//! The U-Boot-hosted flash agent: a flash agent whose commands are typed at a
//! bootloader prompt.
//!
//! A bootloader prompt that reads and writes its board's flash is a block interface
//! once something drives it as one. This agent is that driver. It types commands
//! through the [`UBoot`] driver, reads what they print, and joins the uniform surface
//! as [`FlashAgent::UBoot`](crate::agent::FlashAgent::UBoot). `dump`, `flash` and
//! `verify` then run over it through the one write path.
//!
//! # The vendor `flash` medium
//!
//! Its medium is the vendor `flash` command of an EcoNet U-Boot, the stock loader of
//! a Gemtek W1700K. That board has no USB device port, and its BootROM runs only
//! Gemtek's signed BL2. Neither of its loaders sends a file over the network. The
//! stock loader's prompt, `ECNT> `, is therefore the one place on the board that
//! reads and writes its flash.
//!
//! The command addresses SPI-NAND through the vendor's bad-block layer, which
//! presents a logical disk and remaps blocks on its own. Remapping is the medium's
//! job, as it is for a Rockchip loader's NAND layer. [`ecnt`] describes the two
//! tables the layer keeps. Three rules follow from the medium:
//!
//! - **A sector is an erase block.** Every write starts on a block. A short image
//!   is padded to the block with `0xff`, an erased page's own value.
//! - **A window is one block.** The console moves about 2.3 KiB a second back to the
//!   host, so a block is about two minutes of reading.
//! - **The address ceiling is the logical end.** Past it, the command addresses the
//!   chip directly, where the vendor keeps its own tables.
//!
//! # Opening
//!
//! The loader names its flash in its boot banner and nowhere else. The agent
//! therefore opens from a power-on, in five steps:
//!
//! 1. It waits, sending nothing, for the countdown, and stops it with one Ctrl-C.
//!    A key pressed during the boot hung unit 1's loader twice **\[UNVERIFIED\]**.
//! 2. It reads the banner. A chip with no row in [`PARTS`] is refused.
//! 3. It runs `help`, which must list `flash`, `crc32`, `md` and `loady`.
//! 4. It reads `loadaddr`, where the two buffers go.
//! 5. It finds both tables, reading each page with `flash read` and `md.b`.
//!
//! # A write
//!
//! Each block is written in three steps:
//!
//! 1. The block goes to RAM by the agent's [route](#routes), and the board's `crc32`
//!    of it must equal the file's. A disagreement sends it again, three times at
//!    most. Nothing on the flash changes until the two agree.
//! 2. `flash erase`, then `flash write`. The vendor's write does not erase.
//! 3. `flash read` into a second buffer, whose `crc32` must equal the file's again.
//!
//! A disagreement at step 3 is narrowed by the `crc32` of halves to the first byte
//! that differs, which `md.b` then reads. The error names the byte and both values.
//!
//! # Routes
//!
//! A block reaches the board's RAM by one of two routes, and the plan names it:
//!
//! - **The console**, by `loady`, which needs nothing but the line. A block of
//!   256 KiB takes about 25 seconds at 115200 baud.
//! - **The network**, by the board's own `tftpboot` from a server on this machine,
//!   which [`route_by_pull`](UBootAgent::route_by_pull) sets up. It needs a cable to
//!   the board's network port, an address on the board's subnet, and the right to
//!   listen on port 69. It moves a block in well under a second. The read-back is
//!   on the board either way, so the network shortens a write and not a `dump`.
//!
//! # Stops
//!
//! A line from [`ecnt::REMAP_LINES`] in any `flash` command's answer stops the agent
//! at once, with [`Error::FlashRemapped`]. So does any answer it cannot read. The
//! agent then refuses every command, and the board is opened again from a power-on.
//!
//! # What it does not do
//!
//! It types no `saveenv`, as the U-Boot driver composes none. It erases a block only
//! to write the same block. It writes no table and reads no chip physically.

use std::net::{IpAddr, SocketAddr};

use super::{InterruptAt, UBoot};
use crate::agent::{AddressCeiling, Caps, Difference, FlashInfo};
use crate::codec::crc::crc32;
use crate::codec::ecnt::{self, Banner, Bmt, FlashCommand, Rawb, Verdict};
use crate::codec::tftp::PORT;
use crate::codec::uboot_reply;
use crate::console::ConsoleSink;
use crate::image::SyncWriter;
use crate::progress::Cancel;
use crate::tftp::{self, Listener, UBootPull};
use crate::transport::{Datagram, Serial};
use crate::{Error, Result};

