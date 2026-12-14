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
//! **Until the prompt appears, Ctrl-C is the only key the driver sends**, unless the
//! caller names others. A board can show a boot menu in place of a plain countdown,
//! and a menu acts on other keys.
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
//! A board can count down with no banner at all. Mainline prints each second of its
//! countdown as `\b\b\b%2d `: three backspaces over the last number, then the next.
//! A build with its banner taken out prints those ticks alone. **\[DOC\]**
//!
//! The Realtek loader of a Hasivo S600WP-5XGT-1S+ switch counts down that way, on
//! U-Boot 2011.12. The driver takes a tick from 9 down to 1 as the countdown. It
//! leaves a tick of 0 alone, because the board is booting by then. A tick needs its
//! trailing space. Without it, a percentage that overwrites itself would match too,
//! such as `\b\b\b\b 50%`.
//!
//! A board that runs out its countdown boots. As it hands over, `bootm` prints
//! `Starting kernel ...` on ARM, MIPS, RISC-V and x86. **\[DOC\]**
//!
//! The driver notes that line and goes on waiting, because what boots can be a
//! second U-Boot with a countdown of its own. If no prompt follows, the error says
//! the board booted, and does not suggest another prompt.
//!
//! A board that does not stop for Ctrl-C alone takes [`InterruptKeys`]. These are the
//! keys its own countdown asks for, named by whoever knows the board. A vendor loader
//! can want ESC, or a sequence such as Ctrl-C, `z`, `h`.
//!
//! Those keys go only to a countdown or an autoboot notice. They never go out
//! once a boot menu has appeared, because a menu runs the entry a letter labels. A
//! menu still gets Ctrl-C alone. A digit and Enter are never interrupt keys. Once the
//! prompt appears, one Ctrl-C clears whatever the keys left on the command line.
//!
//! **When** the first Ctrl-C goes out is the caller's choice, an [`InterruptAt`].
//! By default it goes out at once, so a board with `bootdelay=0`, which looks for a
//! key only once, finds one already waiting. Some vendor loaders hang on a key that
//! arrives during their boot, before the countdown. The stock loader of a Gemtek
//! W1700K stopped twice that way, and only a power cycle brought it back
//! **\[UNVERIFIED\]** (two runs on one unit). [`InterruptAt::Countdown`] sends
//! nothing while the board prints, and Ctrl-C once the countdown appears.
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
//! # Reading RAM back over the console
//!
//! [`UBoot::capture`] copies a range of the board's RAM to the host with nothing but
//! the console. It types `md.b` for each chunk of [`CAPTURE_CHUNK`] bytes and reads
//! the hex back into bytes, every line's address checked to follow the last. Then
//! it asks the board's own `crc32` of the same chunk and compares it with the
//! host's CRC-32 of what arrived. A board with no `crc32` has each chunk read twice,
//! and the two must agree. A chunk that disagrees is read again, up to
//! [`CAPTURE_RETRIES`] times.
//!
//! It types only `md.b` and `crc32`, which read RAM and write nothing. Filling that
//! RAM from flash is a command of its own, such as `flash read` on a vendor loader,
//! and the caller types it. On some vendor loaders a flash read can rewrite a
//! bad-block table, so whether to run one stays the caller's decision.
//!
//! The console moves about 2.3 KiB of RAM a second at 115200 baud, because `md.b`
//! prints five characters for each byte. That suits a partition of a few MiB, such
//! as the one holding a router's calibration data, and not a whole flash.
//!
//! A capture can continue one that stopped. [`UBoot::resume_capture`] takes the
//! first bytes of the range that the caller already holds, and their CRC-32. Before
//! it reads anything, it asks the board's `crc32` of the same bytes. It goes on from
//! where they end only if the two agree.
//!
//! The board vouches for the bytes. A file cut short partway through a write is
//! caught that way, and so is RAM that holds other bytes than it did. A board with no
//! `crc32` cannot vouch for them, and a capture from it starts from the beginning.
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

use std::time::Duration;

use crate::codec::console::{Console, Pattern, text};
use crate::codec::crc::{crc32, crc32_update};
use crate::codec::{uboot_reply, xmodem};
use crate::console::{self, ConsoleSink, DEFAULT_READS, LINE_END, MAX_BYTES, Patience};
use crate::image::ImageWriter;
use crate::modem::{self, ModemSink, Receiver};
use crate::progress::{Cancel, Progress, ProgressSink};
use crate::transport::Serial;
use crate::{Error, Result};

pub mod agent;
pub mod sysrq;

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

/// Each second of a countdown from 9 down to 1, as mainline U-Boot prints it.
///
/// `printf("\b\b\b%2d ", bootdelay)` moves back over the last number and writes
/// the next. A build with no countdown banner prints these alone. A tick of 0 is
/// left out, because the board is booting by then. The trailing space keeps a
/// percentage counter that overwrites itself, `\b\b\b\b 50%`, from matching.
/// **\[DOC\]**
const COUNTDOWN_TICKS: [&[u8]; 9] = [
    b"\x08\x08\x08 9 ",
    b"\x08\x08\x08 8 ",
    b"\x08\x08\x08 7 ",
    b"\x08\x08\x08 6 ",
    b"\x08\x08\x08 5 ",
    b"\x08\x08\x08 4 ",
    b"\x08\x08\x08 3 ",
    b"\x08\x08\x08 2 ",
    b"\x08\x08\x08 1 ",
];

/// What U-Boot prints as it hands control to an operating system.
///
/// `bootm` prints `Starting kernel ...` on ARM, MIPS, RISC-V and x86. A board that
/// printed it has run out its countdown. **\[DOC\]**
const BOOTING: &[u8] = b"Starting kernel";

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
    total_silent_reads: None,
};

/// How long to wait for a console to echo what was typed.
///
/// A prompt echoes as it reads, within milliseconds, so a few quiet reads in a row
/// mean the echo is not coming. It counts quiet reads, so a long command arriving
/// over several reads is waited through.
const ECHO: Patience = Patience {
    silent_reads: 3,
    max_bytes: 64 * 1024,
    total_silent_reads: None,
};

/// How many quiet reads [`InterruptAt::Countdown`] waits, from the start, before it
/// asks a silent line whether a prompt is already waiting.
///
/// A board that is booting prints. A line silent this long from the moment the
/// driver started holds a board at its prompt, or one not yet powered on.
const PROBE_AFTER: u32 = 3;

/// How many bytes of RAM one `md.b` shows during a [`UBoot::capture`].
///
/// U-Boot prints five characters for each byte, so 64 KiB is about 320 KiB of text.
/// That stays well inside the [`MAX_BYTES`] a wait for the prompt reads, and a
/// chunk read again costs half a minute at 115200 baud.
pub const CAPTURE_CHUNK: u64 = 64 * 1024;

/// How many times a capture reads one chunk again after it disagrees with its
/// check, before it stops.
pub const CAPTURE_RETRIES: u32 = 3;

/// What U-Boot prints as it switches its console to a new rate, at the old one.
/// **\[DOC\]**
const SWITCH_BANNER: &[u8] = b"## Switch baudrate to";

/// How long the line must stay quiet before [`UBoot::switch_baud`] switches this
/// end.
///
/// U-Boot pauses 50 ms after its banner, switches, and pauses 50 ms more before it
/// reads. A quiet spell of 200 ms is past both pauses with room to spare.
/// **\[DOC\]**
const SETTLE_READ: Duration = Duration::from_millis(200);

/// How many short reads wait for the count that follows a countdown banner.
const COUNT_READS: u32 = 3;

/// How many reads that bring bytes the settling wait allows, before it switches
/// anyway.
const SETTLE_READS: u32 = 32;

/// How many times [`UBoot::switch_baud`] sends its carriage return at the new rate
/// before it gives up.
pub const SWITCH_ATTEMPTS: u32 = 3;

/// How long each attempt waits for the prompt at the new rate.
const SWITCH_WAIT: Patience = Patience {
    silent_reads: 3,
    max_bytes: 64 * 1024,
    total_silent_reads: None,
};

/// How a [`UBoot::capture`] checked each chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureCheck {
    /// The board's own `crc32` of each chunk matched the host's CRC-32 of the bytes
    /// that arrived.
    BoardCrc32,
    /// The board has no `crc32`, so each chunk was read twice and the two agreed.
    ReadTwice,
}

impl CaptureCheck {
    /// How the check is said in a sentence, as in "every chunk agreed with ...".
    pub fn describe(self) -> &'static str {
        match self {
            CaptureCheck::BoardCrc32 => "the board's own crc32 of it",
            CaptureCheck::ReadTwice => "a second read of it, because the board has no crc32",
        }
    }
}

/// What a [`UBoot::capture`] read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Captured {
    /// The first address of the range.
    pub address: u64,
    /// How many bytes the range holds: those [`held`](Self::held) from an earlier
    /// capture, and those read and written out this time.
    pub bytes: u64,
    /// How many bytes at the start of the range were held from an earlier capture,
    /// vouched for by the board's `crc32`, and not read again. Zero for a capture
    /// from the beginning.
    pub held: u64,
    /// The CRC-32 of the whole range, the value `crc32 <address> <bytes>` prints on
    /// the board for it.
    pub crc32: u32,
    /// How each chunk read this time was checked.
    pub check: CaptureCheck,
    /// How many chunks were read again because they disagreed at first.
    pub retries: u32,
}

/// What a caller already holds of a capture it continues with
/// [`UBoot::resume_capture`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Resume {
    /// How many bytes from the start of the range are held.
    pub held: u64,
    /// Their CRC-32, as [`crc32`] computes it.
    pub crc32: u32,
}

/// A capture that stopped, opened to be continued.
///
/// [`open`](Self::open) reads what the file holds into a [`Resume`], which
/// [`UBoot::resume_capture`] asks the board to vouch for. It is for a front-end with
/// a file system: a tab holds no file it can open again.
#[cfg(not(target_arch = "wasm32"))]
pub struct HeldCapture {
    /// The file, cut back to its last whole chunk and open at its end, where the
    /// capture writes on.
    pub file: std::fs::File,
    /// How many bytes the file holds, and their CRC-32.
    pub resume: Resume,
    /// The SHA-256 of those bytes so far, for the caller to hash on from.
    pub hasher: crate::codec::sha256::Sha256,
}

#[cfg(not(target_arch = "wasm32"))]
impl HeldCapture {
    /// Open the file at `path` to continue a capture of `len` bytes. `None` means
    /// there is no file, and so nothing to continue.
    ///
    /// A capture writes a chunk only once it is checked, and a run that stopped
    /// partway through a write leaves part of one. The file is therefore cut back to
    /// its last whole [`CAPTURE_CHUNK`], or kept whole when it already holds the
    /// whole range. What remains is read once, for its CRC-32 and the start of its
    /// SHA-256. Whether those bytes are the board's is the board's to say, by its
    /// `crc32`, before anything more is read.
    ///
    /// A file longer than `len` is another capture's, and is refused with
    /// [`Error::InvalidRequest`]. It is left as it was.
    pub fn open(path: &std::path::Path, len: u64) -> Result<Option<Self>> {
        use std::io::Read;

        let shown = path.display();
        let mut file = match std::fs::File::options().read(true).write(true).open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::Io(format!("cannot open {shown}: {e}"))),
        };
        let on_disk = file
            .metadata()
            .map_err(|e| Error::Io(format!("cannot read the size of {shown}: {e}")))?
            .len();
        if on_disk > len {
            return Err(Error::InvalidRequest(format!(
                "{shown} holds {on_disk} bytes, more than the {len} this capture reads, so it is \
                 another capture's"
            )));
        }
        let held = if on_disk == len {
            len
        } else {
            on_disk - on_disk % CAPTURE_CHUNK
        };
        file.set_len(held)
            .map_err(|e| Error::Io(format!("cannot cut {shown} back to {held} bytes: {e}")))?;

        let mut hasher = crate::codec::sha256::Sha256::new();
        let mut sum = 0u32;
        let mut chunk = vec![0u8; CAPTURE_CHUNK as usize];
        let mut left = held;
        while left > 0 {
            let n = left.min(CAPTURE_CHUNK) as usize;
            file.read_exact(&mut chunk[..n])
                .map_err(|e| Error::Io(format!("cannot read {shown}: {e}")))?;
            hasher.update(&chunk[..n]);
            sum = crc32_update(sum, &chunk[..n]);
            left -= n as u64;
        }
        // The file is open at `held`, which is where the capture writes on.
        Ok(Some(Self {
            file,
            resume: Resume { held, crc32: sum },
            hasher,
        }))
    }
}

