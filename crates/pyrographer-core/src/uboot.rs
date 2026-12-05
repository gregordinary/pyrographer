//! The U-Boot driver: a bootloader prompt, driven over a serial line.
//!
//! Like [`recovery`](crate::recovery), this driver consumes a [`Serial`] transport
//! directly, with no [`FlashAgent`](crate::agent::FlashAgent). It types commands
//! and reads what they print, and addresses no sectors itself. It therefore offers
//! no block interface, and a front-end has no block verbs to gray out for it.
//!
//! # The RAM-boot flow
//!
//! This driver runs after a bootstrap. [`bootstrap::download_boot`] loads a U-Boot
//! into DRAM over USB. That U-Boot answers on the serial line, and this driver
//! drives it there. The two halves of the RAM-boot flow meet here. A maskrom board
//! is given a mainline U-Boot over USB. The console then tells it to start a
//! [`Gadget`] that exposes the board's flash to the host.
//!
//! # Prompts
//!
//! The prompt varies by board: `=> `, `U-Boot> `, or a board-specific
//! `CONFIG_SYS_PROMPT`. pyrographer keeps no catalog of boards, just as it leaves
//! loader blobs for the user to supply. [`DEFAULT_PROMPT`] is therefore a default,
//! and [`UBoot::with_prompt`] names another.
//!
//! The prompt matches only where it begins a line, as [`Pattern::line_start`]
//! describes. Command output can hold the prompt partway through a line. U-Boot's
//! `crc32` prints `==> ` before the checksum, and a prompt matched there would end
//! the command early.
//!
//! # Interrupting autoboot
//!
//! **Until the prompt appears, Ctrl-C is the only key the driver sends.** A board can
//! show a boot menu in place of a plain countdown, and a menu acts on other keys.
//! Enter runs the highlighted entry. From U-Boot 2025.10, a letter or a digit runs
//! the entry it is the shortcut for. On an OpenWrt router, such an entry can
//! install a bootloader. **\[DOC\]**
//!
//! Ctrl-C is safe wherever the board is:
//!
//! | Where the board is | What Ctrl-C does there |
//! |---|---|
//! | A plain countdown | Stops it, as any key does |
//! | A boot menu, counting down or not | Closes the menu, and the prompt follows |
//! | The prompt | Prints `<INTERRUPT>` and a new prompt, and drops a half-typed line |
//!
//! The menu row holds from U-Boot 2021.04. A boot menu from an earlier release has
//! no key that closes it. Its console is one of its entries, and reaching that
//! entry means moving through the menu and pressing Enter. The driver does neither.
//! It names the menu in its error and stops.
//!
//! A build with `AUTOBOOT_KEYED` stops only for its own key or string, and prints a
//! notice of its own in place of the countdown banner. The driver names that in its
//! error too. **\[DOC\]** (U-Boot's source, from 2016.01 to 2026.10.)
//!
//! **When** the first Ctrl-C goes out is the caller's choice, an [`InterruptAt`].
//! By default it goes out at once, so a board with `bootdelay=0`, which looks for a
//! key only once, finds one already waiting. Some vendor loaders hang on a key that
//! arrives during their boot, before the countdown. The stock loader of a Gemtek
//! W1700K stopped twice that way, and only a power cycle brought it back
//! **\[UNVERIFIED\]** (two runs on one unit). [`InterruptAt::Countdown`] sends
//! nothing while the board prints, and Ctrl-C once the countdown banner appears.
//!
//! # Typing a line
//!
//! **A line is checked before it runs.** The driver writes a command's text, waits
//! for the console to echo it, and only then writes the line end. A console echoes
//! what it read, so an echo that matches the text is the far end holding exactly
//! the command typed. An echo that does not match means a byte was lost or altered
//! on the way. The driver then sends Ctrl-C, which discards the line unrun.
//!
//! It types the text again one byte at a time, and each byte waits for its own
//! echo. Some vendor loaders drop bytes from a line sent in one burst
//! **\[COMMUNITY\]**, and a byte at a time is how a person types. A second mismatch
//! is Ctrl-C and an error, and the line end is never sent.
//!
//! A command is therefore printable ASCII. A control character would act on the
//! line rather than join it, and the echo of any other byte is the console's to
//! choose.
//!
//! # Exit status
//!
//! U-Boot's hush shell sets `$?`. Whether a given build has hush or the simple
//! parser depends on its build configuration, which pyrographer cannot read from
//! outside. Nothing here therefore depends on `$?`. A caller that must judge success
//! judges the returned text. **\[UNVERIFIED\]**
//!
//! # The boot override
//!
//! [`UBoot::plan_boot_override`] and [`UBoot::boot_override`] set `boot_targets` and
//! run `boot`. They send **no `saveenv`**, by design. U-Boot keeps its environment
//! in RAM until `saveenv` writes it to storage. The override therefore lasts until
//! the next reset, and the boot order in storage is unchanged. **\[DOC\]**
//!
//! The property holds by construction, not by a check: this module has no `saveenv`
//! operation, so no path it composes can emit one. The StarFive backend makes OTP
//! fuse burning unreachable the same way, by never offering it. [`UBoot::run`]
//! types whatever a caller passes it. A front-end that exposes [`UBoot::run`]
//! exposes a raw prompt, and says so.
//!
//! The plan is **async**, unlike [`plan_recover`](crate::recovery::plan_recover),
//! because it queries the board. It runs `printenv boot_targets`, and reports the
//! current order beside the order it would set.
//! [`plan_write`](crate::verbs::plan_write) likewise asks the device rather than
//! assuming.
//!
//! [`bootstrap::download_boot`]: crate::bootstrap::download_boot
//! [`Serial`]: crate::transport::Serial

use crate::codec::console::{Console, Pattern, text};
use crate::codec::uboot_reply;
use crate::console::{self, ConsoleSink, DEFAULT_READS, LINE_END, MAX_BYTES, Patience};
use crate::progress::Cancel;
use crate::transport::Serial;
use crate::{Error, Result};

/// The prompt mainline U-Boot presents unless a board's config says otherwise.
pub const DEFAULT_PROMPT: &str = "=> ";

/// The countdown banner U-Boot prints while it waits to be interrupted.
///
/// Matched as a prefix of the line, without the countdown digits after it, because
/// some builds rewrite those in place with backspaces. **\[DOC\]**
pub const AUTOBOOT_BANNER: &[u8] = b"Hit any key to stop autoboot";

/// Ctrl-C, the one key the driver sends before it has seen the prompt.
///
/// The [module documentation](self#interrupting-autoboot) says why no other key is
/// safe there.
pub const INTERRUPT: &[u8] = &[0x03];

/// What U-Boot's boot menu prints beneath its entries, in every release.
///
/// From 2021.04, the line goes on to name the key that closes the menu. **\[DOC\]**
const BOOT_MENU: &[u8] = b"Press UP/DOWN to move, ENTER to select";

/// Part of the notice a keyed autoboot prints in place of the countdown banner.
///
/// A build with `AUTOBOOT_KEYED` prints its own `CONFIG_AUTOBOOT_PROMPT`, such as
/// `Autoboot in 3 seconds` or `Hit SPACE in 3 seconds to stop autoboot`, and
/// nearly every one holds this. [`AUTOBOOT_BANNER`] holds it too, and both end at
/// the same byte. The banner begins first, so the earliest match is the banner.
const AUTOBOOT_NOTICE: &[u8] = b"utoboot";

/// The environment variable that names U-Boot's boot order.
pub const BOOT_TARGETS: &str = "boot_targets";

/// How long to wait to find out whether a gadget command *returned*.
///
/// It is short on purpose, because running out of it is the **success** signal. A
/// running gadget holds the console and never returns the prompt. A prompt that
/// does arrive means the command returned, and a gadget command that returns has
/// failed. See [`UBoot::start_gadget`]. It counts quiet reads, as every wait here
/// does, so an error that runs to several lines is read to its prompt.
const GADGET_SETTLE: Patience = Patience {
    silent_reads: 3,
    max_bytes: 64 * 1024,
};

/// How long to wait for a console to echo what was typed.
///
/// A prompt echoes as it reads, within milliseconds, so a few quiet reads in a row
/// mean the echo is not coming. It counts quiet reads, so a long command arriving
/// over several reads is waited through.
const ECHO: Patience = Patience {
    silent_reads: 3,
    max_bytes: 64 * 1024,
};

/// How many quiet reads [`InterruptAt::Countdown`] waits, from the start, before it
/// asks a silent line whether a prompt is already waiting.
///
/// A board that is booting prints. A line silent this long from the moment the
/// driver started holds a board at its prompt, or one not yet powered on.
const PROBE_AFTER: u32 = 3;