#[cfg(any(test, feature = "testing"))]
pub mod testing;

/// The prompt of an EcoNet vendor U-Boot.
pub const ECNT_PROMPT: &str = "ECNT> ";

/// How many quiet reads in a row the open waits for the board to be powered on.
///
/// Each read carries the serial transport's one-second deadline, so a person has
/// about two minutes.
pub const POWER_ON_READS: u32 = 120;

/// How many quiet reads in all one command at the prompt can take, two minutes,
/// before the agent gives up on its prompt. Every command the agent types answers
/// in seconds, or prints without a pause as `md.b` does. **\[WEAK\]**
const QUIET_IN_ALL: u32 = 120;

/// How many times a block is sent to RAM before the write stops, while the board's
/// `crc32` of it disagrees with the file's.
pub const LOAD_ATTEMPTS: u32 = 3;

/// How many bytes the network route's first load carries, to prove the route
/// before a plan names it.
pub const PROBE_BYTES: usize = 4096;

/// The name the network route's first load is served as.
pub const PROBE_NAME: &str = "pyrographer-probe.bin";

/// How many blocks a scan for a table reads before it stops.
///
/// The vendor's own scan steps over a block it finds marked bad, and a table more
/// than this far from where the pool says is not one the agent trusts.
const TABLE_SCAN: u32 = 8;

/// How far below U-Boot's relocated code the two buffers must end. U-Boot's heap
/// and stack lie beneath its code. **\[WEAK\]**
const BELOW_UBOOT: u64 = 64 << 20;

/// The commands the medium needs, and what each is for.
const REQUIRED: [(&str, &str); 4] = [
    ("flash", "reads, erases and writes the flash"),
    (
        "crc32",
        "checks each block the board holds against the file",
    ),
    ("md", "reads bytes back to the host"),
    ("loady", "puts each block in the board's RAM"),
];

/// A NAND part whose geometry the medium knows.
///
/// The banner names the chip and its size and nothing else. A part's pages and
/// blocks come from its datasheet. So a part is opened only where a row here pins
/// it, as [`soc`](crate::soc) pins a loader's reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    /// The vendor's name for it, as the banner prints it.
    pub chip: &'static str,
    /// Its size in bytes, as the banner prints it.
    pub size: u64,
    /// Its page size in bytes.
    pub page: u32,
    /// Its erase block size in bytes.
    pub block: u32,
}

/// The parts the medium opens:
///
/// - **W25N04LV**, pinned by unit 1. Its banner names the chip and its size, and
///   the stock kernel prints `erase size: 256 KiB, page size: 4096`.
/// - **W25N04KV**, the part most units carry, from public boot logs
///   **\[COMMUNITY\]**. Fifteen and more units' stock loaders, AXON 1.6 to 2.0,
///   print `_SPI_NAND_DEVICE_ID_W25N04K` with `Flash Size=0x20000000` and a pool of
///   250, and the stock kernel prints `erase size: 128 KiB, page size: 2048`. No
///   unit has printed it here.
///
/// A banner that names neither, character for character, opens nothing.
pub const PARTS: [Part; 2] = [
    Part {
        chip: "_SPI_NAND_DEVICE_ID_W25N04L",
        size: 0x2000_0000,
        page: 4096,
        block: 0x4_0000,
    },
    Part {
        chip: "_SPI_NAND_DEVICE_ID_W25N04K",
        size: 0x2000_0000,
        page: 2048,
        block: 0x2_0000,
    },
];

/// The pinned part the banner names, or [`None`].
pub fn part(chip: &str, size: u64) -> Option<Part> {
    PARTS
        .iter()
        .find(|part| part.chip == chip && part.size == size)
        .copied()
}

/// The vendor's logical flash, as the open found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorFlash {
    /// What the boot banner said.
    pub banner: Banner,
    /// The part the banner names.
    pub part: Part,
    /// The block the factory bad-block table is in.
    pub rawb_block: u32,
    /// The factory bad-block table.
    pub rawb: Rawb,
    /// The block the remap table is in.
    pub bmt_block: u32,
    /// The remap table.
    pub bmt: Bmt,
}

impl VendorFlash {
    /// How many blocks the chip has.
    pub fn blocks(&self) -> u32 {
        (self.part.size / u64::from(self.part.block)) as u32
    }

    /// How many blocks lie below the pool.
    pub fn system_blocks(&self) -> u32 {
        self.blocks() - self.banner.pool_blocks
    }

