//! The TFTP commands: a push to a board's server, a server a board pulls from, and
//! a receiver a board uploads to.
//!
//! TFTP has no flash agent behind it, so these are a group of their own, as the
//! Android commands are. A transfer with a U-Boot console behind it is checked with
//! U-Boot's `crc32`. One with no console is somebody's recovery mode, which can
//! write what it receives, so it shows a plan and asks first.

use std::net::{IpAddr, SocketAddr};
use std::path::Path;

use pyrographer_core::Error;
use pyrographer_core::codec::tftp::{Agreed, PORT};
use pyrographer_core::console;
use pyrographer_core::image::{FileAt, SyncWriter};
use pyrographer_core::progress::{Cancel, Progress};
use pyrographer_core::tftp::{self, Event, PushPlan, ServePlan, UBootPull, UBootPush};
use pyrographer_core::transport::{DEFAULT_BAUD, SerialTransport, UdpTransport};
use pyrographer_core::uboot::{self, InterruptAt, InterruptKeys, UBoot};
use pyrographer_core::verbs;

use super::landing::{self, Landing};
use super::{
    CliError, ProgressRenderer, Run, baud_flag, confirmed_that, echo_console, hex_lower,
    human_bytes, interrupt_at_option, interrupt_keys_option, no_more, show_event, tapped,
    wire_log_option,
};

/// Run a `tftp` action.
pub(super) fn cmd_tftp(mut args: pico_args::Arguments) -> Run {
    let action: Option<String> = args
        .subcommand()
        .map_err(|e| CliError::Usage(format!("tftp needs an action: {e}")))?;
    match action.as_deref() {
        Some("push") => tftp_push(args),
        Some("serve") => tftp_serve(args),
        Some("receive") => tftp_receive(args),
        Some(other) => Err(CliError::Usage(format!(
            "unknown tftp action '{other}'. The actions are {TFTP_ACTIONS}"
        ))),
        None => Err(CliError::Usage(format!(
            "tftp needs an action: {TFTP_ACTIONS}"
        ))),
    }
}

/// Every `tftp` action, for a usage message.
const TFTP_ACTIONS: &str = "push, serve and receive";

/// How long a push with no console asks for, unless `--wait` says otherwise.
const DEFAULT_WAIT_SECONDS: u32 = 30;

/// Where a server or a receiver listens, unless `--bind` says otherwise: every
/// address this machine has, on port 69.
const DEFAULT_BIND: &str = "0.0.0.0";

/// What a non-interactive push to a recovery mode is told.
const NO_TERMINAL_FOR_PUSH: &str = "this command sends a file to a board's TFTP server, which can \
     write what it receives, and needs confirmation, but no terminal is attached. Pass --yes to \
     confirm the push, or --dry-run to print the plan only.";

/// What a non-interactive serve is told.
const NO_TERMINAL_FOR_SERVE: &str = "this command serves a file to a board, which can write what it \
     fetches, and needs confirmation, but no terminal is attached. Pass --yes to confirm the \
     serve, or --dry-run to print the plan only.";

/// An address and port, as `--to` or `--bind` takes them: `192.168.1.1`, or
/// `192.168.1.1:6969`, or `[fe80::1]:69`. A bare address takes port 69.
fn socket_address(text: &str, flag: &str) -> std::result::Result<SocketAddr, CliError> {
    if let Ok(addr) = text.parse::<SocketAddr>() {
        return Ok(addr);
    }
    text.parse::<IpAddr>()
        .map(|ip| SocketAddr::new(ip, PORT))
        .map_err(|_| {
            CliError::Usage(format!(
                "{flag} takes an address, like 192.168.1.1, or an address and a port, like \
                 192.168.1.1:69, and {text:?} is neither"
            ))
        })
}

/// The name a board is told or asks for: `--as`, or the file's own name.
fn transfer_name(path: &str, named: Option<String>) -> std::result::Result<String, CliError> {
    if let Some(name) = named {
        return Ok(name);
    }
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| {
            CliError::Usage(format!(
                "{path} has no file name to tell the board. Name one with --as"
            ))
        })
}