/// When [`UBoot::interrupt_autoboot`] sends its first Ctrl-C.
///
/// Either way, the first countdown or boot menu is answered once. A menu gets
/// Ctrl-C, and a countdown gets the [`InterruptKeys`], Ctrl-C unless the caller named
/// others.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InterruptAt {
    /// At once, and again when the countdown appears.
    ///
    /// A board with `bootdelay=0` looks for a key once, and only a key already
    /// waiting stops it. This is the default.
    #[default]
    Start,
    /// Only once the countdown appears: its banner, or a tick of one with none.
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
                     once, or countdown, which waits for the countdown"
                ))
            })
    }
}

/// The most keys an [`InterruptKeys`] holds. An autoboot stop string is a few
/// characters, and a longer sequence is more likely a mistake than a key.
pub const MAX_INTERRUPT_KEYS: usize = 16;

/// The keys [`UBoot::interrupt_autoboot`] sends to a countdown.
///
/// The default is Ctrl-C alone, which stops a mainline countdown and closes a boot
/// menu. A board whose countdown wants other keys is given them here, by name. A
/// vendor loader can ask for ESC, and a build with `AUTOBOOT_KEYED` stops only for
/// its own string. pyrographer keeps no catalog of boards, so the person names the
/// keys and nothing guesses them.
///
/// The keys answer the first countdown or autoboot notice, and never a boot
/// menu, as the [module documentation](self#interrupting-autoboot) says. The first
/// key sent at once under [`InterruptAt::Start`] is still Ctrl-C, because nothing is
/// known yet about what is reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptKeys {
    bytes: Vec<u8>,
}

impl Default for InterruptKeys {
    fn default() -> Self {
        Self {
            bytes: INTERRUPT.to_vec(),
        }
    }
}

impl InterruptKeys {
    /// Read keys named in order and separated by commas, as in `ctrl-c,z,h`.
    ///
    /// Each name is `ctrl-c`, `esc` or `space`, or letters typed as they are written,
    /// such as `s` or `stop`. Letters keep their case. A named key is matched first,
    /// so the letters e, s and c are written `e,s,c`. A digit and Enter are refused,
    /// because from U-Boot 2025.10 a boot menu runs the entry a digit labels, and
    /// Enter runs the highlighted one.
    pub fn parse(spec: &str) -> Result<Self> {
        let mut bytes = Vec::new();
        for name in spec.split(',').map(str::trim) {
            match name.to_ascii_lowercase().as_str() {
                "" => {
                    return Err(Error::InvalidRequest(format!(
                        "{spec:?} names an empty key. Separate keys with single commas, as in \
                         ctrl-c,z,h"
                    )));
                }
                "ctrl-c" => bytes.push(0x03),
                "esc" => bytes.push(0x1b),
                "space" => bytes.push(b' '),
                "enter" | "return" | "cr" | "lf" => {
                    return Err(Error::InvalidRequest(
                        "Enter is never an interrupt key. A boot menu runs its highlighted entry \
                         on Enter"
                            .to_string(),
                    ));
                }
                _ => {
                    for c in name.chars() {
                        if c.is_ascii_digit() {
                            return Err(Error::InvalidRequest(format!(
                                "{c:?} is a digit, and a digit is never an interrupt key. From \
                                 U-Boot 2025.10 a boot menu runs the entry a digit labels"
                            )));
                        }
                        if !c.is_ascii_alphabetic() {
                            return Err(Error::InvalidRequest(format!(
                                "{c:?} is not a key pyrographer sends. An interrupt key is \
                                 ctrl-c, esc, space, or letters"
                            )));
                        }
                        bytes.push(c as u8);
                    }
                }
            }
        }
        if bytes.len() > MAX_INTERRUPT_KEYS {
            return Err(Error::InvalidRequest(format!(
                "{spec:?} names {} keys, and an interrupt takes at most {MAX_INTERRUPT_KEYS}",
                bytes.len()
            )));
        }
        Ok(Self { bytes })
    }

    /// The bytes that go out, in order.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Whether these are the default, Ctrl-C alone.
    pub fn is_ctrl_c(&self) -> bool {
        self.bytes == INTERRUPT
    }