/// When [`UBoot::interrupt_autoboot`] sends its first Ctrl-C.
///
/// Either way, Ctrl-C is the only key sent before the prompt, and the first
/// countdown banner or boot menu is answered with one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InterruptAt {
    /// At once, and again when the countdown banner appears.
    ///
    /// A board with `bootdelay=0` looks for a key once, and only a key already
    /// waiting stops it. This is the default.
    #[default]
    Start,
    /// Only once the countdown banner appears.
    ///
    /// Nothing is sent while the board prints its boot log. A line silent from the
    /// start is asked once, with one Ctrl-C, because a board already at its prompt
    /// prints nothing until it is. This suits a loader that hangs on a key during
    /// its boot, as the stock loader of a Gemtek W1700K did **\[UNVERIFIED\]**.
    Countdown,
}

impl InterruptAt {
    /// Both, in the order a front-end offers them.
    pub const ALL: [InterruptAt; 2] = [InterruptAt::Start, InterruptAt::Countdown];

    /// The word a command line names this by.
    pub fn word(self) -> &'static str {
        match self {
            InterruptAt::Start => "start",
            InterruptAt::Countdown => "countdown",
        }
    }

    /// Read a moment by its word.
    pub fn parse(word: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|at| at.word() == word)
            .ok_or_else(|| {
                Error::InvalidRequest(format!(
                    "'{word}' is not a moment to interrupt at. Use start, which sends Ctrl-C at \
                     once, or countdown, which waits for the countdown banner"
                ))
            })
    }
}

/// A U-Boot gadget that hands a board's flash to the host over USB.
///
/// Both take the console for as long as they run, and both take the same three
/// arguments, a [`GadgetDevice`]. They differ in what the host sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gadget {
    /// `rockusb`: the board appears to `list` as a loader-mode device.
    ///
    /// Mainline's gadget does not answer `K_FW_READ_FLASH_INFO`, so `info` and the
    /// partition verbs fail against it. A read by LBA asks for no flash
    /// information.
    Rockusb,
    /// `ums`, USB mass storage: the board's flash appears to the host as a disk,
    /// which the Block backend reads.
    ///
    /// On an RK3576, this gadget read the whole eMMC from a RAM-booted U-Boot, past
    /// the 32 MiB point where rkbin's loader returns fill.
    Ums,
}

impl Gadget {
    /// Every gadget, in the order a front-end offers them.
    pub const ALL: [Gadget; 2] = [Gadget::Rockusb, Gadget::Ums];

    /// The U-Boot command that starts this gadget, which is also its name on a
    /// command line.
    pub fn command_word(self) -> &'static str {
        match self {
            Gadget::Rockusb => "rockusb",
            Gadget::Ums => "ums",
        }
    }

    /// Read a gadget by its command word.
    pub fn parse(name: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|gadget| gadget.command_word() == name)
            .ok_or_else(|| {
                Error::InvalidRequest(format!(
                    "'{name}' is not a gadget pyrographer starts. It starts rockusb, which \
                     answers as a loader, and ums, which appears to the host as a disk"
                ))
            })
    }
}

/// Which block device a gadget command exposes: U-Boot's `<controller>
/// <interface> <index>`.
///
/// These are the three arguments of `rockusb 0 mmc 0` and `ums 0 mmc 0`.
/// pyrographer knows no board's storage layout, so the caller names the device and
/// nothing infers it. The default is controller 0, `mmc`, device 0. That default
/// suits an eMMC board, and matches the book's guide to RAM-booting U-Boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GadgetDevice {
    /// The USB controller index the gadget runs on.
    pub controller: u32,
    /// The block interface: `mmc`, `nvme`, `scsi`.
    pub interface: String,
    /// Which device of that interface.
    pub index: u32,
}

impl Default for GadgetDevice {
    fn default() -> Self {
        Self {
            controller: 0,
            interface: "mmc".to_string(),
            index: 0,
        }
    }
}

impl GadgetDevice {
    /// Read `mmc:0`, or `0:mmc:0` for a gadget on a USB controller other than the
    /// first.
    ///
    /// The interface must be alphanumeric, so a device spec cannot carry a second
    /// command into the line it is formatted into.
    pub fn parse(spec: &str) -> Result<Self> {
        let parts: Vec<&str> = spec.split(':').collect();
        let (controller, interface, index) = match parts.as_slice() {
            [interface, index] => ("0", *interface, *index),
            [controller, interface, index] => (*controller, *interface, *index),
            _ => {
                return Err(Error::InvalidRequest(format!(
                    "'{spec}' is not a device: write it <interface>:<index>, as in mmc:0, or \
                     <controller>:<interface>:<index> when the gadget is not on USB controller 0"
                )));
            }
        };

        if interface.is_empty() || !interface.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(Error::InvalidRequest(format!(
                "'{interface}' is not a U-Boot block interface. Use an interface name such as \
                 mmc, nvme, or scsi"
            )));
        }
        let number = |what: &str, value: &str| {
            value.parse::<u32>().map_err(|_| {
                Error::InvalidRequest(format!("the {what} in '{spec}' is not a number"))
            })
        };

        Ok(Self {
            controller: number("controller", controller)?,
            interface: interface.to_string(),
            index: number("device index", index)?,
        })
    }

    /// The line that starts `gadget` on this device.
    pub fn command(&self, gadget: Gadget) -> String {
        format!(
            "{} {} {} {}",
            gadget.command_word(),
            self.controller,
            self.interface,
            self.index
        )
    }
}

/// What a boot override would change, before any of it happens.
///
/// It is the console counterpart of [`WritePlan`](crate::verbs::WritePlan) and
/// [`RecoveryPlan`](crate::recovery::RecoveryPlan). Like a write plan, it is
/// produced by asking the target. A U-Boot prompt reports its current environment,
/// so the plan carries the current boot order beside the order the override would
/// set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootPlan {
    /// The order the board reports right now, or `None` for a build where
    /// `boot_targets` is not set at all.
    pub current: Option<String>,
    /// The order the override would set.
    pub targets: String,
    /// Whether the change outlives the next reset. **Always `false`**, because the
    /// environment stays in RAM until `saveenv` writes it, and no path here emits
    /// `saveenv`. It is a field of the plan, so that a front-end shows it to the
    /// person confirming the override. [`RecoveryPlan::verified`] is a field for
    /// the same reason.
    ///
    /// [`RecoveryPlan::verified`]: crate::recovery::RecoveryPlan::verified
    pub persistent: bool,
}

impl BootPlan {
    /// Whether the board already boots in the order this would set, so the
    /// override changes nothing.
    pub fn is_no_change(&self) -> bool {
        self.current.as_deref() == Some(self.targets.as_str())
    }

    /// Say yes to this plan.
    ///
    /// It consumes the plan, so one confirmation authorizes one override and cannot
    /// be replayed. [`RecoveryPlan::confirm`] has the same shape.
    ///
    /// **The confirmation is a plain yes, not a typed coordinate.** A typed
    /// `bus:address` catches a clone with its source and destination swapped, a
    /// mistake careful reading misses. An override has no second board and destroys
    /// nothing. It changes volatile RAM on one board for one boot. A typed
    /// confirmation for a harmless act would teach people to skim the one that
    /// guards a destructive act.
    ///
    /// [`RecoveryPlan::confirm`]: crate::recovery::RecoveryPlan::confirm
    pub fn confirm(self) -> ConfirmedBoot {
        ConfirmedBoot(self)
    }
}

/// A [`BootPlan`] a caller has agreed to, and the only thing
/// [`UBoot::boot_override`] takes.
// Not `Clone`: one confirmation, one override.
#[derive(Debug)]
pub struct ConfirmedBoot(BootPlan);

impl ConfirmedBoot {
    /// The plan that was confirmed.
    pub fn plan(&self) -> &BootPlan {
        &self.0
    }
}

/// A U-Boot prompt on the other end of a serial line.
///
/// It owns the line and the [`Console`] accumulated from it. The cursor into that
/// transcript stops one command's output from being read as the next command's.
/// It is generic over [`Serial`], so a scripted serial stands in for a board.
pub struct UBoot<S: Serial> {
    serial: S,
    console: Console,
    prompt: String,
    reads: u32,
    interrupt_at: InterruptAt,
}

impl<S: Serial> UBoot<S> {
    /// Take a serial line that a U-Boot is on, at the default prompt and read
    /// budget.
    ///
    /// Nothing is sent and nothing is read. The driver only holds the line. A
    /// caller usually calls [`interrupt_autoboot`](Self::interrupt_autoboot)
    /// first.
    pub fn new(serial: S) -> Self {
        Self {
            serial,
            console: Console::new(),
            prompt: DEFAULT_PROMPT.to_string(),
            reads: DEFAULT_READS,
            interrupt_at: InterruptAt::Start,
        }
    }

