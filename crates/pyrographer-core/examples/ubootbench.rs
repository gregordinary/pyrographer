//! A bench pass of the serial console against a real U-Boot, run in QEMU.
//!
//! Everything the console and the U-Boot driver do is pinned against a scripted
//! serial line. A script agrees with the code that was written to it, so this pass
//! puts the same code in front of mainline U-Boot itself: the board is
//! `qemu-system-aarch64 -M virt`, its console is a pseudo-terminal, and the far end
//! of every check is pyrographer's own CLI.
//!
//! It is the instrument, not the driver. What it adds is the board's lifecycle.
//! QEMU starts with the CPU stopped, and the board is powered on through QEMU's QMP
//! socket. The CLI starts as soon as U-Boot has printed its first line, so it
//! attaches partway through the boot log and meets the countdown or the boot menu,
//! as it does when a person starts it just after power-on.
//!
//! # A property of QEMU, not of a board
//!
//! In QEMU 8.2, a byte that reaches the emulated PL011 before U-Boot has set the
//! UART up leaves the console's input stuck for the rest of the session. Nothing
//! typed afterwards arrives. The CLI sends Ctrl-C as soon as it opens the port,
//! which is right for a board, where a byte sent before the UART is up is lost.
//! So the CLI is never started before the board has spoken. The harness holds its
//! own handle on the port from power-on, and reads only that first output, so QEMU
//! sees a reader throughout and nothing the CLI needs is lost.
//!
//! # Running
//!
//! `bench/run-uboot-bench.sh` builds the three U-Boot images and runs this. By hand:
//!
//! ```text
//! cargo build --release -p pyrographer --bin pyrographer
//! cargo build --release -p pyrographer-core --example ubootbench
//! ./target/release/examples/ubootbench --cli target/release/pyrographer \
//!     --base <u-boot.bin> --menu <u-boot.bin with AUTOBOOT_MENU_SHOW> \
//!     --keyed <u-boot.bin with AUTOBOOT_KEYED>
//! ```
//!
//! It needs no privilege. Linux only: it watches `/proc` to know when the CLI has
//! opened the port.
//!
//! # A person at a terminal
//!
//! `term` reads its keys from a terminal and refuses a pipe. Pass 6 gives it one
//! with util-linux's `script`, which runs a command on a pseudo-terminal of its own
//! and passes what the harness writes to it on as keys.
//!
//! # TFTP
//!
//! With `--net`, four more passes drive `tftp push`, `tftp serve` and `tftp receive`
//! against the same U-Boot, over a network. The harness must then be root of a
//! network namespace of its own, which `unshare -rn` gives an unprivileged user.
//! It makes a tap device at `192.168.1.254/24`, the address OpenWrt's BPI-R3 U-Boot
//! pulls from, and QEMU puts the board's NIC on it. Port 69 binds there with no
//! privilege on the real machine. Every transfer is checked with U-Boot's own
//! `crc32`, or byte for byte for an upload.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use pyrographer_core::codec::console::{Console, Pattern};
use pyrographer_core::codec::crc::crc32;
use pyrographer_core::console::{self, Patience};
use pyrographer_core::progress::Cancel;
use pyrographer_core::transport::{Serial, SerialTransport};
use pyrographer_core::uboot::AUTOBOOT_BANNER;

/// What the boot-menu build's default entry prints when it runs.
const DEFAULT_RAN: &str = "DEFAULT-RAN";
/// What its second entry, the one standing in for an install, prints.
const DANGER_RAN: &str = "DANGER-RAN";
/// What every boot menu prints beneath its entries.
const BOOT_MENU: &str = "Press UP/DOWN to move, ENTER to select";
/// What a keyed autoboot prints in place of the plain banner, by default.
const KEYED_NOTICE: &str = "Autoboot in ";

/// How long one CLI command may take before the bench gives up on it.
const CLI_DEADLINE: Duration = Duration::from_secs(90);

fn main() {
    let args = match Args::parse() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };

    let mut bench = Bench::default();
    if let Err(message) = run(&args, &mut bench) {
        bench.record("the bench ran to its end", false, message);
    }
    let _ = std::fs::remove_dir_all(&args.files);
    bench.report();
    std::process::exit(if bench.failed() { 1 } else { 0 });
}

// ---------------------------------------------------------------------------
// The passes
// ---------------------------------------------------------------------------