    /// How many blocks the vendor's layer maps one to one: the system blocks, less
    /// one for each factory-bad block. **\[DOC\]**
    pub fn logical_blocks(&self) -> u32 {
        self.system_blocks() - self.rawb.bad.len() as u32
    }

    /// The medium in one line, for a plan: the chip, the pool and both tables.
    ///
    /// The agent compares it whole before a write, as [`soc`](crate::soc) compares
    /// a loader's reply. A table that changed between the plan and the write
    /// therefore stops the write.
    pub fn identity(&self) -> String {
        let list = |items: Vec<String>| {
            if items.is_empty() {
                String::new()
            } else {
                format!(": {}", items.join(", "))
            }
        };
        format!(
            "{}, {} MiB in {} KiB blocks; pool of {} blocks; factory bad-block table in \
             block {} lists {}{}; remap table in block {} maps {}{}",
            self.banner.chip,
            self.part.size >> 20,
            self.part.block >> 10,
            self.banner.pool_blocks,
            self.rawb_block,
            self.rawb.bad.len(),
            list(self.rawb.bad.iter().map(u16::to_string).collect()),
            self.bmt_block,
            self.bmt.mapped.len(),
            list(
                self.bmt
                    .mapped
                    .iter()
                    .map(|(from, to)| format!("{from} to {to}"))
                    .collect()
            ),
        )
    }
}

/// Where the agent keeps a block in the board's RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Buffers {
    /// Where a block arrives from the host: the board's own `loadaddr`.
    pub arrived: u64,
    /// Where a block read from the flash goes, one block above.
    pub read_back: u64,
}

impl Buffers {
    /// Two buffers of `block` bytes from `loadaddr`, checked against where U-Boot
    /// relocated itself.
    fn at(loadaddr: u64, block: u64, relocated_at: Option<u64>) -> Result<Self> {
        let end = loadaddr
            .checked_add(2 * block)
            .ok_or_else(|| Error::Protocol(format!("loadaddr {loadaddr:#x} is not in RAM")))?;
        if let Some(top) = relocated_at
            && end.saturating_add(BELOW_UBOOT) > top
        {
            return Err(Error::Protocol(format!(
                "two blocks from loadaddr {loadaddr:#x} end at {end:#x}, within {} MiB of \
                 where U-Boot runs ({top:#x}). U-Boot's heap and stack lie there, so \
                 pyrographer does not load into it.",
                BELOW_UBOOT >> 20
            )));
        }
        Ok(Self {
            arrived: loadaddr,
            read_back: loadaddr + block,
        })
    }
}

/// How a block reaches the board's RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// By `loady`, over the console.
    Console,
    /// By the board's own `tftpboot`, from a server on this machine.
    Pull {
        /// The board's address.
        board: IpAddr,
        /// Where this machine listens, on port 69 of the address that faces the
        /// board.
        server: SocketAddr,
    },
}

impl Route {
    /// The route in a sentence or two, for a plan.
    pub fn describe(&self) -> String {
        match self {
            Route::Console => "Each block goes to the board's RAM by loady, over the console, \
                 at about 10 KiB a second at 115200 baud."
                .to_string(),
            Route::Pull { board, server } => format!(
                "Each block goes to the board's RAM by its own tftpboot, from {server}, to the \
                 board at {board}. serverip is set for this session only, and nothing is saved."
            ),
        }
    }
}

/// What a person asks of the network route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PullRoute {
    /// The board's address. With none, the loader's own `ipaddr`. With one,
    /// `ipaddr` is set to it for this session, in RAM.
    pub board: Option<IpAddr>,
}

/// The network route, once it is proved.
struct Network<N: Datagram> {
    net: N,
    listener: Listener<N::Socket>,
    board: IpAddr,
}

/// Whether a failed load left the board at its prompt, so a block can be sent
/// again. [`tftp::pull_through_uboot`] stops `tftpboot` and finds the prompt before
/// it reports a transfer's failure.
fn load_failed_at_prompt(err: &Error) -> bool {
    matches!(
        err,
        Error::LoadMismatch { .. }
            | Error::NoRequest { .. }
            | Error::Unanswered { .. }
            | Error::NotListening(_)
            | Error::DeviceRefused { .. }
    )
}

/// The loader's prompt, and whether the agent is still in step with it.
struct Prompt<S: Serial> {
    uboot: UBoot<S>,
    desynchronized: bool,
}

