//! The bootstrap that RAM-boots a MediaTek board into U-Boot over its debug UART,
//! writing nothing.
//!
//! A MediaTek BootROM listens on the debug UART for a handshake for a moment after
//! power-on, whatever boot medium the board's straps select. A host that answers in
//! time loads TF-A's BL2 into SRAM and runs it. A BL2 built for a RAM boot with
//! UART download then takes the FIP, which holds BL31 and U-Boot, over the same
//! line. U-Boot comes up in DRAM, and pyrographer writes nothing to the board's
//! storage. This is the counterpart of the StarFive RAM boot in
//! [`starfive`](super::starfive), for a board whose BootROM speaks MediaTek's
//! protocol rather than XMODEM.
//!
//! U-Boot itself can write. OpenWrt's eMMC build for the BPI-R3 saves its
//! default environment to the eMMC when it finds none there, before it reads a
//! key. Its boot delay is zero, so its first menu entry runs at once, and that
//! entry saves the environment. **\[DOC\]**
//!
//! [`uart_boot`] carries out the whole of it, and leaves U-Boot stopped at its
//! prompt, where [`uboot`](crate::uboot) takes over on the same port.
//!
//! # The sequence
//!
//! 1. Probe for the BootROM's handshake until it answers. The person powers the
//!    board on after the probing starts.
//! 2. Ask the BootROM what chip it is, and whether it requires a signed agent.
//!    Refuse a chip other than the one named, and a BootROM that requires one.
//! 3. Move the line to the BL2 rate, send BL2, and compare the BootROM's checksum
//!    over what it received with the file's. Move the line back, and jump to BL2 in
//!    AArch64.
//! 4. Wait for BL2's UART download to start, reach it, check its version, and move
//!    the line to the FIP rate.
//! 5. Send the FIP in packets, each checked by BL2, and tell BL2 to run it. Read
//!    BL2's account of how much it received.
//! 6. Move the line back to the console's rate, wait for U-Boot, and stop its
//!    autoboot.
//!
//! The byte layouts are the sans-I/O codecs [`codec::mtk_brom`] and
//! [`codec::mtk_uartdl`]. Each says what its facts rest on.
//!
//! # The handshake's window
//!
//! The BootROM listens briefly, so the probe resends its first byte every
//! [`PROBE_WAIT`], through [`Serial::read_within`]. A one-second read would let the
//! window pass between two probes. Until the BootROM answers, the probe sends
//! nothing but that first byte, `0xa0`. The second byte is a line feed, and goes out
//! only after the BootROM's answer. The probe stops, rather than keep sending, at a
//! far end that is plainly not a BootROM. That is a console that echoes what it is
//! sent, or a board whose boot log shows it booted from its storage.
//!
//! # Hardware verification
//!
//! No MediaTek board has run this bootstrap. A scripted serial pins every exchange
//! against the receivers' behavior. The BL2 half is read from MediaTek's
//! BSD-licensed receiver. The BootROM half is **\[COMMUNITY\]**, and its checksum
//! agrees with a public MT7986 log. It is **\[UNVERIFIED\]** until a board's wire
//! log settles it.
//!
//! [`codec::mtk_brom`]: crate::codec::mtk_brom
//! [`codec::mtk_uartdl`]: crate::codec::mtk_uartdl

use std::time::Duration;

use crate::codec::console::{Console, Pattern, text};
use crate::codec::mtk_brom::{self, Identity, TargetConfig};
use crate::codec::mtk_uartdl::{self, PacketHeader, Received, Verdict};
use crate::console::{self, ConsoleSink, Patience};
use crate::progress::{Cancel, Progress, ProgressSink};
use crate::recovery::FIT_MAGIC;
use crate::transport::Serial;
use crate::uboot::{AUTOBOOT_BANNER, UBoot};
use crate::{Error, Result};

/// A MediaTek chip a RAM boot knows the facts of.
///
/// A value of this type names where BL2 loads, how large BL2 can be, and the
/// console's rate. Each comes from TF-A's platform source for the chip **\[DOC\]**.
/// It also holds the hardware code the chip's BootROM answers with. The boot
/// compares that code before it sends anything. [`Chip::parse`] is the only way to
/// get one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chip {
    /// The canonical name: `"mt7986"`.
    name: &'static str,
    /// The hardware code the chip's BootROM answers with.
    hw_code: u16,
    /// Where BL2 is loaded and run: TF-A's `BL2_BASE`.
    bl2_address: u32,
    /// How many bytes of SRAM BL2 runs in: `BL2_LIMIT` less `BL2_BASE`.
    bl2_limit: usize,
    /// The rate the console runs at once BL2 and BL31 set it up: TF-A's
    /// `UART_BAUDRATE`.
    console_baud: u32,
}

/// Every chip a RAM boot knows.
const CHIPS: &[Chip] = &[
    // TF-A `plat/mediatek/mt7986`: BL2_BASE 0x201000 and BL2_LIMIT 0x280000 in
    // `bl2.mk` and `platform_def.h`, UART_BAUDRATE 115200 in `mt7986_def.h`. The
    // hardware code is a public BPI-R3 log's, and TF-A's SOC_CHIP_ID agrees.
    // **[COMMUNITY]** until a board answers pyrographer.
    Chip {
        name: "mt7986",
        hw_code: 0x7986,
        bl2_address: 0x20_1000,
        bl2_limit: 0x28_0000 - 0x20_1000,
        console_baud: 115_200,
    },
];

impl Chip {
    /// Look a chip up by name: `"mt7986"`, `"MT7986"`, and the package variants
    /// `"mt7986a"` and `"mt7986b"` all name the same entry.
    ///
    /// A name with no entry returns [`Error::InvalidRequest`], naming the chips
    /// there are.
    pub fn parse(name: &str) -> Result<Chip> {
        let wanted = name.trim().to_ascii_lowercase();
        CHIPS
            .iter()
            .copied()
            .find(|chip| {
                wanted
                    .strip_prefix(chip.name)
                    .is_some_and(|variant| matches!(variant, "" | "a" | "b"))
            })
            .ok_or_else(|| {
                Error::InvalidRequest(format!(
                    "no MediaTek chip named '{name}' is known to the RAM boot. Known: {}",
                    Chip::names()
                ))
            })
    }

    /// Every known chip, for a front-end that offers a choice of them.
    pub fn all() -> &'static [Chip] {
        CHIPS
    }

    /// Every known chip's name, comma-separated, for a message.
    pub fn names() -> String {
        CHIPS
            .iter()
            .map(|chip| chip.name)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The canonical name: `"mt7986"`.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The hardware code the chip's BootROM answers with.
    pub fn hw_code(&self) -> u16 {
        self.hw_code
    }

    /// Where BL2 is loaded and run.
    pub fn bl2_address(&self) -> u32 {
        self.bl2_address
    }

    /// How many bytes of SRAM BL2 runs in.
    pub fn bl2_limit(&self) -> usize {
        self.bl2_limit
    }

    /// The rate the console runs at: before the boot, between the two transfers,
    /// and once U-Boot is up. The line is opened at this rate.
    pub fn console_baud(&self) -> u32 {
        self.console_baud
    }
}

/// The rate the BootROM takes BL2 at by default. mtk_uartboot's default, which a
/// public MT7986 log ran at. **\[COMMUNITY\]**
pub const BL2_BAUD: u32 = 460_800;

/// The rate BL2 takes the FIP at by default. mtk_uartboot's default, which the
/// same log ran at. **\[COMMUNITY\]**
pub const FIP_BAUD: u32 = 921_600;

/// The rates the two transfers run at.
///
/// An adapter that cannot run one of them, or a line that cannot carry it cleanly,
/// can be given a lower one. A rate equal to the console's is no change, and the
/// boot asks for none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rates {
    /// The rate the BootROM takes BL2 at.
    pub bl2: u32,
    /// The rate BL2 takes the FIP at.
    pub fip: u32,
}

impl Default for Rates {
    fn default() -> Self {
        Rates {
            bl2: BL2_BAUD,
            fip: FIP_BAUD,
        }
    }
}

/// The two files a RAM boot sends, borrowed for the length of the call, and the
/// chip and rates it sends them for.
#[derive(Debug, Clone, Copy)]
pub struct UartBootRequest<'a> {
    /// The chip the board carries.
    pub chip: Chip,
    /// BL2: the raw `bl2.bin` of a TF-A built with `BOOT_DEVICE=ram` and
    /// `RAM_BOOT_UART_DL=1`.
    pub bl2: &'a [u8],
    /// The FIP that holds BL31 and U-Boot, such as OpenWrt's
    /// `*-bl31-uboot.fip`.
    pub fip: &'a [u8],
    /// The rates the two transfers run at.
    pub rates: Rates,
}

/// What a RAM boot would send, worked out before anything is.
///
/// It needs no confirmation, because pyrographer writes nothing. A front-end uses it
/// to say what is about to be sent. Making it refuses a file that is not what it was
/// given as, before the board is powered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UartBootPlan {
    /// The chip the boot is for.
    pub chip: Chip,
    /// How many bytes of BL2 the BootROM is sent.
    pub bl2_bytes: u64,
    /// The checksum the BootROM has to answer for BL2 to run.
    pub bl2_checksum: u16,
    /// How many bytes of FIP BL2 is sent.
    pub fip_bytes: u64,
    /// The rates the two transfers run at.
    pub rates: Rates,
}