    /// The keys in the form [`parse`](Self::parse) reads, as in `ctrl-c,z,h`.
    pub fn spec(&self) -> String {
        self.bytes
            .iter()
            .map(|&byte| match byte {
                0x03 => "ctrl-c".to_string(),
                0x1b => "esc".to_string(),
                b' ' => "space".to_string(),
                letter => char::from(letter).to_string(),
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    /// The keys as a sentence names them, as in "Ctrl-C, z, h".
    pub fn describe(&self) -> String {
        self.bytes
            .iter()
            .map(|&byte| match byte {
                0x03 => "Ctrl-C".to_string(),
                0x1b => "Esc".to_string(),
                b' ' => "Space".to_string(),
                letter => char::from(letter).to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ")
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
    /// How long, in quiet reads in all, a command can go without its prompt, or
    /// `None` for no such bound. See [`with_quiet_in_all`](Self::with_quiet_in_all).
    quiet_in_all: Option<u32>,
    interrupt_at: InterruptAt,
    interrupt_keys: InterruptKeys,
    /// Whether [`reboot_linux`](Self::reboot_linux) reset the board, so a silent line
    /// is a board starting.
    after_reboot: bool,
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
            quiet_in_all: None,
            interrupt_at: InterruptAt::Start,
            interrupt_keys: InterruptKeys::default(),
            after_reboot: false,
        }
    }

    /// Drive a board whose prompt is not `=> `.
    pub fn with_prompt(mut self, prompt: &str) -> Self {
        self.prompt = prompt.to_string();
        self
    }

    /// Give up on a command's answer after `reads` quiet reads in all, as well as
    /// after the quiet in a row every wait allows.
    ///
    /// A board that resets partway through a command boots on, and a booting or
    /// running system prints a line every few seconds. Each line starts the quiet
    /// in a row over, so a wait for the prompt would last as long as it prints. A
    /// driver whose commands cannot be canceled sets this, so such a wait ends.
    pub fn with_quiet_in_all(mut self, reads: u32) -> Self {
        self.quiet_in_all = Some(reads);
        self
    }

    /// Send the first Ctrl-C at another moment. See [`InterruptAt`].
    pub fn with_interrupt_at(mut self, at: InterruptAt) -> Self {
        self.interrupt_at = at;
        self
    }

    /// Answer the countdown with other keys than Ctrl-C. See [`InterruptKeys`].
    pub fn with_interrupt_keys(mut self, keys: InterruptKeys) -> Self {
        self.interrupt_keys = keys;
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
    /// [module documentation](self#interrupting-autoboot). Named [`InterruptKeys`] are
    /// the exception. They go to the first countdown or autoboot notice, and a
    /// boot menu gets Ctrl-C in their place. Once they went out, one Ctrl-C at the
    /// prompt clears whatever they left on the line. Ctrl-C at a prompt only
    /// brings another prompt, so the call is idempotent against a board already at
    /// one.
    ///
    /// At [`InterruptAt::Start`] it sends one Ctrl-C at once. The first can go out
    /// before the board is reading, so the first countdown or boot menu is answered
    /// with one more. At [`InterruptAt::Countdown`] nothing goes out until the
    /// countdown or menu appears. The one exception is a Ctrl-C to a line silent from
    /// the start. A countdown is U-Boot's banner, or a tick of a countdown that prints
    /// none.
    ///
    /// Either way it then waits for the prompt at the start of a line. A board's
    /// boot log comes first, so the wait counts quiet reads, as every wait here
    /// does.
    ///
    /// A wait that ends with no prompt returns [`Error::Protocol`] with the
    /// transcript. From what the console showed, the error names a boot menu that
    /// Ctrl-C did not close, a keyed autoboot, or a board that booted.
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
                    total_silent_reads: None,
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
                if found.is_none() && self.console.stream_len() == start && !self.after_reboot {
                    // Silent from the start: a board at its prompt, or one not yet
                    // powered on. Neither is booting, so a key is safe here. A board
                    // just reset by SysRq is starting, and gets nothing.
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
                total_silent_reads: None,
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

            match seen(found.pattern) {
                Seen::Prompt => {
                    // Keys other than Ctrl-C can outlast the countdown and land on the
                    // command line, where the next command would follow them.
                    if shown.keys_sent {
                        self.stop(sink).await?;
                    }
                    return Ok(());
                }
                // A countdown or a menu: the board is reading keys now. The first
                // of the two is answered, once. A menu gets Ctrl-C, whatever the
                // keys are, because it runs the entry a letter labels.
                seen @ (Seen::Countdown | Seen::Menu) => {
                    if seen == Seen::Countdown {
                        shown.countdown = true;
                    } else {
                        shown.menu = true;
                    }
                    if !shown.answered {
                        if shown.menu {
                            shown.answered = true;
                            self.serial.write_all(INTERRUPT).await?;
                        } else if self.interrupt_keys.is_ctrl_c() || !self.counted_out(sink).await?
                        {
                            shown.answered = true;
                            self.send_interrupt_keys(&mut shown).await?;
                        }
                        // A banner that already says 0 comes after the board has
                        // decided. A named key sent now reaches whatever comes
                        // next, such as a menu that runs the entry a letter labels.
                        // So nothing goes out, as no tick at 0 is answered.
                    }
                }
                // A notice of the board's own: only keys a person named answer it.
                Seen::Notice => {
                    shown.notice = true;
                    if !shown.answered && !shown.menu && !self.interrupt_keys.is_ctrl_c() {
                        shown.answered = true;
                        self.send_interrupt_keys(&mut shown).await?;
                    }
                }
                // The board is booting. The wait goes on, because what boots can be
                // a second U-Boot with a countdown of its own, and that countdown is
                // answered as the first was. Nothing is sent now: a key reaches
                // whatever is starting.
                Seen::Booted => {
                    shown.booted = true;
                    shown.answered = false;
                }
            }
        }
    }

    /// Whether the countdown banner just matched already counts 0.
    ///
    /// The count follows the banner, usually in the same read. A few short reads
    /// wait for it when it has not come. A banner with no count at all is not
    /// counted out.
    async fn counted_out(&mut self, sink: ConsoleSink<'_>) -> Result<bool> {
        let mut buf = [0u8; 64];
        for _ in 0..COUNT_READS {
            if let Some(count) = banner_count(self.console.unread()) {
                return Ok(count == 0);
            }
            match self.serial.read_within(&mut buf, SETTLE_READ).await {
                Ok(0) | Err(Error::Timeout { .. }) => {}
                Ok(n) => {
                    sink(&buf[..n]);
                    self.console.push(&buf[..n]);
                }
                Err(other) => return Err(other),
            }
        }
        Ok(banner_count(self.console.unread()) == Some(0))
    }

    /// Send the interrupt keys to a countdown, and note when they are other than
    /// Ctrl-C.
    async fn send_interrupt_keys(&mut self, shown: &mut Shown) -> Result<()> {
        self.serial.write_all(self.interrupt_keys.bytes()).await?;
        shown.keys_sent = !self.interrupt_keys.is_ctrl_c();
        Ok(())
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
            answer_patience(self.reads, self.quiet_in_all),
            sink,
            cancel,
        )
        .await
        .map_err(|err| self.no_prompt(err))?;

        let output = trim_ends(self.console.before(&found)).to_vec();
        self.console.consume(&found);
        Ok(output)
    }

    /// Copy `len` bytes of the board's RAM from `address` to `out`, over the console.
    ///
    /// The [module documentation](self#reading-ram-back-over-the-console) gives the
    /// method. It reports [`Progress`] by chunk, and stops between chunks once
    /// `cancel` is set. A cancel that lands while `md.b` is printing sends Ctrl-C,
    /// which stops it and returns the board to its prompt.
    ///
    /// What `md.b` prints goes to `sink` like any other console output. A caller
    /// capturing secrets passes a sink that shows nothing. The errors here name
    /// addresses and never the bytes, for the same reason.
    ///
    /// A chunk that still disagrees after [`CAPTURE_RETRIES`] more reads returns
    /// [`Error::Protocol`] naming the chunk. The bytes before it are already in
    /// `out`, and the caller decides what to do with a partial capture. Every chunk
    /// in `out` has been checked, so [`resume_capture`](Self::resume_capture) can
    /// continue from them.
    pub async fn capture(
        &mut self,
        address: u64,
        len: u64,
        out: &mut dyn ImageWriter,
        progress: ProgressSink<'_>,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<Captured> {
        check_capture_range(address, len)?;
        self.capture_from(
            address,
            len,
            Resume::default(),
            None,
            out,
            progress,
            sink,
            cancel,
        )
        .await
    }

    /// Continue a capture of `len` bytes from `address`, of which the caller already
    /// holds the first [`Resume::held`].
    ///
    /// The board vouches for those bytes first. The driver types `crc32` over them
    /// and compares its answer with [`Resume::crc32`], before it reads anything. A
    /// difference is [`Error::ResumeMismatch`], and nothing is written to `out`.
    /// Otherwise it reads the rest as [`capture`](Self::capture) does, and `out`
    /// receives only the bytes after the held ones. The [`Captured`] it returns
    /// describes the whole range, its CRC-32 included. [`Progress`] counts the bytes
    /// read this time.
    ///
    /// A board with no `crc32` cannot vouch for the held bytes, and the call returns
    /// [`Error::InvalidRequest`] after that one command. A [`Resume`] holding nothing
    /// is a capture from the beginning.
    // A resumed capture takes what `capture` takes and what is already held.
    #[allow(clippy::too_many_arguments)]
    pub async fn resume_capture(
        &mut self,
        address: u64,
        len: u64,
        resume: Resume,
        out: &mut dyn ImageWriter,
        progress: ProgressSink<'_>,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<Captured> {
        check_capture_range(address, len)?;
        if resume.held > len {
            return Err(Error::InvalidRequest(format!(
                "{:#x} bytes are held of a capture {len:#x} bytes long, so they are from \
                 another capture",
                resume.held
            )));
        }
        let check = if resume.held == 0 {
            None
        } else {
            self.vouch(address, resume, sink, cancel).await?;
            Some(CaptureCheck::BoardCrc32)
        };
        self.capture_from(address, len, resume, check, out, progress, sink, cancel)
            .await
    }

    /// Ask the board's `crc32` whether it holds the bytes a resumed capture begins
    /// with.
    async fn vouch(
        &mut self,
        address: u64,
        resume: Resume,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<()> {
        let command = format!("crc32 {address:#x} {:#x}", resume.held);
        let printed = self.run(&command, sink, cancel).await?;
        let Some(sum) = uboot_reply::crc32(&printed) else {
            if uboot_reply::unknown_command(&printed) {
                return Err(Error::InvalidRequest(
                    "this board has no crc32, so it cannot vouch for the bytes held from an \
                     earlier capture. Capture the range from the beginning instead."
                        .to_string(),
                ));
            }
            return Err(Error::Protocol(format!(
                "`{command}` printed something pyrographer does not read as a checksum: {}",
                text(&printed)
            )));
        };
        let board = covered(&command, sum, address, resume.held)?;
        if board != resume.crc32 {
            return Err(Error::ResumeMismatch {
                address,
                bytes: resume.held,
                board: sum.value,
                held: resume.crc32,
            });
        }
        Ok(())
    }

    /// Read the range after the bytes `resume` holds, a chunk at a time, each one
    /// checked, and continue its CRC-32 from theirs.
    ///
    /// `check` is how earlier chunks were checked, if anything is known of it.
    // The loop behind both captures takes theirs, and what a resumed one knows.
    #[allow(clippy::too_many_arguments)]
    async fn capture_from(
        &mut self,
        address: u64,
        len: u64,
        resume: Resume,
        mut check: Option<CaptureCheck>,
        out: &mut dyn ImageWriter,
        progress: ProgressSink<'_>,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<Captured> {
        let to_read = len - resume.held;
        progress(Progress::Started {
            total_bytes: to_read,
        });
        let mut whole = resume.crc32;
        let mut retries = 0u32;
        let mut done = resume.held;
        while done < len {
            if cancel.is_canceled() {
                return Err(Error::Canceled);
            }
            let at = address + done;
            let n = (len - done).min(CAPTURE_CHUNK);

            let mut disagreements = 0;
            let bytes = loop {
                let why = match self.show(at, n, sink, cancel).await? {
                    Err(why) => why,
                    Ok(bytes) => {
                        let (agreed, used) =
                            self.agrees(&bytes, at, n, check, sink, cancel).await?;
                        check = Some(used);
                        if agreed {
                            break bytes;
                        }
                        match used {
                            CaptureCheck::BoardCrc32 => {
                                "the board's crc32 of it is not the CRC-32 of what arrived"
                                    .to_string()
                            }
                            CaptureCheck::ReadTwice => "two reads of it disagree".to_string(),
                        }
                    }
                };
                disagreements += 1;
                retries += 1;
                if disagreements > CAPTURE_RETRIES {
                    return Err(Error::Protocol(format!(
                        "the {n:#x} bytes at {at:#x} did not read back the same way in {} \
                         tries: {why}. The {done:#x} bytes before them were written out. A \
                         chunk that keeps disagreeing points at the wiring or the baud rate.",
                        CAPTURE_RETRIES + 1
                    )));
                }
            };

            out.write_all(&bytes).await?;
            whole = crc32_update(whole, &bytes);
            done += n;
            progress(Progress::Advanced {
                done_bytes: done - resume.held,
                total_bytes: to_read,
            });
        }
        out.flush().await?;
        progress(Progress::Finished {
            done_bytes: to_read,
        });

        Ok(Captured {
            address,
            bytes: len,
            held: resume.held,
            crc32: whole,
            check: check.unwrap_or(CaptureCheck::BoardCrc32),
            retries,
        })
    }

    /// Show `n` bytes of RAM at `at` with `md.b`, and read them back.
    ///
    /// Output that does not read as those bytes is `Ok(Err(why))`, a disagreement
    /// the caller retries. Anything else that goes wrong is an error, and none of
    /// them quotes the console, because what it shows is the bytes being captured.
    async fn show(
        &mut self,
        at: u64,
        n: u64,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<std::result::Result<Vec<u8>, String>> {
        let command = format!("md.b {at:#x} {n:#x}");
        match self.run(&command, sink, cancel).await {
            Ok(printed) => Ok(uboot_reply::memory_display(&printed, at, n)),
            Err(Error::Canceled) => {
                // md.b may still be printing, and Ctrl-C stops it at the next line.
                let _ = self.serial.write_all(INTERRUPT).await;
                Err(Error::Canceled)
            }
            Err(Error::Protocol(_)) => Err(Error::Protocol(format!(
                "U-Boot did not come back to its prompt after `{command}`. Its output is not \
                 shown, because it holds the bytes being captured. A wire log keeps it."
            ))),
            Err(other) => Err(other),
        }
    }

    /// Whether `bytes` are the `n` bytes at `at`, by the board's `crc32` or, on a
    /// board without one, by a second read. It returns the check it used.
    ///
    /// `check` is what earlier chunks used. A board found to lack `crc32` is not
    /// asked again.
    async fn agrees(
        &mut self,
        bytes: &[u8],
        at: u64,
        n: u64,
        check: Option<CaptureCheck>,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<(bool, CaptureCheck)> {
        if check != Some(CaptureCheck::ReadTwice) {
            let command = format!("crc32 {at:#x} {n:#x}");
            let printed = self.run(&command, sink, cancel).await?;
            if let Some(sum) = uboot_reply::crc32(&printed) {
                let board = covered(&command, sum, at, n)?;
                return Ok((board == crc32(bytes), CaptureCheck::BoardCrc32));
            }
            if check.is_some() || !uboot_reply::unknown_command(&printed) {
                return Err(Error::Protocol(format!(
                    "`{command}` printed something pyrographer does not read as a checksum: {}",
                    text(&printed)
                )));
            }
        }
        let again = self.show(at, n, sink, cancel).await?;
        Ok((again.as_deref() == Ok(bytes), CaptureCheck::ReadTwice))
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
            answer_patience(self.reads, self.quiet_in_all),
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
            answer_patience(self.reads, self.quiet_in_all),
            sink,
            cancel,
        )
        .await
        .map_err(|err| self.no_prompt(err))?;

        let output = trim_ends(self.console.before(&found)).to_vec();
        self.console.consume(&found);
        Ok(output)
    }

    /// Wait for a board being powered on to reach its countdown, a boot menu or its
    /// prompt, sending nothing.
    ///
    /// It suits a caller that needs the board's boot log, which is printed once, at
    /// power-on. The person powers the board on while this waits. The wait allows
    /// `quiet_reads` quiet reads in a row, which can be longer than any command's.
    /// Nothing is consumed: [`interrupt_autoboot`](Self::interrupt_autoboot) finds
    /// what arrived and answers it. At [`InterruptAt::Countdown`] it then sends its
    /// first Ctrl-C to the countdown, and never to a line still booting.
    ///
    /// A line that stays silent returns [`Error::Protocol`] saying to power the board
    /// on with the command waiting.
    pub async fn wait_for_boot(
        &mut self,
        quiet_reads: u32,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<()> {
        let start = self.console.stream_len();
        let found = console::look_for_patiently(
            &mut self.serial,
            &mut self.console,
            &interrupt_patterns(&self.prompt),
            Patience::quiet_for(quiet_reads),
            sink,
            cancel,
        )
        .await?;
        if found.is_some() {
            return Ok(());
        }
        let received = self.console.stream_len() - start;
        Err(Error::Protocol(if received == 0 {
            format!(
                "nothing arrived on the console in {quiet_reads} quiet reads. Power the board on \
                 with this command waiting, so its boot log is read from the start."
            )
        } else {
            format!(
                "the board printed neither U-Boot's countdown nor its prompt {}. Recent console \
                 output:\n{}\n{}",
                Patience::quiet_for(quiet_reads).why_it_ended(received),
                self.console.tail_text(),
                self.prompt_hint()
            )
        }))
    }

    /// Run one command whose prompt can follow a row of progress dots on the same
    /// line, and return what it printed.
    ///
    /// It is [`run`](Self::run) for a command that prints dots while it works and no
    /// line break before the prompt. The vendor `flash write` on a Gemtek W1700K's
    /// stock loader prints `.............ECNT> `. The prompt is matched where it
    /// begins a line, or right after a dot, and nowhere else. The dot is part of the
    /// output returned.
    pub async fn run_dotted(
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

        let dotted = [b".".as_slice(), self.prompt.as_bytes()].concat();
        let found = console::wait_for(
            &mut self.serial,
            &mut self.console,
            &[
                Pattern::line_start(self.prompt.as_bytes()),
                Pattern::anywhere(&dotted),
            ],
            answer_patience(self.reads, self.quiet_in_all),
            sink,
            cancel,
        )
        .await
        .map_err(|err| self.no_prompt(err))?;

        let mut output = self.console.before(&found).to_vec();
        if found.pattern == 1 {
            output.push(b'.');
        }
        self.console.consume(&found);
        Ok(trim_ends(&output).to_vec())
    }

    /// The board's own CRC-32 of the `len` bytes of RAM at `address`.
    ///
    /// It runs `crc32` and reads the line it prints, which must cover exactly that
    /// range. A board without `crc32`, or an answer that is not a checksum of the
    /// range, returns [`Error::Protocol`].
    pub async fn crc32(
        &mut self,
        address: u64,
        len: u64,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<u32> {
        if len == 0 {
            return Err(Error::InvalidRequest(
                "a checksum needs a length of at least one byte".to_string(),
            ));
        }
        let command = format!("crc32 {address:#x} {len:#x}");
        let printed = self.run(&command, sink, cancel).await?;
        match uboot_reply::crc32(&printed) {
            Some(sum) => covered(&command, sum, address, len),
            None => Err(Error::Protocol(format!(
                "`{command}` printed something pyrographer does not read as a checksum: {}",
                text(&printed)
            ))),
        }
    }

    /// Put `data` in the board's RAM at `address` with `loady`, over the console.
    ///
    /// It types `loady <address>`, waits for the receiver to ask with `C`, and sends
    /// `data` as a one-file YMODEM batch named `name`. It then reads to the prompt,
    /// and refuses a `## Total Size` that is not the length sent. It does not check
    /// what landed: the caller asks the board's [`crc32`](Self::crc32) for that.
    ///
    /// A transfer that fails leaves U-Boot's receiver waiting for blocks, and the
    /// next command would be read as one. So it sends `CAN` until the receiver gives
    /// up, then Ctrl-C, and waits for the prompt before it returns the error.
    // A load takes the address and the bytes, and the three things a front-end
    // watches it through, which each go somewhere different, as the modem senders
    // do.
    #[allow(clippy::too_many_arguments)]
    pub async fn load_ymodem(
        &mut self,
        address: u64,
        name: &str,
        data: &[u8],
        progress: ProgressSink<'_>,
        events: ModemSink<'_>,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<()> {
        if data.is_empty() {
            return Err(Error::InvalidRequest(
                "an empty file loads nothing, and leaves crc32 nothing to check".to_string(),
            ));
        }
        let command = format!("loady {address:#x}");
        self.send(&command, sink, cancel).await?;

        // The receiver says it is ready on a line of its own, then asks with a `C`
        // at the start of the next. A prompt instead means the command returned.
        let found = console::look_for_patiently(
            &mut self.serial,
            &mut self.console,
            &[
                Pattern::line_start(b"C"),
                Pattern::line_start(self.prompt.as_bytes()),
            ],
            answer_patience(self.reads, self.quiet_in_all),
            sink,
            cancel,
        )
        .await?;
        match found {
            Some(found) if found.pattern == 0 => self.console.consume(&found),
            Some(found) => {
                let said = text(trim_ends(self.console.before(&found)));
                self.console.consume(&found);
                return Err(Error::Protocol(format!(
                    "`{command}` came back to the prompt without asking for the file. It said: {}",
                    if said.is_empty() {
                        "nothing at all".to_string()
                    } else {
                        said
                    }
                )));
            }
            None => {
                return Err(Error::Protocol(format!(
                    "`{command}` did not ask for the file. Recent console output:\n{}",
                    self.console.tail_text()
                )));
            }
        }

        let sent = modem::send_ymodem(
            &mut self.serial,
            &mut self.console,
            name,
            data,
            Receiver::Command,
            progress,
            events,
            sink,
            cancel,
        )
        .await;
        if let Err(err) = sent {
            self.abandon_transfer(sink).await;
            return Err(err);
        }

        let found = console::wait_for(
            &mut self.serial,
            &mut self.console,
            &[Pattern::line_start(self.prompt.as_bytes())],
            answer_patience(self.reads, self.quiet_in_all),
            sink,
            cancel,
        )
        .await
        .map_err(|err| self.no_prompt(err))?;
        let printed = self.console.before(&found).to_vec();
        self.console.consume(&found);
        match uboot_reply::total_size(&printed) {
            Some(size) if size != data.len() as u64 => Err(Error::Protocol(format!(
                "`{command}` took {size} bytes, and {} were sent",
                data.len()
            ))),
            _ => Ok(()),
        }
    }

    /// End a YMODEM receiver left waiting by a failed transfer, and find the
    /// prompt again.
    ///
    /// U-Boot's receiver ends its transfer on a run of `CAN`. Ctrl-C then discards
    /// anything left on the command line. A board that does not come back is found
    /// out by the next command.
    async fn abandon_transfer(&mut self, sink: ConsoleSink<'_>) {
        let _ = self.serial.write_all(&[xmodem::CAN; 5]).await;
        let _ = self.serial.write_all(INTERRUPT).await;
        if let Ok(Some(found)) = console::look_for_patiently(
            &mut self.serial,
            &mut self.console,
            &[Pattern::line_start(self.prompt.as_bytes())],
            answer_patience(self.reads, self.quiet_in_all),
            sink,
            &Cancel::new(),
        )
        .await
        {
            self.console.consume(&found);
        }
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

    /// Stop the command that is running with Ctrl-C, and find the prompt again.
    ///
    /// It sends one Ctrl-C at once, whatever [`InterruptAt`] says, because the board
    /// is past its boot and running a command. A network command ends its transfer
    /// on Ctrl-C, and `md` stops at its next line. Then it waits for the prompt at
    /// the start of a line, counting quiet reads. A board that does not come back is
    /// [`Error::Protocol`], with the transcript.
    pub async fn stop(&mut self, sink: ConsoleSink<'_>) -> Result<()> {
        self.serial.write_all(INTERRUPT).await?;
        let found = console::look_for_patiently(
            &mut self.serial,
            &mut self.console,
            &[Pattern::line_start(self.prompt.as_bytes())],
            answer_patience(self.reads, self.quiet_in_all),
            sink,
            &Cancel::new(),
        )
        .await?;
        match found {
            Some(found) => {
                self.console.consume(&found);
                Ok(())
            }
            None => Err(Error::Protocol(format!(
                "U-Boot did not come back to its prompt after Ctrl-C. Recent console output:\n{}",
                self.console.tail_text()
            ))),
        }
    }

    /// Switch the console to `baud`, at the board and on this line, and find the
    /// prompt at the new rate.
    ///
    /// It types `setenv baudrate <baud>`. U-Boot keeps the variable in RAM, and this
    /// module sends no `saveenv`. The next reset therefore brings the board back at
    /// the rate its stored environment names. U-Boot answers `## Switch baudrate to <baud> bps
    /// and press ENTER ...`, switches, and waits for a carriage return at the new
    /// rate. **\[DOC\]** (U-Boot's `setenv` in 2011.12, and its `baudrate` callback
    /// from 2012.10 on.)
    ///
    /// The driver waits for the line to fall quiet, past the pause U-Boot takes on
    /// each side of its switch. Then it switches this end with
    /// [`Serial::set_baud`] and sends the carriage return. A Ctrl-C after it brings
    /// a prompt on a line of its own, past anything the switch left on the line. A
    /// return lost in the switch is sent again, up to [`SWITCH_ATTEMPTS`] times.
    ///
    /// A board that refuses the rate says why and comes back to its prompt at the
    /// old one. The call then returns [`Error::Protocol`] with what the board
    /// printed, and the line keeps its rate. A board that switches and is not heard
    /// at the new rate is [`Error::Protocol`] too. Its rate is unknown then, and a
    /// power cycle brings it back.
    ///
    /// **This end is tried at the new rate before the board is asked to move.** An
    /// adapter that cannot run at it is found while the board is still at the old
    /// rate, and the board is left alone. Once the command is entered the board is
    /// moving, so `cancel` is not asked again until the prompt is found. A failure
    /// there names the rate the board is at.
    pub async fn switch_baud(
        &mut self,
        baud: u32,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<()> {
        if cancel.is_canceled() {
            return Err(Error::Canceled);
        }
        // Not in a tab: changing a rate there closes the port and opens it again, and
        // a browser refuses a rate at the open itself.
        if cfg!(not(target_arch = "wasm32"))
            && let Some(old) = self.serial.baud()
            && old != baud
        {
            let tried = self.serial.set_baud(baud).await;
            self.serial.set_baud(old).await?;
            if let Err(error) = tried {
                return Err(Error::InvalidRequest(format!(
                    "this end of the line cannot run at {baud} baud ({error}), so the board was \
                     not asked to switch"
                )));
            }
        }

        let command = format!("setenv baudrate {baud}");
        self.send(&command, sink, cancel).await?;
        self.follow_to(baud, &command, sink)
            .await
            .map_err(|error| match error {
                // The board is at a rate this error already names, or said why it
                // stayed at its own.
                Error::Protocol(_) => error,
                error => Error::Protocol(format!(
                    "U-Boot was told to switch to {baud} baud, and this end lost it there: \
                     {error}. Open the port at {baud} baud to reach the board, or power-cycle it \
                     to bring it back at its stored rate"
                )),
            })
    }

    /// Wait for U-Boot's answer to an entered `setenv baudrate`, move this end to the
    /// new rate, and find the prompt there.
    ///
    /// It takes no [`Cancel`]. The board moves whatever this end does, and stopping
    /// partway would leave the two at different rates. Every wait is counted.
    async fn follow_to(&mut self, baud: u32, command: &str, sink: ConsoleSink<'_>) -> Result<()> {
        let cancel = &Cancel::new();
        let found = console::look_for_patiently(
            &mut self.serial,
            &mut self.console,
            &[
                Pattern::anywhere(SWITCH_BANNER),
                Pattern::line_start(self.prompt.as_bytes()),
            ],
            answer_patience(self.reads, self.quiet_in_all),
            sink,
            cancel,
        )
        .await?;
        let Some(found) = found else {
            return Err(Error::Protocol(format!(
                "U-Boot did not answer `{command}`. Recent console output:\n{}",
                self.console.tail_text()
            )));
        };
        if found.pattern == 1 {
            let printed = text(trim_ends(self.console.before(&found)));
            self.console.consume(&found);
            let printed = if printed.is_empty() {
                "nothing".to_string()
            } else {
                printed
            };
            return Err(Error::Protocol(format!(
                "U-Boot stayed at its rate rather than switch to {baud} baud. It printed: \
                 {printed}"
            )));
        }
        self.console.consume(&found);
        self.settle(sink).await?;
        self.serial.set_baud(baud).await?;

        for _ in 0..SWITCH_ATTEMPTS {
            self.serial.write_all(LINE_END).await?;
            self.serial.write_all(INTERRUPT).await?;
            let found = console::look_for_patiently(
                &mut self.serial,
                &mut self.console,
                &[Pattern::line_start(self.prompt.as_bytes())],
                SWITCH_WAIT,
                sink,
                cancel,
            )
            .await?;
            if let Some(found) = found {
                self.console.consume(&found);
                return Ok(());
            }
        }
        Err(Error::Protocol(format!(
            "U-Boot switched to {baud} baud and did not answer at that rate. The board's rate is \
             unknown now. A power cycle brings it back at the rate its stored environment \
             names, because nothing was saved."
        )))
    }

    /// Put the console back at `baud` after work at another rate, whether or not
    /// that work finished.
    ///
    /// It stops whatever is running first, as [`stop`](Self::stop) does, because a
    /// capture that was canceled or that failed can leave `md` printing. Then it
    /// switches as [`switch_baud`](Self::switch_baud) does.
    ///
    /// What the stopped command was printing is not sent to `sink`. The error for a
    /// board that does not come back does not quote it either. A capture's output
    /// is the bytes being captured. The switch itself goes to `sink`.
    ///
    /// It takes no [`Cancel`]. A person who stopped the work still wants the rate
    /// back, and every wait here is counted.
    pub async fn restore_baud(&mut self, baud: u32, sink: ConsoleSink<'_>) -> Result<()> {
        self.stop(&mut |_| {}).await.map_err(|error| match error {
            Error::Protocol(_) => Error::Protocol(
                "U-Boot did not come back to its prompt after Ctrl-C, so its console's rate was \
                 left as it is. What it printed is not shown, because it can hold the bytes \
                 being captured."
                    .to_string(),
            ),
            other => other,
        })?;
        self.switch_baud(baud, sink, &Cancel::new()).await
    }

    /// Read until the line falls quiet for [`SETTLE_READ`], streaming what arrives,
    /// and give up waiting after [`SETTLE_READS`] reads that brought bytes.
    async fn settle(&mut self, sink: ConsoleSink<'_>) -> Result<()> {
        let mut buf = [0u8; 256];
        for _ in 0..SETTLE_READS {
            match self.serial.read_within(&mut buf, SETTLE_READ).await {
                Ok(0) | Err(Error::Timeout { .. }) => return Ok(()),
                Ok(n) => {
                    sink(&buf[..n]);
                    self.console.push(&buf[..n]);
                }
                Err(other) => return Err(other),
            }
        }
        Ok(())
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
        .await;
        let found = self.discard_on_error(found).await?;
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
            answer_patience(self.reads, self.quiet_in_all),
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

    /// Pass `result` on, and on an error, a cancel included, send Ctrl-C first.
    ///
    /// The far end holds a typed line that was never entered. Left there, it would
    /// be the start of whatever a person types next.
    async fn discard_on_error<T>(&mut self, result: Result<T>) -> Result<T> {
        if result.is_err() {
            let _ = self.serial.write_all(INTERRUPT).await;
        }
        result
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
            .await;
            let found = self.discard_on_error(found).await?;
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
        let booted = if shown.booted {
            " The board booted instead: U-Boot printed \"Starting kernel\"."
        } else {
            ""
        };
        let cause = if shown.keys_sent {
            format!(
                "The interrupt keys ({}) went out at the board's countdown, and the prompt did \
                 not follow.{booted} Check the keys against what the board asks for. A loader \
                 whose vendor locked it ignores every key.",
                self.interrupt_keys.describe()
            )
        } else if shown.menu {
            "The board is showing U-Boot's boot menu, and Ctrl-C did not close it. A boot \
             menu from U-Boot 2021.01 or earlier has no key that closes it. Choose its \
             \"U-Boot console\" entry at a terminal, then run this again. pyrographer does \
             not move through a menu, because Enter on the wrong entry runs it."
                .to_string()
        } else if shown.notice && !shown.countdown {
            "The board printed an autoboot notice of its own, not U-Boot's \"Hit any key to \
             stop autoboot\". A U-Boot built with AUTOBOOT_KEYED stops only for its own key \
             or string, and pyrographer sends only Ctrl-C until it is given other keys. Name \
             the board's key or string as the interrupt keys, then run this again."
                .to_string()
        } else if shown.booted && shown.countdown {
            "Ctrl-C went out at the board's countdown, and the board booted anyway: U-Boot \
             printed \"Starting kernel\". Its loader wants other keys, or ignores every key. \
             Name the keys it asks for as the interrupt keys, then run this again."
                .to_string()
        } else if shown.booted {
            "The board booted before any countdown pyrographer recognizes: U-Boot printed \
             \"Starting kernel\". pyrographer answers U-Boot's \"Hit any key to stop \
             autoboot\", the bare seconds of a countdown with no banner, a boot menu, and a \
             keyed autoboot's notice. Stop this board's countdown at a terminal, then run \
             this again. At a prompt, the first Ctrl-C only brings another prompt."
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
    /// The countdown: U-Boot's banner, or a tick of a countdown with none.
    countdown: bool,
    /// A boot menu.
    menu: bool,
    /// Whether the first countdown, menu or notice has been answered.
    answered: bool,
    /// An autoboot notice other than the countdown banner.
    notice: bool,
    /// Whether interrupt keys other than Ctrl-C went out.
    keys_sent: bool,
    /// Whether U-Boot announced it was handing control to an operating system.
    booted: bool,
}

/// The count a countdown banner shows, read from what follows the banner: `:  2 `
/// is 2. `None` when no count has arrived, or what follows is not one.
fn banner_count(after: &[u8]) -> Option<u32> {
    let rest = after.strip_prefix(b":").unwrap_or(after);
    let digits: Vec<u8> = rest
        .iter()
        .copied()
        .skip_while(|&b| b == b' ')
        .take_while(u8::is_ascii_digit)
        .collect();
    std::str::from_utf8(&digits).ok()?.parse().ok()
}

/// The checksum `sum` gives, if it covers the `len` bytes from `at` that `command`
/// asked about.
///
/// A board that answers for another range has computed something else, and its
/// value says nothing about the bytes asked for.
fn covered(command: &str, sum: uboot_reply::Crc32, at: u64, len: u64) -> Result<u32> {
    if sum.covers(at, len) {
        Ok(sum.value)
    } else {
        Err(Error::Protocol(format!(
            "`{command}` answered for {:#x} to {:#x}, not the range it was asked for",
            sum.first, sum.last
        )))
    }
}

/// How long a command's answer is waited for: `reads` quiet reads in a row, and
/// `quiet_in_all` in all where one is set.
fn answer_patience(reads: u32, quiet_in_all: Option<u32>) -> Patience {
    Patience {
        total_silent_reads: quiet_in_all,
        ..Patience::quiet_for(reads)
    }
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

/// What a match in [`UBoot::interrupt_autoboot`]'s watch is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// The prompt, at the start of a line.
    Prompt,
    /// The countdown: U-Boot's banner, or a tick of a countdown with none.
    Countdown,
    /// A boot menu.
    Menu,
    /// A keyed autoboot's notice.
    Notice,
    /// U-Boot handing control to an operating system.
    Booted,
}

/// What [`UBoot::interrupt_autoboot`] watches for besides the prompt, and what each
/// one is.
const WATCHED: [(Seen, &[u8]); 13] = [
    (Seen::Countdown, AUTOBOOT_BANNER),
    (Seen::Menu, BOOT_MENU),
    (Seen::Notice, AUTOBOOT_NOTICE),
    (Seen::Booted, BOOTING),
    (Seen::Countdown, COUNTDOWN_TICKS[0]),
    (Seen::Countdown, COUNTDOWN_TICKS[1]),
    (Seen::Countdown, COUNTDOWN_TICKS[2]),
    (Seen::Countdown, COUNTDOWN_TICKS[3]),
    (Seen::Countdown, COUNTDOWN_TICKS[4]),
    (Seen::Countdown, COUNTDOWN_TICKS[5]),
    (Seen::Countdown, COUNTDOWN_TICKS[6]),
    (Seen::Countdown, COUNTDOWN_TICKS[7]),
    (Seen::Countdown, COUNTDOWN_TICKS[8]),
];

/// What [`UBoot::interrupt_autoboot`] watches for: the prompt at the start of a
/// line, then [`WATCHED`] in its order. [`seen`] says what a match is.
fn interrupt_patterns(prompt: &str) -> [Pattern<'_>; WATCHED.len() + 1] {
    let mut patterns = [Pattern::line_start(prompt.as_bytes()); WATCHED.len() + 1];
    for (slot, (_, bytes)) in patterns[1..].iter_mut().zip(WATCHED) {
        *slot = Pattern::anywhere(bytes);
    }
    patterns
}

/// What the pattern at `index` of [`interrupt_patterns`] is.
fn seen(index: usize) -> Seen {
    match index.checked_sub(1) {
        None => Seen::Prompt,
        Some(index) => WATCHED[index].0,
    }
}

/// Refuse a capture of nothing, or of a range past the end of the address space,
/// before anything is typed.
fn check_capture_range(address: u64, len: u64) -> Result<()> {
    if len == 0 {
        return Err(Error::InvalidRequest(
            "a capture needs a length of at least one byte".to_string(),
        ));
    }
    if address.checked_add(len).is_none() {
        return Err(Error::InvalidRequest(format!(
            "{len:#x} bytes from {address:#x} run past the end of the address space"
        )));
    }
    Ok(())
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

    /// Keys are read by name, in order, and render back to the same names.
    #[test]
    fn interrupt_keys_are_read_by_name_in_order() {
        let keys = InterruptKeys::parse("ctrl-c,z,h").unwrap();
        assert_eq!(keys.bytes(), &[0x03, b'z', b'h']);
        assert_eq!(keys.describe(), "Ctrl-C, z, h");
        assert_eq!(keys.spec(), "ctrl-c,z,h");
        assert_eq!(InterruptKeys::parse(&keys.spec()).unwrap(), keys);

        assert_eq!(InterruptKeys::parse("ESC").unwrap().bytes(), &[0x1b]);
        assert_eq!(
            InterruptKeys::parse(" esc , ctrl-c ").unwrap().bytes(),
            &[0x1b, 0x03]
        );
        assert_eq!(InterruptKeys::parse("space").unwrap().bytes(), b" ");
        assert_eq!(InterruptKeys::parse("Stop").unwrap().bytes(), b"Stop");
        assert_eq!(InterruptKeys::parse("e,s,c").unwrap().bytes(), b"esc");

        assert_eq!(InterruptKeys::default().bytes(), INTERRUPT);
        assert!(InterruptKeys::default().is_ctrl_c());
        assert!(InterruptKeys::parse("ctrl-c").unwrap().is_ctrl_c());
        assert!(!keys.is_ctrl_c());
    }

    /// A digit and Enter run boot-menu entries, so neither is ever a key. Nor is
    /// anything outside the vocabulary, an empty name, or a sequence too long to
    /// be one.
    #[test]
    fn interrupt_keys_refuse_what_would_run_a_menu_entry() {
        for spec in [
            "1",
            "ctrl-c,6",
            "s1",
            "enter",
            "ctrl-c,CR",
            "z,,h",
            "",
            "ctrl-x",
            "!",
            "\r",
            "abcdefghijklmnopq",
        ] {
            assert!(
                matches!(InterruptKeys::parse(spec), Err(Error::InvalidRequest(_))),
                "{spec:?} was read as keys"
            );
        }
        let Err(Error::InvalidRequest(message)) = InterruptKeys::parse("ctrl-c,7") else {
            panic!("a digit was read as a key");
        };
        assert!(message.contains("2025.10"), "{message}");
    }

    /// Named keys answer the countdown banner in one write, and the Ctrl-C sent at
    /// once is still Ctrl-C alone. Once the prompt appears, one Ctrl-C clears
    /// whatever the keys left on the line, and the new prompt ends the wait.
    #[test]
    fn named_keys_answer_the_countdown_and_the_line_is_cleared() {
        let steps = vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"Hit any key to stop autoboot:  3 ".to_vec()),
            SerialStep::ExpectTx(vec![0x03, b'z', b'h']),
            SerialStep::Rx(b"\x08\x08\x08 0 \r\nRTL9300# zh".to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\nRTL9300# ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_prompt("RTL9300# ")
            .with_interrupt_keys(InterruptKeys::parse("ctrl-c,z,h").unwrap());
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("the keys stopped the countdown");
        uboot.into_serial().assert_drained();
    }

    /// A keyed autoboot prints a notice of its own. Named keys answer it, where
    /// Ctrl-C alone leaves it unanswered.
    #[test]
    fn named_keys_answer_a_keyed_autoboot_notice() {
        let steps = vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(
                b"Net:   eth0\r\nAutoboot in 3 seconds, to stop use 's' key\r\n".to_vec(),
            ),
            SerialStep::ExpectTx(b"s".to_vec()),
            SerialStep::Rx(b"=> ".to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_interrupt_keys(InterruptKeys::parse("s").unwrap());
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("the keyed autoboot stopped");
        uboot.into_serial().assert_drained();
    }

    /// A boot menu gets Ctrl-C whatever the named keys are, because it runs the
    /// entry a letter labels. Its own countdown banner follows its statusline, and is
    /// not answered again. No named key went out, so the line needs no clearing.
    #[test]
    fn a_boot_menu_gets_ctrl_c_whatever_the_named_keys_are() {
        let steps = vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(R3_MENU.to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"\x1b[15;1H\x1b[2K\x1b[?25h\x1b[2J\x1b[1;1HMT7986> ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_prompt("MT7986> ")
            .with_interrupt_keys(InterruptKeys::parse("ctrl-c,z,h").unwrap());
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("the menu closed to the prompt");
        uboot.into_serial().assert_drained();
    }

    /// Interrupting at the countdown with named keys sends nothing during the boot
    /// log, and the keys once the banner appears.
    #[test]
    fn named_keys_wait_for_the_countdown_when_asked_to() {
        let steps = vec![
            SerialStep::Rx(b"U-Boot 2011.12\r\nDRAM:  256 MiB\r\n".to_vec()),
            SerialStep::Rx(b"Hit Esc key to stop autoboot:  1 ".to_vec()),
            SerialStep::ExpectTx(vec![0x1b]),
            SerialStep::Rx(b"\x08\x08\x08 0 \r\nRTL9300# ".to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\nRTL9300# ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_prompt("RTL9300# ")
            .with_interrupt_at(InterruptAt::Countdown)
            .with_interrupt_keys(InterruptKeys::parse("esc").unwrap());
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("Esc stopped the countdown");
        uboot.into_serial().assert_drained();
    }

    /// Keys that went out and brought no prompt are named in the error, ahead of
    /// the prompt hint, because the keys are the likelier cause.
    #[test]
    fn named_keys_that_bring_no_prompt_are_named() {
        let steps = vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"Hit any key to stop autoboot:  3 ".to_vec()),
            SerialStep::ExpectTx(vec![0x03, b'z', b'h']),
            SerialStep::Rx(b"\x08\x08\x08 2 ".to_vec()),
            SerialStep::Timeout,
            SerialStep::Timeout,
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_prompt("RTL9300# ")
            .with_reads(2)
            .with_interrupt_keys(InterruptKeys::parse("ctrl-c,z,h").unwrap());
        let result = pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()));
        let Err(Error::Protocol(message)) = result else {
            panic!("{result:?}");
        };
        assert!(message.contains("Ctrl-C, z, h"), "{message}");
        assert!(
            !message.contains("Boards use different prompts"),
            "{message}"
        );
        let cause = message.rsplit('\n').next().unwrap_or_default();
        assert!(!cause.contains("  "), "one space between words: {cause}");
        uboot.into_serial().assert_drained();
    }

    /// A countdown with no banner, as the Realtek loader of a Hasivo switch prints it:
    /// mainline's ticks alone. The bytes are the switch's own, from a wire log, the
    /// tick's trailing space in a read of its own. The first tick is answered with
    /// the named keys, and the line is cleared at the prompt.
    #[test]
    fn a_countdown_with_no_banner_is_answered_at_its_first_tick() {
        let steps = vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"Net:   Net Initialization Skipped\r\nNo ethernet found.\r\n".to_vec()),
            SerialStep::Rx(b"\x08\x08\x08 2".to_vec()),
            SerialStep::Rx(b" ".to_vec()),
            SerialStep::ExpectTx(vec![0x03, b'z', b'h']),
            SerialStep::Rx(b"\x08\x08\x08 0 \r\nRTL9300# # ".to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\nRTL9300# # ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_prompt("RTL9300# ")
            .with_interrupt_keys(InterruptKeys::parse("ctrl-c,z,h").unwrap());
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("the keys answered the first tick");
        uboot.into_serial().assert_drained();
    }

    /// A banner that already counts 0 arrives after the board has decided to boot,
    /// so the named keys stay home: the next thing to read them can be a boot menu,
    /// which runs the entry a letter labels. The wait goes on past the boot, and a
    /// second U-Boot's countdown is answered as the first would have been.
    #[test]
    fn named_keys_are_not_sent_at_a_count_of_zero_and_a_second_countdown_is_answered() {
        let steps = vec![
            SerialStep::Rx(b"Hit any key to stop autoboot:  0 \r\n".to_vec()),
            SerialStep::Rx(b"Starting kernel ...\r\n".to_vec()),
            SerialStep::Rx(b"U-Boot 2026.10\r\nHit any key to stop autoboot:  3 ".to_vec()),
            SerialStep::ExpectTx(vec![b'z', b'h']),
            SerialStep::Rx(b"\r\n=> ".to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\n=> ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_interrupt_at(InterruptAt::Countdown)
            .with_interrupt_keys(InterruptKeys::parse("z,h").unwrap());
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("the second countdown was answered");
        uboot.into_serial().assert_drained();

        assert_eq!(banner_count(b":  0 \r\n"), Some(0));
        assert_eq!(banner_count(b": 10 "), Some(10));
        assert_eq!(banner_count(b""), None);
        assert_eq!(banner_count(b":  "), None);
    }

    /// Waiting for the countdown, nothing goes out during the boot log, and the keys
    /// go to the first tick of a countdown with no banner.
    #[test]
    fn a_countdown_with_no_banner_is_waited_for_when_asked_to() {
        let steps = vec![
            SerialStep::Rx(b"U-Boot 2011.12.(3.6.8.55120)\r\nNo ethernet found.\r\n".to_vec()),
            SerialStep::Rx(b"\x08\x08\x08 2 ".to_vec()),
            SerialStep::ExpectTx(vec![0x03, b'z', b'h']),
            SerialStep::Rx(b"\x08\x08\x08 0 \r\nRTL9300# # ".to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"<INTERRUPT>\r\nRTL9300# # ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_prompt("RTL9300# ")
            .with_interrupt_at(InterruptAt::Countdown)
            .with_interrupt_keys(InterruptKeys::parse("ctrl-c,z,h").unwrap());
        pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()))
            .expect("the keys answered the first tick");
        uboot.into_serial().assert_drained();
    }

    /// A percentage that overwrites itself backs up over its digits as a tick does.
    /// It is no countdown, and no key goes out at it.
    #[test]
    fn a_percentage_that_overwrites_itself_is_not_a_countdown() {
        let steps = vec![
            SerialStep::Rx(
                b"Loading: \x08\x08\x08\x08  5%\x08\x08\x08\x08 50%\x08\x08\x08\x08100%\r\n"
                    .to_vec(),
            ),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_reads(2)
            .with_interrupt_at(InterruptAt::Countdown)
            .with_interrupt_keys(InterruptKeys::parse("ctrl-c,z,h").unwrap());
        let result = pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()));
        assert!(matches!(result, Err(Error::Protocol(_))), "{result:?}");
        uboot.into_serial().assert_drained();
    }

    /// A board that boots before any countdown the driver knows is named as booted,
    /// and the error does not send a person looking for another prompt.
    #[test]
    fn a_board_that_boots_past_a_countdown_it_never_showed_is_named_as_booted() {
        let steps = vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(
                b"No ethernet found.\r\n## Booting kernel from Legacy Image at 81000000 ...\r\n\
                  \r\nStarting kernel ...\r\n\r\n"
                    .to_vec(),
            ),
            SerialStep::Rx(b"console [ttyS0] enabled\r\n".to_vec()),
            SerialStep::Timeout,
            SerialStep::Timeout,
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_prompt("RTL9300# ")
            .with_reads(2);
        let result = pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()));
        let Err(Error::Protocol(message)) = result else {
            panic!("{result:?}");
        };
        assert!(message.contains("booted before any countdown"), "{message}");
        assert!(
            !message.contains("Boards use different prompts"),
            "{message}"
        );
        uboot.into_serial().assert_drained();
    }

    /// Ctrl-C that went out at a countdown the board then ran out is named with the
    /// boot, because the loader wants other keys. These are the switch's bytes when
    /// it is sent Ctrl-C alone.
    #[test]
    fn ctrl_c_at_a_countdown_that_booted_anyway_asks_for_the_boards_keys() {
        let steps = vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"No ethernet found.\r\n\x08\x08\x08 2 ".to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(
                b"\x08\x08\x08 1 \x08\x08\x08 0 \r\n## Booting image from partition ... 0\r\n\
                  \r\nStarting kernel ...\r\n\r\n"
                    .to_vec(),
            ),
            SerialStep::Timeout,
            SerialStep::Timeout,
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_prompt("RTL9300# ")
            .with_reads(2);
        let result = pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()));
        let Err(Error::Protocol(message)) = result else {
            panic!("{result:?}");
        };
        assert!(
            message.contains("Ctrl-C went out at the board's countdown"),
            "{message}"
        );
        assert!(message.contains("interrupt keys"), "{message}");
        uboot.into_serial().assert_drained();
    }

    /// Named keys followed by a boot say both: the keys went out, and the board
    /// booted.
    #[test]
    fn named_keys_followed_by_a_boot_say_the_board_booted() {
        let steps = vec![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"\x08\x08\x08 2 ".to_vec()),
            SerialStep::ExpectTx(vec![0x1b]),
            SerialStep::Rx(b"\x08\x08\x08 1 \x08\x08\x08 0 \r\nStarting kernel ...\r\n".to_vec()),
            SerialStep::Timeout,
            SerialStep::Timeout,
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps))
            .with_reads(2)
            .with_interrupt_keys(InterruptKeys::parse("esc").unwrap());
        let result = pollster::block_on(uboot.interrupt_autoboot(&mut |_| {}, &Cancel::new()));
        let Err(Error::Protocol(message)) = result else {
            panic!("{result:?}");
        };
        assert!(message.contains("The board booted instead"), "{message}");
        uboot.into_serial().assert_drained();
    }

    /// The watch list and what each entry is stay index for index, the prompt
    /// first.
    #[test]
    fn every_watched_pattern_says_what_it_is() {
        let patterns = interrupt_patterns("=> ");
        assert_eq!(seen(0), Seen::Prompt);
        assert!(patterns[0].line_start);
        for (index, (kind, bytes)) in WATCHED.iter().enumerate() {
            assert_eq!(seen(index + 1), *kind);
            assert_eq!(patterns[index + 1].bytes, *bytes);
            assert!(!patterns[index + 1].line_start);
        }
    }

    /// What `md.b` prints for `bytes` at `address`, as U-Boot 2014.04 lays it out:
    /// sixteen bytes a line, four spaces, then the text.
    fn md_lines(address: u64, bytes: &[u8]) -> String {
        let mut out = String::new();
        for (index, line) in bytes.chunks(16).enumerate() {
            out.push_str(&format!("{:08x}:", address + index as u64 * 16));
            for byte in line {
                out.push_str(&format!(" {byte:02x}"));
            }
            out.push_str(&" ".repeat((16 - line.len()) * 3 + 4));
            for &byte in line {
                out.push(if (0x20..0x7f).contains(&byte) {
                    byte as char
                } else {
                    '.'
                });
            }
            out.push_str("\r\n");
        }
        out
    }

    /// What `crc32` prints for `bytes` at `address`, in 2014's capitals.
    fn crc_line(address: u64, bytes: &[u8]) -> String {
        format!(
            "CRC32 for {address:08x} ... {:08x} ==> {:08x}\r\n",
            address + bytes.len() as u64 - 1,
            crate::codec::crc::crc32(bytes)
        )
    }

    /// RAM that is not one repeated byte, so a misplaced line shows.
    fn some_ram(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 + i / 256) as u8).collect()
    }

    /// Run a capture against `steps`, returning what it reported and wrote.
    fn capture(
        steps: Vec<SerialStep>,
        address: u64,
        len: u64,
    ) -> (Result<Captured>, Vec<u8>, Vec<Progress>) {
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let mut out = crate::image::SyncWriter::new(Vec::new());
        let mut events = Vec::new();
        let result = pollster::block_on(uboot.capture(
            address,
            len,
            &mut out,
            &mut |event| events.push(event),
            &mut |_| {},
            &Cancel::new(),
        ));
        if result.is_ok() {
            uboot.into_serial().assert_drained();
        }
        (result, out.into_inner(), events)
    }

    /// A capture of more than one chunk: each shown with `md.b`, each closed by the
    /// board's own `crc32`, written out in order.
    #[test]
    fn ram_is_captured_a_chunk_at_a_time_and_each_chunk_is_checked() {
        let address = 0x8180_0000u64;
        let ram = some_ram(CAPTURE_CHUNK as usize + 0x30);
        let (first, second) = ram.split_at(CAPTURE_CHUNK as usize);
        let second_at = address + CAPTURE_CHUNK;
        let steps = script![
            typed("md.b 0x81800000 0x10000"),
            answered(&md_lines(address, first)),
            typed("crc32 0x81800000 0x10000"),
            answered(&crc_line(address, first)),
            typed("md.b 0x81810000 0x30"),
            answered(&md_lines(second_at, second)),
            typed("crc32 0x81810000 0x30"),
            answered(&crc_line(second_at, second)),
        ];
        let (result, written, events) = capture(steps, address, ram.len() as u64);
        let captured = result.expect("both chunks agreed");
        assert_eq!(written, ram);
        assert_eq!(captured.bytes, ram.len() as u64);
        assert_eq!(captured.crc32, crate::codec::crc::crc32(&ram));
        assert_eq!(captured.check, CaptureCheck::BoardCrc32);
        assert_eq!(captured.retries, 0);
        assert_eq!(events.len(), 4, "started, two chunks, finished: {events:?}");
    }

    /// A line garbled on the way reads as a disagreement, and the chunk is shown
    /// again rather than written out wrong.
    #[test]
    fn a_chunk_garbled_on_the_way_is_read_again() {
        let ram = some_ram(0x20);
        let garbled = md_lines(0x1000, &ram).replacen("00001010:", "00001011:", 1);
        let steps = script![
            typed("md.b 0x1000 0x20"),
            answered(&garbled),
            typed("md.b 0x1000 0x20"),
            answered(&md_lines(0x1000, &ram)),
            typed("crc32 0x1000 0x20"),
            answered(&crc_line(0x1000, &ram)),
        ];
        let (result, written, _) = capture(steps, 0x1000, 0x20);
        assert_eq!(result.expect("the second read agreed").retries, 1);
        assert_eq!(written, ram);
    }

    /// A board with no `crc32` has each chunk read twice, and the two must agree.
    /// It is asked for `crc32` once, and never again.
    #[test]
    fn a_board_without_crc32_has_each_chunk_read_twice() {
        let address = 0x4020_0000u64;
        let ram = some_ram(CAPTURE_CHUNK as usize + 0x10);
        let (first, second) = ram.split_at(CAPTURE_CHUNK as usize);
        let second_at = address + CAPTURE_CHUNK;
        let steps = script![
            typed("md.b 0x40200000 0x10000"),
            answered(&md_lines(address, first)),
            typed("crc32 0x40200000 0x10000"),
            answered("Unknown command 'crc32' - try 'help'\r\n"),
            typed("md.b 0x40200000 0x10000"),
            answered(&md_lines(address, first)),
            typed("md.b 0x40210000 0x10"),
            answered(&md_lines(second_at, second)),
            typed("md.b 0x40210000 0x10"),
            answered(&md_lines(second_at, second)),
        ];
        let (result, written, _) = capture(steps, address, ram.len() as u64);
        assert_eq!(
            result.expect("every pair agreed").check,
            CaptureCheck::ReadTwice
        );
        assert_eq!(written, ram);
    }

    /// A chunk that never agrees stops the capture, and the error names the chunk
    /// by address and quotes none of its bytes.
    #[test]
    fn a_chunk_that_never_agrees_stops_the_capture_without_quoting_it() {
        let ram = b"admin_password=hunter2\nserial=XY".to_vec();
        let mut wrong = ram.clone();
        wrong[0] ^= 1;
        let mut steps = Vec::new();
        for _ in 0..=CAPTURE_RETRIES {
            steps.extend(typed("md.b 0x400 0x20"));
            steps.push(answered(&md_lines(0x400, &ram)));
            steps.extend(typed("crc32 0x400 0x20"));
            steps.push(answered(&crc_line(0x400, &wrong)));
        }
        let (result, written, _) = capture(steps, 0x400, 0x20);
        let Err(Error::Protocol(message)) = result else {
            panic!("{result:?}");
        };
        assert!(
            message.contains("0x400") && message.contains("4 tries"),
            "{message}"
        );
        assert!(
            !message.contains("hunter2") && !message.contains("61 64"),
            "{message}"
        );
        assert!(written.is_empty(), "nothing unchecked was written");
    }

    /// A board that never comes back to its prompt after `md.b` is an error that
    /// does not carry the console, because the console holds the bytes.
    #[test]
    fn a_capture_that_loses_the_prompt_does_not_quote_the_console() {
        let steps = script![
            typed("md.b 0x400 0x10"),
            SerialStep::Rx(b"\r\n00000400: 68 75 6e 74 65 72 32".to_vec()),
            SerialStep::Timeout,
            SerialStep::Timeout,
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps)).with_reads(2);
        let mut out = crate::image::SyncWriter::new(Vec::new());
        let result = pollster::block_on(uboot.capture(
            0x400,
            0x10,
            &mut out,
            &mut |_| {},
            &mut |_| {},
            &Cancel::new(),
        ));
        let Err(Error::Protocol(message)) = result else {
            panic!("{result:?}");
        };
        assert!(message.contains("not shown"), "{message}");
        assert!(!message.contains("68 75"), "{message}");
    }

    /// A length of zero, or a range past the end of the address space, is refused
    /// before anything is typed.
    #[test]
    fn a_capture_of_nothing_or_past_the_end_is_refused() {
        for (address, len) in [(0x1000, 0), (u64::MAX - 4, 0x10)] {
            let (result, _, _) = capture(vec![], address, len);
            assert!(
                matches!(result, Err(Error::InvalidRequest(_))),
                "{result:?}"
            );
        }
    }

    /// Run a resumed capture against `steps`, returning what it reported and wrote,
    /// and the serial line so a test can check it was used up.
    fn resumed(
        steps: Vec<SerialStep>,
        address: u64,
        len: u64,
        held: &[u8],
    ) -> (Result<Captured>, Vec<u8>, Vec<Progress>, ScriptedSerial) {
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let mut out = crate::image::SyncWriter::new(Vec::new());
        let mut events = Vec::new();
        let resume = Resume {
            held: held.len() as u64,
            crc32: crate::codec::crc::crc32(held),
        };
        let result = pollster::block_on(uboot.resume_capture(
            address,
            len,
            resume,
            &mut out,
            &mut |event| events.push(event),
            &mut |_| {},
            &Cancel::new(),
        ));
        (result, out.into_inner(), events, uboot.into_serial())
    }

    /// A resumed capture asks the board's crc32 of what is held, and only then reads
    /// on. The file receives the rest, and the report covers the whole range.
    #[test]
    fn a_resumed_capture_reads_on_once_the_board_vouches_for_what_is_held() {
        let address = 0x8180_0000u64;
        let ram = some_ram(2 * CAPTURE_CHUNK as usize + 0x30);
        let (held, rest) = ram.split_at(CAPTURE_CHUNK as usize);
        let (second, third) = rest.split_at(CAPTURE_CHUNK as usize);
        let second_at = address + CAPTURE_CHUNK;
        let third_at = second_at + CAPTURE_CHUNK;
        let steps = script![
            typed("crc32 0x81800000 0x10000"),
            answered(&crc_line(address, held)),
            typed("md.b 0x81810000 0x10000"),
            answered(&md_lines(second_at, second)),
            typed("crc32 0x81810000 0x10000"),
            answered(&crc_line(second_at, second)),
            typed("md.b 0x81820000 0x30"),
            answered(&md_lines(third_at, third)),
            typed("crc32 0x81820000 0x30"),
            answered(&crc_line(third_at, third)),
        ];
        let (result, written, events, serial) = resumed(steps, address, ram.len() as u64, held);
        let captured = result.expect("the held chunk was vouched for and the rest agreed");
        serial.assert_drained();
        assert_eq!(written, rest, "only what was not held is written");
        assert_eq!(captured.bytes, ram.len() as u64);
        assert_eq!(captured.held, CAPTURE_CHUNK);
        assert_eq!(captured.crc32, crate::codec::crc::crc32(&ram));
        assert_eq!(captured.check, CaptureCheck::BoardCrc32);
        assert_eq!(
            events.first(),
            Some(&Progress::Started {
                total_bytes: rest.len() as u64
            }),
            "progress counts what is read this time"
        );
    }

    /// Held bytes the board does not vouch for stop the capture before anything is
    /// read, and the error carries both checksums.
    #[test]
    fn a_resume_the_board_does_not_vouch_for_reads_nothing() {
        let ram = some_ram(0x40);
        let mut changed = ram[..0x20].to_vec();
        changed[3] ^= 0x10;
        let steps = script![
            typed("crc32 0x400 0x20"),
            answered(&crc_line(0x400, &changed)),
        ];
        let (result, written, _, serial) = resumed(steps, 0x400, 0x40, &ram[..0x20]);
        serial.assert_drained();
        let Err(Error::ResumeMismatch {
            address,
            bytes,
            board,
            held,
        }) = result
        else {
            panic!("{result:?}");
        };
        assert_eq!((address, bytes), (0x400, 0x20));
        assert_eq!(board, crate::codec::crc::crc32(&changed));
        assert_eq!(held, crate::codec::crc::crc32(&ram[..0x20]));
        assert!(
            written.is_empty(),
            "nothing is read past held bytes in doubt"
        );
    }

    /// A board with no crc32 cannot vouch for held bytes, and says so after the one
    /// command that found out.
    #[test]
    fn a_resume_on_a_board_without_crc32_is_refused() {
        let ram = some_ram(0x40);
        let steps = script![
            typed("crc32 0x400 0x20"),
            answered("Unknown command 'crc32' - try 'help'\r\n"),
        ];
        let (result, written, _, serial) = resumed(steps, 0x400, 0x40, &ram[..0x20]);
        serial.assert_drained();
        let Err(Error::InvalidRequest(message)) = result else {
            panic!("{result:?}");
        };
        assert!(message.contains("no crc32"), "{message}");
        assert!(written.is_empty());
    }

    /// A resume that holds the whole range has nothing left to read. The board
    /// vouches for it, and the report covers it all.
    #[test]
    fn a_resume_that_holds_the_whole_range_only_asks_the_board() {
        let ram = some_ram(0x40);
        let steps = script![typed("crc32 0x400 0x40"), answered(&crc_line(0x400, &ram))];
        let (result, written, _, serial) = resumed(steps, 0x400, 0x40, &ram);
        serial.assert_drained();
        let captured = result.expect("the board vouched for the whole range");
        assert!(written.is_empty());
        assert_eq!((captured.bytes, captured.held), (0x40, 0x40));
        assert_eq!(captured.crc32, crate::codec::crc::crc32(&ram));
    }

    /// More held than the range holds cannot be this capture's, and is refused
    /// before anything is typed.
    #[test]
    fn more_held_than_the_range_holds_is_refused() {
        let ram = some_ram(0x40);
        let (result, _, _, serial) = resumed(vec![], 0x400, 0x20, &ram);
        serial.assert_drained();
        assert!(
            matches!(result, Err(Error::InvalidRequest(_))),
            "{result:?}"
        );
    }

    /// U-Boot's banner at the old rate, the rest of its line read while the line
    /// settles, then the switch here, the carriage return U-Boot waits for, and a
    /// prompt at the new rate.
    #[test]
    fn a_rate_switch_is_answered_and_the_prompt_found_at_the_new_rate() {
        let steps = script![
            typed("setenv baudrate 115200"),
            SerialStep::Rx(b"\r\n## Switch baudrate to 115200 bps".to_vec()),
            SerialStep::Rx(b" and press ENTER ...\r\n".to_vec()),
            SerialStep::Timeout,
            SerialStep::SetBaud(115_200),
            SerialStep::ExpectTx(b"\r".to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"RTL9300# # <INTERRUPT>\r\nRTL9300# # ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps)).with_prompt("RTL9300# ");
        pollster::block_on(uboot.switch_baud(115_200, &mut |_| {}, &Cancel::new()))
            .expect("the console switched");
        uboot.into_serial().assert_drained();
    }

    /// A rate the board refuses leaves both ends where they were, and the error
    /// carries what the board said.
    #[test]
    fn a_rate_the_board_refuses_leaves_the_line_alone() {
        let steps = script![
            typed("setenv baudrate 460800"),
            answered("## Baudrate 460800 bps not supported\r\n"),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let result = pollster::block_on(uboot.switch_baud(460_800, &mut |_| {}, &Cancel::new()));
        let Err(Error::Protocol(message)) = result else {
            panic!("{result:?}");
        };
        assert!(message.contains("stayed at its rate"), "{message}");
        assert!(message.contains("not supported"), "{message}");
        uboot.into_serial().assert_drained();
    }

    /// A carriage return lost in the switch is sent again. The Ctrl-C that went
    /// with it reached a board still waiting for its return, which ignores it.
    #[test]
    fn a_return_lost_in_the_switch_is_sent_again() {
        let steps = script![
            typed("setenv baudrate 115200"),
            SerialStep::Rx(
                b"\r\n## Switch baudrate to 115200 bps and press ENTER ...\r\n".to_vec()
            ),
            SerialStep::Timeout,
            SerialStep::SetBaud(115_200),
            SerialStep::ExpectTx(b"\r".to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::ExpectTx(b"\r".to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"=> <INTERRUPT>\r\n=> ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        pollster::block_on(uboot.switch_baud(115_200, &mut |_| {}, &Cancel::new()))
            .expect("the second return was heard");
        uboot.into_serial().assert_drained();
    }

    /// A board that switches and is never heard at the new rate is named, with
    /// the power cycle that brings it back.
    #[test]
    fn a_board_not_heard_at_the_new_rate_is_named() {
        let mut steps = script![
            typed("setenv baudrate 115200"),
            SerialStep::Rx(
                b"\r\n## Switch baudrate to 115200 bps and press ENTER ...\r\n".to_vec()
            ),
            SerialStep::Timeout,
            SerialStep::SetBaud(115_200),
        ];
        for _ in 0..SWITCH_ATTEMPTS {
            steps.push(SerialStep::ExpectTx(b"\r".to_vec()));
            steps.push(SerialStep::ExpectTx(INTERRUPT.to_vec()));
            steps.extend([
                SerialStep::Timeout,
                SerialStep::Timeout,
                SerialStep::Timeout,
            ]);
        }
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let result = pollster::block_on(uboot.switch_baud(115_200, &mut |_| {}, &Cancel::new()));
        let Err(Error::Protocol(message)) = result else {
            panic!("{result:?}");
        };
        assert!(message.contains("power cycle"), "{message}");
        uboot.into_serial().assert_drained();
    }

    /// **The rate goes back after a capture that was stopped.** `md` is still
    /// printing, so one Ctrl-C stops it, and the switch follows at the prompt. None
    /// of what `md` printed reaches the sink, and the switch does.
    #[test]
    fn the_rate_goes_back_after_a_stopped_capture_and_shows_none_of_its_bytes() {
        let steps = script![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"b4000010: de ad be ef    ....\r\n<INTERRUPT>\r\n=> ".to_vec()),
            typed("setenv baudrate 38400"),
            SerialStep::Rx(b"\r\n## Switch baudrate to 38400 bps and press ENTER ...\r\n".to_vec()),
            SerialStep::Timeout,
            SerialStep::SetBaud(38_400),
            SerialStep::ExpectTx(b"\r".to_vec()),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"=> <INTERRUPT>\r\n=> ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let mut shown = Vec::new();
        pollster::block_on(uboot.restore_baud(38_400, &mut |bytes| shown.extend_from_slice(bytes)))
            .expect("the console went back");
        uboot.into_serial().assert_drained();
        let shown = String::from_utf8_lossy(&shown);
        assert!(!shown.contains("de ad be ef"), "{shown}");
        assert!(shown.contains("Switch baudrate to 38400"), "{shown}");
    }

    /// A board that does not come back to its prompt keeps its rate, and the error
    /// quotes nothing it printed.
    #[test]
    fn a_board_that_does_not_stop_keeps_its_rate_and_its_bytes_stay_unquoted() {
        let mut steps = script![
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"b4000010: de ad be ef    ....\r\n".to_vec()),
        ];
        steps.extend((0..2).map(|_| SerialStep::Timeout));
        let mut uboot = UBoot::new(ScriptedSerial::new(steps)).with_reads(2);
        let result = pollster::block_on(uboot.restore_baud(38_400, &mut |_| {}));
        let Err(Error::Protocol(message)) = result else {
            panic!("{result:?}");
        };
        assert!(message.contains("left as it is"), "{message}");
        assert!(!message.contains("de ad"), "{message}");
        uboot.into_serial().assert_drained();
    }

    /// A partial capture is cut back to its last whole chunk, what it keeps is
    /// hashed for the board to vouch for, and it is left open where the capture
    /// writes on. One that already holds the whole range is kept whole, one longer
    /// than the range is refused, and a missing one is nothing to continue.
    #[test]
    fn a_partial_capture_is_cut_back_to_its_last_whole_chunk() {
        use std::io::Write;

        use crate::codec::sha256::Sha256;

        let dir = std::env::temp_dir().join(format!("pyrographer-resume-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let partial = dir.join("ram.bin.partial");
        let chunk = CAPTURE_CHUNK as usize;
        let bytes: Vec<u8> = (0..2 * chunk + 100)
            .map(|i| (i * 7 + i / 256) as u8)
            .collect();
        let len = bytes.len() as u64;

        // Stopped partway through the second chunk: cut back to the first.
        std::fs::write(&partial, &bytes[..chunk + 100]).expect("a partial file");
        let mut held = HeldCapture::open(&partial, len)
            .expect("the file is readable")
            .expect("a file to continue");
        assert_eq!(held.resume.held, CAPTURE_CHUNK);
        assert_eq!(held.resume.crc32, crc32(&bytes[..chunk]));
        let mut expected = Sha256::new();
        expected.update(&bytes[..chunk]);
        held.file.write_all(b"next").expect("a write at the end");
        drop(held.file);
        assert_eq!(held.hasher.finish(), expected.finish());
        let on_disk = std::fs::read(&partial).expect("the partial file");
        assert_eq!(on_disk.len(), chunk + 4, "written on after the held chunk");
        assert_eq!(&on_disk[..chunk], &bytes[..chunk]);
        assert_eq!(&on_disk[chunk..], b"next");

        // The whole range, its last chunk short: kept whole.
        std::fs::write(&partial, &bytes).expect("a whole partial file");
        let held = HeldCapture::open(&partial, len)
            .expect("the file is readable")
            .expect("a file to continue");
        assert_eq!(held.resume.held, len);
        drop(held);

        // Longer than the range: another capture's, and left as it was.
        assert!(matches!(
            HeldCapture::open(&partial, CAPTURE_CHUNK),
            Err(Error::InvalidRequest(_))
        ));
        assert_eq!(std::fs::read(&partial).expect("the partial file"), bytes);

        // No file: nothing to continue.
        std::fs::remove_file(&partial).expect("the partial file is removed");
        assert!(
            HeldCapture::open(&partial, len)
                .expect("a missing file is no error")
                .is_none()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A resume that holds nothing is a capture from the beginning, and asks the
    /// board nothing first.
    #[test]
    fn a_resume_that_holds_nothing_is_a_capture_from_the_beginning() {
        let ram = some_ram(0x20);
        let steps = script![
            typed("md.b 0x400 0x20"),
            answered(&md_lines(0x400, &ram)),
            typed("crc32 0x400 0x20"),
            answered(&crc_line(0x400, &ram)),
        ];
        let (result, written, _, serial) = resumed(steps, 0x400, 0x20, &[]);
        serial.assert_drained();
        let captured = result.expect("a capture from the beginning");
        assert_eq!(written, ram);
        assert_eq!(captured.held, 0);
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

    /// A line whose adapter knows its rate and refuses some, over a board that
    /// answers `setenv baudrate` as U-Boot does.
    struct RatedLine {
        rate: u32,
        refuses: u32,
        /// How many moves to `refuses` succeed before it is refused.
        allowed: u32,
        sent: Vec<u8>,
        answers: std::collections::VecDeque<Vec<u8>>,
    }

    impl Serial for RatedLine {
        async fn read_within(
            &mut self,
            buf: &mut [u8],
            deadline: std::time::Duration,
        ) -> Result<usize> {
            let Some(chunk) = self.answers.pop_front() else {
                return Err(Error::Timeout {
                    what: "serial read",
                    waited: deadline,
                });
            };
            let n = chunk.len().min(buf.len());
            buf[..n].copy_from_slice(&chunk[..n]);
            if n < chunk.len() {
                self.answers.push_front(chunk[n..].to_vec());
            }
            Ok(n)
        }

        async fn write_all(&mut self, data: &[u8]) -> Result<()> {
            self.sent.extend_from_slice(data);
            let typed = String::from_utf8_lossy(data).into_owned();
            if typed.starts_with("setenv baudrate") {
                self.answers.push_back(data.to_vec());
            } else if typed == "\r" && self.sent.windows(15).any(|w| w == b"setenv baudrate") {
                self.answers.push_back(
                    b"\r\n## Switch baudrate to 921600 bps and press ENTER ...\r\n".to_vec(),
                );
            }
            Ok(())
        }

        async fn set_baud(&mut self, baud: u32) -> Result<()> {
            if baud == self.refuses {
                if self.allowed == 0 {
                    return Err(Error::Transport(format!("{baud} is not a rate it has")));
                }
                self.allowed -= 1;
            }
            self.rate = baud;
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

        fn baud(&self) -> Option<u32> {
            Some(self.rate)
        }
    }

    /// An adapter that cannot run at the new rate is found before the board is
    /// asked to switch, and nothing is typed. One that fails only once the board
    /// has moved is reported with the rate to open the port at.
    #[test]
    fn a_rate_this_end_cannot_run_at_never_strands_the_board() {
        let line = RatedLine {
            rate: 38_400,
            refuses: 921_600,
            allowed: 0,
            sent: Vec::new(),
            answers: std::collections::VecDeque::new(),
        };
        let mut uboot = UBoot::new(line);
        let error = pollster::block_on(uboot.switch_baud(921_600, &mut |_| {}, &Cancel::new()))
            .expect_err("the adapter refuses it");
        assert!(matches!(error, Error::InvalidRequest(_)), "{error}");
        assert!(error.to_string().contains("not asked to switch"), "{error}");
        let line = uboot.into_serial();
        assert!(line.sent.is_empty(), "nothing was typed");
        assert_eq!(line.rate, 38_400, "and this end is back at its rate");

        // The trial passes, and the adapter fails once the board has moved.
        let line = RatedLine {
            rate: 38_400,
            refuses: 921_600,
            allowed: 1,
            sent: Vec::new(),
            answers: std::collections::VecDeque::new(),
        };
        let mut uboot = UBoot::new(line);
        let error = pollster::block_on(uboot.switch_baud(921_600, &mut |_| {}, &Cancel::new()))
            .expect_err("the adapter fails after the board moved");
        assert!(error.to_string().contains("at 921600 baud"), "{error}");
        assert!(error.to_string().contains("power-cycle"), "{error}");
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

    /// The vendor `flash write` on a W1700K's stock loader prints its dots and then
    /// the prompt, with no line break between (log D).
    #[test]
    fn a_prompt_after_a_row_of_dots_ends_the_command() {
        let steps = script![
            typed("flash write 0x600000 0x100000 0x89000000"),
            SerialStep::Rx(
                b"\nwrite: src=0x89000000, len=0x100000, dst=0x600000\r\n.............ECNT> "
                    .to_vec()
            ),
            typed("flash erase 0x600000 0x40000"),
            SerialStep::Rx(b"\nerase: addr=0x600000, len=0x40000\r\nECNT> ".to_vec()),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps)).with_prompt("ECNT> ");
        let output = pollster::block_on(uboot.run_dotted(
            "flash write 0x600000 0x100000 0x89000000",
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("it ran");
        assert_eq!(
            output,
            b"write: src=0x89000000, len=0x100000, dst=0x600000\r\n.............".as_slice()
        );
        // A prompt at the start of a line ends it too.
        let output = pollster::block_on(uboot.run_dotted(
            "flash erase 0x600000 0x40000",
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("it ran");
        assert_eq!(output, b"erase: addr=0x600000, len=0x40000".as_slice());
    }

    #[test]
    fn a_board_without_loady_says_so_and_stays_at_its_prompt() {
        let steps = script![
            typed("loady 0x81800000"),
            answered("Unknown command 'loady' - try 'help'\r\n"),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let error = pollster::block_on(uboot.load_ymodem(
            0x8180_0000,
            "f.bin",
            b"data",
            &mut |_| {},
            &mut |_| {},
            &mut |_| {},
            &Cancel::new(),
        ))
        .unwrap_err();
        let Error::Protocol(message) = error else {
            panic!("{error:?}");
        };
        assert!(message.contains("Unknown command 'loady'"), "{message}");
    }

    /// A receiver that cancels leaves U-Boot reading blocks. The driver ends the
    /// transfer and finds the prompt, so the next command is read as one.
    #[test]
    fn a_failed_load_ends_the_transfer_and_finds_the_prompt() {
        let header = xmodem::ymodem_header(&xmodem::ymodem_name("f.bin"), 4);
        let steps = script![
            typed("loady 0x81800000"),
            SerialStep::Rx(
                b"\r\n## Ready for binary (ymodem) download to 0x81800000 at 115200 bps...\r\nC"
                    .to_vec()
            ),
            SerialStep::ExpectTx(header),
            SerialStep::Rx(vec![xmodem::CAN, xmodem::CAN]),
            SerialStep::ExpectTx(vec![xmodem::CAN; 5]),
            SerialStep::ExpectTx(INTERRUPT.to_vec()),
            SerialStep::Rx(b"\r\n## Binary (ymodem) download aborted\r\n=> ".to_vec()),
            typed("version"),
            answered("U-Boot 2026.10\r\n"),
        ];
        let mut uboot = UBoot::new(ScriptedSerial::new(steps));
        let error = pollster::block_on(uboot.load_ymodem(
            0x8180_0000,
            "f.bin",
            b"data",
            &mut |_| {},
            &mut |_| {},
            &mut |_| {},
            &Cancel::new(),
        ))
        .unwrap_err();
        assert!(matches!(error, Error::Protocol(_)), "{error:?}");
        let output = pollster::block_on(uboot.run("version", &mut |_| {}, &Cancel::new()))
            .expect("the board is at its prompt again");
        assert_eq!(output, b"U-Boot 2026.10");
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