impl<S: Serial> Prompt<S> {
    /// Refuse a command on a prompt the agent has fallen out of step with.
    fn live(&self) -> Result<()> {
        if self.desynchronized {
            Err(Error::Desynchronized)
        } else {
            Ok(())
        }
    }

    /// Fall out of step on an error that leaves the board's state unknown.
    fn note<T>(&mut self, result: Result<T>) -> Result<T> {
        if let Err(err) = &result
            && loses_step(err)
        {
            self.desynchronized = true;
        }
        result
    }

    /// Run a `flash` command and read its verdict.
    async fn flash(&mut self, command: FlashCommand) -> Result<()> {
        self.live()?;
        let typed = command.command();
        let printed = match command {
            FlashCommand::Write { .. } => {
                self.uboot
                    .run_dotted(&typed, &mut |_| {}, &Cancel::new())
                    .await
            }
            _ => self.uboot.run(&typed, &mut |_| {}, &Cancel::new()).await,
        };
        let printed = self.note(printed)?;
        let outcome = match ecnt::verdict(&printed, &command) {
            Verdict::Done => Ok(()),
            Verdict::Remapped(said) => Err(Error::FlashRemapped {
                command: typed,
                said,
            }),
            Verdict::Unread(said) => Err(Error::Protocol(format!(
                "`{typed}` printed something pyrographer does not read as its answer, so it \
                 stopped: {said}"
            ))),
        };
        self.note(outcome)
    }

    /// Copy `len` bytes of the board's RAM at `address` to the host.
    async fn capture(&mut self, address: u64, len: u64) -> Result<Vec<u8>> {
        self.live()?;
        let mut out = SyncWriter::new(Vec::with_capacity(len as usize));
        let captured = self
            .uboot
            .capture(
                address,
                len,
                &mut out,
                &mut |_| {},
                &mut |_| {},
                &Cancel::new(),
            )
            .await;
        self.note(captured)?;
        Ok(out.into_inner())
    }

    /// The board's CRC-32 of `len` bytes of RAM at `address`.
    async fn crc32(&mut self, address: u64, len: u64) -> Result<u32> {
        self.live()?;
        let sum = self
            .uboot
            .crc32(address, len, &mut |_| {}, &Cancel::new())
            .await;
        self.note(sum)
    }

    /// Put `data` in the board's RAM at `address` by `loady`.
    async fn load(&mut self, address: u64, name: &str, data: &[u8]) -> Result<()> {
        self.live()?;
        let loaded = self
            .uboot
            .load_ymodem(
                address,
                name,
                data,
                &mut |_| {},
                &mut |_| {},
                &mut |_| {},
                &Cancel::new(),
            )
            .await;
        self.note(loaded)
    }

    /// Put `data` in the board's RAM at `address` by `tftpboot`, served as `name`,
    /// and check it with the board's `crc32`.
    ///
    /// A failed transfer that left the board at its prompt keeps the agent in step,
    /// so the block can go again.
    async fn pull<N: Datagram>(
        &mut self,
        network: &mut Network<N>,
        address: u64,
        name: &str,
        data: &[u8],
    ) -> Result<()> {
        self.live()?;
        network.listener.serve_as(name)?;
        let mut file = data.to_vec();
        let pulled = tftp::pull_through_uboot(
            &mut self.uboot,
            &mut network.net,
            &mut network.listener,
            &UBootPull {
                board: Some(network.board),
                address: Some(address),
                bytes: data.len() as u64,
            },
            &mut file,
            &mut |_| {},
            &mut |_| {},
            &mut |_| {},
            &Cancel::new(),
        )
        .await;
        match pulled {
            Ok(_) => Ok(()),
            Err(err) if load_failed_at_prompt(&err) || matches!(err, Error::InvalidRequest(_)) => {
                Err(err)
            }
            Err(err) => self.note(Err(err)),
        }
    }

    /// Read page 0 of `block` into `ram`, and bring its first `len` bytes back.
    async fn page(&mut self, part: &Part, block: u32, len: usize, ram: u64) -> Result<Vec<u8>> {
        let flash = u64::from(block) * u64::from(part.block);
        self.flash(FlashCommand::Read {
            flash,
            len: u64::from(part.page),
            ram,
        })
        .await?;
        self.capture(ram, len as u64).await
    }
}

/// Whether an error leaves the agent out of step with the board.
///
/// A refusal made before anything was sent, a cancel, and a mismatch the agent
/// found and reported all leave the board at its prompt. Anything else means the
/// console did not answer as expected, or the vendor layer changed its tables.
fn loses_step(err: &Error) -> bool {
    !matches!(
        err,
        Error::Canceled
            | Error::InvalidRequest(_)
            | Error::LoadMismatch { .. }
            | Error::VerifyMismatch { .. }
    )
}