fn run(args: &Args, bench: &mut Bench) -> Result<(), String> {
    println!("== pass 1: the base build, interrupted during its boot ==");
    let mut board = Board::start(args, &args.base, "base", false)?;
    let version = cli_from_boot(args, &mut board, &["uboot", "--cmd", "version"])?;
    bench.record(
        "uboot reaches the prompt from partway through the boot",
        version.status.success(),
        version.verdict(),
    );
    bench.record(
        "and answers with U-Boot's version",
        version.stdout.contains("U-Boot 20"),
        first_line(&version.stdout),
    );
    bench.record(
        "the countdown was stopped, not run out",
        version.stderr.contains(as_text(AUTOBOOT_BANNER))
            && !version.stderr.contains("Scanning for bootflows"),
        "the banner is in the transcript, and no boot was attempted",
    );

    println!();
    println!("== pass 2: a prompt inside command output ==");
    let crc = cli(
        args,
        &board.pty,
        &["uboot", "--cmd", "crc32 0x40000000 0x100"],
    )?;
    let line = crc.stdout.trim();
    bench.record(
        "crc32's `==> ` line comes back whole",
        crc.status.success() && is_crc32_line(line),
        line,
    );
    let next = cli(args, &board.pty, &["uboot", "--cmd", "echo after-crc32"])?;
    bench.record(
        "the next command reads its own output",
        next.status.success() && next.stdout.trim() == "after-crc32",
        next.stdout.trim(),
    );

    println!();
    println!("== pass 2b: interrupting at the countdown, at a waiting prompt ==");
    let probed = cli(
        args,
        &board.pty,
        &[
            "uboot",
            "--interrupt-at",
            "countdown",
            "--cmd",
            "echo probed",
        ],
    )?;
    bench.record(
        "a silent line is asked once, and the prompt answers",
        probed.status.success() && probed.stdout.trim() == "probed",
        probed.verdict(),
    );

    println!();
    println!("== pass 3: the port is claimed ==");
    claim_pass(args, &board, bench)?;
    drop(board);

    println!();
    println!("== pass 3b: interrupting at the countdown, during the boot ==");
    let mut board = Board::start(args, &args.base, "base", false)?;
    let version = cli_from_boot(
        args,
        &mut board,
        &["uboot", "--interrupt-at", "countdown", "--cmd", "version"],
    )?;
    bench.record(
        "uboot waits for the countdown, then reaches the prompt",
        version.status.success() && version.stdout.contains("U-Boot 20"),
        version.verdict(),
    );
    bench.record(
        "and the countdown was stopped, not run out",
        version.stderr.contains(as_text(AUTOBOOT_BANNER))
            && !version.stderr.contains("Scanning for bootflows"),
        "the banner is in the transcript, and no boot was attempted",
    );
    drop(board);

    match &args.keyed {
        Some(keyed) => keyed_pass(args, keyed, bench)?,
        None => {
            println!();
            println!("no --keyed: the keyed-autoboot pass was not run.");
        }
    }
    match &args.menu {
        Some(menu) => menu_passes(args, menu, bench)?,
        None => {
            println!();
            println!("no --menu: the boot-menu passes were not run.");
        }
    }
    if args.net {
        tftp_passes(args, bench)?;
    } else {
        println!();
        println!(
            "no --net: the TFTP passes were not run. They need a network namespace of their \
             own, which run-uboot-bench.sh makes with unshare -rn where the host allows it."
        );
    }
    Ok(())
}

/// Pass 3c, against the build whose autoboot stops only for its own string.
fn keyed_pass(args: &Args, keyed: &Path, bench: &mut Bench) -> Result<(), String> {
    println!();
    println!("== pass 3c: a keyed autoboot, stopped by named keys ==");
    let mut board = Board::start(args, keyed, "keyed", false)?;
    let version = cli_from_boot(
        args,
        &mut board,
        &["uboot", "--interrupt", "ctrl-c,z,h", "--cmd", "version"],
    )?;
    bench.record(
        "the named keys stop a keyed autoboot, and the prompt answers",
        version.status.success() && version.stdout.contains("U-Boot 20"),
        version.verdict(),
    );
    bench.record(
        "the countdown was the keyed one, stopped, not run out",
        version.stderr.contains(KEYED_NOTICE) && !version.stderr.contains("Scanning for bootflows"),
        "the keyed notice is in the transcript, and no boot was attempted",
    );
    bench.record(
        "the line was cleared once the prompt appeared",
        version.stderr.contains("<INTERRUPT>"),
        "U-Boot printed <INTERRUPT> for the Ctrl-C at its prompt",
    );
    Ok(())
}

/// Passes 4 to 6, against the build with a boot menu.
fn menu_passes(args: &Args, menu: &Path, bench: &mut Bench) -> Result<(), String> {
    println!();
    println!("== pass 4: a carriage return at a boot menu ==");
    let board = Board::start(args, menu, "menu", false)?;
    let ran = carriage_return_at_the_menu(&board)?;
    // The countdown starts at 5. Had it ticked to 4, the entry could have run
    // because time ran out rather than because of the keystroke.
    bench.record(
        "a carriage return runs the menu's default entry",
        ran.contains(DEFAULT_RAN) && !ran.contains("autoboot: 4"),
        "at once, before the countdown moved. This is the keystroke uboot no longer sends",
    );
    drop(board);

    println!();
    println!("== pass 5: Ctrl-C at a boot menu ==");
    let mut board = Board::start(args, menu, "menu", false)?;
    let reached = cli_from_boot(args, &mut board, &["uboot", "--cmd", "echo at-the-prompt"])?;
    bench.record(
        "uboot reaches the prompt through the boot menu",
        reached.status.success() && reached.stdout.trim() == "at-the-prompt",
        reached.verdict(),
    );
    bench.record(
        "the menu was on the screen",
        reached.stderr.contains(BOOT_MENU),
        "its statusline is in the transcript",
    );
    bench.record(
        "and no entry ran",
        !reached.stderr.contains(DEFAULT_RAN) && !reached.stderr.contains(DANGER_RAN),
        "neither entry's marker is in the transcript",
    );
    drop(board);

    println!();
    println!("== pass 6: a person at the boot menu, with term ==");
    let mut board = Board::start(args, menu, "menu", false)?;
    board.power_on_until_it_speaks()?;
    term_pass(args, &board, bench)?;
    Ok(())
}

/// The board's address on the bench network, from `bench/uboot/base.config`.
const BOARD_IP: &str = "192.168.1.1";

/// The host's address on the bench network, where the board's U-Boot pulls from.
const HOST_IP: &str = "192.168.1.254";

/// The file every TFTP pass moves, in the harness's working directory.
const PAYLOAD: &str = "payload.bin";

/// Its length: 3 MiB and some, a whole number of no block size, so every transfer
/// ends on a short block.
const PAYLOAD_LEN: usize = 3 * 1024 * 1024 + 4321;

/// How much RAM pass 10b uploads: more than 65536 blocks of the 1468 bytes
/// `tftpput` asks for, so the block number wraps from 65535 to 0 partway through.
const WRAP_LEN: u64 = 0x600_0000;

/// Where pass 9b writes what it captures.
const CAPTURED: &str = "captured.bin";

/// How much of the payload pass 9b reads back: four whole chunks of `md.b` and a
/// part of a fifth, so the capture crosses chunk boundaries and ends on a short
/// line.
const CAPTURE_LEN: usize = 4 * 64 * 1024 + 4321;