/// Check a RAM boot's two files, and say what would be sent.
///
/// It is pure. It refuses, each with a sentence that says why:
///
/// - A BL2 that is empty, of odd length, or larger than the chip's SRAM
/// - A BL2 that starts with a BootROM boot header, which is a BL2 for a flash
///   medium, such as OpenWrt's `*-preloader.bin`
/// - A BL2 that is a FIP or a FIT image, the shapes of the other payloads
/// - A FIP that does not start with a FIP's table of contents, or that is larger
///   than BL2's 4 MiB buffer
/// - A rate of zero
pub fn plan_uart_boot(request: &UartBootRequest<'_>) -> Result<UartBootPlan> {
    let chip = request.chip;
    let bl2 = request.bl2;
    let refuse = |what: &str, why: String| Err(Error::InvalidRequest(format!("{what}: {why}")));

    if bl2.is_empty() {
        return refuse("BL2 file", "it is empty".to_string());
    }
    if let Some(header) = mtk_brom::boot_header(bl2) {
        return refuse(
            "BL2 file",
            format!(
                "it starts with {header}, so it is a BL2 for a flash medium, such as OpenWrt's \
                 *-preloader.bin. A RAM boot runs BL2 from SRAM, and needs the raw bl2.bin of a \
                 BL2 built with BOOT_DEVICE=ram and RAM_BOOT_UART_DL=1"
            ),
        );
    }
    if mtk_uartdl::is_fip(bl2) {
        return refuse(
            "BL2 file",
            "it is a FIP. The BL2 and the FIP may have been given in each other's place"
                .to_string(),
        );
    }
    if bl2.starts_with(&FIT_MAGIC) {
        return refuse(
            "BL2 file",
            "it is a FIT image, the shape of a U-Boot payload, not a BL2".to_string(),
        );
    }
    if !bl2.len().is_multiple_of(2) {
        return refuse(
            "BL2 file",
            format!(
                "it is {} bytes, an odd length. The BootROM checks what it receives as 16-bit \
                 words, and an AArch64 BL2 is always a whole number of them",
                bl2.len()
            ),
        );
    }
    if bl2.len() > chip.bl2_limit {
        return refuse(
            "BL2 file",
            format!(
                "it is {} bytes, and BL2 runs in {} bytes of the {}'s SRAM, from {:#x}",
                bl2.len(),
                chip.bl2_limit,
                chip.name,
                chip.bl2_address
            ),
        );
    }

    let fip = request.fip;
    if !mtk_uartdl::is_fip(fip) {
        return refuse(
            "FIP file",
            format!(
                "it does not start with a FIP's table of contents ({:#010x}), so it is not a \
                 FIP. OpenWrt's is the *-bl31-uboot.fip for the board",
                mtk_uartdl::FIP_MAGIC
            ),
        );
    }
    if fip.len() > mtk_uartdl::BUFFER_SIZE {
        return refuse(
            "FIP file",
            format!(
                "it is {} bytes, and BL2 receives at most {} bytes into its buffer",
                fip.len(),
                mtk_uartdl::BUFFER_SIZE
            ),
        );
    }

    if request.rates.bl2 == 0 || request.rates.fip == 0 {
        return Err(Error::InvalidRequest(
            "a transfer rate of 0 baud cannot be run".to_string(),
        ));
    }

    Ok(UartBootPlan {
        chip,
        bl2_bytes: bl2.len() as u64,
        bl2_checksum: mtk_brom::checksum(bl2),
        fip_bytes: fip.len() as u64,
        rates: request.rates,
    })
}

/// Who moved the line to a new rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateChange {
    /// The BootROM agreed to it, for BL2 or back to the console's rate.
    BootRom,
    /// BL2 agreed to it, for the FIP.
    Bl2,
    /// The host moved back to the console's rate after the FIP, where BL31 and
    /// U-Boot speak.
    Console,
}

/// Something the RAM boot did, or heard from the board, outside its progress.
///
/// It is the MediaTek counterpart of [`ModemEvent`](crate::modem::ModemEvent). A
/// front-end shows it as a line of a transfer log, through its `Display`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// The BootROM answered the handshake.
    BootRomAnswered,
    /// What the BootROM says the chip is.
    Identified(Identity),
    /// What the BootROM requires before it runs an agent.
    Configured(TargetConfig),
    /// The line moved to a new rate.
    Rate {
        /// Who moved it.
        by: RateChange,
        /// The new rate.
        baud: u32,
    },
    /// BL2 is in SRAM, and the BootROM's checksum over it equals the file's.
    Bl2Loaded {
        /// How many bytes.
        bytes: u64,
        /// Where.
        address: u32,
        /// The checksum both sides computed.
        checksum: u16,
    },
    /// The BootROM jumped to BL2 in AArch64.
    Jumped {
        /// Where.
        address: u32,
    },
    /// BL2's UART download answered the handshake, at this version.
    Bl2Answered {
        /// The receiver's version.
        version: u8,
    },
    /// A FIP packet went out. `resend` is 0 the first time, and counts the resends
    /// after.
    PacketSent {
        /// Which packet, counting from 0.
        index: u32,
        /// How many bytes it carries.
        len: u16,
        /// Which resend this is.
        resend: u32,
    },
    /// BL2 kept the packet.
    PacketAccepted {
        /// Which packet.
        index: u32,
    },
    /// BL2 computed another checksum, and dropped the packet.
    PacketCorrupt {
        /// Which packet.
        index: u32,
        /// The checksum the header carried.
        sent: u16,
        /// The checksum BL2 computed.
        computed: u16,
    },
    /// BL2 has the whole FIP, and is running it.
    FipReceived(Received),
}

impl std::fmt::Display for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Event::BootRomAnswered => write!(f, "the BootROM answered the handshake"),
            Event::Identified(identity) => write!(f, "the BootROM reports {identity}"),
            Event::Configured(config) => write!(f, "the BootROM reports {config}"),
            Event::Rate {
                by: RateChange::BootRom,
                baud,
            } => write!(f, "the BootROM moved the line to {baud} baud"),
            Event::Rate {
                by: RateChange::Bl2,
                baud,
            } => write!(f, "BL2 moved the line to {baud} baud"),
            Event::Rate {
                by: RateChange::Console,
                baud,
            } => write!(f, "the line is back at {baud} baud, the console's rate"),
            Event::Bl2Loaded {
                bytes,
                address,
                checksum,
            } => write!(
                f,
                "BL2 loaded: {bytes} bytes at {address:#x}, and the BootROM's checksum \
                 {checksum:#06x} matches the file's"
            ),
            Event::Jumped { address } => {
                write!(f, "the BootROM jumped to {address:#x} in AArch64")
            }
            Event::Bl2Answered { version } => {
                write!(f, "BL2's UART download answered, version {version:#04x}")
            }
            Event::PacketSent {
                index,
                len,
                resend: 0,
            } => write!(f, "sent FIP packet {index} ({len} bytes)"),
            Event::PacketSent { index, len, resend } => write!(
                f,
                "sent FIP packet {index} ({len} bytes) again, resend {resend}"
            ),
            Event::PacketAccepted { index } => write!(f, "FIP packet {index} accepted"),
            Event::PacketCorrupt {
                index,
                sent,
                computed,
            } => write!(
                f,
                "FIP packet {index} arrived corrupt: BL2 computed {computed:#06x}, where \
                 {sent:#06x} was sent"
            ),
            Event::FipReceived(received) => write!(
                f,
                "BL2 has the FIP: {} bytes at {:#x}",
                received.len, received.address
            ),
        }
    }
}

/// Where a RAM boot reports its [`Event`]s.
///
/// It is a plain closure, the same idiom as [`ProgressSink`]. Pass `&mut |_| {}` to
/// ignore them.
pub type EventSink<'a> = &'a mut dyn FnMut(Event);

/// What a RAM boot that ran to the end found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Booted {
    /// What the BootROM said the chip is.
    pub identity: Identity,
}

/// How long the probe waits for the BootROM's answer to one handshake byte.
///
/// It is longer than the 16 ms an FTDI adapter holds a lone received byte before it
/// passes the byte on. That is the adapter's default latency timer **\[DOC\]**,
/// in FTDI's AN232B-04. It is also short enough to probe about fifteen times in the
/// BootROM's window, which mtkclient puts at about 0.3 s **\[COMMUNITY\]**. The
/// value is chosen by reasoning. **\[WEAK\]**
pub const PROBE_WAIT: Duration = Duration::from_millis(20);

/// How many first bytes the probe sends before it gives up: a minute, on a silent
/// line, for a person to power the board on. **\[WEAK\]**
const PROBES: u32 = 3000;

/// How many echoed first bytes mean a console is running on the line, rather than
/// noise.
const ECHOES: u32 = 3;

/// Text that means the board booted from its storage, so the BootROM's window
/// passed: the BootROM's own last line **\[COMMUNITY\]**, TF-A's log prefix, and
/// U-Boot's banner.
const BOOTED: [&[u8]; 3] = [b"Jump to BL", b"NOTICE:", b"U-Boot "];

/// How many reads in a row an answer the protocol owes can take to arrive.
/// **\[WEAK\]**
const ANSWER_READS: u32 = 5;

/// How many reads drain the line after the handshake or a rate change.
const DRAIN_READS: u32 = 16;

/// How many bytes go to the line in one write, so that progress and cancellation
/// are checked as a transfer runs, and no write outlasts a transport's deadline.
const WRITE_CHUNK: usize = 4096;

/// How many bytes of FIP go in one packet. **\[WEAK\]**
const PACKET: usize = 16 * 1024;

/// How many times a corrupt packet is resent before the transfer gives up.
const RESENDS: u32 = 5;

/// How many times the probe starts BL2's handshake over before it gives up.
const BL2_HANDSHAKES: u32 = 10;

/// How long to wait for BL2 to set up DRAM and start its UART download.
const BL2_START: Patience = Patience {
    silent_reads: 30,
    max_bytes: 64 * 1024,
    total_silent_reads: None,
};

/// How long to wait for the rest of a line BL2 is printing.
const LINE: Patience = Patience {
    silent_reads: 5,
    max_bytes: 256,
    total_silent_reads: None,
};

/// How long to wait for U-Boot to come up after the FIP. BL31 and U-Boot both print
/// banners on the way.
const UBOOT_START: Patience = Patience {
    silent_reads: 30,
    max_bytes: 256 * 1024,
    total_silent_reads: None,
};

/// What TF-A prints when it stops on an error.
const TF_A_ERROR: &[u8] = b"ERROR:";

/// What U-Boot prints when it stops on a fatal error.
const UBOOT_GAVE_UP: &[u8] = b"### ERROR ### Please RESET the board ###";