/// A U-Boot prompt driven as a flash agent.
///
/// Its one medium is the vendor `flash` command of an EcoNet U-Boot, as the
/// [module documentation](self) describes. It holds the serial line for its whole
/// life, so nothing else can type at the prompt while it is open. Where the network
/// route is set up, it holds the network and its listener on port 69 too.
///
/// `N` is the platform's network, [`Transport::Net`](crate::transport::Transport::Net).
/// An agent opens on its console, and takes a network only once asked to.
pub struct UBootAgent<S: Serial, N: Datagram> {
    prompt: Prompt<S>,
    flash: VendorFlash,
    buffers: Buffers,
    commands: Vec<String>,
    network: Option<Network<N>>,
    id: crate::agent::AgentId,
}

impl<S: Serial, N: Datagram> UBootAgent<S, N> {
    /// Which agent this is, as [`AgentId`](crate::agent::AgentId)
    /// describes.
    pub(crate) fn id(&self) -> crate::agent::AgentId {
        self.id
    }

    /// Open the vendor flash behind the stock loader on `serial`, from a power-on.
    ///
    /// The person powers the board on while this waits, as the
    /// [module documentation](self#opening) describes. The boot log goes to `sink`
    /// as it arrives. Nothing the agent types afterward is shown, because what
    /// `md.b` prints is the flash's contents.
    ///
    /// `cancel` stops the wait for the power-on. Once the prompt is reached, the open
    /// runs to its end.
    pub async fn open_vendor_flash(
        serial: S,
        sink: ConsoleSink<'_>,
        cancel: &Cancel,
    ) -> Result<Self> {
        let mut uboot = UBoot::new(serial)
            .with_prompt(ECNT_PROMPT)
            .with_interrupt_at(InterruptAt::Countdown);
        let mut boot_log = Vec::new();
        {
            let mut tee = |bytes: &[u8]| {
                boot_log.extend_from_slice(bytes);
                sink(bytes);
            };
            uboot
                .wait_for_boot(POWER_ON_READS, &mut tee, cancel)
                .await?;
            uboot.interrupt_autoboot(&mut tee, cancel).await?;
        }
        // The agent's commands take no cancel, so a board that resets under one into
        // something that keeps printing must not hold its wait for hours.
        let mut prompt = Prompt {
            uboot: uboot.with_quiet_in_all(QUIET_IN_ALL),
            desynchronized: false,
        };

        let banner = ecnt::banner(&boot_log).ok_or_else(|| {
            Error::Protocol(
                "the board reached its prompt without printing the banner that names its \
                 flash. The stock loader names its flash only at power-on. Power the board off, \
                 then run this again and power it on while pyrographer waits."
                    .to_string(),
            )
        })?;
        let part = part(&banner.chip, banner.flash_size).ok_or_else(|| {
            Error::InvalidRequest(format!(
                "the loader names its flash {} with {:#x} bytes. pyrographer knows the pages and \
                 blocks of {} only, and opens no other part.",
                banner.chip,
                banner.flash_size,
                PARTS.map(|part| part.chip).join(", ")
            ))
        })?;
        let blocks = (part.size / u64::from(part.block)) as u32;
        if banner.pool_blocks == 0 || banner.pool_blocks >= blocks {
            return Err(Error::Protocol(format!(
                "the banner gives a pool of {} blocks, on a chip of {blocks}",
                banner.pool_blocks
            )));
        }

        let help = prompt.uboot.run("help", &mut |_| {}, &Cancel::new()).await;
        let have = uboot_reply::commands(&prompt.note(help)?);
        if let Some((name, does)) = REQUIRED
            .iter()
            .find(|(name, _)| !have.iter().any(|have| have == name))
        {
            return Err(Error::Protocol(format!(
                "the loader's help lists no `{name}` command, and the agent needs one that \
                 {does}"
            )));
        }

        let loadaddr = prompt
            .uboot
            .variable("loadaddr", &mut |_| {}, &Cancel::new())
            .await;
        let loadaddr = prompt.note(loadaddr)?;
        let loadaddr = loadaddr
            .as_deref()
            .and_then(|value| crate::codec::hex_u64(value.trim().trim_start_matches("0x")))
            .ok_or_else(|| {
                Error::Protocol(format!(
                    "the loader's loadaddr is {}, which is not an address to load into",
                    loadaddr.as_deref().unwrap_or("not set")
                ))
            })?;
        let buffers = Buffers::at(loadaddr, u64::from(part.block), banner.relocated_at)?;

        let system_blocks = blocks - banner.pool_blocks;
        let scan = TABLE_SCAN.min(banner.pool_blocks);
        let mut found_rawb = None;
        for block in system_blocks..system_blocks + scan {
            let page = prompt
                .page(&part, block, ecnt::RAWB_LEN, buffers.read_back)
                .await?;
            if let Some(table) = ecnt::rawb(&page, system_blocks) {
                found_rawb = Some((block, table));
                break;
            }
        }
        let Some((rawb_block, rawb)) = found_rawb else {
            return Err(Error::Protocol(format!(
                "no block from {system_blocks} to {} reads as the factory bad-block table. The \
                 loader rebuilds a table it cannot find at its next boot, so pyrographer writes \
                 nothing until one reads.",
                system_blocks + scan - 1
            )));
        };

        let bmt_len = ecnt::bmt_len(banner.pool_blocks);
        let mut found_bmt = None;
        for block in (blocks - scan..blocks).rev() {
            let page = prompt
                .page(&part, block, bmt_len, buffers.read_back)
                .await?;
            if let Some(table) = ecnt::bmt(&page, banner.pool_blocks) {
                found_bmt = Some((block, table));
                break;
            }
        }
        let Some((bmt_block, bmt)) = found_bmt else {
            return Err(Error::Protocol(format!(
                "no block from {} down to {} reads as the remap table for a pool of {} blocks",
                blocks - 1,
                blocks - scan,
                banner.pool_blocks
            )));
        };

        Ok(Self {
            id: crate::agent::AgentId::next(),
            prompt,
            flash: VendorFlash {
                banner,
                part,
                rawb_block,
                rawb,
                bmt_block,
                bmt,
            },
            buffers,
            commands: have,
            network: None,
        })
    }