/// Passes 7 to 10: TFTP in every direction, over a tap device in this namespace,
/// a pull through the prompt (9c), and a serve of any name that lingers (9d).
fn tftp_passes(args: &Args, bench: &mut Bench) -> Result<(), String> {
    println!();
    println!("== the network: tap0 at {HOST_IP}/24, the board at {BOARD_IP} ==");
    let tap = [
        &["link", "set", "lo", "up"][..],
        &["tuntap", "add", "tap0", "mode", "tap"],
        &["addr", "add", "192.168.1.254/24", "dev", "tap0"],
        &["link", "set", "tap0", "up"],
    ];
    for words in tap {
        let status = Command::new("ip")
            .args(words)
            .status()
            .map_err(|e| format!("cannot run ip: {e}"))?;
        if !status.success() {
            return Err(format!(
                "ip {} failed with {status}. The TFTP passes need root of a network \
                 namespace, as unshare -rn gives",
                words.join(" ")
            ));
        }
    }
    let payload: Vec<u8> = (0..PAYLOAD_LEN as u32)
        .map(|i| (i.wrapping_mul(2_246_822_519).rotate_left(13) >> 24) as u8)
        .collect();
    std::fs::write(args.files.join(PAYLOAD), &payload)
        .map_err(|e| format!("cannot write the payload: {e}"))?;
    let sum = format!("{:08x}", crc32(&payload));
    let transferred = format!("Bytes transferred = {PAYLOAD_LEN}");

    let mut board = Board::start(args, &args.base, "net", true)?;

    println!();
    println!("== pass 7: a push through U-Boot's prompt ==");
    board.power_on_until_it_speaks()?;
    let pushed = cli(args, &board.pty, &["tftp", "push", PAYLOAD])?;
    bench.record(
        "tftp push types tftpsrv, loads the file, and U-Boot's crc32 agrees",
        pushed.status.success() && pushed.stdout.contains("U-Boot's crc32 agrees"),
        pushed.verdict(),
    );
    let loaded = board_crc32(args, &board.pty)?;
    bench.record(
        "U-Boot's own crc32 of what it loaded is the file's",
        loaded.as_deref() == Some(sum.as_str()),
        crc_detail(&loaded, &sum),
    );

    println!();
    println!("== pass 8: a push to tftpsrv with no console ==");
    let mut listening =
        Running::spawn(args, &board.pty, &["uboot", "--cmd", "tftpsrv 0x40400000"])?;
    if !listening.wait_until_open(&board.pty) {
        listening.stop();
        return Err("the run typing tftpsrv never opened the port".to_string());
    }
    let to = format!("{BOARD_IP}:69");
    let pushed =
        Running::plain(args, &["tftp", "push", PAYLOAD, "--to", &to, "--yes"])?.finish()?;
    let typed = listening.finish()?;
    bench.record(
        "tftp push with no console is answered by tftpsrv, in 512-byte lock-step",
        pushed.status.success() && pushed.stdout.contains("512-byte blocks in lock-step"),
        line_with(&pushed.stdout, "Sent \""),
    );
    bench.record(
        "tftpsrv took every byte",
        typed.status.success() && typed.stdout.contains(&transferred),
        line_with(&typed.stdout, "Bytes transferred"),
    );
    let loaded = board_crc32(args, &board.pty)?;
    bench.record(
        "and U-Boot's crc32 of it is the file's",
        loaded.as_deref() == Some(sum.as_str()),
        crc_detail(&loaded, &sum),
    );

    println!();
    println!("== pass 9: a pull, after a name nobody serves ==");
    let mut serving = Running::plain(
        args,
        &[
            "tftp",
            "serve",
            PAYLOAD,
            "--bind",
            HOST_IP,
            "--yes",
            "--verbose",
        ],
    )?;
    if !wait_for_udp_port(69) {
        serving.stop();
        return Err("tftp serve never bound port 69".to_string());
    }
    let wrong = cli(
        args,
        &board.pty,
        &["uboot", "--cmd", "tftpboot 0x40400000 wrong.bin"],
    )?;
    bench.record(
        "a name nobody serves is refused, and U-Boot does not retry it",
        wrong.stdout.contains("TFTP error") && wrong.stdout.contains("Not retrying"),
        line_with(&wrong.stdout, "TFTP error"),
    );
    let pulled = cli(
        args,
        &board.pty,
        &[
            "uboot",
            "--cmd",
            "setenv tftpwindowsize 16; tftpboot 0x40400000 payload.bin",
        ],
    )?;
    let served = serving.finish()?;
    bench.record(
        "tftp serve reports the name it does not serve, and refuses it",
        served.stderr.contains("asks to read \"wrong.bin\"") && served.stderr.contains("refused"),
        line_with(&served.stderr, "wrong.bin"),
    );
    bench.record(
        "and serves the right name in the window tftpboot asks for",
        served.status.success() && served.stdout.contains("in windows of 16"),
        line_with(&served.stdout, "Served \""),
    );
    bench.record(
        "tftpboot took every byte",
        pulled.stdout.contains(&transferred),
        line_with(&pulled.stdout, "Bytes transferred"),
    );
    let loaded = board_crc32(args, &board.pty)?;
    bench.record(
        "and U-Boot's crc32 of it is the file's",
        loaded.as_deref() == Some(sum.as_str()),
        crc_detail(&loaded, &sum),
    );

    println!();
    println!("== pass 9b: the pulled file, captured back over the console ==");
    let _ = std::fs::remove_file(args.files.join(CAPTURED));
    let captured = cli(
        args,
        &board.pty,
        &[
            "uboot",
            "--capture",
            "0x40400000",
            "--length",
            &format!("{CAPTURE_LEN:x}"),
            "--out",
            CAPTURED,
        ],
    )?;
    let bytes = std::fs::read(args.files.join(CAPTURED)).unwrap_or_default();
    bench.record(
        "uboot --capture reads RAM back over the console, and it is the file's first bytes",
        captured.status.success() && bytes == payload[..CAPTURE_LEN],
        format!("{}, {} bytes captured", captured.verdict(), bytes.len()),
    );
    bench.record(
        "every chunk was closed by U-Boot's own crc32",
        captured.stdout.contains("the board's own crc32"),
        line_with(&captured.stdout, "agreed"),
    );

    println!();
    println!("== pass 9c: a pull through U-Boot's prompt, checked by its crc32 ==");
    // serverip points elsewhere first, so the pass shows the serve setting it.
    cli(
        args,
        &board.pty,
        &["uboot", "--cmd", "setenv serverip 192.168.1.99"],
    )?;
    let pulled = cli(
        args,
        &board.pty,
        &["tftp", "serve", PAYLOAD, "--addr", "0x40400000"],
    )?;
    bench.record(
        "tftp serve --port types tftpboot, serves the file, and U-Boot's crc32 agrees",
        pulled.status.success() && pulled.stdout.contains("U-Boot's crc32 agrees"),
        pulled.verdict(),
    );
    bench.record(
        "serverip is the address that faces the board, for the session",
        pulled
            .stdout
            .contains(&format!("serverip is {HOST_IP} for this session")),
        line_with(&pulled.stdout, "serverip"),
    );
    let loaded = board_crc32(args, &board.pty)?;
    bench.record(
        "and U-Boot's own crc32 of it is the file's",
        loaded.as_deref() == Some(sum.as_str()),
        crc_detail(&loaded, &sum),
    );

    println!();
    println!("== pass 9d: a name the board makes up, served by --any-name, then a linger ==");
    let mut serving = Running::plain(
        args,
        &[
            "tftp",
            "serve",
            PAYLOAD,
            "--bind",
            HOST_IP,
            "--any-name",
            "--linger",
            "10",
            "--yes",
        ],
    )?;
    if !wait_for_udp_port(69) {
        serving.stop();
        return Err("tftp serve never bound port 69".to_string());
    }
    // With no file name and no bootfile, tftpboot asks for one made from the
    // board's address: C0A80101.img for 192.168.1.1.
    let pulled = cli(
        args,
        &board.pty,
        &[
            "uboot",
            "--cmd",
            &format!("setenv serverip {HOST_IP}; setenv bootfile; tftpboot 0x40400000"),
        ],
    )?;
    // The load is checked before anything else is typed at the board.
    let loaded = board_crc32(args, &board.pty)?;
    // A board's own report, as a ZTE MF286D sends one to port 69.
    let note = std::net::UdpSocket::bind((HOST_IP, 0))
        .and_then(|socket| socket.send_to(b"OK:bench", (HOST_IP, 69)));
    let again = cli(
        args,
        &board.pty,
        &["uboot", "--cmd", "tftpboot 0x41400000 again.bin"],
    )?;
    let served = serving.finish()?;
    bench.record(
        "tftp serve --any-name serves the name tftpboot makes from the board's address",
        served.status.success() && served.stderr.contains("asks to read \"C0A80101.img\""),
        line_with(&served.stderr, "C0A80101.img"),
    );
    bench.record(
        "tftpboot took every byte",
        pulled.stdout.contains(&transferred),
        line_with(&pulled.stdout, "Bytes transferred"),
    );
    bench.record(
        "and U-Boot's crc32 of it is the file's",
        loaded.as_deref() == Some(sum.as_str()),
        crc_detail(&loaded, &sum),
    );
    bench.record(
        "--linger prints a datagram that is not TFTP, with its text",
        note.is_ok()
            && served
                .stderr
                .contains("sent 8 bytes that are not TFTP: \"OK:bench\""),
        line_with(&served.stderr, "not TFTP"),
    );
    bench.record(
        "and refuses a request after the transfer, which tftpboot reports",
        again.stdout.contains("served its file once"),
        line_with(&again.stdout, "TFTP error"),
    );

    println!();
    println!("== pass 10: an upload with tftpput ==");
    let _ = std::fs::remove_file(args.files.join("uploaded.bin"));
    let mut receiving = Running::plain(
        args,
        &[
            "tftp",
            "receive",
            "uploaded.bin",
            "--name",
            "up.bin",
            "--bind",
            HOST_IP,
        ],
    )?;
    if !wait_for_udp_port(69) {
        receiving.stop();
        return Err("tftp receive never bound port 69".to_string());
    }
    let put = cli(
        args,
        &board.pty,
        &[
            "uboot",
            "--cmd",
            &format!("tftpput 0x40400000 {PAYLOAD_LEN:x} up.bin"),
        ],
    )?;
    let received = receiving.finish()?;
    let uploaded = std::fs::read(args.files.join("uploaded.bin")).unwrap_or_default();
    bench.record(
        "tftp receive takes tftpput's upload, and it is the file byte for byte",
        received.status.success() && uploaded == payload,
        format!("{}, {} bytes received", received.verdict(), uploaded.len()),
    );
    bench.record(
        "U-Boot sent every byte",
        put.stdout.contains(&transferred),
        line_with(&put.stdout, "Bytes transferred"),
    );
    bench.record(
        "and the CRC-32 tftp receive reports is the file's",
        received.stdout.contains(&format!("CRC-32 is {sum}")),
        line_with(&received.stdout, "CRC-32"),
    );
    bench.record(
        "and the file lands under its own name, with no partial file left",
        !args.files.join("uploaded.bin.partial").exists(),
        "uploaded.bin.partial is gone",
    );

    println!();
    println!("== pass 10b: an upload long enough to wrap the block number ==");
    let range = format!("0x40400000 {WRAP_LEN:x}");
    let asked = cli(
        args,
        &board.pty,
        &["uboot", "--cmd", &format!("crc32 {range}")],
    )?;
    let Some(board_sum) = asked
        .stdout
        .split("==> ")
        .nth(1)
        .map(|rest| rest.chars().take(8).collect::<String>())
    else {
        return Err(format!(
            "crc32 {range} printed no checksum: {}",
            asked.stdout
        ));
    };
    let _ = std::fs::remove_file(args.files.join("big.bin"));
    let mut receiving = Running::plain(
        args,
        &[
            "tftp", "receive", "big.bin", "--name", "big.bin", "--bind", HOST_IP, "--crc32",
            &board_sum,
        ],
    )?;
    if !wait_for_udp_port(69) {
        receiving.stop();
        return Err("tftp receive never bound port 69".to_string());
    }
    let put = cli(
        args,
        &board.pty,
        &["uboot", "--cmd", &format!("tftpput {range} big.bin")],
    )?;
    let received = receiving.finish()?;
    let landed = std::fs::metadata(args.files.join("big.bin")).map_or(0, |m| m.len());
    bench.record(
        "tftp receive takes an upload of more than 65536 blocks of 1468 bytes",
        received.status.success() && landed == WRAP_LEN,
        format!("{}, {landed} bytes", received.verdict()),
    );
    bench.record(
        "U-Boot sent every byte across the wrap",
        put.stdout
            .contains(&format!("Bytes transferred = {WRAP_LEN}")),
        line_with(&put.stdout, "Bytes transferred"),
    );
    bench.record(
        "and the file agrees with U-Boot's crc32, which --crc32 named",
        received.stdout.contains("It agrees with the CRC-32"),
        format!("U-Boot's crc32 {board_sum}"),
    );
    let _ = std::fs::remove_file(args.files.join("big.bin"));
    Ok(())
}