    /// Drive a board whose prompt is not `=> `.
    pub fn with_prompt(mut self, prompt: &str) -> Self {
        self.prompt = prompt.to_string();
        self
    }

    /// Send the first Ctrl-C at another moment. See [`InterruptAt`].
    pub fn with_interrupt_at(mut self, at: InterruptAt) -> Self {
        self.interrupt_at = at;
        self
    }

    /// Allow a different number of quiet reads in a row on each wait. See
    /// [`DEFAULT_READS`].
    pub fn with_reads(mut self, reads: u32) -> Self {
        self.reads = reads;
        self
    }

    /// The prompt this driver is matching.
    pub fn prompt(&self) -> &str {
        &self.prompt
    }

    /// The transcript so far, and the cursor into it.
    pub fn console(&self) -> &Console {
        &self.console
    }

    /// Give the serial line back, so a caller can watch what a `boot` brought up.
    pub fn into_serial(self) -> S {
        self.serial
    }

    /// Stop the autoboot countdown, or close a boot menu, and reach the prompt.
    ///
    /// It sends Ctrl-C ([`INTERRUPT`]) and nothing else, for the reasons in the
    /// [module documentation](self#interrupting-autoboot). Ctrl-C at a prompt only
    /// brings another prompt, so the call is idempotent against a board already at
    /// one.
    ///
    /// At [`InterruptAt::Start`] it sends one Ctrl-C at once. The first can go out
    /// before the board is reading, so the first countdown banner or boot menu is
    /// answered with one more. At [`InterruptAt::Countdown`] nothing goes out until
    /// the banner or menu appears. The one exception is a Ctrl-C to a line silent
    /// from the start.
    ///
    /// Either way it then waits for the prompt at the start of a line. A board's
    /// boot log comes first, so the wait counts quiet reads, as every wait here
    /// does.
    ///
    /// A wait that ends with no prompt returns [`Error::Protocol`] with the
    /// transcript. From what the console showed, the error names a boot menu that
    /// Ctrl-C did not close, or a keyed autoboot.
    pub async fn interrupt_autoboot(
        &mut self,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<()> {
        let start = self.console.stream_len();
        match self.interrupt_at {
            InterruptAt::Start => self.serial.write_all(INTERRUPT).await?,
            InterruptAt::Countdown => {
                // Listen first. Whatever this finds stays unconsumed, and the
                // loop below finds it again and answers it.
                let probe = Patience {
                    silent_reads: PROBE_AFTER.min(self.reads),
                    max_bytes: MAX_BYTES,
                };
                let found = console::look_for_patiently(
                    &mut self.serial,
                    &mut self.console,
                    &interrupt_patterns(&self.prompt),
                    probe,
                    sink,
                    cancel,
                )
                .await?;
                if found.is_none() && self.console.stream_len() == start {
                    // Silent from the start: a board at its prompt, or one not yet
                    // powered on. Neither is booting, so a key is safe here.
                    self.serial.write_all(INTERRUPT).await?;
                }
            }
        }

        let mut shown = Shown::default();
        loop {
            let received = self.console.stream_len() - start;
            let patience = Patience {
                silent_reads: self.reads,
                max_bytes: MAX_BYTES.saturating_sub(received),
            };
            let found = console::look_for_patiently(
                &mut self.serial,
                &mut self.console,
                &interrupt_patterns(&self.prompt),
                patience,
                sink,
                cancel,
            )
            .await?;
            let Some(found) = found else {
                let received = self.console.stream_len() - start;
                return Err(self.not_interrupted(shown, received));
            };
            self.console.consume(&found);

            match found.pattern {
                0 => return Ok(()),
                // A countdown or a menu: the board is reading keys now. The first
                // of the two is answered, once.
                1 | 2 => {
                    if found.pattern == 1 {
                        shown.banner = true;
                    } else {
                        shown.menu = true;
                    }
                    if !shown.answered {
                        shown.answered = true;
                        self.serial.write_all(INTERRUPT).await?;
                    }
                }
                _ => shown.notice = true,
            }
        }
    }

    /// Run one command and return what it printed.
    ///
    /// It types the command and **checks and consumes the echo** before it presses
    /// Enter, as the [module documentation](self#typing-a-line) describes. It then
    /// reads to the next prompt and returns what lay between. A console echoes what
    /// is typed before the far end acts on it, so the bytes after a write begin with
    /// the command itself. Consuming that echo explicitly is cheaper and less
    /// fragile than a sentinel, which would have to be told apart from its own
    /// echo. It also needs no cooperation from the far end.
    ///
    /// The line terminators after the echo and before the prompt are trimmed, so
    /// the output is the text of the answer. Nothing else is interpreted. No exit
    /// status is read (see the module documentation), so a caller that must judge
    /// success judges this text. An empty command is refused, because an empty line
    /// only produces another prompt.
    ///
    /// The prompt that ends the output is the first one at the start of a line. A
    /// line of output that itself begins with the prompt still ends it early, as an
    /// `echo` of the prompt would.
    pub async fn run(
        &mut self,
        command: &str,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<Vec<u8>> {
        if command.trim().is_empty() {
            return Err(Error::InvalidRequest(
                "a console command cannot be empty. An empty line only produces another prompt"
                    .to_string(),
            ));
        }
        self.send(command, sink, cancel).await?;

        let found = console::wait_for(
            &mut self.serial,
            &mut self.console,
            &[Pattern::line_start(self.prompt.as_bytes())],
            Patience::quiet_for(self.reads),
            sink,
            cancel,
        )
        .await
        .map_err(|err| self.no_prompt(err))?;

        let output = trim_ends(self.console.before(&found)).to_vec();
        self.console.consume(&found);
        Ok(output)
    }

    /// Start `gadget` on `device`, exposing the board's flash over USB.
    ///
    /// This is the last step of the RAM-boot flow. It starts the gadget through
    /// which a mainline U-Boot, brought up from maskrom, exposes its flash to the
    /// host. On success, a [`Gadget::Rockusb`] board appears to `list` as a
    /// loader-mode device. A [`Gadget::Ums`] board appears to `list --blocks` as a
    /// disk.
    ///
    /// **Here a spent budget is the success signal, by design.** A running gadget
    /// owns the console and never returns to the prompt. A prompt that does come
    /// back means the command returned, for example on an unknown command or a
    /// missing device. The driver then returns [`Error::Protocol`] carrying what
    /// U-Boot printed. Nothing else can be checked from the serial side. The caller
    /// confirms on the USB bus that the gadget enumerated.
    ///
    /// On success, it returns the command line that was sent, so a caller can show
    /// exactly what was typed.
    pub async fn start_gadget(
        &mut self,
        gadget: Gadget,
        device: &GadgetDevice,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<String> {
        let command = device.command(gadget);
        self.send(&command, sink, cancel).await?;

        let returned = console::look_for_patiently(
            &mut self.serial,
            &mut self.console,
            &[Pattern::line_start(self.prompt.as_bytes())],
            GADGET_SETTLE,
            sink,
            cancel,
        )
        .await?;

        match returned {
            Some(found) => {
                let said = text(trim_ends(self.console.before(&found)));
                self.console.consume(&found);
                Err(Error::Protocol(format!(
                    "U-Boot came back to the prompt after `{command}`, so no gadget is running. It \
                     said: {}",
                    if said.is_empty() {
                        "nothing at all".to_string()
                    } else {
                        said
                    }
                )))
            }
            // The prompt never came back, which is what a gadget holding the
            // console looks like.
            None => Ok(command),
        }
    }

    /// Read one variable from the board's environment, with `printenv <name>`.
    ///
    /// A variable that is not set reads as [`None`], as
    /// [`uboot_reply::variable`] reads U-Boot's answer. `name` is checked first,
    /// because it is typed into a command line: a variable's name is letters,
    /// digits and underscores, and anything else returns [`Error::InvalidRequest`].
    pub async fn variable(
        &mut self,
        name: &str,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<Option<String>> {
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(Error::InvalidRequest(format!(
                "{name:?} is not an environment variable's name. A name is letters, digits \
                 and underscores"
            )));
        }
        let printed = self.run(&format!("printenv {name}"), sink, cancel).await?;
        Ok(uboot_reply::variable(&printed, name))
    }

    /// Type a command that holds the console while it waits for something else,
    /// and return once it prints `ready`.
    ///
    /// `tftpsrv` is such a command: it says it is listening, then holds the console
    /// until a transfer arrives over the network. [`run`](Self::run) cannot drive
    /// it, because the prompt comes back only once the transfer is done. This
    /// returns what the command printed up to `ready`, and
    /// [`conclude`](Self::conclude) reads the rest.
    ///
    /// A command that returns to the prompt before `ready` did not start, and this
    /// returns [`Error::Protocol`] carrying what U-Boot printed. So does a wait
    /// that ends with neither.
    pub async fn begin(
        &mut self,
        command: &str,
        ready: &[u8],
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<Vec<u8>> {
        if command.trim().is_empty() {
            return Err(Error::InvalidRequest(
                "a console command cannot be empty. An empty line only produces another prompt"
                    .to_string(),
            ));
        }
        self.send(command, sink, cancel).await?;

        let found = console::look_for_patiently(
            &mut self.serial,
            &mut self.console,
            &[
                Pattern::line_start(self.prompt.as_bytes()),
                Pattern::anywhere(ready),
            ],
            Patience::quiet_for(self.reads),
            sink,
            cancel,
        )
        .await?;
        let Some(found) = found else {
            return Err(Error::Protocol(format!(
                "U-Boot printed neither {:?} nor its prompt after `{command}`. Recent console \
                 output:\n{}",
                text(ready),
                self.console.tail_text()
            )));
        };
        let printed = self.console.before(&found).to_vec();
        self.console.consume(&found);
        if found.pattern == 0 {
            let said = text(trim_ends(&printed));
            return Err(Error::Protocol(format!(
                "U-Boot came back to the prompt after `{command}`, so it did not start. It said: \
                 {}",
                if said.is_empty() {
                    "nothing at all".to_string()
                } else {
                    said
                }
            )));
        }
        Ok(printed)
    }

    /// Wait for a command [`begin`](Self::begin) started to return to the prompt,
    /// and return what it printed since `ready`.
    ///
    /// The wait counts quiet reads, as every wait here does. A command still
    /// printing its progress keeps the wait open.
    pub async fn conclude(&mut self, sink: ConsoleSink<'_>, cancel: &Cancel) -> Result<Vec<u8>> {
        let found = console::wait_for(
            &mut self.serial,
            &mut self.console,
            &[Pattern::line_start(self.prompt.as_bytes())],
            Patience::quiet_for(self.reads),
            sink,
            cancel,
        )
        .await
        .map_err(|err| self.no_prompt(err))?;

        let output = trim_ends(self.console.before(&found)).to_vec();
        self.console.consume(&found);
        Ok(output)
    }

    /// Ask the board for its current boot order, and report what an override would
    /// set. This is the dry run.
    ///
    /// It is async because it asks the board. It runs `printenv boot_targets` and
    /// reads the answer. A build with no `boot_targets` at all
    /// reports [`None`] as the current order, which is a finding and not a failure.
    ///
    /// `targets` is checked here, before anything is set. A boot order is words
    /// separated by spaces, and anything else returns [`Error::InvalidRequest`]. The
    /// check stops a second command from being smuggled into the `setenv` line this
    /// composes.
    pub async fn plan_boot_override(
        &mut self,
        targets: &str,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<BootPlan> {
        let targets = check_targets(targets)?;
        let printed = self
            .run(&format!("printenv {BOOT_TARGETS}"), sink, cancel)
            .await?;

        Ok(BootPlan {
            current: uboot_reply::variable(&printed, BOOT_TARGETS),
            targets,
            // No path in this module emits `saveenv`; the environment stays in RAM.
            persistent: false,
        })
    }

    /// Set the boot order and boot, for this boot only.
    ///
    /// It sends two lines: `setenv boot_targets <targets>`, then `boot`. It sends
    /// **no `saveenv`**, so the stored order is unchanged and the next reset
    /// restores it.
    ///
    /// `boot` does not return to a prompt, because the board is booting and the
    /// console belongs to whatever comes up. Nothing is waited for after it. To see
    /// what it brought up, a caller takes the line back with
    /// [`into_serial`](Self::into_serial) and watches it, or calls
    /// [`drain`](Self::drain).
    pub async fn boot_override(
        &mut self,
        confirmed: ConfirmedBoot,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<()> {
        let targets = &confirmed.plan().targets;
        // Re-checked, not trusted: a `ConfirmedBoot` is consent, not validation,
        // and this is the line the value is formatted into.
        let targets = check_targets(targets)?;

        self.run(&format!("setenv {BOOT_TARGETS} {targets}"), sink, cancel)
            .await?;
        self.send("boot", sink, cancel).await
    }

    /// Read whatever the board says next for `reads` reads, streaming it to `sink`.
    ///
    /// A caller uses this to watch a `boot` start. It matches nothing and waits for
    /// nothing. Silence costs a read, so a board that sends nothing ends the drain
    /// once `reads` are spent. What arrives goes to `sink` and to the transcript.
    pub async fn drain(
        &mut self,
        reads: u32,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<()> {
        // A pattern that cannot occur, so the loop spends its whole budget: this is
        // the read loop used for its side effect, which is the transcript.
        console::look_for(
            &mut self.serial,
            &mut self.console,
            &[],
            reads,
            sink,
            cancel,
        )
        .await?;
        Ok(())
    }

    /// Type a line, check its echo, and only then press Enter, leaving the cursor at
    /// the start of whatever the far end says next.
    ///
    /// The [module documentation](self#typing-a-line) gives the order and the retry.
    /// Nothing is written for a command that is not printable ASCII.
    async fn send(&mut self, command: &str, sink: ConsoleSink<'_>, cancel: &Cancel) -> Result<()> {
        check_command(command)?;
        let start = self.console.stream_len();
        self.serial.write_all(command.as_bytes()).await?;

        let found = console::look_for_patiently(
            &mut self.serial,
            &mut self.console,
            &[Pattern::anywhere(command.as_bytes())],
            ECHO,
            sink,
            cancel,
        )
        .await?;
        match found {
            Some(found) => self.console.consume(&found),
            None => {
                // Discard whatever the far end holds of the line, unrun.
                self.serial.write_all(INTERRUPT).await?;
                if self.console.stream_len() == start {
                    return Err(self.no_echo(command));
                }
                self.after_discard(command, sink, cancel).await?;
                self.type_slowly(command, sink, cancel).await?;
            }
        }
        self.serial.write_all(LINE_END).await
    }

    /// Wait for the prompt that follows a line discarded with Ctrl-C.
    async fn after_discard(
        &mut self,
        command: &str,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<()> {
        let found = console::look_for_patiently(
            &mut self.serial,
            &mut self.console,
            &[Pattern::line_start(self.prompt.as_bytes())],
            Patience::quiet_for(self.reads),
            sink,
            cancel,
        )
        .await?;
        let Some(found) = found else {
            return Err(Error::Protocol(format!(
                "the console echoed something other than `{command}`, and the prompt did not \
                 come back after Ctrl-C discarded the line. Nothing was run. What arrived:\n{}\n{}",
                self.console.tail_text(),
                self.prompt_hint()
            )));
        };
        self.console.consume(&found);
        Ok(())
    }

    /// Type `command` one byte at a time, each byte waiting for its own echo.
    ///
    /// A byte whose echo does not come back as itself is answered with Ctrl-C, and
    /// the line is never ended.
    async fn type_slowly(
        &mut self,
        command: &str,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<()> {
        for (index, &byte) in command.as_bytes().iter().enumerate() {
            self.serial.write_all(&[byte]).await?;
            let expected = [byte];
            let found = console::look_for_patiently(
                &mut self.serial,
                &mut self.console,
                &[Pattern::anywhere(&expected)],
                ECHO,
                sink,
                cancel,
            )
            .await?;
            match found {
                Some(found) if found.start == self.console.cursor() => self.console.consume(&found),
                _ => {
                    self.serial.write_all(INTERRUPT).await?;
                    return Err(Error::Protocol(format!(
                        "the console did not echo byte {index} of `{command}` ({:?}) as typed, \
                         even with the line typed one byte at a time. Ctrl-C discarded the line, \
                         so nothing was run. A line that loses bytes this way points at the \
                         wiring or the baud rate. What arrived:\n{}",
                        char::from(byte),
                        self.console.tail_text()
                    )));
                }
            }
        }
        Ok(())
    }

    /// The error for a console that echoed nothing at all.
    fn no_echo(&self, command: &str) -> Error {
        Error::Protocol(format!(
            "the console did not echo `{command}`, so pyrographer did not press Enter, and Ctrl-C \
             discarded the line. A U-Boot prompt echoes what is typed. If the console does not \
             echo, the cause can be a different boot stage, a different baud rate, or a console \
             on another UART. What arrived:\n{}",
            self.console.tail_text()
        ))
    }

    /// Add the most common cause to the error for a prompt that never came.
    ///
    /// Only a wait with no match is rewritten. A port that disconnected keeps its
    /// own error, because a disconnected line is not a board with a different
    /// prompt.
    fn no_prompt(&self, err: Error) -> Error {
        let Error::Protocol(message) = err else {
            return err;
        };
        Error::Protocol(format!("{message}\n{}", self.prompt_hint()))
    }

    /// Say why an interrupt never reached the prompt, from what the console showed
    /// while it waited.
    fn not_interrupted(&self, shown: Shown, received: u64) -> Error {
        let cause = if shown.menu {
            "The board is showing U-Boot's boot menu, and Ctrl-C did not close it. A boot \
             menu from U-Boot 2021.01 or earlier has no key that closes it. Choose its \
             \"U-Boot console\" entry at a terminal, then run this again. pyrographer does \
             not move through a menu, because Enter on the wrong entry runs it."
                .to_string()
        } else if shown.notice && !shown.banner {
            "The board printed an autoboot notice of its own, not U-Boot's \"Hit any key to \
             stop autoboot\". A U-Boot built with AUTOBOOT_KEYED stops only for its own key \
             or string, and pyrographer sends only Ctrl-C. Stop the autoboot at a terminal \
             with that key, then run this again."
                .to_string()
        } else {
            self.prompt_hint()
        };
        Error::Protocol(format!(
            "the U-Boot prompt did not appear on the console {}. Recent console output:\n{}\n{cause}",
            Patience::quiet_for(self.reads).why_it_ended(received),
            self.console.tail_text(),
        ))
    }

    /// The most common cause of a prompt that never came: a board with another one.
    fn prompt_hint(&self) -> String {
        format!(
            "The expected prompt is {:?}. Boards use different prompts, such as `=> `, \
             `U-Boot> `, or a board-specific CONFIG_SYS_PROMPT. If the transcript above shows \
             the board's prompt, name it.",
            self.prompt
        )
    }
}

/// What the console showed while [`UBoot::interrupt_autoboot`] waited for the
/// prompt.
#[derive(Debug, Default, Clone, Copy)]
struct Shown {
    /// U-Boot's own countdown banner.
    banner: bool,
    /// A boot menu.
    menu: bool,
    /// Whether the first banner or menu has been answered with a Ctrl-C.
    answered: bool,
    /// An autoboot notice other than the countdown banner.
    notice: bool,
}

/// Check a boot order, and return the tidied form that will be set.
///
/// A boot order is words separated by spaces (`mmc0 mmc1 usb0 pxe dhcp`), and
/// anything else is refused. The refusal is a safety check, not tidiness, because
/// this value is formatted into a `setenv` line. A `;` or `&&` inside it would add
/// a second command on a path that no gate guards.
fn check_targets(targets: &str) -> Result<String> {
    let tidied = targets.split_whitespace().collect::<Vec<_>>().join(" ");
    if tidied.is_empty() {
        return Err(Error::InvalidRequest(
            "name the boot order to set, as in `mmc0` or `mmc0 usb0`".to_string(),
        ));
    }
    if let Some(bad) = tidied
        .chars()
        .find(|&c| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == ' '))
    {
        return Err(Error::InvalidRequest(format!(
            "a boot order is words separated by spaces, like `mmc0 usb0`, and {bad:?} cannot be \
             part of one"
        )));
    }
    Ok(tidied)
}

/// What [`UBoot::interrupt_autoboot`] watches for, in the order its match arms
/// read them: the prompt, the countdown banner, a boot menu, and a keyed
/// autoboot's notice.
fn interrupt_patterns(prompt: &str) -> [Pattern<'_>; 4] {
    [
        Pattern::line_start(prompt.as_bytes()),
        Pattern::anywhere(AUTOBOOT_BANNER),
        Pattern::anywhere(BOOT_MENU),
        Pattern::anywhere(AUTOBOOT_NOTICE),
    ]
}

/// Refuse a command the driver cannot type and check, before any byte goes out.
///
/// A command is printable ASCII. A control character would act on the line: a
/// newline inside the text would submit two commands where the caller wrote one.
/// The echo of any other byte is the console's to choose, so it could not be
/// checked against what was typed.
fn check_command(command: &str) -> Result<()> {
    match command.chars().find(|c| !(' '..='~').contains(c)) {
        None => Ok(()),
        Some(bad) if bad.is_control() => Err(Error::InvalidRequest(format!(
            "a console command is a single line, and {bad:?} cannot be part of it. Send the \
             commands one at a time."
        ))),
        Some(bad) => Err(Error::InvalidRequest(format!(
            "a console command is printable ASCII, and {bad:?} is not. pyrographer checks each \
             byte's echo before it presses Enter, and a console echoes other bytes in ways of \
             its own."
        ))),
    }
}

/// Trim the line terminators a command's output is bracketed by.
///
/// One follows the echo, and one precedes the prompt. Neither is part of what the
/// command printed.
fn trim_ends(bytes: &[u8]) -> &[u8] {
    let is_end = |b: u8| b == b'\r' || b == b'\n';
    let mut from = 0;
    let mut to = bytes.len();
    while from < to && is_end(bytes[from]) {
        from += 1;
    }
    while to > from && is_end(bytes[to - 1]) {
        to -= 1;
    }
    &bytes[from..to]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::testing::{ScriptedSerial, SerialStep, typed_line};

    /// A command typed at a console that echoes it, as the driver types every
    /// command. The scripted serial asserts each write, so a driver that pressed
    /// Enter before the echo fails here.
    fn typed(command: &str) -> Vec<SerialStep> {
        typed_line(command)
    }

    /// What a console sends once Enter is pressed: the line end, the command's
    /// output, and the next prompt. A real U-Boot sends the same sequence, so a
    /// driver that misreads it fails here.
    fn answered(output: &str) -> SerialStep {
        SerialStep::Rx(format!("\r\n{output}{DEFAULT_PROMPT}").into_bytes())
    }

    /// Steps written one after another, whether one step or several.
    struct Steps(Vec<SerialStep>);

    impl From<SerialStep> for Steps {
        fn from(step: SerialStep) -> Self {
            Steps(vec![step])
        }
    }

    impl From<Vec<SerialStep>> for Steps {
        fn from(steps: Vec<SerialStep>) -> Self {
            Steps(steps)
        }
    }

    /// A script built from single steps and from [`typed`]'s groups of them.
    macro_rules! script {
        ($($part:expr),* $(,)?) => {{
            let mut steps: Vec<SerialStep> = Vec::new();
            $( steps.extend(Steps::from($part).0); )*
            steps
        }};
    }

    /// A board that is counting down. The first Ctrl-C can go out before the board
    /// reads, so the banner is answered with a second one, and the prompt follows.
    #[test]
    fn autoboot_is_interrupted_on_a_board_that_is_counting_down() {
        let steps = vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"\x1b[2K\rHit any key to stop autoboot: 2".to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"\x1b[2K\rHit any key to stop autoboot: 0\r\n=> ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("the countdown was interrupted");
        uboot.into_serial().assert_drained();
    }

    /// A board already at a prompt never prints the banner, and the same call must
    /// work there. Ctrl-C at a prompt prints `<INTERRUPT>` and a new prompt, so the
    /// call is idempotent.
    #[test]
    fn autoboot_is_interrupted_on_a_board_already_at_a_prompt() {
        let steps = vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("Ctrl-C brings the prompt back");
        uboot.into_serial().assert_drained();
    }

    /// A boot menu drawn as OpenWrt's BPI-R3 U-Boot draws it, with control
    /// sequences around every line. Ctrl-C during its countdown closes it. U-Boot
    /// clears the screen and moves the cursor home as the menu closes, and the
    /// prompt follows with no line end before it.
    #[test]
    fn a_boot_menu_is_closed_with_ctrl_c_and_its_prompt_is_found() {
        let steps = vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(R3_MENU.to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"\x1b[15;1H\x1b[2K\x1b[?25h\x1b[2J\x1b[1;1HMT7986> ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps)).with_prompt("MT7986> ");
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("the menu closed to the prompt");
        uboot.into_serial().assert_drained();
    }

    /// OpenWrt's BPI-R3 boot menu, as U-Boot 2025.10 draws it. Entries 6 and 7
    /// install to NOR and NAND, and from 2025.10 their digits run them.
    const R3_MENU: &[u8] = b"\x1b[?25l\x1b[2J\x1b[1;1H\x1b[1;1H\x1b[2K\x1b[2;3H\
        ( ( ( OpenWrt ) ) )  [SD card]\x1b[K\x1b[3;1H\x1b[2K\
        \x1b[4;7H\x1b[7m1. Run default boot command.\x1b[0m\
        \x1b[5;7H  2. Boot system via TFTP.\
        \x1b[9;7H  6. Install bootloader, recovery and production to NOR.\
        \x1b[10;7H  7. Install bootloader, recovery and production to NAND.\
        \x1b[14;1H\x1b[2K\x1b[15;3HPress UP/DOWN to move, ENTER to select, ESC to quit\x1b[K\
        \x1b[16;1H\x1b[2K\x1b[15;3HHit any key to stop autoboot: 3 ";

    /// A boot menu from U-Boot 2021.01 or earlier has no key that closes it.
    /// Ctrl-C stops its countdown and leaves it drawn. The driver presses nothing
    /// else, and its error names the menu rather than the prompt.
    #[test]
    fn a_boot_menu_with_no_way_out_is_named_and_left_alone() {
        let steps = vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(
                b"\x1b[2J\x1b[1;1H  *** U-Boot Boot Menu ***\r\n\r\n     Boot from eMMC\r\n\
                  \x1b[7m     U-Boot console\x1b[0m\r\n\r\n  Press UP/DOWN to move, ENTER to \
                  select\x1b[6;1H  Hit any key to stop autoboot:  2 "
                    .to_vec(),
            ),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"\x1b[6;1H\x1b[2K".to_vec()),
            SerialStep::Timeout,
            SerialStep::Timeout,
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps)).with_reads(2);
        let result = pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()));
        let Err(Error::Protocol(message)) = result else {
            panic!("a menu that stays open is a protocol failure: {result:?}");
        };
        assert!(message.contains("boot menu"), "{message}");
        assert!(message.contains("2021.01"), "{message}");
        assert!(
            !message.contains("Boards use different prompts"),
            "{message}"
        );
        uboot.into_serial().assert_drained();
    }

    /// A keyed autoboot prints a notice of its own and stops only for its own key.
    /// The error says so, and does not suggest the prompt is wrong.
    #[test]
    fn a_keyed_autoboot_is_named_rather_than_the_prompt() {
        let steps = vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(
                b"Net:   eth0\r\nAutoboot in 3 seconds, to stop use 's' key\r\n".to_vec(),
            ),
            SerialStep::Timeout,
            SerialStep::Timeout,
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps)).with_reads(2);
        let result = pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()));
        let Err(Error::Protocol(message)) = result else {
            panic!("{result:?}");
        };
        assert!(message.contains("AUTOBOOT_KEYED"), "{message}");
        assert!(
            !message.contains("Boards use different prompts"),
            "{message}"
        );
    }