/// Refuse any of `flags`, which belong to another form of the command.
fn refuse_flags(
    args: &mut pico_args::Arguments,
    flags: &[&'static str],
    why: &str,
) -> std::result::Result<(), CliError> {
    for flag in flags {
        let given: Option<String> = args
            .opt_value_from_str(*flag)
            .map_err(|e| CliError::Usage(format!("{flag}: {e}")))?;
        if given.is_some() {
            return Err(CliError::Usage(format!("{flag} {why}")));
        }
    }
    Ok(())
}

/// Refuse any of `switches`, which take no value and belong to another form.
fn refuse_switches(
    args: &mut pico_args::Arguments,
    switches: &[&'static str],
    why: &str,
) -> std::result::Result<(), CliError> {
    for switch in switches {
        if args.contains(*switch) {
            return Err(CliError::Usage(format!("{switch} {why}")));
        }
    }
    Ok(())
}

/// Print one of a transfer's events. A request a server hears, a refusal and a
/// failed transfer are printed always, because a board asking for a name nobody
/// expected is what a failed recovery most needs to show. The rest wait for
/// `--verbose`.
fn show_tftp_event(verbose: bool, event: Event) {
    let always = matches!(
        event,
        Event::Requested { .. }
            | Event::Refused { .. }
            | Event::Failed { .. }
            | Event::Message { .. }
            | Event::Lingering { .. }
    );
    show_event(verbose || always, event);
}

/// How a transfer ran, as a person reads it: the block size and the window.
fn blocks_words(agreed: &Agreed) -> String {
    if agreed.window_size == 1 {
        format!("{}-byte blocks in lock-step", agreed.block_size)
    } else {
        format!(
            "{}-byte blocks in windows of {}",
            agreed.block_size, agreed.window_size
        )
    }
}

/// Open the file a push or a serve sends, measure it, and check it.
///
/// A U-Boot legacy image that its own checksums say is damaged is refused here,
/// before a port is opened or a plan is shown ([`tftp::check_uimage`]).
fn open_file(path: &str) -> std::result::Result<(FileAt, u64), CliError> {
    let mut file = FileAt::open(path)?;
    let len = pyrographer_core::image::ReadAt::size(&file);
    pollster::block_on(tftp::check_uimage(&mut file))?;
    Ok((file, len))
}

/// What `tftp push` reads off the command line.
#[derive(Debug, PartialEq, Eq)]
struct PushArgs {
    /// The file to send.
    path: String,
    /// The name the server is told, where it is not the file's own.
    name: Option<String>,
    /// Whether a console is behind the server, and what goes with each case.
    route: PushRoute,
    /// Print every step of the transfer.
    verbose: bool,
}

/// The two forms of a push.
#[derive(Debug, PartialEq, Eq)]
enum PushRoute {
    /// A server with no console behind it: a board's recovery mode.
    Recovery {
        /// The server.
        to: SocketAddr,
        /// How many seconds to ask for.
        wait: u32,
        /// Skip the confirmation.
        yes: bool,
        /// Print the plan and stop.
        dry_run: bool,
    },
    /// A U-Boot prompt on a serial line, which types `tftpsrv` and checks the load
    /// with `crc32`.
    Console(UBootLine),
}

/// A U-Boot prompt on a serial line, as `--port` and the options that go with it
/// name it, for a load through the prompt.
#[derive(Debug, PartialEq, Eq)]
struct UBootLine {
    /// The serial port.
    port: String,
    /// Its rate.
    baud: u32,
    /// U-Boot's prompt.
    prompt: String,
    /// How many quiet reads in a row each wait allows.
    reads: u32,
    /// When the first Ctrl-C goes out.
    interrupt_at: InterruptAt,
    /// The keys that answer the countdown.
    interrupt_keys: InterruptKeys,
    /// The board's address, set for this session when it differs.
    board: Option<IpAddr>,
    /// Where U-Boot loads the file, where it is not `loadaddr`.
    address: Option<u64>,
    /// Where to write the wire log, if anywhere.
    wire_log: Option<String>,
}

/// Read the options of a load through a U-Boot prompt on `port`. `to` is `--to`,
/// which names the board's address here, and `how` says which command listens on
/// port 69, for the refusal of a port in `--to`.
fn uboot_line(
    args: &mut pico_args::Arguments,
    port: String,
    to: Option<String>,
    how: &str,
) -> std::result::Result<UBootLine, CliError> {
    let board = match to {
        Some(text) => Some(text.parse::<IpAddr>().map_err(|_| {
            CliError::Usage(format!(
                "with --port, --to takes the board's address alone, like 192.168.1.1. {how}, \
                 and {text:?} is not an address"
            ))
        })?),
        None => None,
    };
    let address: Option<u64> = args
        .opt_value_from_fn("--addr", hex_address)
        .map_err(|e| CliError::Usage(format!("--addr: {e}")))?;
    let baud: u32 = args
        .opt_value_from_str("--baud")
        .map_err(|e| CliError::Usage(format!("--baud takes a rate, like 115200: {e}")))?
        .unwrap_or(DEFAULT_BAUD);
    let prompt: String = args
        .opt_value_from_str("--prompt")
        .map_err(|e| CliError::Usage(format!("--prompt takes the prompt to match: {e}")))?
        .unwrap_or_else(|| uboot::DEFAULT_PROMPT.to_string());
    let reads: u32 = args
        .opt_value_from_str("--reads")
        .map_err(|e| CliError::Usage(format!("--reads takes a count: {e}")))?
        .unwrap_or(console::DEFAULT_READS);
    if reads == 0 {
        return Err(CliError::Usage(
            "--reads must be at least 1. With 0, the command waits for no output".to_string(),
        ));
    }
    let wire_log = wire_log_option(args)?;
    let interrupt_at = interrupt_at_option(args)?;
    let interrupt_keys = interrupt_keys_option(args)?;
    Ok(UBootLine {
        port,
        baud,
        prompt,
        reads,
        interrupt_at,
        interrupt_keys,
        board,
        address,
        wire_log,
    })
}

/// The flags of a load through a U-Boot prompt, which the form with no console
/// refuses.
const UBOOT_LINE_FLAGS: [&str; 7] = [
    "--addr",
    "--baud",
    "--prompt",
    "--reads",
    "--interrupt-at",
    "--interrupt",
    "--wire-log",
];

/// Read a hexadecimal address, with or without `0x`, as U-Boot writes one.
pub(super) fn hex_address(text: &str) -> std::result::Result<u64, String> {
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    if !pyrographer_core::codec::is_hex(digits) {
        return Err(format!("{text:?} is not a hexadecimal address"));
    }
    u64::from_str_radix(digits, 16)
        .map_err(|e| format!("{text:?} is not a hexadecimal address: {e}"))
}

/// Read `tftp push`'s file, its server or its port, and the options of that form.
fn parse_push(args: &mut pico_args::Arguments) -> std::result::Result<PushArgs, CliError> {
    let verbose = args.contains("--verbose");
    let name: Option<String> = args
        .opt_value_from_str("--as")
        .map_err(|e| CliError::Usage(format!("--as names the file for the board: {e}")))?;
    let port: Option<String> = args
        .opt_value_from_str("--port")
        .map_err(|e| CliError::Usage(format!("--port names a serial port: {e}")))?;
    let to: Option<String> = args
        .opt_value_from_str("--to")
        .map_err(|e| CliError::Usage(format!("--to names the board's address: {e}")))?;

    let route = if let Some(port) = port {
        refuse_switches(
            args,
            &["--yes", "--dry-run"],
            "is for a push with no console. A push through U-Boot's prompt loads RAM, writes \
             nothing, and asks no confirmation",
        )?;
        refuse_flags(
            args,
            &["--wait"],
            "is for a push with no console. tftpsrv is listening before the push starts",
        )?;
        PushRoute::Console(uboot_line(args, port, to, "tftpsrv listens on port 69")?)
    } else {
        let why = "is for a push through U-Boot's prompt, which --port names";
        refuse_flags(args, &UBOOT_LINE_FLAGS, why)?;
        let Some(to) = to else {
            return Err(CliError::Usage(
                "tftp push needs --to <address>, the board's TFTP server, or --port <path>, a \
                 U-Boot prompt to type tftpsrv at"
                    .to_string(),
            ));
        };
        let to = socket_address(&to, "--to")?;
        let wait: u32 = args
            .opt_value_from_str("--wait")
            .map_err(|e| CliError::Usage(format!("--wait takes a number of seconds: {e}")))?
            .unwrap_or(DEFAULT_WAIT_SECONDS);
        if wait == 0 {
            return Err(CliError::Usage(
                "--wait must be at least 1. A push asks once a second".to_string(),
            ));
        }
        PushRoute::Recovery {
            to,
            wait,
            yes: args.contains("--yes"),
            dry_run: args.contains("--dry-run"),
        }
    };

    let path: String = args.free_from_str().map_err(|_| {
        CliError::Usage("tftp push needs the file to send, as in `tftp push openwrt.bin`".into())
    })?;
    Ok(PushArgs {
        path,
        name,
        route,
        verbose,
    })
}

/// `tftp push`: send a file to a board's TFTP server.
fn tftp_push(mut args: pico_args::Arguments) -> Run {
    let PushArgs {
        path,
        name,
        route,
        verbose,
    } = parse_push(&mut args)?;
    no_more(args)?;

    let name = transfer_name(&path, name)?;
    let (mut file, len) = open_file(&path)?;
    let mut net = UdpTransport::new();
    let cancel = Cancel::new();
    let mut render = ProgressRenderer::new("Sending", "Sent");

    match route {
        PushRoute::Recovery {
            to,
            wait,
            yes,
            dry_run,
        } => {
            let plan = pollster::block_on(tftp::plan_push(&mut net, to, &name, len, wait))?;
            print!("{}", render_push_plan(&path, &plan));
            if dry_run {
                println!("Dry run: nothing was sent.");
                return Ok(());
            }
            if !confirmed_that(yes, NO_TERMINAL_FOR_PUSH)? {
                println!("Nothing was sent.");
                return Ok(());
            }
            eprintln!(
                "Asking {to} to take the file. Start the board's TFTP server now, if it is not \
                 running."
            );
            let sent = pollster::block_on(tftp::push(
                &mut net,
                plan.confirm(),
                &mut file,
                &mut |event| render.render(event),
                &mut |event| show_tftp_event(verbose, event),
                &cancel,
            ))?;
            println!(
                "\nSent {name:?} to {}: {} in {}. Its CRC-32 is {:08x}.",
                sent.peer,
                human_bytes(sent.bytes),
                blocks_words(&sent.agreed),
                sent.crc32
            );
            println!("{}", tftp::NOT_READ_BACK);
            println!("{}", verbs::LEAVE_POWERED);
            Ok(())
        }
        PushRoute::Console(UBootLine {
            port,
            baud,
            prompt,
            reads,
            interrupt_at,
            interrupt_keys,
            board,
            address,
            wire_log,
        }) => {
            let line = SerialTransport::open_at(&port, baud)?;
            let loaded = tapped(line, wire_log.as_deref(), |serial| {
                let mut uboot = UBoot::new(serial)
                    .with_prompt(&prompt)
                    .with_reads(reads)
                    .with_interrupt_at(interrupt_at)
                    .with_interrupt_keys(interrupt_keys);
                pollster::block_on(uboot.interrupt_autoboot(&mut echo_console, &cancel))?;
                eprintln!("\nAt the prompt.");
                Ok(pollster::block_on(tftp::push_through_uboot(
                    &mut uboot,
                    &mut net,
                    &UBootPush {
                        board,
                        address,
                        name: &name,
                        bytes: len,
                    },
                    &mut file,
                    &mut |event| {
                        // The push starts while U-Boot's `Loading: ` line is open
                        // in the transcript, so its first line starts a new one.
                        if matches!(event, Progress::Started { .. }) {
                            eprintln!();
                        }
                        render.render(event)
                    },
                    &mut |event| show_tftp_event(verbose, event),
                    &mut echo_console,
                    &cancel,
                ))?)
            })?;
            println!(
                "\nLoaded {path} into the board's RAM at {:#x}: {} in {}. U-Boot's crc32 agrees \
                 with the file's, {:08x}.",
                loaded.address,
                human_bytes(loaded.transfer.bytes),
                blocks_words(&loaded.transfer.agreed),
                loaded.transfer.crc32
            );
            println!("Nothing was written to the board's storage.");
            eprintln!(
                "The board is at its prompt. `pyrographer term --port {port}{}` types at it.",
                baud_flag(baud)
            );
            Ok(())
        }
    }
}

/// The plan a person agrees to before a push to a recovery mode.
fn render_push_plan(path: &str, plan: &PushPlan) -> String {
    format!(
        "\n\
         This will send a file by TFTP to the server at {to}.\n\
         \n  \
         file   {path}, {size}\n  \
         name   {name:?}, the name the server is told\n  \
         from   {from}, the address this machine faces {ip} from\n  \
         asks   once a second, for up to {wait} seconds, until the server answers\n\
         \n\
         Warning: {not_read_back}\n\
         A board in a recovery mode can write what it receives to its flash.\n\
         {leave_powered}\n",
        to = plan.to,
        size = human_bytes(plan.bytes),
        name = plan.name,
        from = plan.from,
        ip = plan.to.ip(),
        wait = plan.attempts,
        not_read_back = tftp::NOT_READ_BACK,
        leave_powered = verbs::LEAVE_POWERED,
    )
}

/// What `tftp serve` reads off the command line.
#[derive(Debug, PartialEq, Eq)]
struct ServeArgs {
    path: String,
    name: Option<String>,
    bind: SocketAddr,
    route: ServeRoute,
    verbose: bool,
}

/// The two forms of a serve.
#[derive(Debug, PartialEq, Eq)]
enum ServeRoute {
    /// A board with no console behind it: a recovery mode that fetches a file.
    Recovery {
        /// Skip the confirmation.
        yes: bool,
        /// Print the plan and stop.
        dry_run: bool,
        /// Serve the file under whatever name a board reads.
        any_name: bool,
        /// How many seconds to listen on after the transfer.
        linger: u32,
    },
    /// A U-Boot prompt on a serial line, which types `tftpboot` and checks the load
    /// with `crc32`.
    Console(UBootLine),
}

fn parse_serve(args: &mut pico_args::Arguments) -> std::result::Result<ServeArgs, CliError> {
    let verbose = args.contains("--verbose");
    let name: Option<String> = args
        .opt_value_from_str("--as")
        .map_err(|e| CliError::Usage(format!("--as names the file the board asks for: {e}")))?;
    let bind = bind_option(args)?;
    let port: Option<String> = args
        .opt_value_from_str("--port")
        .map_err(|e| CliError::Usage(format!("--port names a serial port: {e}")))?;
    let route = match port {
        Some(port) => {
            refuse_switches(
                args,
                &["--yes", "--dry-run"],
                "is for a serve with no console. A serve through U-Boot's prompt loads RAM, \
                 writes nothing, and asks no confirmation",
            )?;
            refuse_switches(
                args,
                &["--any-name"],
                "is for a serve with no console. Through U-Boot's prompt, pyrographer types \
                 the name itself",
            )?;
            refuse_flags(
                args,
                &["--linger"],
                "is for a serve with no console. Through U-Boot's prompt, its crc32 reports \
                 the result",
            )?;
            let to: Option<String> = args
                .opt_value_from_str("--to")
                .map_err(|e| CliError::Usage(format!("--to names the board's address: {e}")))?;
            ServeRoute::Console(uboot_line(
                args,
                port,
                to,
                "tftpboot asks this machine's port 69",
            )?)
        }
        None => {
            let why = "is for a serve through U-Boot's prompt, which --port names";
            refuse_flags(args, &UBOOT_LINE_FLAGS, why)?;
            refuse_flags(args, &["--to"], why)?;
            let any_name = args.contains("--any-name");
            if any_name && name.is_some() {
                return Err(CliError::Usage(
                    "--any-name serves the file under every name a board asks for, so --as \
                     has no name to set"
                        .to_string(),
                ));
            }
            let linger: u32 = args
                .opt_value_from_str("--linger")
                .map_err(|e| CliError::Usage(format!("--linger takes a number of seconds: {e}")))?
                .unwrap_or(0);
            ServeRoute::Recovery {
                yes: args.contains("--yes"),
                dry_run: args.contains("--dry-run"),
                any_name,
                linger,
            }
        }
    };
    let path: String = args.free_from_str().map_err(|_| {
        CliError::Usage(
            "tftp serve needs the file to serve, as in `tftp serve recovery.itb`".into(),
        )
    })?;
    Ok(ServeArgs {
        path,
        name,
        bind,
        route,
        verbose,
    })
}

/// Read `--bind`, where a server or a receiver listens.
fn bind_option(args: &mut pico_args::Arguments) -> std::result::Result<SocketAddr, CliError> {
    let bind: Option<String> = args
        .opt_value_from_str("--bind")
        .map_err(|e| CliError::Usage(format!("--bind takes an address: {e}")))?;
    socket_address(bind.as_deref().unwrap_or(DEFAULT_BIND), "--bind")
}

/// `tftp serve`: serve one file to the first board that asks for it by name, or
/// load it through a U-Boot prompt that asks for it.
fn tftp_serve(mut args: pico_args::Arguments) -> Run {
    let ServeArgs {
        path,
        name,
        bind,
        route,
        verbose,
    } = parse_serve(&mut args)?;
    no_more(args)?;

    let name = transfer_name(&path, name)?;
    let (mut file, len) = open_file(&path)?;
    let mut net = UdpTransport::new();
    // The port is bound before the plan is shown, or before a console is typed
    // at, so a port this program cannot bind is refused before anything else.
    let mut listener = pollster::block_on(tftp::listen(&mut net, bind, &name))?;
    let cancel = Cancel::new();

    let (yes, dry_run, any_name, linger) = match route {
        ServeRoute::Recovery {
            yes,
            dry_run,
            any_name,
            linger,
        } => (yes, dry_run, any_name, linger),
        ServeRoute::Console(UBootLine {
            port,
            baud,
            prompt,
            reads,
            interrupt_at,
            interrupt_keys,
            board,
            address,
            wire_log,
        }) => {
            let mut render = ProgressRenderer::new("Serving", "Served");
            let line = SerialTransport::open_at(&port, baud)?;
            let loaded = tapped(line, wire_log.as_deref(), |serial| {
                let mut uboot = UBoot::new(serial)
                    .with_prompt(&prompt)
                    .with_reads(reads)
                    .with_interrupt_at(interrupt_at)
                    .with_interrupt_keys(interrupt_keys);
                pollster::block_on(uboot.interrupt_autoboot(&mut echo_console, &cancel))?;
                eprintln!("\nAt the prompt.");
                Ok(pollster::block_on(tftp::pull_through_uboot(
                    &mut uboot,
                    &mut net,
                    &mut listener,
                    &UBootPull {
                        board,
                        address,
                        bytes: len,
                    },
                    &mut file,
                    &mut |event| {
                        // The transfer starts while U-Boot's `Loading: ` line is
                        // open in the transcript, so its first line starts a new
                        // one.
                        if matches!(event, Progress::Started { .. }) {
                            eprintln!();
                        }
                        render.render(event)
                    },
                    &mut |event| show_tftp_event(verbose, event),
                    &mut echo_console,
                    &cancel,
                ))?)
            })?;
            println!(
                "\nLoaded {path} into the board's RAM at {:#x}: {} in {}. U-Boot's crc32 agrees \
                 with the file's, {:08x}.",
                loaded.address,
                human_bytes(loaded.transfer.bytes),
                blocks_words(&loaded.transfer.agreed),
                loaded.transfer.crc32
            );
            println!(
                "Nothing was written to the board's storage. U-Boot's serverip is {} for this \
                 session, and nothing was saved.",
                loaded.transfer.local.ip()
            );
            eprintln!(
                "The board is at its prompt. `pyrographer term --port {port}{}` types at it.",
                baud_flag(baud)
            );
            return Ok(());
        }
    };

    let mut plan = tftp::plan_serve(listener, len).lingering(linger);
    if any_name {
        plan = plan.answering_any_name();
    }
    print!("{}", render_serve_plan(&path, &plan));
    if dry_run {
        println!("Dry run: the port was bound to check it, and nothing was served.");
        return Ok(());
    }
    if !confirmed_that(yes, NO_TERMINAL_FOR_SERVE)? {
        println!("Nothing was served.");
        return Ok(());
    }

    let asked = if any_name {
        "any name".to_string()
    } else {
        format!("{name:?}")
    };
    eprintln!(
        "Waiting for a board to ask for {asked} on {}. Press Ctrl-C to stop.",
        plan.listener().local()
    );
    let mut render = ProgressRenderer::new("Serving", "Served");
    let served = pollster::block_on(tftp::serve(
        &mut net,
        plan.confirm(),
        &mut file,
        &mut |event| render.render(event),
        &mut |event| show_tftp_event(verbose, event),
        &cancel,
    ))?;
    let served_as = if any_name {
        path.clone()
    } else {
        format!("{name:?}")
    };
    println!(
        "\nServed {served_as} to {}: {} in {}. Its CRC-32 is {:08x}.",
        served.peer,
        human_bytes(served.bytes),
        blocks_words(&served.agreed),
        served.crc32
    );
    println!("{}", tftp::NOT_READ_BACK);
    println!("{}", verbs::LEAVE_POWERED);
    Ok(())
}

/// The plan a person agrees to before a serve.
fn render_serve_plan<S>(path: &str, plan: &ServePlan<S>) -> String {
    let listener = plan.listener();
    let local = listener.local();
    let (name, listens) = if plan.any_name() {
        (
            "any name a board asks for, each one printed".to_string(),
            format!(
                "on {local}. Every client that reads from it gets this file, and a write is \
                 refused."
            ),
        )
    } else {
        (
            format!("{:?}, the only name served", listener.name()),
            format!("on {local}. Every other name asked for is refused and reported."),
        )
    };
    let ends = match plan.linger() {
        0 => "after one complete transfer".to_string(),
        seconds => format!(
            "after one complete transfer, then listens up to {seconds} seconds more, serves \
             nothing, and prints any datagram that is not TFTP"
        ),
    };
    format!(
        "\n\
         This will serve a file by TFTP to the first board that asks for it.\n\
         \n  \
         file      {path}, {size}\n  \
         name      {name}\n  \
         listens   {listens}\n  \
         ends      {ends}\n\
         \n\
         Warning: {not_read_back}\n\
         A board in a recovery mode can write what it fetches to its flash.\n\
         {leave_powered}\n",
        size = human_bytes(plan.bytes()),
        not_read_back = tftp::NOT_READ_BACK,
        leave_powered = verbs::LEAVE_POWERED,
    )
}

/// What `tftp receive` reads off the command line.
#[derive(Debug, PartialEq, Eq)]
struct ReceiveArgs {
    path: String,
    name: String,
    bind: SocketAddr,
    force: bool,
    verbose: bool,
    /// The CRC-32 the received file must have, where the person knows it.
    crc32: Option<u32>,
    /// The SHA-256 the received file must have, where the person knows it.
    sha256: Option<[u8; 32]>,
    /// The most the file can hold, in bytes.
    max_size: u64,
}

/// Read a byte count: decimal digits, with an optional `K`, `M`, `G` or `T` for
/// KiB, MiB, GiB or TiB.
fn size_value(text: &str) -> std::result::Result<u64, String> {
    let (digits, scale) = match text.char_indices().last() {
        Some((at, unit)) if unit.is_ascii_alphabetic() => {
            let shift = match unit.to_ascii_uppercase() {
                'K' => 10,
                'M' => 20,
                'G' => 30,
                'T' => 40,
                other => return Err(format!("`{other}` is not K, M, G or T")),
            };
            (&text[..at], shift)
        }
        _ => (text, 0),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("`{text}` is not a byte count, such as 4G or 512M"));
    }
    digits
        .parse::<u64>()
        .ok()
        .and_then(|count| count.checked_mul(1 << scale))
        .filter(|&bytes| bytes > 0)
        .ok_or_else(|| format!("`{text}` is not a byte count this can hold"))
}

/// Read a CRC-32 written as eight hex digits, with or without `0x`.
fn crc32_value(text: &str) -> std::result::Result<u32, String> {
    let digits = text.strip_prefix("0x").unwrap_or(text);
    if digits.len() != 8 || !pyrographer_core::codec::is_hex(digits) {
        return Err(format!(
            "{text:?} is not a CRC-32, which is eight hex digits"
        ));
    }
    u32::from_str_radix(digits, 16).map_err(|e| format!("{text:?} is not a CRC-32: {e}"))
}

/// Read a SHA-256 written as 64 hex digits, as `sha256sum` prints one.
fn sha256_value(text: &str) -> std::result::Result<[u8; 32], String> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 || !bytes.iter().all(u8::is_ascii_hexdigit) {
        return Err(format!("{text:?} is not a SHA-256, which is 64 hex digits"));
    }
    let mut digest = [0u8; 32];
    for (byte, pair) in digest.iter_mut().zip(bytes.chunks(2)) {
        let pair = std::str::from_utf8(pair).map_err(|e| e.to_string())?;
        *byte = u8::from_str_radix(pair, 16).map_err(|e| e.to_string())?;
    }
    Ok(digest)
}