    /// Load each block by the board's own `tftpboot` from now on, served from this
    /// machine over `net`.
    ///
    /// It sets the route up and proves it before it is used:
    ///
    /// 1. The loader's `help` must list `tftpboot`.
    /// 2. The board's address is `route.board`, or the loader's `ipaddr`.
    /// 3. A listener is bound on port 69 of the address that faces the board. A
    ///    port this program lacks the privilege for is
    ///    [`Error::PrivilegedPort`], with the remedy.
    /// 4. [`PROBE_BYTES`] go to the second buffer by `tftpboot`, and the board's
    ///    `crc32` of them must be the host's. That proves the cable, the addresses
    ///    and the firewall before a plan names the route.
    ///
    /// `serverip` is set for the session, in RAM, and nothing is saved. A route that
    /// fails leaves the console route in place and the board at its prompt, and the
    /// error says why.
    pub async fn route_by_pull(&mut self, mut net: N, route: PullRoute) -> Result<Route> {
        self.prompt.live()?;
        if !self.commands.iter().any(|name| name == "tftpboot") {
            return Err(Error::InvalidRequest(
                "the loader's help lists no tftpboot, so a block cannot reach its RAM over \
                 the network. Use the console route"
                    .to_string(),
            ));
        }
        let board = match route.board {
            Some(board) => board,
            None => {
                let said = self
                    .prompt
                    .uboot
                    .variable("ipaddr", &mut |_| {}, &Cancel::new())
                    .await;
                let said = self.prompt.note(said)?;
                let said = said.ok_or_else(|| {
                    Error::InvalidRequest(
                        "the loader has no ipaddr. Name the board's address, on this machine's \
                         subnet"
                            .to_string(),
                    )
                })?;
                said.trim().parse::<IpAddr>().map_err(|_| {
                    Error::Protocol(format!(
                        "the loader's ipaddr is {said:?}, which is not an address"
                    ))
                })?
            }
        };
        let facing = tftp::facing(&mut net, SocketAddr::new(board, PORT)).await?;
        let listener = tftp::listen(&mut net, SocketAddr::new(facing, PORT), PROBE_NAME).await?;
        let mut network = Network {
            net,
            listener,
            board,
        };
        let probe: Vec<u8> = (0..PROBE_BYTES)
            .map(|i| (i as u32).wrapping_mul(2_654_435_761).rotate_left(11) as u8)
            .collect();
        self.prompt
            .pull(&mut network, self.buffers.read_back, PROBE_NAME, &probe)
            .await?;
        let route = Route::Pull {
            board,
            server: network.listener.local(),
        };
        self.network = Some(network);
        Ok(route)
    }