    /// A board powered on after the port opened prints its boot log before the
    /// countdown, and each read brings a few bytes of it. The wait counts quiet
    /// reads, so a log far longer than the read allowance is waited through.
    #[test]
    fn a_long_boot_log_before_the_countdown_is_waited_through() {
        let mut steps = vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Timeout,
        ];
        for line in 0..120 {
            steps.push(SerialStep::Rx(
                format!("DRAM:  bank {line}\r\n").into_bytes(),
            ));
        }
        steps.push(SerialStep::Rx(
            b"Hit any key to stop autoboot:  2 ".to_vec(),
        ));
        steps.push(SerialStep::ExpectTx(INTERRUPT.to_vec()));
        steps.push(SerialStep::Rx(b"\x08\x08\x08 0 \r\n=> ".to_vec()));

        let mut uboot = UBoot::new(ScriptedSerial::new(steps)).with_reads(3);
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("the countdown arrived after the log");
        uboot.into_serial().assert_drained();
    }

    /// The end of a Gemtek W1700K's stock boot log and its countdown, as unit 1
    /// printed them (AXON 2.5).
    const AXON_LOG_END: &[u8] = b"AN mode\r\nset mac reg init\r\nusxgmii_pcs_int en 1\r\n\
        USXGMII_10G exit\r\nU-boot version: 2.5\r\n";
    const AXON_COUNTDOWN: &[u8] = b"Hit any key to stop autoboot:  4 ";

    /// Interrupting at the countdown sends nothing while the board prints its boot
    /// log, and Ctrl-C once the banner appears. The script asserts the order: a
    /// write before the banner fails it.
    #[test]
    fn interrupting_at_the_countdown_sends_nothing_before_the_banner() {
        let steps = vec![
            SerialStep::Rx(b"Secure key exist\r\n\r\r\nAN7581DRAMC V0.8\r\r\n".to_vec()),
            SerialStep::Rx(AXON_LOG_END.to_vec()),
            SerialStep::Rx(AXON_COUNTDOWN.to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"\x08\x08\x08 0 \r\r\nECNT> ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_prompt("ECNT> ")
            .with_interrupt_at(InterruptAt::Countdown);
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("the countdown was interrupted");
        uboot.into_serial().assert_drained();
    }

    /// A boot log that pauses is still a board booting. A line that has spoken
    /// is never probed, however long it then falls quiet.
    #[test]
    fn a_boot_log_that_pauses_is_not_probed() {
        let steps = vec![
            SerialStep::Rx(b"DRAM FLOW DONE!!!\r\n".to_vec()),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Rx(AXON_LOG_END.to_vec()),
            SerialStep::Rx(AXON_COUNTDOWN.to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"\x08\x08\x08 0 \r\r\nECNT> ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_prompt("ECNT> ")
            .with_interrupt_at(InterruptAt::Countdown);
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("the countdown was interrupted");
        uboot.into_serial().assert_drained();
    }

    /// A board already at its prompt prints nothing. A line silent from the start
    /// is asked once with Ctrl-C, and the prompt that answers ends the wait.
    #[test]
    fn interrupting_at_the_countdown_asks_a_silent_line_once() {
        let steps = vec![
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\nECNT> ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_prompt("ECNT> ")
            .with_interrupt_at(InterruptAt::Countdown);
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("the prompt answered");
        uboot.into_serial().assert_drained();
    }

    /// A moment is read by its word, and nothing else is one.
    #[test]
    fn an_interrupt_moment_is_read_by_its_word() {
        for at in InterruptAt::ALL {
            assert_eq!(InterruptAt::parse(at.word()).unwrap(), at);
        }
        assert_eq!(InterruptAt::default(), InterruptAt::Start);
        assert!(matches!(
            InterruptAt::parse("banner"),
            Err(Error::InvalidRequest(_))
        ));
    }

    /// A far end that prints `chunks`, one per read, whatever it is sent, and then
    /// falls quiet. It records every byte it was sent.
    struct Indifferent {
        chunks: std::collections::VecDeque<Vec<u8>>,
        sent: Vec<u8>,
    }

    impl Serial for Indifferent {
        async fn read_within(
            &mut self,
            buf: &mut [u8],
            deadline: std::time::Duration,
        ) -> Result<usize> {
            let Some(chunk) = self.chunks.pop_front() else {
                return Err(Error::Timeout {
                    what: "serial read",
                    waited: deadline,
                });
            };
            let n = chunk.len().min(buf.len());
            buf[..n].copy_from_slice(&chunk[..n]);
            if n < chunk.len() {
                self.chunks.push_front(chunk[n..].to_vec());
            }
            Ok(n)
        }

        async fn write_all(&mut self, data: &[u8]) -> Result<()> {
            self.sent.extend_from_slice(data);
            Ok(())
        }

        async fn set_baud(&mut self, _baud: u32) -> Result<()> {
            Ok(())
        }

        async fn set_signal(
            &mut self,
            _signal: crate::transport::Signal,
            _asserted: bool,
        ) -> Result<()> {
            Ok(())
        }

        async fn send_break(&mut self, _hold: std::time::Duration) -> Result<()> {
            Ok(())
        }
    }

    /// **Until the prompt appears, nothing but Ctrl-C goes out.** No carriage
    /// return, letter or digit reaches a boot menu, which would run an entry. The
    /// far end here ignores what it is sent, so every case runs to its end and
    /// every byte the driver wrote is checked. That includes the cases that fail.
    #[test]
    fn nothing_but_ctrl_c_is_sent_before_the_prompt() {
        let cases: [(&str, Vec<&[u8]>); 6] = [
            (
                "a countdown",
                vec![b"Hit any key to stop autoboot:  2 ", b"\r\n=> "],
            ),
            ("the R3's menu", vec![R3_MENU, b"\x1b[2J\x1b[1;1H=> "]),
            (
                "a menu with no way out",
                vec![b"Press UP/DOWN to move, ENTER to select\r\n"],
            ),
            (
                "a keyed autoboot",
                vec![b"Autoboot in 3 seconds\r\n", b"Starting kernel"],
            ),
            (
                "a prompt in the output",
                vec![b"crc32 ==> 1234\r\n", b"=> "],
            ),
            ("a silent board", vec![]),
        ];
        for at in InterruptAt::ALL {
            for (case, chunks) in cases.clone() {
                let far_end = Indifferent {
                    chunks: chunks.into_iter().map(<[u8]>::to_vec).collect(),
                    sent: Vec::new(),
                };
                let mut uboot = UBoot::new(far_end).with_reads(2).with_interrupt_at(at);
                let _ = pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()));
                let sent = uboot.into_serial().sent;
                // Waiting for the countdown sends nothing to a keyed autoboot, which
                // shows neither a countdown nor a menu.
                if at == InterruptAt::Start {
                    assert!(!sent.is_empty(), "{case}: nothing was sent");
                }
                assert!(
                    sent.iter().all(|&byte| byte == INTERRUPT[0]),
                    "{case}, interrupting at {}: sent {sent:?}",
                    at.word()
                );
            }
        }
    }

    /// A command's output is what lay between the echo and the next prompt. It
    /// excludes the command, the prompt, and the line terminators on either side.
    #[test]
    fn a_command_returns_what_lay_between_its_echo_and_the_prompt() {
        let steps = script![
            typed("version"),
            answered("U-Boot 2026.04 (Aug 22 2026 - 10:14:03)\r\n"),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let output =
            pollster::block_on(uboot.run("version", &mut |_| {}, &Cancel::new())).expect("it ran");
        assert_eq!(output, b"U-Boot 2026.04 (Aug 22 2026 - 10:14:03)");
    }

    /// The cursor, end to end. Of two commands in a row, the second must read its
    /// own output. It must not find the first command's prompt in the transcript
    /// and return at once.
    #[test]
    fn a_second_command_reads_its_own_output_and_not_the_first_prompt() {
        let steps = script![
            typed("printenv boot_targets"),
            answered("boot_targets=mmc0 usb0\r\n"),
            typed("version"),
            answered("U-Boot 2026.04\r\n"),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let cancel = Cancel::new();
        let (first, second) = pollster::block_on(async {
            let first = uboot
                .run("printenv boot_targets", &mut |_| {}, &cancel)
                .await?;
            let second = uboot.run("version", &mut |_| {}, &cancel).await?;
            Ok::<_, Error>((first, second))
        })
        .expect("both ran");
        assert_eq!(first, b"boot_targets=mmc0 usb0");
        assert_eq!(second, b"U-Boot 2026.04");
    }

    /// A far end that does not echo leaves the driver no way to tell a command from
    /// its answer. The line is discarded with Ctrl-C, Enter is never pressed, and
    /// the error names the missing echo rather than a missing prompt.
    #[test]
    fn a_console_that_does_not_echo_is_named_and_never_sent_enter() {
        let steps = vec![
            SerialStep::ExpectTx(b"version".to_vec()),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let result = pollster::block_on(uboot.run("version", &mut |_| {}, &Cancel::new()));
        let Err(Error::Protocol(message)) = result else {
            panic!("a console that does not echo is a protocol failure: {result:?}");
        };
        assert!(message.contains("did not echo"), "{message}");
        assert!(message.contains("did not press Enter"), "{message}");
        uboot.into_serial().assert_drained();
    }

    /// A loader that drops a byte from a burst echoes a line that is not the one
    /// typed. The driver discards it with Ctrl-C before it can run, waits for the
    /// prompt, and types the line again a byte at a time. The bytes are those a
    /// Gemtek W1700K's stock loader is reported to drop.
    #[test]
    fn a_line_that_lost_a_byte_is_discarded_and_typed_again_slowly() {
        let command = "flash read 0x400000 0x200000 0x81800000";
        let mut steps = vec![
            SerialStep::ExpectTx(command.as_bytes().to_vec()),
            // One 0 lost from the RAM address.
            SerialStep::Rx(b"flash read 0x400000 0x200000 0x8180000".to_vec()),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\nECNT> ".to_vec()),
        ];
        for &byte in command.as_bytes() {
            steps.push(SerialStep::ExpectTx(vec![byte]));
            steps.push(SerialStep::Rx(vec![byte]));
        }
        steps.push(SerialStep::ExpectTx(b"\r".to_vec()));
        steps.push(SerialStep::Rx(
            b"\r\nread: src=0x400000, len=0x200000, dst=0x81800000\r\nECNT> ".to_vec(),
        ));

        let mut uboot = UBoot::new(ScriptedSerial::new(steps)).with_prompt("ECNT> ");
        let output = pollster::block_on(uboot.run(command, &mut |_| {}, &Cancel::new()))
            .expect("the second typing went through");
        assert_eq!(output, b"read: src=0x400000, len=0x200000, dst=0x81800000");
        uboot.into_serial().assert_drained();
    }

    /// A byte that still comes back wrong when typed alone ends the attempt. The
    /// line is discarded and Enter is never pressed.
    #[test]
    fn a_line_that_cannot_be_typed_even_slowly_is_discarded_unrun() {
        let steps = vec![
            SerialStep::ExpectTx(b"md.b 0x10 0x10".to_vec()),
            SerialStep::Rx(b"md.b 0x10 0x1".to_vec()),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()),
            SerialStep::ExpectTx(b"m".to_vec()),
            SerialStep::Rx(b"m".to_vec()),
            SerialStep::ExpectTx(b"d".to_vec()),
            SerialStep::Rx(b"f".to_vec()),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let result = pollster::block_on(uboot.run("md.b 0x10 0x10", &mut |_| {}, &Cancel::new()));
        let Err(Error::Protocol(message)) = result else {
            panic!("{result:?}");
        };
        assert!(message.contains("byte 1"), "{message}");
        assert!(message.contains("nothing was run"), "{message}");
        uboot.into_serial().assert_drained();
    }

    /// A command is printable ASCII. A newline would submit two commands, and the
    /// echo of a byte outside ASCII is the console's to choose. Both are refused
    /// before a byte goes out.
    #[test]
    fn a_command_that_is_not_printable_ascii_is_refused_before_anything_is_sent() {
        for bad in ["setenv x 1\nsaveenv", "echo caf\u{e9}", "tab\there"] {
            let mut uboot = UBoot::new(ScriptedSerial::new(vec![]));
            let result = pollster::block_on(uboot.run(bad, &mut |_| {}, &Cancel::new()));
            assert!(
                matches!(result, Err(Error::InvalidRequest(_))),
                "{bad:?} was not refused: {result:?}"
            );
        }
    }

    /// U-Boot's `crc32` prints `==> ` before the checksum, and `==> ` holds the
    /// prompt `=> `. The command's output is returned whole, and the next command
    /// reads its own output, not the rest of this one's.
    #[test]
    fn crc32_output_is_returned_whole_and_the_next_command_is_not_off_by_one() {
        let steps = script![
            typed("crc32 0x40000000 0x100"),
            answered("crc32 for 40000000 ... 400000ff ==> e417ec0a\r\n",),
            typed("version"),
            answered("U-Boot 2026.10\r\n"),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let cancel = Cancel::new();
        let (crc, version) = pollster::block_on(async {
            let crc = uboot
                .run("crc32 0x40000000 0x100", &mut |_| {}, &cancel)
                .await?;
            let version = uboot.run("version", &mut |_| {}, &cancel).await?;
            Ok::<_, Error>((crc, version))
        })
        .expect("both ran");
        assert_eq!(crc, b"crc32 for 40000000 ... 400000ff ==> e417ec0a");
        assert_eq!(version, b"U-Boot 2026.10");
        uboot.into_serial().assert_drained();
    }

    /// A value holding the prompt partway through a line is output, and so is a
    /// board's own prompt printed partway through one.
    #[test]
    fn a_prompt_partway_through_a_line_is_output() {
        let steps = script![
            typed("printenv note"),
            answered("note=type => to see the prompt\r\n"),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let output = pollster::block_on(uboot.run("printenv note", &mut |_| {}, &Cancel::new()))
            .expect("it ran");
        assert_eq!(output, b"note=type => to see the prompt");

        let steps = script![
            typed("echo hello"),
            SerialStep::Rx(b"\r\nhello MT7986> world\r\nMT7986> ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps)).with_prompt("MT7986> ");
        let output = pollster::block_on(uboot.run("echo hello", &mut |_| {}, &Cancel::new()))
            .expect("it ran");
        assert_eq!(output, b"hello MT7986> world");
    }

    /// The plan asks the board rather than assuming, and reports the board's answer
    /// beside what it would set. Planning writes nothing.
    #[test]
    fn the_plan_reports_the_order_the_board_believes_now() {
        let steps = script![
            typed("printenv boot_targets"),
            answered("boot_targets=mmc1 mmc0 usb0 pxe dhcp\r\n",),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let plan =
            pollster::block_on(uboot.plan_boot_override("mmc0", &mut |_| {}, &Cancel::new()))
                .expect("the board answered");
        assert_eq!(plan.current.as_deref(), Some("mmc1 mmc0 usb0 pxe dhcp"));
        assert_eq!(plan.targets, "mmc0");
        assert!(!plan.persistent, "the environment stays in RAM");
        assert!(!plan.is_no_change());
    }

    /// A build with no `boot_targets` is a finding, not a failure. U-Boot reports
    /// the missing variable in prose, and the plan reports that nothing is set. It
    /// does not invent an order.
    #[test]
    fn a_board_with_no_boot_order_reports_none_rather_than_failing() {
        let steps = script![
            typed("printenv boot_targets"),
            answered("## Error: \"boot_targets\" not defined\r\n",),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let plan =
            pollster::block_on(uboot.plan_boot_override("mmc0", &mut |_| {}, &Cancel::new()))
                .expect("the board answered");
        assert_eq!(plan.current, None);
    }

    /// **The override sends `setenv` and `boot`, and nothing else.** The scripted
    /// serial asserts every byte written. A `saveenv` added to this path would make
    /// a volatile change permanent, and fails here. This test pins the property the
    /// module states: there is no `saveenv` operation, and no path composes one.
    #[test]
    fn the_override_sets_the_order_and_boots_without_saving_it() {
        let steps = script![
            typed("printenv boot_targets"),
            answered("boot_targets=mmc1 usb0\r\n"),
            typed("setenv boot_targets mmc0"),
            answered(""),
            typed("boot"),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let cancel = Cancel::new();
        pollster::block_on(async {
            let plan = uboot
                .plan_boot_override("mmc0", &mut |_| {}, &cancel)
                .await?;
            uboot
                .boot_override(plan.confirm(), &mut |_| {}, &cancel)
                .await
        })
        .expect("the override went out");
        uboot.into_serial().assert_drained();
    }

    /// A boot order is words and spaces. Anything else would be carried into the
    /// `setenv` line this composes. The refusal comes before the board is asked
    /// anything.
    #[test]
    fn a_boot_order_carrying_a_second_command_is_refused() {
        for bad in ["mmc0; saveenv", "mmc0 && saveenv", "", "   "] {
            let mut uboot = UBoot::new(ScriptedSerial::new(vec![]));
            let result =
                pollster::block_on(uboot.plan_boot_override(bad, &mut |_| {}, &Cancel::new()));
            assert!(
                matches!(result, Err(Error::InvalidRequest(_))),
                "{bad:?} was not refused: {result:?}"
            );
        }
    }

    /// A running gadget never returns the prompt, so a wait for the prompt that
    /// runs out is the success signal.
    #[test]
    fn a_gadget_that_holds_the_console_is_reported_as_started() {
        let steps = script![
            typed("rockusb 0 mmc 0"),
            SerialStep::Rx(b"\r\n".to_vec()),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let command = pollster::block_on(uboot.start_gadget(
            Gadget::Rockusb,
            &GadgetDevice::default(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the gadget has the console");
        assert_eq!(command, "rockusb 0 mmc 0");
    }

    /// Mass storage starts and succeeds the same way. `ums` prints its LUN line and
    /// keeps the console.
    #[test]
    fn a_mass_storage_gadget_is_started_by_its_own_command() {
        let steps = script![
            typed("ums 0 mmc 0"),
            SerialStep::Rx(
                b"\r\nUMS: LUN 0, dev mmc 0, hwpart 0, sector 0x0, count 0xe8f8000\r\n".to_vec(),
            ),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let command = pollster::block_on(uboot.start_gadget(
            Gadget::Ums,
            &GadgetDevice::default(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the gadget has the console");
        assert_eq!(command, "ums 0 mmc 0");
        uboot.into_serial().assert_drained();
    }

    /// A prompt that comes back means the command returned, and a gadget command
    /// that returns has failed. The error carries what U-Boot printed.
    #[test]
    fn a_gadget_command_that_returns_is_a_failure_carrying_what_u_boot_said() {
        let steps = script![
            typed("rockusb 0 mmc 0"),
            answered("Unknown command 'rockusb' - try 'help'\r\n",),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let result = pollster::block_on(uboot.start_gadget(
            Gadget::Rockusb,
            &GadgetDevice::default(),
            &mut |_| {},
            &Cancel::new(),
        ));
        let Err(Error::Protocol(message)) = result else {
            panic!("a gadget that did not start is a protocol failure: {result:?}");
        };
        assert!(message.contains("Unknown command 'rockusb'"), "{message}");
    }

    /// A command that holds the console is started and finished in two steps. The
    /// first returns at the line that says it is ready, and the second reads to
    /// the prompt it comes back to, with the progress it printed between.
    #[test]
    fn a_command_that_holds_the_console_is_begun_and_concluded() {
        let steps = script![
            typed("tftpsrv"),
            SerialStep::Rx(
                b"\r\nUsing virtio-net#32 device\r\n\
                  Listening for TFTP transfer on 192.168.1.1\r\n\
                  Load address: 0x40400000\r\nLoading: *\x08"
                    .to_vec(),
            ),
            SerialStep::Timeout,
            SerialStep::Rx(
                format!(
                    "####\r\n\t 2.2 MiB/s\r\ndone\r\nBytes transferred = 4096 (1000 hex)\r\n\
                     {DEFAULT_PROMPT}"
                )
                .into_bytes(),
            ),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let cancel = Cancel::new();
        let started =
            pollster::block_on(uboot.begin("tftpsrv", b"Loading: ", &mut |_| {}, &cancel))
                .expect("tftpsrv starts");
        assert_eq!(
            uboot_reply::load_address(&started),
            Some(0x4040_0000),
            "what it printed before it was ready comes back"
        );
        let ended =
            pollster::block_on(uboot.conclude(&mut |_| {}, &cancel)).expect("tftpsrv returns");
        assert_eq!(uboot_reply::bytes_transferred(&ended), Some(4096));
        uboot.into_serial().assert_drained();
    }

    /// A command that comes back to the prompt before it says it is ready did not
    /// start, and the error carries what U-Boot said.
    #[test]
    fn a_command_that_returns_before_it_is_ready_did_not_start() {
        let steps = script![
            typed("tftpsrv"),
            answered("*** ERROR: `ipaddr' not set\r\n"),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let result =
            pollster::block_on(uboot.begin("tftpsrv", b"Loading: ", &mut |_| {}, &Cancel::new()));
        let Err(Error::Protocol(message)) = result else {
            panic!("a command that did not start is a protocol failure: {result:?}");
        };
        assert!(message.contains("`ipaddr' not set"), "{message}");
    }

    /// A variable is read by name, and one that is not set reads as none. A name
    /// that could carry a second command is refused before anything is typed.
    #[test]
    fn a_variable_is_read_and_a_missing_one_is_none() {
        let steps = script![
            typed("printenv ipaddr"),
            answered("ipaddr=192.168.1.1\r\n"),
            typed("printenv serverip"),
            answered("## Error: \"serverip\" not defined\r\n",),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let cancel = Cancel::new();
        let ip = pollster::block_on(uboot.variable("ipaddr", &mut |_| {}, &cancel)).unwrap();
        assert_eq!(ip.as_deref(), Some("192.168.1.1"));
        let none = pollster::block_on(uboot.variable("serverip", &mut |_| {}, &cancel)).unwrap();
        assert_eq!(none, None);
        let smuggled = pollster::block_on(uboot.variable("ipaddr; saveenv", &mut |_| {}, &cancel));
        assert!(matches!(smuggled, Err(Error::InvalidRequest(_))));
        uboot.into_serial().assert_drained();
    }

    /// A caller writes a device spec in the two forms U-Boot's own command takes.
    /// An interface that is not a word is refused, because it is formatted into a
    /// command line.
    #[test]
    fn a_gadget_device_reads_the_forms_it_says_it_does() {
        assert_eq!(
            GadgetDevice::parse("mmc:0")
                .unwrap()
                .command(Gadget::Rockusb),
            "rockusb 0 mmc 0"
        );
        assert_eq!(
            GadgetDevice::parse("1:nvme:2")
                .unwrap()
                .command(Gadget::Ums),
            "ums 1 nvme 2"
        );
        assert_eq!(
            GadgetDevice::default().command(Gadget::Ums),
            "ums 0 mmc 0",
            "the default is the line the maskrom guide types"
        );
        assert!(GadgetDevice::parse("mmc").is_err());
        assert!(GadgetDevice::parse("mmc 0; saveenv:0").is_err());
        assert!(GadgetDevice::parse("mmc:zero").is_err());
    }

    /// A gadget is named by the command that starts it, and nothing else is one.
    #[test]
    fn a_gadget_is_read_by_its_command_word() {
        for gadget in Gadget::ALL {
            assert_eq!(Gadget::parse(gadget.command_word()).unwrap(), gadget);
        }
        for bad in ["", "dfu", "Rockusb", "ums;saveenv"] {
            assert!(
                matches!(Gadget::parse(bad), Err(Error::InvalidRequest(_))),
                "{bad:?} was read as a gadget"
            );
        }
    }

    /// An empty command only asks for another prompt, which is not what a caller
    /// running a command intends.
    #[test]
    fn an_empty_command_is_refused() {
        let mut uboot = UBoot::new(ScriptedSerial::new(vec![]));
        let result = pollster::block_on(uboot.run("  ", &mut |_| {}, &Cancel::new()));
        assert!(
            matches!(result, Err(Error::InvalidRequest(_))),
            "{result:?}"
        );
    }
}