/// U-Boot's own `crc32` over what the last load reported, through `uboot --cmd`.
fn board_crc32(args: &Args, pty: &str) -> Result<Option<String>, String> {
    let check = cli(args, pty, &["uboot", "--cmd", "crc32 $fileaddr $filesize"])?;
    Ok(check
        .stdout
        .split("==> ")
        .nth(1)
        .map(|rest| rest.chars().take(8).collect()))
}

/// A checksum comparison, for the report.
fn crc_detail(board: &Option<String>, file: &str) -> String {
    format!(
        "U-Boot's crc32 {}, the file's {file}",
        board.as_deref().unwrap_or("never came")
    )
}

/// Wait until a UDP socket in this namespace is bound to `port`, by `/proc/net/udp`.
fn wait_for_udp_port(port: u16) -> bool {
    let wanted = format!(":{port:04X} ");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let bound = std::fs::read_to_string("/proc/net/udp")
            .unwrap_or_default()
            .lines()
            .skip(1)
            .any(|line| {
                line.split_whitespace()
                    .nth(1)
                    .is_some_and(|local| format!("{local} ").ends_with(&wanted))
            });
        if bound {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    false
}

/// Drive `term` as a person would: close the boot menu with Ctrl-C, send a file to
/// `loady`, check it with U-Boot's own `crc32`, and leave.
///
/// `script` gives `term` its terminal, and `stty -g` before and after says whether
/// `term` left that terminal as it found it.
fn term_pass(args: &Args, board: &Board, bench: &mut Bench) -> Result<(), String> {
    let payload: Vec<u8> = (0..3000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let file = args
        .work
        .join(format!("term-payload-{}.bin", std::process::id()));
    std::fs::write(&file, &payload).map_err(|e| format!("cannot write the payload: {e}"))?;

    let command = format!(
        "stty -g; '{}' term --port '{}' --send-ymodem '{}'; stty -g",
        args.cli.display(),
        board.pty,
        file.display()
    );
    // What a person would type, as the other passes print it: the binary's own
    // path and the payload's are this machine's, not the bench's.
    println!(
        "  $ script -qec \"stty -g; pyrographer term --port {} --send-ymodem payload.bin; \
         stty -g\" /dev/null",
        board.pty
    );
    let mut child = Command::new("script")
        .args(["-qefc", &command, "/dev/null"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run script, from util-linux: {e}"))?;
    let mut keys = child.stdin.take().ok_or("script took no input")?;
    let seen: Arc<Mutex<Vec<u8>>> = Arc::default();
    let reader = {
        let seen = seen.clone();
        let mut out = child.stdout.take().ok_or("script gave no output")?;
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 {
                    break;
                }
                seen.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        })
    };
    // Where the text after `from` first holds `needle`, waiting up to `secs`.
    let wait_for = |needle: &str, from: usize, secs: u64| -> Option<usize> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            {
                let seen = seen.lock().unwrap();
                let text = String::from_utf8_lossy(&seen[from.min(seen.len())..]).into_owned();
                if let Some(at) = text.find(needle) {
                    return Some(from + at + needle.len());
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        None
    };
    let mut press = |bytes: &[u8]| {
        let _ = keys.write_all(bytes);
        let _ = keys.flush();
    };

    let menu = wait_for("Connected to", 0, 10).and_then(|at| wait_for(BOOT_MENU, at, 20));
    press(b"\x03");
    let prompt = menu.and_then(|at| wait_for("=> ", at, 10));
    bench.record(
        "term shows the boot menu, and Ctrl-C closes it to the prompt",
        prompt.is_some(),
        if prompt.is_some() {
            "the menu's statusline, then the prompt"
        } else {
            "the menu or the prompt never arrived"
        },
    );

    press(b"loady\r");
    let ready = prompt.and_then(|at| wait_for("Ready for binary", at, 10));
    press(b"\x1ds");
    let total = ready.and_then(|at| wait_for("Total Size", at, 30));
    let total = total.and_then(|at| wait_for("=> ", at, 10));
    press(b"crc32 $loadaddr $filesize\r");
    let answered = total.and_then(|at| wait_for("==> ", at, 10).map(|end| (at, end)));
    let board_sum = answered.and_then(|(_, end)| {
        wait_for("\n", end, 5)?;
        let seen = seen.lock().unwrap();
        let text = String::from_utf8_lossy(&seen[end..]).into_owned();
        Some(text.chars().take(8).collect::<String>())
    });
    let expected = format!("{:08x}", crc32(&payload));
    bench.record(
        "a file term sends to loady arrives whole",
        board_sum.as_deref() == Some(expected.as_str()),
        format!(
            "U-Boot's crc32 {}, the file's {expected}",
            board_sum.as_deref().unwrap_or("never came")
        ),
    );

    press(b"\x1dq");
    let status = {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match child.try_wait().map_err(|e| e.to_string())? {
                Some(status) => break Some(status),
                None if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
                None => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        }
    };
    let _ = reader.join();
    let _ = std::fs::remove_file(&file);
    let text = String::from_utf8_lossy(&seen.lock().unwrap()).into_owned();
    // `stty -g` prints the settings as one line of hex fields between colons.
    let settings: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| {
            line.matches(':').count() > 10
                && line.chars().all(|c| c == ':' || c.is_ascii_hexdigit())
        })
        .collect();
    let restored = settings.len() == 2 && settings[0] == settings[1];
    bench.record(
        "Ctrl-] then q leaves, with the terminal's settings restored",
        status.is_some_and(|status| status.success())
            && text.contains("Left the terminal")
            && restored,
        match status {
            Some(status) => format!("{status}, settings before and after alike: {restored}"),
            None => "term did not leave".to_string(),
        },
    );
    Ok(())
}

/// Hold the port with one CLI run, and try it with another and with a lock of the
/// kind tio takes.
fn claim_pass(args: &Args, board: &Board, bench: &mut Bench) -> Result<(), String> {
    let mut holder = Running::spawn(
        args,
        &board.pty,
        &["console", "--expect", "NEVER-PRINTED", "--reads", "15"],
    )?;
    if !holder.wait_until_open(&board.pty) {
        holder.stop();
        return Err("the holding console run never opened the port".to_string());
    }

    let second = cli(args, &board.pty, &["uboot", "--cmd", "version"])?;
    bench.record(
        "a second pyrographer is refused",
        !second.status.success() && second.stderr.contains("is in use"),
        line_with(&second.stderr, "is in use"),
    );

    let other = other_programs_lock(&board.pty);
    bench.record(
        "another program's lock is refused too",
        other == Some(false),
        match other {
            Some(false) => "an independent flock on the port would block",
            Some(true) => "an independent flock was granted while pyrographer held the port",
            None => "the port could not be opened to try",
        },
    );

    holder.stop();
    let after = cli(args, &board.pty, &["uboot", "--cmd", "version"])?;
    bench.record(
        "the port is free once the holder ends",
        after.status.success(),
        after.verdict(),
    );
    Ok(())
}

/// The keystroke the interrupt used to send, sent at a boot menu's countdown, and
/// what the board printed for a while after it.
fn carriage_return_at_the_menu(board: &Board) -> Result<String, String> {
    let mut serial = SerialTransport::open(&board.pty).map_err(|e| e.to_string())?;
    board.power_on()?;

    let mut console = Console::new();
    let mut said = Vec::new();
    let cancel = Cancel::new();
    pollster::block_on(async {
        let banner = console::wait_for(
            &mut serial,
            &mut console,
            &[Pattern::anywhere(AUTOBOOT_BANNER)],
            Patience::quiet_for(30),
            &mut |bytes| said.extend_from_slice(bytes),
            &cancel,
        )
        .await?;
        console.consume(&banner);
        serial.write_all(b"\r").await?;
        // Whatever the board does next. The markers end the wait early.
        console::look_for_patiently(
            &mut serial,
            &mut console,
            &[
                Pattern::anywhere(DEFAULT_RAN.as_bytes()),
                Pattern::anywhere(DANGER_RAN.as_bytes()),
            ],
            Patience::quiet_for(5),
            &mut |bytes| said.extend_from_slice(bytes),
            &cancel,
        )
        .await
    })
    .map_err(|e| e.to_string())?;

    let said = pyrographer_core::codec::console::text(&said);
    print_transcript(&said);
    Ok(said)
}

/// Whether a program that takes the same lock tio takes would be granted it.
///
/// `None` when the port could not be opened at all. The port is opened as serial2
/// opens it, keeping its settings, so the check changes nothing on the line.
fn other_programs_lock(pty: &str) -> Option<bool> {
    let port = serial2::SerialPort::open(pty, serial2::KeepSettings).ok()?;
    let file = std::fs::File::from(std::os::fd::OwnedFd::from(port));
    Some(file.try_lock().is_ok())
}

/// Whether `line` is the one line `crc32` prints over the range the pass asked for.
fn is_crc32_line(line: &str) -> bool {
    let Some(sum) = line.strip_prefix("crc32 for 40000000 ... 400000ff ==> ") else {
        return false;
    };
    sum.len() == 8 && sum.chars().all(|c| c.is_ascii_hexdigit())
}

// ---------------------------------------------------------------------------
// The board
// ---------------------------------------------------------------------------

/// A U-Boot in QEMU, its CPU stopped until [`power_on`](Board::power_on).
struct Board {
    child: Child,
    /// The pseudo-terminal its console is on.
    pty: String,
    /// QEMU's QMP socket, which powers it on.
    qmp: PathBuf,
    /// The harness's own handle on the console, held from power-on and no longer
    /// read once the board has spoken.
    watch: Option<serial2::SerialPort>,
}

impl Board {
    /// Start QEMU with `bios` and the CPU stopped, and find its console. With
    /// `net`, the board's NIC is on `tap0`, which [`tftp_passes`] makes.
    fn start(args: &Args, bios: &Path, name: &str, net: bool) -> Result<Self, String> {
        let qmp = args
            .work
            .join(format!("qmp-{name}-{}.sock", std::process::id()));
        // A UNIX socket's path is held in 108 bytes, terminator included.
        if qmp.as_os_str().len() >= 108 {
            return Err(format!(
                "{} is too long for a UNIX socket. Name a shorter --work directory",
                qmp.display()
            ));
        }
        let _ = std::fs::remove_file(&qmp);
        let nic: &[&str] = if net {
            &[
                "-netdev",
                "tap,id=n0,ifname=tap0,script=no,downscript=no",
                "-device",
                "virtio-net-pci,netdev=n0",
            ]
        } else {
            &["-nic", "none"]
        };
        let mut child = Command::new(&args.qemu)
            .args(["-M", "virt", "-cpu", "cortex-a57", "-m", "1G"])
            .args(["-display", "none", "-monitor", "none"])
            .args(nic)
            .args(["-serial", "pty", "-S"])
            .arg("-qmp")
            .arg(format!("unix:{},server=on,wait=off", qmp.display()))
            .arg("-bios")
            .arg(bios)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", args.qemu))?;

        // QEMU names the pseudo-terminal on its output as it starts. Every line
        // comes back, so a QEMU that refuses to start says why.
        let (tx, rx) = mpsc::channel::<String>();
        for stream in [
            child
                .stdout
                .take()
                .map(|s| Box::new(s) as Box<dyn Read + Send>),
            child
                .stderr
                .take()
                .map(|s| Box::new(s) as Box<dyn Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            let tx = tx.clone();
            thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let _ = tx.send(line);
                }
            });
        }
        drop(tx);

        let mut said = Vec::new();
        let pty = loop {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(line) => match line.find("/dev/pts/") {
                    Some(at) => break line[at..].split_whitespace().next().unwrap_or("").into(),
                    None => said.push(line),
                },
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "QEMU did not say where its console is. It said: {}",
                        said.join(" / ")
                    ));
                }
            }
        };

        println!(
            "  board: QEMU with {}, console {pty}, powered off",
            short(bios)
        );
        Ok(Self {
            child,
            pty,
            qmp,
            watch: None,
        })
    }

    /// Power the board on, and return once U-Boot has printed something, which
    /// means its UART is set up. See the module documentation for why.
    fn power_on_until_it_speaks(&mut self) -> Result<(), String> {
        let mut watch = serial2::SerialPort::open(&self.pty, serial2::KeepSettings)
            .map_err(|e| format!("cannot open {}: {e}", self.pty))?;
        watch
            .set_read_timeout(Duration::from_secs(20))
            .map_err(|e| e.to_string())?;
        self.power_on()?;
        let mut first = [0u8; 256];
        let n = watch
            .read(&mut first)
            .map_err(|e| format!("the board printed nothing after power-on: {e}"))?;
        let said = pyrographer_core::codec::console::text(&first[..n]);
        println!("  board: first output, before the CLI started: {said:?}");
        self.watch = Some(watch);
        Ok(())
    }

    /// Start the CPU, through QMP.
    fn power_on(&self) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match UnixStream::connect(&self.qmp) {
                Ok(stream) => break stream,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
                Err(e) => return Err(format!("cannot reach QEMU's QMP socket: {e}")),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| e.to_string())?;
        let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(stream);

        // The greeting, then one answer per command. Events can come between.
        let mut line = String::new();
        reader.read_line(&mut line).map_err(|e| e.to_string())?;
        for command in ["qmp_capabilities", "cont"] {
            writeln!(writer, "{{\"execute\":\"{command}\"}}").map_err(|e| e.to_string())?;
            loop {
                line.clear();
                if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
                    return Err(format!("QEMU closed QMP before answering {command}"));
                }
                if line.contains("\"return\"") {
                    break;
                }
                if line.contains("\"error\"") {
                    return Err(format!("QEMU refused {command}: {}", line.trim()));
                }
            }
        }
        println!("  board: powered on");
        Ok(())
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.qmp);
    }
}