    /// How a block reaches the board's RAM.
    pub fn route(&self) -> Route {
        match &self.network {
            None => Route::Console,
            Some(network) => Route::Pull {
                board: network.board,
                server: network.listener.local(),
            },
        }
    }

    /// The medium, as the open found it.
    pub fn vendor_flash(&self) -> &VendorFlash {
        &self.flash
    }

    /// Where the agent keeps a block in the board's RAM.
    pub fn buffers(&self) -> Buffers {
        self.buffers
    }

    /// The prompt the agent types at.
    pub fn prompt(&self) -> &str {
        self.prompt.uboot.prompt()
    }

    /// The sector this agent addresses in: one erase block.
    pub fn sector_size(&self) -> u32 {
        self.flash.part.block
    }

    /// The logical flash's geometry, from what the open read. It asks nothing.
    pub fn info(&self) -> FlashInfo {
        FlashInfo {
            size_bytes: u64::from(self.flash.logical_blocks()) * u64::from(self.flash.part.block),
            sector_size: self.flash.part.block,
            chip_id: Some(self.flash.banner.chip.as_bytes().to_vec()),
        }
    }

    /// Whether the agent has fallen out of step with the board, and refuses every
    /// command.
    pub fn is_desynchronized(&self) -> bool {
        self.prompt.desynchronized
    }

    /// The logical end, past which the vendor's command addresses its own tables.
    pub fn address_ceiling(&self) -> AddressCeiling {
        AddressCeiling {
            past_last: u64::from(self.flash.logical_blocks()),
            why: "past the logical end the stock loader's flash command addresses the chip \
                  itself, where its own bad-block tables are kept",
        }
    }

    /// What the medium supports.
    ///
    /// It keeps no partition table on the flash. The stock layout is in its
    /// kernel's command line. It erases only inside a write.
    pub fn caps(&self) -> Caps {
        Caps {
            can_erase: false,
            has_partitions: false,
            can_verify: true,
            can_address_raw_lba: true,
        }
    }

    /// Why a write through this agent would be refused, or [`None`].
    ///
    /// An agent that opened has read the banner, pinned the part and found both
    /// tables. It has nothing to refuse until it falls out of step.
    pub fn write_refusal(&self) -> Option<String> {
        self.prompt.desynchronized.then(|| {
            "this agent is out of step with the board. Power-cycle the board and open it again"
                .to_string()
        })
    }

    /// Read both tables again, and return the medium's identity.
    ///
    /// A table that no longer reads, or reads differently from the open, means the
    /// vendor's layer changed underneath the agent. The answer is then
    /// [`Error::Protocol`], and the agent refuses every command after it.
    pub async fn identity(&mut self) -> Result<Vec<u8>> {
        self.prompt.live()?;
        let part = self.flash.part;
        let ram = self.buffers.read_back;
        let page = self
            .prompt
            .page(&part, self.flash.rawb_block, ecnt::RAWB_LEN, ram)
            .await?;
        let rawb = ecnt::rawb(&page, self.flash.system_blocks());
        let pool = self.flash.banner.pool_blocks;
        let page = self
            .prompt
            .page(&part, self.flash.bmt_block, ecnt::bmt_len(pool), ram)
            .await?;
        let bmt = ecnt::bmt(&page, pool);
        if rawb.as_ref() != Some(&self.flash.rawb) || bmt.as_ref() != Some(&self.flash.bmt) {
            self.prompt.desynchronized = true;
            return Err(Error::Protocol(format!(
                "the vendor's tables no longer read as they did when the agent opened \
                 (blocks {} and {}). Nothing was written. Take a physical backup, then \
                 power-cycle the board and plan again.",
                self.flash.rawb_block, self.flash.bmt_block
            )));
        }
        Ok(self.flash.identity().into_bytes())
    }

    /// Where the block `lba` lies on the flash, for a transfer of `bytes`, checked
    /// against the logical end.
    ///
    /// A transfer is one block: the agent's two buffers in the board's RAM each
    /// hold one, and a longer one would run past them.
    fn span(&self, lba: u64, bytes: usize) -> Result<(u64, u64)> {
        let block = u64::from(self.flash.part.block);
        let bytes = bytes as u64;
        if bytes != block {
            return Err(Error::InvalidRequest(format!(
                "the vendor flash moves one block of {block} bytes at a time, and {bytes} bytes \
                 is not one"
            )));
        }
        let end = lba.saturating_add(1);
        let past_last = u64::from(self.flash.logical_blocks());
        if end > past_last {
            return Err(Error::InvalidRequest(format!(
                "blocks {lba} to {} run past block {past_last}, the vendor flash's logical end",
                end - 1
            )));
        }
        Ok((lba * block, bytes))
    }