fn parse_receive(args: &mut pico_args::Arguments) -> std::result::Result<ReceiveArgs, CliError> {
    let force = args.contains("--force");
    let verbose = args.contains("--verbose");
    let name: String = args.value_from_str("--name").map_err(|e| {
        CliError::Usage(format!(
            "tftp receive needs --name <name>, the name the board writes: {e}"
        ))
    })?;
    let bind = bind_option(args)?;
    let crc32: Option<u32> = args
        .opt_value_from_fn("--crc32", crc32_value)
        .map_err(|e| CliError::Usage(format!("--crc32: {e}")))?;
    let sha256: Option<[u8; 32]> = args
        .opt_value_from_fn("--sha256", sha256_value)
        .map_err(|e| CliError::Usage(format!("--sha256: {e}")))?;
    let max_size = args
        .opt_value_from_fn("--max-size", size_value)
        .map_err(|e| CliError::Usage(format!("--max-size: {e}")))?
        .unwrap_or(tftp::RECEIVE_LIMIT);
    let path: String = args.free_from_str().map_err(|_| {
        CliError::Usage(
            "tftp receive needs the file to write, as in `tftp receive factory.bin --name \
             factory.bin`"
                .into(),
        )
    })?;
    Ok(ReceiveArgs {
        path,
        name,
        bind,
        force,
        verbose,
        crc32,
        sha256,
        max_size,
    })
}