/// The far end the boot is speaking to at a step, for a message.
#[derive(Debug, Clone, Copy)]
enum Party {
    BootRom,
    Bl2,
}

impl std::fmt::Display for Party {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Party::BootRom => write!(f, "the BootROM"),
            Party::Bl2 => write!(f, "BL2"),
        }
    }
}

/// RAM-boot U-Boot over `serial`, and leave it at its prompt.
///
/// The line must be open at the chip's [`console_baud`](Chip::console_baud), and
/// the board powered off. The BootROM listens only for a moment after power-on, so
/// the person powers the board on once this has started. `prompt` is the prompt the
/// U-Boot in the FIP presents. Progress is reported per transfer, and the protocol's
/// steps go to `events`. What the board prints outside a transfer goes to `sink` as
/// it arrives. [`cancel`](Cancel) is checked between probes, between writes and
/// between waits.
///
/// Nothing is written to the board's storage. On success the line can be handed to
/// [`UBoot`].
pub async fn uart_boot<S: Serial>(
    serial: &mut S,
    request: &UartBootRequest<'_>,
    prompt: &str,
    progress: ProgressSink<'_>,
    events: EventSink<'_>,
    sink: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<Booted> {
    let plan = plan_uart_boot(request)?;
    let chip = request.chip;
    let console_baud = chip.console_baud;
    let mut console = Console::new();

    reach_bootrom(&mut *serial, &mut console, sink, cancel).await?;
    events(Event::BootRomAnswered);

    let identity = identify(&mut *serial, cancel).await?;
    events(Event::Identified(identity));
    if identity.hw_code != chip.hw_code {
        return Err(Error::Protocol(format!(
            "the BootROM answers hardware code {:#06x}, and an {} answers {:#06x}. BL2's load \
             address and limits are the {}'s, so nothing was sent. Check which chip the board \
             carries",
            identity.hw_code,
            chip.name.to_ascii_uppercase(),
            chip.hw_code,
            chip.name.to_ascii_uppercase()
        )));
    }

    let config = target_config(&mut *serial, cancel).await?;
    events(Event::Configured(config));
    if let Some(refusal) = config.refusal() {
        return Err(Error::Protocol(refusal));
    }

    if plan.rates.bl2 != console_baud {
        bootrom_rate(&mut *serial, plan.rates.bl2, events, cancel).await?;
    }
    send_bl2(&mut *serial, request, &plan, progress, cancel).await?;
    events(Event::Bl2Loaded {
        bytes: plan.bl2_bytes,
        address: chip.bl2_address,
        checksum: plan.bl2_checksum,
    });
    if plan.rates.bl2 != console_baud {
        bootrom_rate(&mut *serial, console_baud, events, cancel).await?;
    }
    jump(&mut *serial, chip.bl2_address, cancel).await?;
    events(Event::Jumped {
        address: chip.bl2_address,
    });

    await_bl2(&mut *serial, &mut console, sink, cancel).await?;
    reach_bl2(&mut *serial, cancel).await?;
    let version = bl2_version(&mut *serial, cancel).await?;
    events(Event::Bl2Answered { version });
    if plan.rates.fip != console_baud {
        bl2_rate(&mut *serial, plan.rates.fip, events, cancel).await?;
    }
    send_fip(
        &mut *serial,
        request.fip,
        plan.rates.fip,
        progress,
        events,
        cancel,
    )
    .await?;

    echoed(
        &mut *serial,
        &[mtk_uartdl::GO],
        Party::Bl2,
        "the go command",
        cancel,
    )
    .await?;
    let received = fip_received(&mut *serial, &mut console, sink, cancel).await?;
    if received.len != plan.fip_bytes {
        return Err(Error::Protocol(format!(
            "BL2 says it received {} bytes of FIP, and {} were sent",
            received.len, plan.fip_bytes
        )));
    }
    events(Event::FipReceived(received));

    if plan.rates.fip != console_baud {
        serial.set_baud(console_baud).await?;
        events(Event::Rate {
            by: RateChange::Console,
            baud: console_baud,
        });
    }

    await_uboot(&mut *serial, &mut console, prompt, sink, cancel).await?;
    UBoot::new(&mut *serial)
        .with_prompt(prompt)
        .interrupt_autoboot(sink, cancel)
        .await?;
    Ok(Booted { identity })
}

/// Whether `bytes` leaves the far end partway through a line of text, given
/// whether it was before. A byte that is not text, such as the zero of a
/// power-on glitch, changes nothing.
fn within_a_line(bytes: &[u8], before: bool) -> bool {
    bytes
        .iter()
        .rev()
        .find(|&&b| matches!(b, b'\r' | b'\n' | 0x20..=0x7e))
        .map_or(before, |&b| !matches!(b, b'\r' | b'\n'))
}

/// Probe for the BootROM's handshake until it answers, and drain the line.
///
/// It sends the first handshake byte every [`PROBE_WAIT`] until the BootROM answers
/// it, and the next byte only once it has. A read that brings text and ends with the
/// answer counts as the answer, and the text goes to `sink`. A far end that echoes
/// the probe, and a board whose boot log shows it booted from its storage, stop the
/// probe, as the module documentation says.
async fn reach_bootrom<S: Serial>(
    serial: &mut S,
    console: &mut Console,
    sink: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    let booted: Vec<Pattern<'_>> = BOOTED.iter().map(|b| Pattern::anywhere(b)).collect();
    let longest = BOOTED.iter().map(|b| b.len()).max().unwrap_or(1) as u64;
    let mut buf = [0u8; 64];
    let mut step = 0;
    let mut probes = 0;
    let mut echoes = 0;
    let mut noise: u64 = 0;
    // Whether every byte that was not an answer was a zero. An adapter that read
    // the board's power going off delivers that, and then nothing.
    let mut zeros_only = true;
    // Whether the far end is partway through a line of text, since the line was
    // last quiet.
    let mut mid_line = false;

    while step < mtk_brom::HANDSHAKE.len() {
        if cancel.is_canceled() {
            return Err(Error::Canceled);
        }
        if step == 0 {
            if probes == PROBES {
                let stray = match noise {
                    0 => String::new(),
                    1 if zeros_only => " (one 0x00 arrived, and then nothing)".to_string(),
                    1 => " (one byte arrived that was not an answer)".to_string(),
                    n => format!(" ({n} bytes arrived that were not an answer)"),
                };
                let adapter = if noise == 1 && zeros_only {
                    " A lone 0x00 followed by silence is what an FTDI FT232R adapter reads \
                     when the board loses power while the port is open. The adapter then \
                     receives nothing until the port is opened again. Starting again opens it \
                     again, so start with the board already off. A 10 kOhm pull-up on the \
                     adapter's RX line also prevents it."
                } else {
                    ""
                };
                return Err(Error::Protocol(format!(
                    "the BootROM did not answer the handshake{stray}. It listens only for a \
                     moment after power-on: power the board off, start again, and then power it \
                     on.{adapter} Check that the adapter's TX goes to the board's RX and its RX \
                     to the board's TX, and that the grounds are joined"
                )));
            }
            probes += 1;
        }

        let sent = mtk_brom::HANDSHAKE[step];
        serial.write_all(&[sent]).await?;
        let got = match serial.read_within(&mut buf, PROBE_WAIT).await {
            Ok(n) => &buf[..n],
            Err(Error::Timeout { .. }) => {
                step = 0;
                mid_line = false;
                continue;
            }
            Err(other) => return Err(other),
        };

        // A read that ends with the answer is the answer, and what came before it is
        // the board's own text. Anything else is not the answer.
        //
        // At the first byte, the answer is an underscore, and a boot log can print
        // one. The next byte sent is a line feed, which a booting loader or a
        // running Linux reads as Enter. The BootROM prints lines of its own before
        // it answers, and ends each one. So an underscore partway through a line is
        // the log's, and not an answer.
        let (answered, text) = match got.split_last() {
            Some((&last, before))
                if last == mtk_brom::answer(sent)
                    && !(step == 0 && within_a_line(before, mid_line)) =>
            {
                (true, before)
            }
            _ => (false, got),
        };

        // At the first byte, what arrives besides an answer is the board's own, and is
        // looked at before anything more is sent. At a later byte, it is a late answer
        // to an earlier probe, and is dropped.
        if step == 0 {
            if !answered && !got.is_empty() && got.iter().all(|&b| b == sent) {
                echoes += 1;
                if echoes == ECHOES {
                    return Err(Error::Protocol(
                        "the far end sends back what it is sent, so a console is running on \
                         this line, not the BootROM. Power the board off, start again, and then \
                         power it on"
                            .to_string(),
                    ));
                }
            } else if !text.is_empty() {
                mid_line = within_a_line(text, mid_line);
                noise += text.len() as u64;
                zeros_only &= text.iter().all(|&b| b == 0);
                let from = console.stream_len().saturating_sub(longest - 1);
                sink(text);
                console.push(text);
                if console.find_from(&booted, from).is_some() {
                    return Err(Error::Protocol(format!(
                        "the board booted from its storage before the BootROM answered, so its \
                         window has passed. Power the board off, start again, and then power it \
                         on. Recent console output:\n{}",
                        console.tail_text()
                    )));
                }
            }
        }
        if answered {
            step += 1;
            continue;
        }
        step = 0;
    }

    // A late answer to a probe the BootROM answered twice would be read as the next
    // command's echo. Nothing else is owed, so whatever arrives now is dropped.
    quiet_line(&mut *serial).await?;
    console.skip_to_end();
    Ok(())
}

/// Read and drop what arrives until the line is quiet for [`PROBE_WAIT`].
///
/// Nothing is owed where this is called, so a byte that arrives is stale. After the
/// handshake it is a second answer to a probe, and after a rate change it is the
/// glitch of the far end's UART moving to its new clock. Read as the next
/// command's echo, either would fail that command.
async fn quiet_line<S: Serial>(serial: &mut S) -> Result<()> {
    let mut buf = [0u8; 64];
    for _ in 0..DRAIN_READS {
        match serial.read_within(&mut buf, PROBE_WAIT).await {
            Ok(_) => continue,
            Err(Error::Timeout { .. }) => break,
            Err(other) => return Err(other),
        }
    }
    Ok(())
}

/// Ask the BootROM what chip it is.
async fn identify<S: Serial>(serial: &mut S, cancel: &Cancel) -> Result<Identity> {
    let what = "the hardware code request";
    echoed(
        &mut *serial,
        &[mtk_brom::GET_HW_CODE],
        Party::BootRom,
        what,
        cancel,
    )
    .await?;
    let mut code = [0u8; mtk_brom::HW_CODE_ANSWER];
    take(&mut *serial, &mut code, Party::BootRom, what, cancel).await?;

    let what = "the version request";
    echoed(
        &mut *serial,
        &[mtk_brom::GET_VERSIONS],
        Party::BootRom,
        what,
        cancel,
    )
    .await?;
    let mut versions = [0u8; mtk_brom::VERSIONS_ANSWER];
    take(&mut *serial, &mut versions, Party::BootRom, what, cancel).await?;

    Identity::parse(&code, &versions)
}

/// Ask the BootROM what it requires before it runs an agent.
async fn target_config<S: Serial>(serial: &mut S, cancel: &Cancel) -> Result<TargetConfig> {
    let what = "the target config request";
    echoed(
        &mut *serial,
        &[mtk_brom::GET_TARGET_CONFIG],
        Party::BootRom,
        what,
        cancel,
    )
    .await?;
    let mut answer = [0u8; mtk_brom::TARGET_CONFIG_ANSWER];
    take(&mut *serial, &mut answer, Party::BootRom, what, cancel).await?;
    TargetConfig::parse(&answer)
}

/// Move the line to `baud`, by agreement with the BootROM.
async fn bootrom_rate<S: Serial>(
    serial: &mut S,
    baud: u32,
    events: EventSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    let what = format!("the request to move to {baud} baud");
    echoed(
        &mut *serial,
        &[mtk_brom::SET_BAUD],
        Party::BootRom,
        &what,
        cancel,
    )
    .await?;
    echoed(
        &mut *serial,
        &baud.to_be_bytes(),
        Party::BootRom,
        &what,
        cancel,
    )
    .await?;
    let status = take_status(&mut *serial, Party::BootRom, &what, cancel).await?;
    mtk_brom::check_status(&format!("a move to {baud} baud"), status)?;
    serial.set_baud(baud).await?;
    quiet_line(&mut *serial).await?;
    events(Event::Rate {
        by: RateChange::BootRom,
        baud,
    });
    Ok(())
}

/// Send BL2 to the BootROM, and compare the BootROM's checksum with the file's.
async fn send_bl2<S: Serial>(
    serial: &mut S,
    request: &UartBootRequest<'_>,
    plan: &UartBootPlan,
    progress: ProgressSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    let what = "the request to load BL2";
    let address = request.chip.bl2_address;
    echoed(
        &mut *serial,
        &[mtk_brom::SEND_DA],
        Party::BootRom,
        what,
        cancel,
    )
    .await?;
    echoed(
        &mut *serial,
        &address.to_be_bytes(),
        Party::BootRom,
        what,
        cancel,
    )
    .await?;
    let len = request.bl2.len() as u32;
    echoed(
        &mut *serial,
        &len.to_be_bytes(),
        Party::BootRom,
        what,
        cancel,
    )
    .await?;
    // No signature follows the agent.
    echoed(
        &mut *serial,
        &0u32.to_be_bytes(),
        Party::BootRom,
        what,
        cancel,
    )
    .await?;
    let status = take_status(&mut *serial, Party::BootRom, what, cancel).await?;
    mtk_brom::check_status("the BL2 it was offered", status)?;

    let total_bytes = plan.bl2_bytes;
    progress(Progress::Started { total_bytes });
    let mut done_bytes = 0;
    for chunk in request.bl2.chunks(WRITE_CHUNK) {
        if cancel.is_canceled() {
            return Err(Error::Canceled);
        }
        serial.write_all(chunk).await?;
        done_bytes += chunk.len() as u64;
        progress(Progress::Advanced {
            done_bytes,
            total_bytes,
        });
    }

    let mut answer = [0u8; mtk_brom::SEND_DA_ANSWER];
    take(
        &mut *serial,
        &mut answer,
        Party::BootRom,
        "the end of BL2",
        cancel,
    )
    .await?;
    let checksum = mtk_brom::send_da_checksum(&answer)?;
    if checksum != plan.bl2_checksum {
        return Err(Error::Protocol(format!(
            "the BootROM's checksum over the BL2 it received is {checksum:#06x}, and the file's \
             is {:#06x}. What is in SRAM is not the file, so BL2 was not run. A line that cannot \
             carry {} baud cleanly is the usual cause, and a lower BL2 rate can help",
            plan.bl2_checksum, plan.rates.bl2
        )));
    }
    progress(Progress::Finished { done_bytes });
    Ok(())
}

/// Tell the BootROM to jump to BL2 in AArch64.
async fn jump<S: Serial>(serial: &mut S, address: u32, cancel: &Cancel) -> Result<()> {
    let what = "the jump to BL2";
    echoed(
        &mut *serial,
        &[mtk_brom::JUMP_DA64],
        Party::BootRom,
        what,
        cancel,
    )
    .await?;
    echoed(
        &mut *serial,
        &address.to_be_bytes(),
        Party::BootRom,
        what,
        cancel,
    )
    .await?;
    echoed(
        &mut *serial,
        &[mtk_brom::MODE_AARCH64],
        Party::BootRom,
        what,
        cancel,
    )
    .await?;
    let status = take_status(&mut *serial, Party::BootRom, what, cancel).await?;
    mtk_brom::check_status("an AArch64 jump", status)?;
    echoed(
        &mut *serial,
        &[mtk_brom::CONFIRM_AARCH64],
        Party::BootRom,
        what,
        cancel,
    )
    .await?;
    let status = take_status(&mut *serial, Party::BootRom, what, cancel).await?;
    mtk_brom::check_status("the confirmation of an AArch64 jump", status)
}

/// Wait for BL2 to set up DRAM and start its UART download, and for the end of the
/// line that says so.
async fn await_bl2<S: Serial>(
    serial: &mut S,
    console: &mut Console,
    sink: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    console.skip_to_end();
    let found = console::look_for_patiently(
        &mut *serial,
        console,
        &[
            Pattern::anywhere(mtk_uartdl::READY),
            Pattern::anywhere(TF_A_ERROR),
            Pattern::anywhere(b"BL31"),
            Pattern::anywhere(b"U-Boot "),
        ],
        BL2_START,
        &mut *sink,
        cancel,
    )
    .await?;
    match found {
        Some(found) if found.pattern == 0 => {
            console.consume(&found);
            console::rest_of_line(serial, console, LINE, "the board", sink, cancel).await?;
            console.skip_to_end();
            Ok(())
        }
        Some(found) if found.pattern == 1 => Err(Error::Protocol(format!(
            "BL2 stopped on an error. Recent console output:\n{}",
            console.tail_text()
        ))),
        Some(_) => Err(Error::Protocol(format!(
            "BL2 is running and went on to boot from the board's storage, without starting a \
             UART download. A RAM boot needs a BL2 built with BOOT_DEVICE=ram and \
             RAM_BOOT_UART_DL=1. Recent console output:\n{}",
            console.tail_text()
        ))),
        None => Err(Error::Protocol(format!(
            "BL2 was sent and run, and its UART download did not start. Recent console \
             output:\n{}",
            console.tail_text()
        ))),
    }
}

/// Reach BL2's UART download: `mudl`, answered `TF-A` a byte at a time.
///
/// BL2 resets its count on a byte out of order, and answers nothing for it. Any
/// answer that is not the one owed, or none, therefore starts the handshake over.
async fn reach_bl2<S: Serial>(serial: &mut S, cancel: &Cancel) -> Result<()> {
    let mut step = 0;
    let mut rounds = 0;
    while step < mtk_uartdl::REQUEST.len() {
        if cancel.is_canceled() {
            return Err(Error::Canceled);
        }
        if step == 0 {
            if rounds == BL2_HANDSHAKES {
                return Err(Error::Protocol(
                    "BL2's UART download did not answer its handshake".to_string(),
                ));
            }
            rounds += 1;
        }
        serial.write_all(&[mtk_uartdl::REQUEST[step]]).await?;
        let mut byte = [0u8; 1];
        match serial.read(&mut byte).await {
            Ok(1) if byte[0] == mtk_uartdl::RESPONSE[step] => step += 1,
            Ok(_) | Err(Error::Timeout { .. }) => step = 0,
            Err(other) => return Err(other),
        }
    }
    Ok(())
}

/// Ask BL2's UART download for its version, and refuse one this does not speak.
async fn bl2_version<S: Serial>(serial: &mut S, cancel: &Cancel) -> Result<u8> {
    let what = "the version request";
    echoed(
        &mut *serial,
        &[mtk_uartdl::GET_VERSION],
        Party::Bl2,
        what,
        cancel,
    )
    .await?;
    let mut version = [0u8; 1];
    take(&mut *serial, &mut version, Party::Bl2, what, cancel).await?;
    if version[0] != mtk_uartdl::VERSION {
        return Err(Error::Protocol(format!(
            "BL2's UART download is version {:#04x}, and this host speaks version {:#04x}, the \
             one its source defines",
            version[0],
            mtk_uartdl::VERSION
        )));
    }
    Ok(version[0])
}

/// Move the line to `baud`, by agreement with BL2, and reach BL2 again there.
async fn bl2_rate<S: Serial>(
    serial: &mut S,
    baud: u32,
    events: EventSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    let what = format!("the request to move to {baud} baud");
    echoed(
        &mut *serial,
        &[mtk_uartdl::SET_BAUD],
        Party::Bl2,
        &what,
        cancel,
    )
    .await?;
    echoed(&mut *serial, &baud.to_be_bytes(), Party::Bl2, &what, cancel).await?;
    serial.set_baud(baud).await?;
    quiet_line(&mut *serial).await?;
    events(Event::Rate {
        by: RateChange::Bl2,
        baud,
    });
    reach_bl2(&mut *serial, cancel).await.map_err(|e| match e {
        Error::Protocol(message) => Error::Protocol(format!(
            "{message} at {baud} baud. The adapter or the line may not carry that rate, and a \
             lower FIP rate can help"
        )),
        other => other,
    })
}

/// Send the FIP to BL2 in packets, resending a packet BL2 found corrupt.
async fn send_fip<S: Serial>(
    serial: &mut S,
    fip: &[u8],
    baud: u32,
    progress: ProgressSink<'_>,
    events: EventSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    let what = "the request to load the FIP";
    echoed(
        &mut *serial,
        &[mtk_uartdl::LOAD_DATA],
        Party::Bl2,
        what,
        cancel,
    )
    .await?;
    let total = fip.len() as u32;
    echoed(&mut *serial, &total.to_be_bytes(), Party::Bl2, what, cancel).await?;

    let total_bytes = fip.len() as u64;
    progress(Progress::Started { total_bytes });
    let mut done_bytes = 0;
    for (index, data) in fip.chunks(PACKET).enumerate() {
        send_packet(&mut *serial, index as u32, data, baud, events, cancel).await?;
        done_bytes += data.len() as u64;
        progress(Progress::Advanced {
            done_bytes,
            total_bytes,
        });
    }
    progress(Progress::Finished { done_bytes });
    Ok(())
}

/// Send one packet until BL2 keeps it.
///
/// The header's echo is checked before the packet's bytes go, so the bytes never
/// reach BL2's command loop while BL2 is not inside a packet. A data byte read there
/// as a command could run an incomplete FIP, or change the line's rate.
async fn send_packet<S: Serial>(
    serial: &mut S,
    index: u32,
    data: &[u8],
    baud: u32,
    events: EventSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    let header = PacketHeader::for_packet(index, data)?;
    let what = format!("FIP packet {index}");
    for resend in 0..=RESENDS {
        events(Event::PacketSent {
            index,
            len: header.len,
            resend,
        });
        echoed(&mut *serial, &header.to_bytes(), Party::Bl2, &what, cancel).await?;
        for chunk in data.chunks(WRITE_CHUNK) {
            if cancel.is_canceled() {
                return Err(Error::Canceled);
            }
            serial.write_all(chunk).await?;
        }
        let mut reply = [0u8; mtk_uartdl::REPLY];
        take(&mut *serial, &mut reply, Party::Bl2, &what, cancel).await?;
        match mtk_uartdl::verdict(&header, &reply) {
            Verdict::Accepted => {
                events(Event::PacketAccepted { index });
                return Ok(());
            }
            Verdict::Corrupt { computed } => events(Event::PacketCorrupt {
                index,
                sent: header.checksum,
                computed,
            }),
            Verdict::OutOfStep { expected } => {
                return Err(Error::Protocol(format!(
                    "BL2 expected FIP packet {expected}, and was sent packet {index}. The two \
                     sides no longer agree on where the transfer is"
                )));
            }
        }
    }
    Err(Error::Protocol(format!(
        "BL2 found FIP packet {index} corrupt {} times. The line is not carrying {baud} baud \
         cleanly, and a lower FIP rate can help",
        RESENDS + 1
    )))
}

/// Read BL2's account of the FIP it received, from the line it prints.
async fn fip_received<S: Serial>(
    serial: &mut S,
    console: &mut Console,
    sink: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<Received> {
    console.skip_to_end();
    let found = console::look_for_patiently(
        &mut *serial,
        console,
        &[Pattern::anywhere(mtk_uartdl::RECEIVED)],
        LINE,
        &mut *sink,
        cancel,
    )
    .await?;
    let Some(found) = found else {
        return Err(Error::Protocol(format!(
            "BL2 was told to run the FIP, and did not say it received one. Recent console \
             output:\n{}",
            console.tail_text()
        )));
    };
    let mut line = console.matched(&found).to_vec();
    console.consume(&found);
    line.extend_from_slice(
        console::rest_of_line(serial, console, LINE, "the board", sink, cancel)
            .await?
            .as_bytes(),
    );
    mtk_uartdl::parse_received(&line).ok_or_else(|| {
        Error::Protocol(format!(
            "BL2 said it received the FIP in words this host does not read: {}",
            text(&line).trim()
        ))
    })
}

/// Wait for U-Boot's autoboot countdown, or its prompt, after BL31.
async fn await_uboot<S: Serial>(
    serial: &mut S,
    console: &mut Console,
    prompt: &str,
    sink: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    console.skip_to_end();
    let up = console::look_for_patiently(
        &mut *serial,
        console,
        &[
            Pattern::anywhere(AUTOBOOT_BANNER),
            Pattern::line_start(prompt.as_bytes()),
            Pattern::anywhere(TF_A_ERROR),
            Pattern::anywhere(UBOOT_GAVE_UP),
        ],
        UBOOT_START,
        sink,
        cancel,
    )
    .await?;
    match up {
        Some(found) if found.pattern < 2 => Ok(()),
        Some(_) => Err(Error::Protocol(format!(
            "the FIP was sent, and BL31 or U-Boot stopped on an error. Recent console \
             output:\n{}",
            console.tail_text()
        ))),
        None => Err(Error::Protocol(format!(
            "the FIP was sent, and neither U-Boot's autoboot countdown nor the prompt \
             \"{prompt}\" appeared. If its prompt is another, name it. Recent console output:\n{}",
            console.tail_text()
        ))),
    }
}

/// Send `bytes`, and read back the far end's echo of them.
///
/// An echo that differs means the two sides no longer agree on where the exchange
/// is. BL2 answers a command it does not know with `0xff`, and stops, which is
/// said in so many words.
async fn echoed<S: Serial>(
    serial: &mut S,
    bytes: &[u8],
    party: Party,
    what: &str,
    cancel: &Cancel,
) -> Result<()> {
    serial.write_all(bytes).await?;
    let mut echo = vec![0u8; bytes.len()];
    take(&mut *serial, &mut echo, party, what, cancel).await?;
    if echo == bytes {
        return Ok(());
    }
    if matches!(party, Party::Bl2) && bytes.len() == 1 && echo == [mtk_uartdl::UNKNOWN] {
        return Err(Error::Protocol(format!(
            "BL2 did not know the command {:#04x} in {what}, and has stopped. Power the board \
             off and start again",
            bytes[0]
        )));
    }
    Err(Error::Protocol(format!(
        "{party} echoed {} for {what}, where {} was sent. The two sides no longer agree on \
         where the exchange is",
        hex(&echo),
        hex(bytes)
    )))
}

/// Read a status word the BootROM owes.
async fn take_status<S: Serial>(
    serial: &mut S,
    party: Party,
    what: &str,
    cancel: &Cancel,
) -> Result<u16> {
    let mut status = [0u8; mtk_brom::STATUS];
    take(serial, &mut status, party, what, cancel).await?;
    Ok(u16::from_be_bytes(status))
}

/// Read exactly `buf.len()` bytes the protocol owes, allowing [`ANSWER_READS`]
/// quiet reads in a row.
async fn take<S: Serial>(
    serial: &mut S,
    buf: &mut [u8],
    party: Party,
    what: &str,
    cancel: &Cancel,
) -> Result<()> {
    let mut have = 0;
    let mut quiet = 0;
    while have < buf.len() {
        if cancel.is_canceled() {
            return Err(Error::Canceled);
        }
        match serial.read(&mut buf[have..]).await {
            Ok(n) => {
                have += n;
                quiet = 0;
            }
            Err(Error::Timeout { .. }) => {
                quiet += 1;
                if quiet == ANSWER_READS {
                    return Err(Error::Protocol(format!(
                        "{party} stopped answering {what}: {have} of the {} bytes it owes \
                         arrived",
                        buf.len()
                    )));
                }
            }
            Err(other) => return Err(other),
        }
    }
    Ok(())
}

/// Bytes as hexadecimal, for a message.
fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(any(test, feature = "testing"))]
pub mod testing {
    //! A MediaTek board, scripted: what its BootROM, BL2 and U-Boot answer to a RAM
    //! boot, for a [`ScriptedSerial`](crate::transport::testing::ScriptedSerial).
    //!
    //! It is public behind the `testing` feature, which is off in every shipped
    //! build. The GUI enables it to drive a whole MediaTek job with no board, as it
    //! drives the scripted transport.

    use super::*;
    use crate::codec::mtk_brom::{HANDSHAKE, answer};
    use crate::transport::testing::SerialStep;
    use crate::uboot::INTERRUPT;

    /// The prompt the scripted U-Boot presents: OpenWrt's for the MT7986.
    pub const PROMPT: &str = "MT7986> ";

    /// A BL2 that passes the plan: of even length, and longer than one write.
    pub fn bl2() -> Vec<u8> {
        (0..9000u32).map(|i| (i * 7 + 3) as u8).collect()
    }

    /// A FIP that passes the plan, of three packets, the last a short one.
    pub fn fip() -> Vec<u8> {
        let mut fip = mtk_uartdl::FIP_MAGIC.to_le_bytes().to_vec();
        fip.extend((0..40_000u32).map(|i| (i * 13) as u8));
        fip
    }

    pub(crate) fn tx(bytes: &[u8]) -> SerialStep {
        SerialStep::ExpectTx(bytes.to_vec())
    }

    pub(crate) fn rx(bytes: &[u8]) -> SerialStep {
        SerialStep::Rx(bytes.to_vec())
    }

    /// Bytes sent, and the far end's echo of them.
    pub(crate) fn echo(bytes: &[u8]) -> Vec<SerialStep> {
        vec![tx(bytes), rx(bytes)]
    }

    /// The BootROM answering the handshake at once, and the quiet line the drain
    /// finds after it.
    pub(crate) fn handshake() -> Vec<SerialStep> {
        let mut steps = Vec::new();
        for byte in HANDSHAKE {
            steps.push(tx(&[byte]));
            steps.push(rx(&[answer(byte)]));
        }
        steps.push(SerialStep::Timeout);
        steps
    }

    /// The BootROM saying what chip it is, with the versions a public MT7986 log
    /// shows.
    pub(crate) fn identity(code: u16) -> Vec<SerialStep> {
        let mut steps = echo(&[mtk_brom::GET_HW_CODE]);
        let [high, low] = code.to_be_bytes();
        steps.push(rx(&[high, low, 0, 0]));
        steps.extend(echo(&[mtk_brom::GET_VERSIONS]));
        steps.push(rx(&[0x8a, 0x00, 0xca, 0x01, 0x00, 0x01, 0, 0]));
        steps
    }

    pub(crate) fn config(word: u32) -> Vec<SerialStep> {
        let mut steps = echo(&[mtk_brom::GET_TARGET_CONFIG]);
        let mut answer = word.to_be_bytes().to_vec();
        answer.extend([0, 0]);
        steps.push(rx(&answer));
        steps
    }

    /// The BootROM agreeing to a rate, and the host moving to it.
    pub(crate) fn rate_agreed_by_bootrom(baud: u32) -> Vec<SerialStep> {
        let mut steps = echo(&[mtk_brom::SET_BAUD]);
        steps.extend(echo(&baud.to_be_bytes()));
        steps.push(rx(&[0, 0]));
        steps.push(SerialStep::SetBaud(baud));
        steps
    }

    /// BL2 offered, accepted, sent in writes of 4 KiB, and answered with `checksum`.
    pub(crate) fn bl2_taken(bl2: &[u8], checksum: u16) -> Vec<SerialStep> {
        let mut steps = echo(&[mtk_brom::SEND_DA]);
        steps.extend(echo(&0x20_1000u32.to_be_bytes()));
        steps.extend(echo(&(bl2.len() as u32).to_be_bytes()));
        steps.extend(echo(&[0, 0, 0, 0]));
        steps.push(rx(&[0, 0]));
        steps.extend(bl2.chunks(WRITE_CHUNK).map(tx));
        let [high, low] = checksum.to_be_bytes();
        steps.push(rx(&[high, low, 0, 0]));
        steps
    }

    pub(crate) fn jump_taken() -> Vec<SerialStep> {
        let mut steps = echo(&[mtk_brom::JUMP_DA64]);
        steps.extend(echo(&0x20_1000u32.to_be_bytes()));
        steps.extend(echo(&[mtk_brom::MODE_AARCH64]));
        steps.push(rx(&[0, 0]));
        steps.extend(echo(&[mtk_brom::CONFIRM_AARCH64]));
        steps.push(rx(&[0, 0]));
        steps
    }

    /// BL2 setting up DRAM and starting its download, as the public log shows it.
    pub(crate) fn bl2_starts() -> SerialStep {
        rx(b"NOTICE:  BL2: v2.9(release):4a09cff84 ram\r\n\
             NOTICE:  EMI: Using DDR4 settings\r\n\
             NOTICE:  Starting UART download handshake ...\r\n")
    }

    pub(crate) fn bl2_handshake() -> Vec<SerialStep> {
        mtk_uartdl::REQUEST
            .iter()
            .zip(mtk_uartdl::RESPONSE)
            .flat_map(|(&request, response)| [tx(&[request]), rx(&[response])])
            .collect()
    }

    pub(crate) fn version_answered(version: u8) -> Vec<SerialStep> {
        let mut steps = echo(&[mtk_uartdl::GET_VERSION]);
        steps.push(rx(&[version]));
        steps
    }

    /// BL2 agreeing to a rate, the host moving to it, and the handshake again there.
    pub(crate) fn rate_agreed_by_bl2(baud: u32) -> Vec<SerialStep> {
        let mut steps = echo(&[mtk_uartdl::SET_BAUD]);
        steps.extend(echo(&baud.to_be_bytes()));
        steps.push(SerialStep::SetBaud(baud));
        steps.extend(bl2_handshake());
        steps
    }

    /// One packet sent, and BL2's reply to it.
    pub(crate) fn packet(
        index: u32,
        data: &[u8],
        reply_index: u32,
        reply_checksum: u16,
    ) -> Vec<SerialStep> {
        let header = PacketHeader::for_packet(index, data).unwrap();
        let mut steps = echo(&header.to_bytes());
        steps.extend(data.chunks(WRITE_CHUNK).map(tx));
        let mut reply = reply_index.to_be_bytes().to_vec();
        reply.extend(reply_checksum.to_be_bytes());
        steps.push(rx(&reply));
        steps
    }

    /// The FIP offered and sent, every packet kept the first time.
    pub(crate) fn fip_taken(fip: &[u8]) -> Vec<SerialStep> {
        let mut steps = echo(&[mtk_uartdl::LOAD_DATA]);
        steps.extend(echo(&(fip.len() as u32).to_be_bytes()));
        for (index, data) in fip.chunks(PACKET).enumerate() {
            let index = index as u32;
            steps.extend(packet(index, data, index, mtk_uartdl::checksum(data)));
        }
        steps
    }

    /// `GO`, and BL2 saying it has `len` bytes.
    pub(crate) fn go(len: usize) -> Vec<SerialStep> {
        let mut steps = echo(&[mtk_uartdl::GO]);
        steps.push(rx(format!(
            "NOTICE:  Received FIP {len:#x} @ 0x40400000 ...\r\n"
        )
        .as_bytes()));
        steps
    }

    /// BL31 and U-Boot coming up at the console's rate, and the countdown stopped.
    pub(crate) fn uboot_up() -> Vec<SerialStep> {
        vec![
            rx(b"NOTICE:  BL31: v2.9(release):4a09cff84 ram\r\n\r\n\
                 U-Boot 2025.10-OpenWrt (Sep 01 2026 - 12:00:00 +0000)\r\n\r\n\
                 CPU:   MediaTek MT7986\r\n\
                 Hit any key to stop autoboot:  3 "),
            tx(INTERRUPT),
            rx(b"\x08\x08\x08 0 \r\nMT7986> "),
        ]
    }

    /// The whole conversation of a RAM boot at `rates`, from the BootROM's answer to
    /// U-Boot's prompt. The board answers every step the way a working board does.
    ///
    /// The BootROM answers the first probe, says it is an MT7986 with nothing to
    /// authorize, and returns the checksum of `bl2`. BL2 starts its download at once,
    /// keeps every packet of `fip` the first time, and U-Boot's countdown stops at the
    /// first Ctrl-C, at [`PROMPT`].
    pub fn whole_boot(bl2: &[u8], fip: &[u8], rates: Rates) -> Vec<SerialStep> {
        let console = 115_200;
        let mut steps = handshake();
        steps.extend(identity(0x7986));
        steps.extend(config(0));
        if rates.bl2 != console {
            steps.extend(rate_agreed_by_bootrom(rates.bl2));
        }
        steps.extend(bl2_taken(bl2, mtk_brom::checksum(bl2)));
        if rates.bl2 != console {
            steps.extend(rate_agreed_by_bootrom(console));
        }
        steps.extend(jump_taken());
        steps.push(bl2_starts());
        steps.extend(bl2_handshake());
        steps.extend(version_answered(mtk_uartdl::VERSION));
        if rates.fip != console {
            steps.extend(rate_agreed_by_bl2(rates.fip));
        }
        steps.extend(fip_taken(fip));
        steps.extend(go(fip.len()));
        if rates.fip != console {
            steps.push(SerialStep::SetBaud(console));
        }
        steps.extend(uboot_up());
        steps
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::transport::testing::{ScriptedSerial, SerialStep};

    fn mt7986() -> Chip {
        Chip::parse("mt7986").unwrap()
    }

    /// What one run reported.
    struct Run {
        result: Result<Booted>,
        events: Vec<Event>,
        progress: Vec<Progress>,
        said: String,
    }

    fn run_with(bl2: &[u8], fip: &[u8], rates: Rates, steps: Vec<SerialStep>) -> Run {
        let mut serial = ScriptedSerial::new(steps);
        let mut events = Vec::new();
        let mut progress = Vec::new();
        let mut said = Vec::new();
        let result = pollster::block_on(uart_boot(
            &mut serial,
            &UartBootRequest {
                chip: mt7986(),
                bl2,
                fip,
                rates,
            },
            PROMPT,
            &mut |event| progress.push(event),
            &mut |event| events.push(event),
            &mut |bytes| said.extend_from_slice(bytes),
            &Cancel::new(),
        ));
        // Every script ends where the boot does, whether it succeeds or not: a
        // refusal that sent one byte more would read past the script's end.
        serial.assert_drained();
        Run {
            result,
            events,
            progress,
            said: text(&said),
        }
    }

    fn run(steps: Vec<SerialStep>) -> Run {
        run_with(&bl2(), &fip(), Rates::default(), steps)
    }

    fn protocol_error(result: Result<Booted>) -> String {
        match result {
            Err(Error::Protocol(message)) => message,
            other => panic!("expected a protocol error, got {other:?}"),
        }
    }

    /// The whole RAM boot, on the wire: the handshake, the BootROM's identity and
    /// config, BL2 at 460800 checked by the BootROM's checksum, the jump, BL2's
    /// download reached and moved to 921600, the FIP in three packets, BL2's
    /// account of it, and U-Boot's countdown stopped at the console's rate.
    #[test]
    fn a_ram_boot_sends_bl2_then_the_fip_and_stops_at_the_prompt() {
        let bl2 = bl2();
        let fip = fip();
        let run = run_with(
            &bl2,
            &fip,
            Rates::default(),
            whole_boot(&bl2, &fip, Rates::default()),
        );
        let booted = run.result.expect("the RAM boot follows the script");
        assert_eq!(booted.identity.hw_code, 0x7986);

        let lines: Vec<String> = run.events.iter().map(Event::to_string).collect();
        assert_eq!(lines[0], "the BootROM answered the handshake");
        assert!(lines[1].contains("hardware code 0x7986"), "{lines:?}");
        assert!(lines.contains(&"the BootROM moved the line to 460800 baud".to_string()));
        assert!(lines.contains(&"the BootROM moved the line to 115200 baud".to_string()));
        assert!(lines.contains(&"the BootROM jumped to 0x201000 in AArch64".to_string()));
        assert!(lines.contains(&"BL2's UART download answered, version 0x10".to_string()));
        assert!(lines.contains(&"BL2 moved the line to 921600 baud".to_string()));
        assert!(lines.contains(&"FIP packet 2 accepted".to_string()));
        assert!(lines.contains(&"BL2 has the FIP: 40004 bytes at 0x40400000".to_string()));
        assert_eq!(
            lines.last().unwrap(),
            "the line is back at 115200 baud, the console's rate"
        );

        // Two transfers, each started and finished.
        let finished: Vec<u64> = run
            .progress
            .iter()
            .filter_map(|p| match p {
                Progress::Finished { done_bytes } => Some(*done_bytes),
                _ => None,
            })
            .collect();
        assert_eq!(finished, [bl2.len() as u64, fip.len() as u64]);

        assert!(
            run.said.contains("Starting UART download handshake"),
            "{}",
            run.said
        );
        assert!(run.said.contains("Received FIP 0x9c44"), "{}", run.said);
        assert!(run.said.contains("U-Boot 2025.10"), "{}", run.said);
    }

    /// Rates equal to the console's are no change: the boot asks the BootROM and
    /// BL2 for none, and moves the line nowhere.
    #[test]
    fn rates_at_the_consoles_ask_for_no_change() {
        let bl2 = bl2();
        let fip = fip();
        let slow = Rates {
            bl2: 115_200,
            fip: 115_200,
        };
        let run = run_with(&bl2, &fip, slow, whole_boot(&bl2, &fip, slow));
        run.result.expect("the RAM boot follows the script");
        assert!(
            !run.events.iter().any(|e| matches!(e, Event::Rate { .. })),
            "{:?}",
            run.events
        );
    }

    /// The probe resends its first byte while the board is off, and starts over
    /// at a late answer to an earlier probe. Text the BootROM prints before its
    /// answer reaches the transcript.
    #[test]
    fn the_probe_waits_for_the_board_and_starts_over_at_a_late_answer() {
        let mut steps = vec![
            tx(&[0xa0]),
            SerialStep::Timeout,
            tx(&[0xa0]),
            SerialStep::Timeout,
            // The BootROM's own lines, then its answer.
            tx(&[0xa0]),
            rx(b"F0: 102B 0000\r\nV0: 0000 0000 [0001]\r\n\x5f"),
            // A second answer, to the probe that timed out, where 0xf5 is owed.
            tx(&[0x0a]),
            rx(&[0x5f]),
        ];
        steps.extend(handshake());
        steps.extend(identity(0x7986));
        steps.extend(config(0x0000_0001));
        let run = run(steps);
        let message = protocol_error(run.result);
        assert!(message.contains("secure boot"), "{message}");
        assert!(run.said.contains("F0: 102B 0000"), "{}", run.said);
    }

    /// Until the BootROM answers, the probe sends nothing but `0xa0`: a line feed
    /// never reaches a far end that did not answer. Against a far end that never
    /// does, it gives up after its budget, with a sentence about power and wiring.
    #[test]
    fn nothing_but_the_first_byte_is_sent_to_a_far_end_that_never_answers() {
        let mut steps = Vec::new();
        for _ in 0..PROBES {
            steps.push(tx(&[0xa0]));
            steps.push(SerialStep::Timeout);
        }
        let run = run(steps);
        let message = protocol_error(run.result);
        assert!(
            message.contains("did not answer the handshake"),
            "{message}"
        );
        assert!(message.contains("power it on"), "{message}");
        assert!(run.events.is_empty());
    }

    /// One `0x00` and then silence is named as the adapter behavior it matches. Any
    /// other stray byte keeps the plain count.
    #[test]
    fn a_lone_zero_then_silence_names_the_adapter_that_reads_one() {
        let lone = |first: u8| {
            let mut steps = vec![tx(&[0xa0]), rx(&[first])];
            for _ in 1..PROBES {
                steps.push(tx(&[0xa0]));
                steps.push(SerialStep::Timeout);
            }
            protocol_error(run(steps).result)
        };

        let message = lone(0x00);
        assert!(
            message.contains("(one 0x00 arrived, and then nothing)")
                && message.contains("FT232R")
                && message.contains("until the port is opened again"),
            "{message}"
        );
        let message = lone(0x41);
        assert!(
            message.contains("(one byte arrived that was not an answer)")
                && !message.contains("FT232R"),
            "{message}"
        );
    }

    /// A far end that sends the probe back is a console, not the BootROM, and the
    /// probe stops before it sends anything else.
    #[test]
    fn a_console_that_echoes_stops_the_probe() {
        let mut steps = Vec::new();
        for _ in 0..ECHOES {
            steps.push(tx(&[0xa0]));
            steps.push(rx(&[0xa0]));
        }
        let message = protocol_error(run(steps).result);
        assert!(message.contains("a console is running"), "{message}");
    }

    /// A board that boots from its storage is recognized by its boot log, and the
    /// probe stops before U-Boot's boot menu can come up and read a line feed.
    #[test]
    fn a_board_that_boots_from_its_storage_stops_the_probe() {
        let steps = vec![
            tx(&[0xa0]),
            rx(b"F0: 102B 0000\r\nJump to "),
            tx(&[0xa0]),
            rx(b"BL\r\n\r\n"),
        ];
        let run = run(steps);
        let message = protocol_error(run.result);
        assert!(message.contains("booted from its storage"), "{message}");
        assert!(message.contains("Jump to BL"), "{message}");
    }

    /// A boot log that happens to end in an underscore, the BootROM's answer byte,
    /// is still looked at first, and the line feed that would follow an answer is
    /// never sent into it.
    #[test]
    fn a_boot_log_ending_in_the_answers_byte_brings_no_line_feed() {
        let steps = vec![tx(&[0xa0]), rx(b"NOTICE:  BL2: CONFIG_")];
        let message = protocol_error(run(steps).result);
        assert!(message.contains("booted from its storage"), "{message}");
    }

    /// The same log with none of the known boot markers: an underscore at the end of
    /// a line's text, and one alone in the read after it, are both the log's.
    /// Neither brings a line feed. Once the line has been quiet, a real answer counts
    /// again.
    #[test]
    fn an_underscore_partway_through_a_line_is_not_an_answer() {
        let mut steps = vec![
            tx(&[0xa0]),
            rx(b"loading env_"),
            tx(&[0xa0]),
            rx(b"_"),
            tx(&[0xa0]),
            SerialStep::Timeout,
        ];
        steps.extend(handshake());
        steps.extend(identity(0x7986));
        steps.extend(config(1));
        let message = protocol_error(run(steps).result);
        assert!(message.contains("secure boot"), "{message}");
    }

    /// A BootROM that answers another chip's code is refused before BL2 is offered:
    /// BL2's address and limits are the named chip's.
    #[test]
    fn a_bootrom_of_another_chip_is_refused_before_bl2_goes() {
        let mut steps = handshake();
        steps.extend(identity(0x7981));
        let run = run(steps);
        let message = protocol_error(run.result);
        assert!(message.contains("0x7981"), "{message}");
        assert!(message.contains("MT7986"), "{message}");
        assert!(message.contains("nothing was sent"), "{message}");
    }

    /// A rate the BootROM refuses is refused, by name, before the host moves.
    #[test]
    fn a_rate_the_bootrom_refuses_is_named() {
        let mut steps = handshake();
        steps.extend(identity(0x7986));
        steps.extend(config(0));
        steps.extend(echo(&[mtk_brom::SET_BAUD]));
        steps.extend(echo(&460_800u32.to_be_bytes()));
        steps.push(rx(&[0x1d, 0x1d]));
        let message = protocol_error(run(steps).result);
        assert!(message.contains("460800"), "{message}");
        assert!(message.contains("too high"), "{message}");
    }

    /// A BootROM whose checksum over BL2 differs from the file's has something else
    /// in SRAM, and BL2 is not run.
    #[test]
    fn a_bl2_the_bootrom_received_differently_is_not_run() {
        let bl2 = bl2();
        let mut steps = handshake();
        steps.extend(identity(0x7986));
        steps.extend(config(0));
        steps.extend(rate_agreed_by_bootrom(460_800));
        steps.extend(bl2_taken(&bl2, mtk_brom::checksum(&bl2) ^ 0x0100));
        let message = protocol_error(run(steps).result);
        assert!(message.contains("BL2 was not run"), "{message}");
        assert!(message.contains("460800"), "{message}");
    }

    /// The steps up to BL2's download, at the default rates.
    fn up_to_bl2(bl2: &[u8]) -> Vec<SerialStep> {
        let mut steps = handshake();
        steps.extend(identity(0x7986));
        steps.extend(config(0));
        steps.extend(rate_agreed_by_bootrom(460_800));
        steps.extend(bl2_taken(bl2, mtk_brom::checksum(bl2)));
        steps.extend(rate_agreed_by_bootrom(115_200));
        steps.extend(jump_taken());
        steps
    }

    /// A BL2 built for a flash medium runs, and boots on from the board's storage
    /// without starting a download. That is reported in terms of how BL2 has to be
    /// built.
    #[test]
    fn a_bl2_that_boots_on_from_storage_is_reported() {
        let mut steps = up_to_bl2(&bl2());
        steps.push(rx(
            b"NOTICE:  BL2: v2.9(release)\r\nNOTICE:  BL2: Booting BL31\r\n",
        ));
        let message = protocol_error(run(steps).result);
        assert!(message.contains("RAM_BOOT_UART_DL=1"), "{message}");
    }

    /// A BL2 that prints its log and falls quiet is reported with what it printed.
    #[test]
    fn a_bl2_that_never_starts_its_download_is_reported() {
        let mut steps = up_to_bl2(&bl2());
        steps.push(rx(
            b"NOTICE:  BL2: v2.9(release)\r\nNOTICE:  EMI: training\r\n",
        ));
        steps.extend((0..BL2_START.silent_reads).map(|_| SerialStep::Timeout));
        let message = protocol_error(run(steps).result);
        assert!(message.contains("did not start"), "{message}");
        assert!(message.contains("EMI: training"), "{message}");
    }

    /// A receiver of another version is refused before anything is sent to it.
    #[test]
    fn a_download_of_another_version_is_refused() {
        let mut steps = up_to_bl2(&bl2());
        steps.push(bl2_starts());
        steps.extend(bl2_handshake());
        steps.extend(version_answered(0x11));
        let message = protocol_error(run(steps).result);
        assert!(message.contains("version 0x11"), "{message}");
    }

    /// The steps up to the FIP's packets, at the default rates.
    fn up_to_packets(bl2: &[u8], fip: &[u8]) -> Vec<SerialStep> {
        let mut steps = up_to_bl2(bl2);
        steps.push(bl2_starts());
        steps.extend(bl2_handshake());
        steps.extend(version_answered(mtk_uartdl::VERSION));
        steps.extend(rate_agreed_by_bl2(921_600));
        steps.extend(echo(&[mtk_uartdl::LOAD_DATA]));
        steps.extend(echo(&(fip.len() as u32).to_be_bytes()));
        steps
    }

    /// A packet BL2 finds corrupt is sent again, at the same index, and the boot
    /// goes on once BL2 keeps it.
    #[test]
    fn a_corrupt_packet_is_sent_again() {
        let bl2 = bl2();
        let fip = fip();
        let mut steps = up_to_packets(&bl2, &fip);
        let packets: Vec<&[u8]> = fip.chunks(PACKET).collect();
        let first = mtk_uartdl::checksum(packets[0]);
        steps.extend(packet(0, packets[0], 0, first.wrapping_add(1)));
        steps.extend(packet(0, packets[0], 0, first));
        for (index, data) in packets.iter().enumerate().skip(1) {
            let index = index as u32;
            steps.extend(packet(index, data, index, mtk_uartdl::checksum(data)));
        }
        steps.extend(go(fip.len()));
        steps.push(SerialStep::SetBaud(115_200));
        steps.extend(uboot_up());

        let run = run_with(&bl2, &fip, Rates::default(), steps);
        run.result.expect("the resend is kept");
        assert!(run.events.contains(&Event::PacketCorrupt {
            index: 0,
            sent: first,
            computed: first.wrapping_add(1),
        }));
        assert!(run.events.contains(&Event::PacketSent {
            index: 0,
            len: PACKET as u16,
            resend: 1,
        }));
    }

    /// A BL2 that expects another packet is out of step, and the transfer stops.
    #[test]
    fn a_bl2_out_of_step_stops_the_transfer() {
        let bl2 = bl2();
        let fip = fip();
        let mut steps = up_to_packets(&bl2, &fip);
        let data = &fip[..PACKET];
        steps.extend(packet(0, data, 1, 0));
        let message = protocol_error(run_with(&bl2, &fip, Rates::default(), steps).result);
        assert!(message.contains("expected FIP packet 1"), "{message}");
    }

    /// A packet BL2 finds corrupt every time stops the transfer, with the rate to
    /// lower.
    #[test]
    fn a_packet_corrupt_every_time_stops_the_transfer() {
        let bl2 = bl2();
        let fip = fip();
        let mut steps = up_to_packets(&bl2, &fip);
        let data = &fip[..PACKET];
        for _ in 0..=RESENDS {
            steps.extend(packet(0, data, 0, 0x0bad));
        }
        let message = protocol_error(run_with(&bl2, &fip, Rates::default(), steps).result);
        assert!(message.contains("corrupt 6 times"), "{message}");
        assert!(message.contains("921600"), "{message}");
    }

    /// A header echoed wrong means the two sides disagree, and the packet's bytes
    /// are not sent into a receiver that is not inside a packet.
    #[test]
    fn a_header_echoed_wrong_stops_before_the_packets_bytes() {
        let bl2 = bl2();
        let fip = fip();
        let mut steps = up_to_packets(&bl2, &fip);
        let header = PacketHeader::for_packet(0, &fip[..PACKET])
            .unwrap()
            .to_bytes();
        steps.push(tx(&header));
        steps.push(rx(&[0xff, 0, 0, 0, 0, 0, 0, 0]));
        let message = protocol_error(run_with(&bl2, &fip, Rates::default(), steps).result);
        assert!(message.contains("no longer agree"), "{message}");
    }

    /// BL2 saying it received another length is reported, and U-Boot is not
    /// waited for.
    #[test]
    fn a_fip_bl2_counts_differently_is_reported() {
        let bl2 = bl2();
        let fip = fip();
        let mut steps = up_to_packets(&bl2, &fip);
        for (index, data) in fip.chunks(PACKET).enumerate() {
            let index = index as u32;
            steps.extend(packet(index, data, index, mtk_uartdl::checksum(data)));
        }
        steps.extend(go(fip.len() - 2));
        let message = protocol_error(run_with(&bl2, &fip, Rates::default(), steps).result);
        assert!(message.contains("40002 bytes"), "{message}");
    }

    /// U-Boot stopping on an error is reported with the transcript.
    #[test]
    fn a_u_boot_that_stops_on_an_error_is_reported() {
        let bl2 = bl2();
        let fip = fip();
        let mut steps = whole_boot(&bl2, &fip, Rates::default());
        steps.truncate(steps.len() - 3);
        steps.push(rx(b"NOTICE:  BL31: v2.9\r\nERROR:   BL31: no memory\r\n"));
        let message = protocol_error(run_with(&bl2, &fip, Rates::default(), steps).result);
        assert!(message.contains("stopped on an error"), "{message}");
        assert!(message.contains("no memory"), "{message}");
    }

    /// The files are checked before the board is asked anything.
    #[test]
    fn the_plan_refuses_files_that_are_not_what_they_were_given_as() {
        let bl2 = bl2();
        let fip = fip();
        let plan = |bl2: &[u8], fip: &[u8]| {
            plan_uart_boot(&UartBootRequest {
                chip: mt7986(),
                bl2,
                fip,
                rates: Rates::default(),
            })
        };
        let refused = |bl2: &[u8], fip: &[u8], why: &str| {
            let Err(Error::InvalidRequest(message)) = plan(bl2, fip) else {
                panic!("expected a refusal that says {why}");
            };
            assert!(message.contains(why), "{message}");
        };

        let mut headered = b"EMMC_BOOT\0\0\0".to_vec();
        headered.extend(&bl2);
        refused(&headered, &fip, "*-preloader.bin");
        refused(&fip, &bl2, "each other's place");
        let mut fit = FIT_MAGIC.to_vec();
        fit.extend([0; 6]);
        refused(&fit, &fip, "FIT image");
        refused(&bl2[..101], &fip, "odd length");
        refused(&vec![0x11; 0x7f002], &fip, "SRAM");
        refused(&[], &fip, "empty");
        refused(&bl2, &bl2, "not a FIP");
        let mut huge = fip.clone();
        huge.resize(mtk_uartdl::BUFFER_SIZE + 2, 0);
        refused(&bl2, &huge, "at most 4194304 bytes");

        let zero = plan_uart_boot(&UartBootRequest {
            chip: mt7986(),
            bl2: &bl2,
            fip: &fip,
            rates: Rates { bl2: 0, fip: 1 },
        });
        assert!(matches!(zero, Err(Error::InvalidRequest(_))));

        // A refused file is refused by the boot too, before anything is sent.
        let mut serial = ScriptedSerial::new(vec![]);
        let result = pollster::block_on(uart_boot(
            &mut serial,
            &UartBootRequest {
                chip: mt7986(),
                bl2: &fip,
                fip: &bl2,
                rates: Rates::default(),
            },
            PROMPT,
            &mut |_| {},
            &mut |_| {},
            &mut |_| {},
            &Cancel::new(),
        ));
        assert!(
            matches!(result, Err(Error::InvalidRequest(_))),
            "{result:?}"
        );
    }

    /// The plan counts the files, and carries the checksum the BootROM has to give.
    #[test]
    fn the_plan_counts_the_files_and_carries_the_checksum() {
        let bl2 = bl2();
        let fip = fip();
        let plan = plan_uart_boot(&UartBootRequest {
            chip: mt7986(),
            bl2: &bl2,
            fip: &fip,
            rates: Rates::default(),
        })
        .unwrap();
        assert_eq!(plan.bl2_bytes, 9000);
        assert_eq!(plan.fip_bytes, 40_004);
        assert_eq!(plan.bl2_checksum, mtk_brom::checksum(&bl2));
        assert_eq!(plan.rates, Rates::default());
    }

    /// The files a public MT7986 log ran pass the plan, with the checksum the
    /// BootROM answered in that log. They are kept beside the repository and never in
    /// it, so the test is ignored.
    #[test]
    #[ignore = "reads ../reference, which is not part of the repository"]
    fn the_files_a_public_mt7986_log_ran_pass_the_plan() {
        let base = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../reference/bpi-r3-uartboot-log"
        );
        let bl2 = std::fs::read(format!("{base}/bpi-r3_ram_bl2.bin")).expect("the BL2");
        let fip = std::fs::read(format!("{base}/bpi-r3_ram_fip.bin")).expect("the FIP");
        let plan = plan_uart_boot(&UartBootRequest {
            chip: mt7986(),
            bl2: &bl2,
            fip: &fip,
            rates: Rates::default(),
        })
        .expect("the logged files pass");
        assert_eq!(plan.bl2_checksum, 0xaf88);
        assert_eq!(plan.fip_bytes, 0x433b1);
    }

    /// A chip is named the way its datasheet and its packages name it, and an
    /// unknown name is refused with the names there are.
    #[test]
    fn a_chip_is_named_with_or_without_its_package() {
        for name in ["mt7986", "MT7986", " mt7986a ", "MT7986B"] {
            assert_eq!(Chip::parse(name).unwrap().name(), "mt7986", "{name}");
        }
        for name in ["mt7981", "mt79860", "jh7110", ""] {
            let Err(Error::InvalidRequest(message)) = Chip::parse(name) else {
                panic!("{name} must be refused");
            };
            assert!(message.contains("mt7986"), "{message}");
        }
    }
}