// ---------------------------------------------------------------------------
// The CLI
// ---------------------------------------------------------------------------

/// What one CLI run ended with.
struct Outcome {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

impl Outcome {
    /// One line for the summary: the exit status, and the last thing it said.
    fn verdict(&self) -> String {
        let said = if self.status.success() {
            first_line(&self.stdout)
        } else {
            last_line(&self.stderr)
        };
        format!("{}, {said}", self.status)
    }
}

/// A CLI run in the background, its output collected as it arrives.
struct Running {
    child: Child,
    out: Option<JoinHandle<String>>,
    err: Option<JoinHandle<String>>,
}

impl Running {
    /// Start `pyrographer <words> --port <pty>`.
    fn spawn(args: &Args, pty: &str, words: &[&str]) -> Result<Self, String> {
        println!("  $ pyrographer {} --port {pty}", words.join(" "));
        Self::start(args, words, &["--port", pty])
    }

    /// Start `pyrographer <words>`, for a command with no serial port.
    fn plain(args: &Args, words: &[&str]) -> Result<Self, String> {
        println!("  $ pyrographer {}", words.join(" "));
        Self::start(args, words, &[])
    }

    /// Start the CLI in the harness's working directory, so a file named in a
    /// command is the harness's own, and the transcript names it as a person would.
    fn start(args: &Args, words: &[&str], more: &[&str]) -> Result<Self, String> {
        let mut child = Command::new(&args.cli)
            .args(words)
            .args(more)
            .current_dir(&args.files)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run {}: {e}", args.cli.display()))?;
        let collect = |mut stream: Box<dyn Read + Send>| {
            thread::spawn(move || {
                let mut bytes = Vec::new();
                let _ = stream.read_to_end(&mut bytes);
                String::from_utf8_lossy(&bytes).into_owned()
            })
        };
        let out = child.stdout.take().map(|s| collect(Box::new(s)));
        let err = child.stderr.take().map(|s| collect(Box::new(s)));
        Ok(Self { child, out, err })
    }