/// `tftp receive`: take one file a board writes, by name.
///
/// The file lands as `dump`'s does: written to `<file>.partial`, and renamed to
/// `<file>` only once the transfer has ended whole and agrees with any checksum
/// the person named. A transfer that fails, or a file that disagrees, stays under
/// the `.partial` name, and `<file>` is left as it was.
fn tftp_receive(mut args: pico_args::Arguments) -> Run {
    let ReceiveArgs {
        path,
        name,
        bind,
        force,
        verbose,
        crc32,
        sha256,
        max_size,
    } = parse_receive(&mut args)?;
    no_more(args)?;

    // Existing files are refused before anything is bound, as `dump` refuses them.
    // The partial file is created by the first block that arrives, so stopping the
    // wait for a board leaves nothing for the next run to refuse.
    landing::check(&path, force)?;
    let mut net = UdpTransport::new();
    let listener = pollster::block_on(tftp::listen(&mut net, bind, &name))?;
    let mut out = SyncWriter::new(Landing::at(&path));

    eprintln!(
        "Waiting on {} for a board to write {name:?}. Press Ctrl-C to stop.",
        listener.local()
    );
    let cancel = Cancel::new();
    let mut render = ProgressRenderer::new("Receiving", "Received");
    let got = pollster::block_on(tftp::receive(
        &mut net,
        listener,
        max_size,
        &mut out,
        &mut |event| render.render(event),
        &mut |event| show_tftp_event(verbose, event),
        &cancel,
    ));
    let got = match got {
        Ok(got) => got,
        Err(error) => {
            if let Some(partial) = out.into_inner().kept() {
                eprintln!(
                    "Warning: the transfer did not finish. What arrived is in {partial}, and \
                     {path} was left as it was."
                );
            }
            return Err(error.into());
        }
    };
    let landing = out.into_inner();
    let digest = landing.digest();

    let mut disagreements = Vec::new();
    if let Some(expected) = crc32
        && expected != got.crc32
    {
        disagreements.push(format!(
            "its CRC-32 is {:08x}, and --crc32 named {expected:08x}",
            got.crc32
        ));
    }
    if let Some(expected) = sha256
        && expected != digest
    {
        disagreements.push(format!(
            "its SHA-256 is {}, and --sha256 named {}",
            hex_lower(&digest),
            hex_lower(&expected)
        ));
    }
    if !disagreements.is_empty() {
        return Err(Error::Protocol(format!(
            "the file {} sent is not the one named: {}. It is in {}, and {path} was left as it \
             was.",
            got.peer,
            disagreements.join(", and "),
            landing.partial()
        ))
        .into());
    }

    landing.land()?;
    println!(
        "\nReceived {name:?} from {}: {} into {path}. Its CRC-32 is {:08x}.",
        got.peer,
        human_bytes(got.bytes),
        got.crc32
    );
    println!("SHA-256:      {}", hex_lower(&digest));
    match (crc32, sha256) {
        (None, None) => println!(
            "Compare it with the board's own: crc32 <address> {:x} at the prompt.",
            got.bytes
        ),
        (Some(_), None) => println!("It agrees with the CRC-32 --crc32 named."),
        (None, Some(_)) => println!("It agrees with the SHA-256 --sha256 named."),
        (Some(_), Some(_)) => {
            println!("It agrees with the CRC-32 and the SHA-256 --crc32 and --sha256 named.")
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn arguments(free: &[&str]) -> pico_args::Arguments {
        pico_args::Arguments::from_vec(free.iter().map(OsString::from).collect())
    }

    /// A checksum to hold a received file to is written as a tool prints it:
    /// eight hex digits for a CRC-32, as U-Boot's `crc32` shows one, and 64 for a
    /// SHA-256, as `sha256sum` does. Anything shorter or longer is refused, so a
    /// value cut off in a paste is not taken for another.
    #[test]
    fn a_receive_reads_the_checksums_it_is_held_to() {
        let args = parse_receive(&mut arguments(&[
            "big.bin",
            "--name",
            "big.bin",
            "--crc32",
            "0x3cfa2317",
            "--sha256",
            "2ce12a53e34c096e820b2028575574c95df76b4cfe1b3143d415ff34f5e0102b",
        ]))
        .expect("both read");
        assert_eq!(args.crc32, Some(0x3cfa_2317));
        assert_eq!(args.sha256.map(|d| d[0]), Some(0x2c));
        assert_eq!(args.sha256.map(|d| d[31]), Some(0x2b));

        assert!(crc32_value("3cfa231").is_err());
        assert!(crc32_value("3cfa23170").is_err());
        assert!(crc32_value("3cfa231g").is_err());
        assert!(sha256_value("2ce12a53").is_err());
        assert!(sha256_value(&"z".repeat(64)).is_err());
    }

    #[test]
    fn an_address_takes_port_69_unless_it_names_one() {
        assert_eq!(
            socket_address("192.168.1.1", "--to").unwrap(),
            "192.168.1.1:69".parse().unwrap()
        );
        assert_eq!(
            socket_address("192.168.1.1:6969", "--to").unwrap(),
            "192.168.1.1:6969".parse().unwrap()
        );
        assert_eq!(socket_address("[fe80::1]:69", "--to").unwrap().port(), 69);
        assert!(socket_address("board", "--to").is_err());
    }

    /// A push with no console says, before anything is agreed to, that nothing
    /// reads the write back and that the board stays powered until it is done.
    #[test]
    fn a_push_plan_says_to_leave_the_board_powered() {
        let plan = PushPlan {
            to: "192.168.1.1:69".parse().unwrap(),
            from: "192.168.1.254".parse().unwrap(),
            name: "openwrt.bin".to_string(),
            bytes: 3 << 20,
            attempts: 30,
        };
        let rendered = render_push_plan("openwrt.bin", &plan);
        assert!(rendered.contains(tftp::NOT_READ_BACK), "{rendered}");
        assert!(
            rendered.ends_with(&format!("{}\n", verbs::LEAVE_POWERED)),
            "{rendered}"
        );
    }

    #[test]
    fn a_push_with_no_console_takes_its_server_and_asks() {
        let mut args = arguments(&["--to", "192.168.1.1", "--wait", "5", "openwrt.bin"]);
        let parsed = parse_push(&mut args).unwrap();
        assert_eq!(
            parsed.route,
            PushRoute::Recovery {
                to: "192.168.1.1:69".parse().unwrap(),
                wait: 5,
                yes: false,
                dry_run: false
            }
        );
        assert_eq!(parsed.path, "openwrt.bin");
    }

    #[test]
    fn a_push_through_a_console_takes_the_line_and_an_address() {
        let mut args = arguments(&[
            "--port",
            "/dev/ttyUSB0",
            "--to",
            "192.168.1.1",
            "--addr",
            "0x46000000",
            "payload.bin",
        ]);
        let parsed = parse_push(&mut args).unwrap();
        let PushRoute::Console(line) = parsed.route else {
            panic!("a console push");
        };
        assert_eq!(line.board, Some("192.168.1.1".parse().unwrap()));
        assert_eq!(line.address, Some(0x4600_0000));
    }

    #[test]
    fn a_serve_through_a_console_takes_the_line_and_refuses_the_plan_flags() {
        let mut args = arguments(&[
            "--port",
            "/dev/ttyUSB0",
            "--bind",
            "192.168.0.10",
            "--to",
            "192.168.0.1",
            "--addr",
            "0x81800000",
            "chainloader.itb",
        ]);
        let parsed = parse_serve(&mut args).unwrap();
        assert_eq!(parsed.bind, "192.168.0.10:69".parse().unwrap());
        let ServeRoute::Console(line) = parsed.route else {
            panic!("a console serve");
        };
        assert_eq!(line.port, "/dev/ttyUSB0");
        assert_eq!(line.board, Some("192.168.0.1".parse().unwrap()));
        assert_eq!(line.address, Some(0x8180_0000));
        assert!(line.interrupt_keys.is_ctrl_c());

        let mut keyed = arguments(&["--port", "/dev/ttyUSB0", "--interrupt", "esc", "f.bin"]);
        let ServeRoute::Console(line) = parse_serve(&mut keyed).unwrap().route else {
            panic!("a console serve");
        };
        assert_eq!(line.interrupt_keys.bytes(), &[0x1b]);

        let mut console_yes = arguments(&["--port", "/dev/ttyUSB0", "--yes", "f.bin"]);
        assert!(parse_serve(&mut console_yes).is_err());
        let mut recovery_keys = arguments(&["--interrupt", "esc", "f.bin"]);
        assert!(parse_serve(&mut recovery_keys).is_err());
        let mut recovery_to = arguments(&["--to", "192.168.0.1", "f.bin"]);
        assert!(parse_serve(&mut recovery_to).is_err());
        let mut recovery_addr = arguments(&["--addr", "0x1000", "f.bin"]);
        assert!(parse_serve(&mut recovery_addr).is_err());
    }

    /// A flag that belongs to the other form is refused, rather than dropped: a
    /// confirmation flag on a push that asks none, or a console flag on a push that
    /// has none, would leave a person believing in something that is not there.
    #[test]
    fn a_flag_for_the_other_form_is_refused() {
        let mut console_yes = arguments(&["--port", "/dev/ttyUSB0", "--yes", "f.bin"]);
        assert!(parse_push(&mut console_yes).is_err());
        let mut console_wait = arguments(&["--port", "/dev/ttyUSB0", "--wait", "5", "f.bin"]);
        assert!(parse_push(&mut console_wait).is_err());
        let mut recovery_addr = arguments(&["--to", "10.0.0.1", "--addr", "0x1000", "f.bin"]);
        assert!(parse_push(&mut recovery_addr).is_err());
        let mut recovery_keys =
            arguments(&["--to", "10.0.0.1", "--interrupt", "ctrl-c,z,h", "f.bin"]);
        assert!(parse_push(&mut recovery_keys).is_err());
        let mut console_port_in_to =
            arguments(&["--port", "/dev/ttyUSB0", "--to", "192.168.1.1:69", "f.bin"]);
        assert!(parse_push(&mut console_port_in_to).is_err());
        let mut neither = arguments(&["f.bin"]);
        assert!(parse_push(&mut neither).is_err());
    }

    /// `--any-name` and `--linger` shape a serve with no console. Through a
    /// console they are refused, and `--as` beside `--any-name` names nothing.
    #[test]
    fn any_name_and_linger_belong_to_a_serve_with_no_console() {
        let mut args = arguments(&["--any-name", "--linger", "120", "--yes", "f.bin"]);
        let ServeRoute::Recovery {
            any_name, linger, ..
        } = parse_serve(&mut args).unwrap().route
        else {
            panic!("a serve with no console");
        };
        assert!(any_name);
        assert_eq!(linger, 120);

        let mut plain = arguments(&["f.bin"]);
        let ServeRoute::Recovery {
            any_name, linger, ..
        } = parse_serve(&mut plain).unwrap().route
        else {
            panic!("a serve with no console");
        };
        assert!(!any_name);
        assert_eq!(linger, 0);

        let mut console_any = arguments(&["--port", "/dev/ttyUSB0", "--any-name", "f.bin"]);
        assert!(parse_serve(&mut console_any).is_err());
        let mut console_linger = arguments(&["--port", "/dev/ttyUSB0", "--linger", "5", "f.bin"]);
        assert!(parse_serve(&mut console_linger).is_err());
        let mut named = arguments(&["--any-name", "--as", "x.bin", "f.bin"]);
        assert!(parse_serve(&mut named).is_err());
    }

    #[test]
    fn a_serve_listens_on_every_address_unless_bound() {
        let mut args = arguments(&["recovery.itb"]);
        assert_eq!(
            parse_serve(&mut args).unwrap().bind,
            "0.0.0.0:69".parse().unwrap()
        );
        let mut bound = arguments(&["--bind", "192.168.1.254", "recovery.itb"]);
        assert_eq!(
            parse_serve(&mut bound).unwrap().bind,
            "192.168.1.254:69".parse().unwrap()
        );
    }

    /// A receive takes 4 GiB unless told otherwise, and a limit is written as a
    /// person writes a size.
    #[test]
    fn a_receive_reads_the_most_it_takes() {
        let mut plain = arguments(&["--name", "up.bin", "out.bin"]);
        assert_eq!(
            parse_receive(&mut plain).unwrap().max_size,
            tftp::RECEIVE_LIMIT
        );
        let mut named = arguments(&["--name", "up.bin", "--max-size", "8G", "out.bin"]);
        assert_eq!(parse_receive(&mut named).unwrap().max_size, 8 << 30);

        assert_eq!(size_value("512m"), Ok(512 << 20));
        assert_eq!(size_value("1000"), Ok(1000));
        for wrong in ["", "G", "4X", "-1", "+4G", "0", "4.5G", "99999999999T"] {
            assert!(size_value(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_receive_needs_the_name_the_board_writes() {
        let mut args = arguments(&["out.bin"]);
        assert!(parse_receive(&mut args).is_err());
        let mut named = arguments(&["--name", "up.bin", "out.bin"]);
        let parsed = parse_receive(&mut named).unwrap();
        assert_eq!(
            (parsed.name.as_str(), parsed.path.as_str()),
            ("up.bin", "out.bin")
        );
    }

    #[test]
    fn the_name_defaults_to_the_files_own() {
        assert_eq!(
            transfer_name("/tmp/build/openwrt.itb", None).unwrap(),
            "openwrt.itb"
        );
        assert_eq!(
            transfer_name("/tmp/build/openwrt.itb", Some("x.bin".into())).unwrap(),
            "x.bin"
        );
    }

    #[test]
    fn a_hex_address_reads_with_or_without_its_prefix() {
        assert_eq!(hex_address("0x40400000"), Ok(0x4040_0000));
        assert_eq!(hex_address("40400000"), Ok(0x4040_0000));
        assert!(hex_address("forty").is_err());
    }
}