    /// Fill `buf` with the blocks from `lba`, read over the console.
    pub async fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<()> {
        self.prompt.live()?;
        let (flash, len) = self.span(lba, buf.len())?;
        let ram = self.buffers.read_back;
        self.prompt
            .flash(FlashCommand::Read { flash, len, ram })
            .await?;
        let bytes = self.prompt.capture(ram, len).await?;
        buf.copy_from_slice(&bytes);
        Ok(())
    }

    /// Write `data` to the blocks from `lba`: into RAM, checked, then erased and
    /// programmed.
    ///
    /// It is steps 1 and 2 of [a write](self#a-write). Step 3 is
    /// [`compare_on_board`](Self::compare_on_board), which the write loop calls
    /// next.
    ///
    /// **This is the raw block interface, and it carries no gate.**
    /// [`verbs::flash`](crate::verbs::flash) gates a write, and calls this.
    pub async fn write(&mut self, lba: u64, data: &[u8]) -> Result<()> {
        self.prompt.live()?;
        let (flash, len) = self.span(lba, data.len())?;
        let ram = self.buffers.arrived;
        let file = crc32(data);
        let name = format!("block{lba}.bin");

        let mut attempt = 0;
        loop {
            attempt += 1;
            let loaded = match &mut self.network {
                Some(network) => self.prompt.pull(network, ram, &name, data).await,
                None => {
                    self.prompt.load(ram, &name, data).await?;
                    let board = self.prompt.crc32(ram, len).await?;
                    if board == file {
                        Ok(())
                    } else {
                        Err(Error::LoadMismatch {
                            address: ram,
                            bytes: len,
                            board,
                            file,
                        })
                    }
                }
            };
            match loaded {
                Ok(()) => break,
                Err(err) if load_failed_at_prompt(&err) && attempt < LOAD_ATTEMPTS => {}
                Err(err) => return Err(err),
            }
        }

        self.prompt
            .flash(FlashCommand::Erase { flash, len })
            .await?;
        // From here the block is erased and its bytes are only in RAM. A failure
        // says so, and gives the line that finishes the block.
        let write = FlashCommand::Write { flash, len, ram };
        self.prompt
            .flash(write)
            .await
            .map_err(|cause| Error::BlockErased {
                flash,
                len,
                write: write.command(),
                cause: Box::new(cause),
            })
    }

    /// Read the blocks from `lba` into RAM on the board, and compare them there with
    /// `expected`.
    ///
    /// The blocks that hold `expected` are read whole, and the board's `crc32` covers
    /// exactly `expected`'s bytes. Only the commands and their answers cross the line.
    /// A disagreement is narrowed by the `crc32` of halves to the first byte that
    /// differs, which `md.b` reads. [`None`] means the two agree.
    pub async fn compare_on_board(
        &mut self,
        lba: u64,
        expected: &[u8],
    ) -> Result<Option<Difference>> {
        self.prompt.live()?;
        let block = self.flash.part.block as usize;
        let (flash, len) = self.span(lba, expected.len().div_ceil(block) * block)?;
        let ram = self.buffers.read_back;
        self.prompt
            .flash(FlashCommand::Read { flash, len, ram })
            .await?;
        if self.prompt.crc32(ram, expected.len() as u64).await? == crc32(expected) {
            return Ok(None);
        }

        // The first difference lies in [low, high). A half whose sums agree holds no
        // difference, so the search moves past it.
        let (mut low, mut high) = (0usize, expected.len());
        while high - low > 1 {
            let middle = low + (high - low) / 2;
            let board = self
                .prompt
                .crc32(ram + low as u64, (middle - low) as u64)
                .await?;
            if board == crc32(&expected[low..middle]) {
                low = middle;
            } else {
                high = middle;
            }
        }
        let found = self.prompt.capture(ram + low as u64, 1).await?[0];
        if found == expected[low] {
            self.prompt.desynchronized = true;
            return Err(Error::Protocol(format!(
                "the board's crc32 says the block from {lba} differs, and the byte its halves \
                 point at, {low:#x}, agrees"
            )));
        }
        Ok(Some(Difference {
            offset: low as u64,
            found,
        }))
    }
}

#[cfg(test)]
mod tests;