    /// Wait until the run has the port open, by its file descriptors in `/proc`.
    fn wait_until_open(&self, pty: &str) -> bool {
        let fds = PathBuf::from(format!("/proc/{}/fd", self.child.id()));
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let open = std::fs::read_dir(&fds)
                .into_iter()
                .flatten()
                .flatten()
                .any(|fd| {
                    std::fs::read_link(fd.path()).is_ok_and(|target| target == Path::new(pty))
                });
            if open {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// Wait for the run to end, and print what it said.
    fn finish(mut self) -> Result<Outcome, String> {
        let deadline = Instant::now() + CLI_DEADLINE;
        let status = loop {
            match self.child.try_wait().map_err(|e| e.to_string())? {
                Some(status) => break status,
                None if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
                None => {
                    self.stop();
                    return Err(format!("the CLI ran past {CLI_DEADLINE:?}"));
                }
            }
        };
        let stdout = self
            .out
            .take()
            .map(|h| h.join().unwrap_or_default())
            .unwrap_or_default();
        let stderr = self
            .err
            .take()
            .map(|h| h.join().unwrap_or_default())
            .unwrap_or_default();
        print_transcript(&stderr);
        for line in stdout.trim().lines() {
            println!("  stdout> {line}");
        }
        Ok(Outcome {
            status,
            stdout,
            stderr,
        })
    }

    /// End the run now.
    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Run one CLI command against a board that is already on.
fn cli(args: &Args, pty: &str, words: &[&str]) -> Result<Outcome, String> {
    Running::spawn(args, pty, words)?.finish()
}

/// Power the board on, and run one CLI command as soon as U-Boot has spoken.
fn cli_from_boot(args: &Args, board: &mut Board, words: &[&str]) -> Result<Outcome, String> {
    board.power_on_until_it_speaks()?;
    cli(args, &board.pty, words)
}

// ---------------------------------------------------------------------------
// Reporting
// ---------------------------------------------------------------------------

/// One expectation and what happened to it.
#[derive(Default)]
struct Bench {
    checks: Vec<(String, bool, String)>,
}

impl Bench {
    /// Note what a check expected and what it got.
    fn record(&mut self, what: &str, ok: bool, detail: impl Into<String>) {
        let detail = detail.into();
        println!("  [{}] {what}: {detail}", if ok { "ok" } else { "FAIL" });
        self.checks.push((what.to_string(), ok, detail));
    }

    /// Whether anything did not hold.
    fn failed(&self) -> bool {
        self.checks.iter().any(|(_, ok, _)| !ok)
    }

    /// The summary a report is pasted from.
    fn report(&self) {
        println!();
        println!("== summary ==");
        for (what, ok, detail) in &self.checks {
            println!("{:<5} {what}: {detail}", if *ok { "ok" } else { "FAIL" });
        }
        let failed = self.checks.iter().filter(|(_, ok, _)| !ok).count();
        println!();
        println!("{} checks, {failed} failed", self.checks.len());
    }
}

/// A transcript, indented under the command that produced it.
fn print_transcript(text: &str) {
    for line in text.lines() {
        println!("    | {line}");
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn line_with(text: &str, needle: &str) -> String {
    text.lines()
        .find(|l| l.contains(needle))
        .unwrap_or("")
        .trim()
        .to_string()
}

/// A path as the report shows it: its directory's name and its own, which says
/// which build it is without saying whose home it is in.
fn short(path: &Path) -> String {
    let mut parts: Vec<_> = path.iter().rev().take(2).collect();
    parts.reverse();
    parts
        .iter()
        .map(|p| p.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn last_line(text: &str) -> String {
    text.lines()
        .rfind(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn as_text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap_or("")
}

// ---------------------------------------------------------------------------
// Arguments
// ---------------------------------------------------------------------------

struct Args {
    cli: PathBuf,
    base: PathBuf,
    menu: Option<PathBuf>,
    /// The same with `AUTOBOOT_KEYED`, stopped only by `zh`.
    keyed: Option<PathBuf>,
    qemu: String,
    work: PathBuf,
    /// Run the TFTP passes, which need root of a network namespace.
    net: bool,
    /// Where the CLI runs, and where the files the passes move are kept.
    files: PathBuf,
}

const USAGE: &str = "\
usage: ubootbench --cli <pyrographer> --base <u-boot.bin> [--menu <u-boot.bin>]
                  [--keyed <u-boot.bin>] [--qemu <qemu-system-aarch64>]
                  [--work <dir>] [--net]

    --cli <path>     the pyrographer binary to drive
    --base <path>    a qemu_arm64 U-Boot with a plain countdown
    --menu <path>    the same with AUTOBOOT_MENU_SHOW, whose default entry prints
                     DEFAULT-RAN and whose second prints DANGER-RAN
    --keyed <path>   the same with AUTOBOOT_KEYED, which stops only for zh
    --qemu <path>    the emulator (default qemu-system-aarch64)
    --work <dir>     where QEMU's QMP sockets go (default the system's temp dir)
    --net            run the TFTP passes too, on a tap device this makes. The
                     harness must be root of a network namespace of its own, as
                     unshare -rn makes one";

impl Args {
    fn parse() -> Result<Self, String> {
        let mut cli = None;
        let mut base = None;
        let mut menu = None;
        let mut keyed = None;
        let mut qemu = "qemu-system-aarch64".to_string();
        let mut work = std::env::temp_dir();
        let mut net = false;

        let mut words = std::env::args().skip(1);
        while let Some(word) = words.next() {
            let mut value = || {
                words
                    .next()
                    .ok_or_else(|| format!("{word} needs a value\n\n{USAGE}"))
            };
            match word.as_str() {
                "--cli" => cli = Some(PathBuf::from(value()?)),
                "--base" => base = Some(PathBuf::from(value()?)),
                "--menu" => menu = Some(PathBuf::from(value()?)),
                "--keyed" => keyed = Some(PathBuf::from(value()?)),
                "--qemu" => qemu = value()?,
                "--work" => work = PathBuf::from(value()?),
                "--net" => net = true,
                "--help" | "-h" => return Err(USAGE.to_string()),
                other => return Err(format!("unknown option {other}\n\n{USAGE}")),
            }
        }
        let files = work.join(format!("ubootbench-{}", std::process::id()));
        std::fs::create_dir_all(&files)
            .map_err(|e| format!("cannot make {}: {e}", files.display()))?;
        Ok(Self {
            cli: cli.ok_or_else(|| format!("--cli is required\n\n{USAGE}"))?,
            base: base.ok_or_else(|| format!("--base is required\n\n{USAGE}"))?,
            menu,
            keyed,
            qemu,
            work,
            net,
            files,
        })
    }
}
