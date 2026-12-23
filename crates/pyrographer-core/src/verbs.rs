//! The verbs: high-level operations written once for every backend.
//!
//! `list` needs no device. Every other verb is generic over the [`Transport`], so
//! one implementation covers every backend in the [`FlashAgent`] enum.
//!
//! The long verbs stream. A Rockchip eMMC can exceed 100 GiB, so [`dump`] moves one
//! window at a time from the device into a caller-supplied sink. [`verify`]
//! compares one window at a time against a caller-supplied source. Neither holds
//! the image in memory. The window is also the unit at which progress is reported
//! and cancellation is checked.
//!
//! A verb therefore consumes two async seams and implements neither. Device bytes
//! cross [`Transport`]. Image bytes cross [`ImageReader`] and [`ImageWriter`],
//! which a file implements under the CLI and a `Blob` under the web flasher.
//! [`crate::image`] explains why that seam is async rather than [`std::io`].
//!
//! ## The gated write path
//!
//! A write to flash runs in four steps: plan, confirmation, write and read-back. A
//! write cannot skip any of them.
//!
//! The plan comes from [`plan_write`], which takes a raw LBA that somebody worked
//! out, or from [`plan_write_partition`], which takes a partition name. Either one
//! asks the device for its geometry, its loader's answer to which SoC it is on, and
//! its partition table. It sends only read commands, and returns a [`WritePlan`].
//! Producing the plan and stopping there is the dry run.
//!
//! The table is read however the range was chosen, so every plan reports which
//! partitions the write would land in. *"The whole of `uboot`"* is a description a
//! person can recognize as wrong, and *"sector 16384"* is not. A name also gives the
//! range an end, so [`plan_write_partition`] refuses an image too big for the
//! partition it names.
//!
//! The plan then reads the start of each of those partitions, and [`contents`]
//! names what it finds. *"The whole of `rootfs`, which now holds an ext4
//! filesystem"* says what the write destroys as well as where it lands. A write
//! that begins outside every partition is read at its first sector too, which is
//! where a bootloader sits. The plan names a format it finds there in
//! [`WritePlan::unpartitioned`].
//!
//! The image is judged too. [`image_refusal`] reads its first bytes and refuses a
//! file a tool unpacks first, such as a compressed stream or an archive. A front-end
//! asks it before it plans, and [`flash`] asks it again before the first window.
//!
//! A front-end can learn whether a write will be refused before it asks a person to
//! confirm one. [`write_refusal`] answers before any plan exists, and
//! [`plan_refusal`] answers for the write a plan describes. On a backend with a
//! loader, this is the wrong-loader gate: the loader's answer must equal the reply
//! pinned for the SoC the caller named.
//!
//! Confirmation is a value. [`WritePlan::confirm`] consumes the plan and returns a
//! [`ConfirmedWrite`], and [`flash`] accepts nothing else. A write nobody agreed to
//! is therefore a compile error, not a matter for code review.
//!
//! [`flash`] makes the same check [`plan_refusal`] makes, through the same function.
//! The refusal a person is shown and the refusal the write makes therefore cannot
//! differ. Just before the first window, it asks the loader for its SoC again and
//! checks that answer too. Only then does it write.
//!
//! Every write is read back, and the read-back cannot be turned off.
//! [`FlashAgent::read_back`] decides when it runs. A per-window read-back stops at
//! the first window that differs, with [`Error::VerifyMismatch`]. A read-back after
//! commit compares a CRC-32 of each window once the device has committed the
//! region, and reports a difference as [`Error::CommitMismatch`]. A backend that
//! cannot read back at all is refused before any byte is written.
//!
//! [`clone`] and [`write_table`] follow the same path with a different source. A
//! clone is planned by [`plan_clone`] and confirmed as a [`ConfirmedClone`]. A table
//! write is planned as a [`SegmentedPlan`] and confirmed as a
//! [`ConfirmedSegmentedWrite`], and [`segmented_refusal`] answers for it. Both write
//! through the same write-then-read-back loop as [`flash`].

use crate::agent::{AddressCeiling, AgentId, FlashAgent, FlashInfo, KnownMedium, ReadBack};
use crate::bootstrap;
use crate::bootstrap::ingenic::IngenicLoader;
use crate::codec::contents::{self, Contents, Format};
use crate::codec::crc::crc32;
use crate::codec::fit;
use crate::codec::gpt;
use crate::codec::idb::{self, IdbImage};
use crate::codec::ingenic_boot::BootRomIdentity;
use crate::codec::rkboot::LoaderImage;
use crate::codec::rkfw;
use crate::codec::rkparam;
use crate::codec::rockusb;
use crate::codec::splhdr;
#[cfg(not(target_arch = "wasm32"))]
use crate::discovery::{self, DeviceInfo};
use crate::fill::{FillReport, FillScanner};
use crate::firmware::{self, ForwardReader, Package};
use crate::image::{BoxFuture, ImageReader, ImageWriter, SyncReader};
use crate::layout::Layout;
use crate::partition::{
    self, GptRepair, GptRepairPart, Overlap, ParamRepair, Partition, PartitionTable, TableFormat,
    TableRecovery,
};
use crate::progress::{Cancel, Progress, ProgressSink};
use crate::soc::Soc;
use crate::transport::Transport;
use crate::{Error, Result};

/// How much a streaming verb moves between progress events and cancellation
/// checks.
///
/// At this size the per-window overhead is negligible against the transfer. A
/// canceled dump still stops promptly, and a progress bar advances often enough to
/// show that the transfer is running.
const WINDOW_BYTES: u64 = 1 << 20;

/// What went wrong with an image, without the sentence around it.
///
/// The two halves of an image failure are known in two places. The image seam
/// knows the cause, such as a file that ran out or a `Blob` that could not be
/// sliced. The verb knows the offset it had reached and the length it was
/// promised. The seam therefore reports the cause alone, the verb writes the
/// sentence, and this function joins the two.
///
/// An error other than [`Error::Io`] came from somewhere other than the image, and
/// is rendered unchanged.
fn cause(err: Error) -> String {
    match err {
        Error::Io(message) => message,
        other => other.to_string(),
    }
}

/// List connected devices in a boot or recovery state.
///
/// It is the one verb that needs no device. It is native-only, because a browser
/// cannot scan a bus, as [`crate::discovery`] explains.
///
/// It reads the bus once and classifies every device with
/// [`discovery::classify`]. A Rockchip board, an Ingenic camera and a phone in
/// fastboot on the same host therefore all appear. Each carries the
/// [`Vendor`](crate::discovery::Vendor) that its verbs dispatch on.
#[cfg(not(target_arch = "wasm32"))]
pub fn list() -> Result<Vec<DeviceInfo>> {
    discovery::list()
}

/// Report flash geometry from a connected device.
pub async fn info<T: Transport>(agent: &mut FlashAgent<T>) -> Result<FlashInfo> {
    agent.info().await
}

/// Ask the running loader what SoC it is on, and return its answer raw.
///
/// This is the evidence the wrong-loader refusal compares, asked on its own. It
/// sends one read command, changes nothing, and returns the bytes as they arrived.
///
/// The reply is returned undecoded, because the gate compares it whole. The gate
/// matches it byte for byte against the reply pinned for a named SoC
/// ([`soc`](crate::soc)), and decodes no fields. The same raw value pins a new
/// SoC: run this against a board whose part is known, and record the answer.
pub async fn chip_version<T: Transport>(agent: &mut FlashAgent<T>) -> Result<Vec<u8>> {
    agent.chip_version().await
}

/// Ask the running loader what it says it can do.
///
/// It is the device's counterpart to [`caps`](FlashAgent::caps). `caps` is
/// pyrographer's account of what a backend implements, and this is the device's
/// account of what it will serve. A backend with nothing to report answers `None`.
///
/// It sends a read command that changes nothing, so any board can be asked. The
/// answer is a report, and no verb refuses on it. [`FlashAgent::capability`]
/// explains why a flag that no board has been seen to set is not grounds for a
/// refusal.
pub async fn capability<T: Transport>(
    agent: &mut FlashAgent<T>,
) -> Result<Option<rockusb::Capability>> {
    agent.capability().await
}

/// Ask which storage medium the backend is currently addressing.
///
/// Every LBA a verb takes is an offset into one medium. On a board with more than
/// one medium populated, the same sector number names more than one place. This is
/// the device's own answer to which one. Every write plan asks it, as
/// [`MediumAnswer`] describes, and `pyrographer storage` asks it alone. A backend
/// that addresses no single medium answers `None`.
pub async fn storage_medium<T: Transport>(
    agent: &mut FlashAgent<T>,
) -> Result<Option<rockusb::StorageMedium>> {
    agent.storage_medium().await
}

/// Point the loader at another storage medium, and confirm the switch.
///
/// rockusb addresses one medium at a time, and the loader chooses which when it
/// starts. On a board with an eMMC and an SD card, or a SPI NOR and an eMMC, this
/// is how the other one is reached. `K_FW_SWITCH_STORAGE` reports no result of its
/// own. The loader is therefore asked which medium it addresses afterwards, and
/// that answer is returned.
///
/// rockchiprs sends the command the same way, and rkdeveloptool's `cs` lists `1`
/// for eMMC, `2` for an SD card and `9` for SPI NOR. On a ROCK 4D, `cs 2` aimed
/// rkbin's RK3576 loader at the board's SD card, and a write through it booted
/// **\[COMMUNITY\]**.
///
/// It writes no flash. It changes what every later sector number means. A plan
/// made before it is refused afterwards with [`Error::MediumChanged`]. A plan made
/// after it says which medium it is on.
///
/// An answer naming another medium is [`Error::StorageNotSwitched`] with that
/// medium. A loader that refuses the confirming question is the same error with
/// none. A DFU board and a block device have no medium to switch, and return
/// [`Error::NotImplemented`].
pub async fn switch_storage<T: Transport>(
    agent: &mut FlashAgent<T>,
    medium: rockusb::StorageMedium,
) -> Result<rockusb::StorageMedium> {
    agent.switch_storage(medium).await?;
    let answered = match agent.storage_medium().await {
        Ok(Some(answered)) => answered,
        Ok(None) => {
            return Err(Error::StorageNotSwitched {
                asked: medium,
                answered: None,
            });
        }
        Err(_) if !agent.is_desynchronized() => {
            return Err(Error::StorageNotSwitched {
                asked: medium,
                answered: None,
            });
        }
        Err(error) => return Err(error),
    };
    if answered != medium {
        return Err(Error::StorageNotSwitched {
            asked: medium,
            answered: Some(answered),
        });
    }
    Ok(answered)
}

/// Bring a maskrom board to loader mode by uploading `loader` into it.
///
/// It acts on a bare [`Transport`] rather than a [`FlashAgent`]. A maskrom board
/// has no reachable flash, so there is no agent to hold until this verb makes the
/// flash reachable. Before a byte goes out, it asks [`loader_blob_refusal`] whether
/// the file claims the SoC named in `soc`. It then uploads the loader's 471 and 472
/// sections over the download-boot control transfers, as [`crate::bootstrap`]
/// describes. It reports through `progress`, and stops once `cancel` is set.
///
/// On success, the board re-enumerates in loader mode as a *different* USB device
/// from the one uploaded to. This is verified against a real RK3576 (2026-07-17).
/// The `0x0472` jump tore down the maskrom device, and a loader appeared at a new
/// address about three seconds later.
///
/// The caller finds the loader again with a fresh discovery. A scripted transport
/// cannot model one device leaving the bus and another arriving, so that step is
/// exercised on hardware and not in the tests.
pub async fn download_boot<T: Transport>(
    transport: &mut T,
    loader: &LoaderImage,
    soc: Option<Soc>,
    progress: ProgressSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    if let Some(refusal) = loader_blob_refusal(soc, loader) {
        return Err(refusal);
    }
    bootstrap::download_boot(transport, loader, progress, cancel).await
}

/// Why this loader file would be refused for this SoC, or `None`.
///
/// It is asked over the file alone, with no device open. It compares the
/// container's own claim about which SoC it was built for, before a byte goes out.
///
/// It is the only gate the maskrom bootstrap can have, and it is weaker than the
/// write path's. [`plan_refusal`] compares a *loader's* answer against pinned
/// bytes. A maskrom board gives no such answer: it serves no chip-version query,
/// and its SRAM cannot be read back. Once the wrong blob is running, nothing is left
/// to ask.
///
/// The claim was written by whoever built the file. This check therefore catches
/// **the wrong file picked**, the mistake a person makes at a bench with a
/// directory full of `_loader.bin` files. It does not attest to what the file
/// contains, and a file that passes is not thereby known good.
///
/// `None` means the upload goes ahead. It covers three situations, and only the
/// first is a check that passed:
///
/// - The container claims the named SoC.
/// - **No SoC was named.** The upload is then the explicit, ungated act a person
///   chose.
/// - **Nothing can be judged.** A loader built from bare stage files carries no
///   container, and so makes no claim. Or the named SoC has no pinned container
///   sample to compare against.
///
/// [`download_boot`] enforces this answer by calling this function, so what a
/// front-end shows and what the upload does cannot differ.
pub fn loader_blob_refusal(soc: Option<Soc>, loader: &LoaderImage) -> Option<Error> {
    container_claim_refusal(soc, loader.chip)
}

/// [`loader_blob_refusal`] over the container's claim alone, so a firmware plan,
/// which keeps the claim and not the container, judges it the same way.
fn container_claim_refusal(soc: Option<Soc>, chip: Option<[u8; 4]>) -> Option<Error> {
    let soc = soc?;
    let chip = chip?;
    match soc.claimed_by_container(&chip) {
        Some(true) | None => None,
        Some(false) => Some(Error::LoaderBlobMismatch {
            named: soc.name(),
            // `claimed_by_container` answered `Some`, so a pinned value is there.
            expected: soc.container_chip().unwrap_or_default().to_vec(),
            found: chip.to_vec(),
        }),
    }
}

/// Bring an Ingenic XBurst board from its boot ROM to DFU mode by uploading a
/// loader.
///
/// It is the Ingenic counterpart of [`download_boot`], and also acts on a bare
/// [`Transport`] rather than a [`FlashAgent`]. A board in its boot ROM has no
/// reachable flash until a DFU-capable U-Boot runs on it. This verb uploads the
/// loader's two stages over the `VR_*` bootstrap protocol, as
/// [`bootstrap::ingenic`] describes. It reports through `progress`, and stops once
/// `cancel` is set.
///
/// It returns the board's identity, read at the one point in the flow where it is
/// readable. The caller binds it to the board's port with a
/// [`CarriedIdentity`](bootstrap::ingenic::CarriedIdentity). The DFU gadget that
/// comes up there is handed it, and the write gate compares it.
///
/// On success, the board re-enumerates as a DFU gadget, a *different* USB device.
/// The caller finds it again with a fresh discovery, as after a Rockchip loader
/// re-enumerates. The whole upload sequence is **\[UNVERIFIED\]**: it has not yet
/// run on an Ingenic board.
pub async fn ingenic_download_boot<T: Transport>(
    transport: &mut T,
    loader: &IngenicLoader,
    progress: ProgressSink<'_>,
    cancel: &Cancel,
) -> Result<BootRomIdentity> {
    bootstrap::ingenic::download_boot(transport, loader, progress, cancel).await
}

/// Ask an Ingenic boot ROM who it is, and upload nothing.
///
/// It is the Ingenic counterpart of [`chip_version`]: the magic, the SoC ID
/// register and the eFuse window, read from a board in its boot ROM. The board can
/// still take a bootstrap afterward. Running it on a board whose part is known is
/// how a `soc` entry is pinned. [`bootstrap::ingenic::identify`] describes the
/// reads.
pub async fn ingenic_identify<T: Transport>(transport: &mut T) -> Result<BootRomIdentity> {
    bootstrap::ingenic::identify(transport).await
}

/// Refuse a read of `sectors` sectors from `lba` that runs past the device's end,
/// from what the device says its size is.
///
/// [`dump`] and [`verify`] read window by window, so a range past the end fails at
/// its last window, after everything before it. On a disk that is hours of reading.
/// A front-end asks this first, before it creates a file. A device that reaches its
/// flash by named region has no device-wide end to compare with, and its region
/// bounds the read.
pub async fn check_read_range<T: Transport>(
    agent: &mut FlashAgent<T>,
    lba: u64,
    sectors: u64,
) -> Result<()> {
    if sectors == 0 {
        return Err(nothing_to_read());
    }
    if !agent.caps().can_address_raw_lba {
        return Ok(());
    }
    let flash = agent.info().await?;
    let total = flash.size_bytes / u64::from(flash.sector_size.max(1));
    match lba.checked_add(sectors) {
        Some(end) if end <= total => Ok(()),
        _ => Err(Error::InvalidRequest(format!(
            "{sectors} sectors from sector {lba} run past the end of the device, which has \
             {total} sectors. Nothing was read"
        ))),
    }
}

/// The refusal of a dump or a verify of no sectors.
///
/// Read as a success, a verify of nothing would report that the flash matches, and
/// a dump of nothing would put an empty file where an image is expected. An image
/// whose length reads as zero is often a device node given where a file belongs.
fn nothing_to_read() -> Error {
    Error::InvalidRequest(
        "there is nothing to read: the length is zero. A verify of nothing would match any \
         flash. If the image is a device node, name a file instead"
            .to_string(),
    )
}

/// Read `sectors` sectors from `lba` and stream them to `out`.
///
/// It emits [`Progress`] as it goes, and stops between windows once `cancel` is
/// set. A canceled dump therefore leaves the device idle, not partway through a
/// command. The bytes already written to `out` stay written, and the caller decides
/// what to do with a partial image.
///
/// Every window is also scanned for constant fill, and the returned [`FillReport`]
/// holds what the scan found. A large run of one repeated byte with a success
/// status is what a silent read failure looks like. A dump across one looks
/// complete and is not, as [`crate::fill`] explains. The report is empty on a
/// healthy read, and a caller may ignore it.
pub async fn dump<T: Transport>(
    agent: &mut FlashAgent<T>,
    lba: u64,
    sectors: u64,
    out: &mut dyn ImageWriter,
    progress: ProgressSink<'_>,
    cancel: &Cancel,
) -> Result<FillReport> {
    if sectors == 0 {
        return Err(nothing_to_read());
    }
    let sector_size = u64::from(agent.sector_size());
    // Checked, because `total_bytes` is a promise: `Progress::Started` announces
    // it and a caller renders a percentage against it, so a silent wrap would
    // make the promise a lie before the read failed for reasons of its own. It
    // also bounds every accumulator in the loop below, which is why none of them
    // needs a check of its own.
    let total_bytes = sectors.checked_mul(sector_size).ok_or_else(|| {
        Error::InvalidRequest(format!(
            "{sectors} sectors of {sector_size} bytes is more bytes than a byte count can hold"
        ))
    })?;
    let window_sectors = agent.window_sectors(WINDOW_BYTES);

    progress(Progress::Started { total_bytes });

    let mut buf = vec![0u8; (window_sectors * sector_size) as usize];
    let mut scanner = FillScanner::new(agent.sector_size());
    let mut at = lba;
    let mut remaining = sectors;
    let mut done_bytes = 0u64;

    while remaining > 0 {
        if cancel.is_canceled() {
            return Err(Error::Canceled);
        }

        let n = remaining.min(window_sectors);
        let window = &mut buf[..(n * sector_size) as usize];

        agent.read(at, window).await?;
        scanner.observe(at, window);
        out.write_all(window)
            .await
            .map_err(|e| Error::Io(format!("cannot write the dump: {}", cause(e))))?;

        at += n;
        remaining -= n;
        done_bytes += n * sector_size;
        progress(Progress::Advanced {
            done_bytes,
            total_bytes,
        });
    }

    out.flush()
        .await
        .map_err(|e| Error::Io(format!("cannot flush the dump: {}", cause(e))))?;
    progress(Progress::Finished { done_bytes });
    Ok(scanner.finish())
}

/// Read the device's partition table, or `None` for a device with no table.
///
/// `Ok(None)` is a finding, not a failure. A board holding a raw image, or a blank
/// one, has no table and is not broken. A table that is present and fails
/// validation is [`Error::CorruptTable`], so a damaged table is never reported as
/// an empty list of partitions.
///
/// A GPT with a damaged primary copy and an intact backup is returned recovered,
/// with [`PartitionTable::recovery`] set. The partitions are the backup's, and the
/// recovery note says the primary is damaged. A primary whose signature is gone is
/// recovered the same way, where nothing else on the device answers for it. A GPT
/// that announces itself and has no intact copy is [`Error::CorruptTable`].
/// [`partition::read`] describes each.
///
/// [`PartitionTable::recovery`]: crate::partition::PartitionTable::recovery
///
/// Only read commands are sent.
pub async fn partitions<T: Transport>(agent: &mut FlashAgent<T>) -> Result<Option<PartitionTable>> {
    let flash = geometry(agent).await?;
    partition::read(agent, &flash).await
}

/// The partition called `name`, from the device's own table.
///
/// The name is matched exactly, for the reason [`PartitionTable::find`] gives. A
/// device with no table cannot resolve a name. Unlike [`partitions`], this function
/// therefore returns an error for a device with no table.
pub async fn find_partition<T: Transport>(
    agent: &mut FlashAgent<T>,
    name: &str,
) -> Result<Partition> {
    let flash = geometry(agent).await?;
    let table = read_table(agent, &flash).await?;
    Ok(table.require()?.find(name)?.clone())
}

/// The device's geometry, refusing one whose sectors have no size.
///
/// Every plan divides by the sector size, in more places than one. A device
/// reports a real size, and a DFU board's is its transfer size, which its descriptor
/// parser refuses at zero. This is asked before the first division, so a zero from
/// anywhere is an error that names the geometry rather than a panic.
async fn geometry<T: Transport>(agent: &mut FlashAgent<T>) -> Result<FlashInfo> {
    let flash = agent.info().await?;
    if flash.sector_size == 0 {
        return Err(Error::InvalidRequest(
            "the device reports a sector size of zero, which is not a geometry anything can be \
             addressed against"
                .to_string(),
        ));
    }
    Ok(flash)
}

/// What the device answered when it was asked for its partition table.
///
/// There are three outcomes, not two. A device with no table and a device whose
/// table is damaged are different findings. A write goes ahead on either, and its
/// plan says which one it found.
enum Table {
    /// The device has a table, and it was read.
    Read(PartitionTable),
    /// The device has no table, which is a valid state for a device.
    Absent,
    /// The device has a table, and it fails validation.
    ///
    /// It is carried as a value, not raised as an error. A write is **not** refused
    /// on a damaged table, because writing a fresh table is how a damaged one is
    /// repaired. A refusal here would leave the tool able to diagnose the damage
    /// and unable to repair it. The plan states the damage instead, and the person
    /// decides.
    Damaged {
        /// The format the table announced itself as.
        format: &'static str,
        /// What failed validation.
        detail: String,
    },
}

impl Table {
    /// The table, for an operation that cannot go on without one.
    ///
    /// Resolving a name needs a table. Planning a write does not, because the plan
    /// uses the table only to *describe* the write. That is the difference between
    /// this method and [`touches`](Self::touches).
    fn require(&self) -> Result<&PartitionTable> {
        match self {
            Table::Read(table) => Ok(table),
            Table::Absent => Err(Error::InvalidRequest(
                "this device has no partition table, so it has no partition to name. Address \
                 the sectors you want by their LBA"
                    .to_string(),
            )),
            Table::Damaged { format, detail } => Err(Error::CorruptTable {
                format,
                detail: detail.clone(),
            }),
        }
    }

    /// Whether the table is a DFU board's, whose partitions are separate regions
    /// rather than ranges of one device.
    fn is_regions(&self) -> bool {
        matches!(self, Table::Read(table) if table.format == TableFormat::DfuAltInfo)
    }

    /// The copy the table was recovered from, where its primary is damaged.
    fn recovery(&self) -> Option<TableRecovery> {
        match self {
            Table::Read(table) => table.recovery.clone(),
            Table::Absent | Table::Damaged { .. } => None,
        }
    }

    /// What the table says about the `sectors` sectors starting at `lba`.
    fn touches(&self, lba: u64, sectors: u64) -> Touches {
        match self {
            Table::Read(table) => Touches::Partitions(table.overlaps(lba, sectors)),
            Table::Absent => Touches::NoTable,
            Table::Damaged { format, detail } => Touches::UnreadableTable {
                format,
                detail: detail.clone(),
            },
        }
    }
}

/// Read the device's partition table, keeping a damaged one rather than raising
/// it.
///
/// A device with no table and a device with a damaged one are different findings.
/// This is the one place that turns that difference into data a plan can carry.
/// Any other failure is returned as an error, such as a device that stopped
/// answering or a desynchronized agent. That failure ends the plan, so there is
/// nothing for the plan to carry.
async fn read_table<T: Transport>(agent: &mut FlashAgent<T>, flash: &FlashInfo) -> Result<Table> {
    match partition::read(agent, flash).await {
        Ok(Some(table)) => Ok(Table::Read(table)),
        Ok(None) => Ok(Table::Absent),
        Err(Error::CorruptTable { format, detail }) => Ok(Table::Damaged { format, detail }),
        Err(other) => Err(other),
    }
}

/// One past the last sector a plan's reads can reach.
///
/// It is the end of the flash, or the backend's address ceiling where that is
/// lower. A DFU board has no end of the flash in its LBA space. Each region sits in
/// a slice of its own, far past the sum of their sizes, so only the ceiling bounds
/// a read there. The region's own length bounds it first.
fn readable_end<T: Transport>(
    agent: &FlashAgent<T>,
    flash: &FlashInfo,
    ceiling: AddressCeiling,
) -> u64 {
    if !agent.caps().can_address_raw_lba {
        return ceiling.past_last;
    }
    (flash.size_bytes / u64::from(flash.sector_size.max(1))).min(ceiling.past_last)
}

/// Read the start of every partition a planned write lands in, and record what
/// each holds.
///
/// Each read starts at the partition's first sector and runs for at most
/// [`contents::PROBE_LEN`] bytes. It stops short at the partition's end and at
/// [`readable_end`]. A partition that starts past the last is left unread. Only
/// read commands are sent, so this is on the dry run's path too. A read that fails
/// ends the plan, as a failure in [`survey`] does.
///
/// A DFU region is read from its start, which is the one place a DFU read can
/// begin.
async fn read_holdings<T: Transport>(
    agent: &mut FlashAgent<T>,
    touches: &mut Touches,
    flash: &FlashInfo,
    ceiling: AddressCeiling,
) -> Result<()> {
    let Touches::Partitions(overlaps) = touches else {
        return Ok(());
    };
    // `plan` refused a zero sector size before any caller reaches this.
    let sector_size = u64::from(flash.sector_size);
    let readable = readable_end(agent, flash, ceiling);
    let probe_sectors = (contents::PROBE_LEN as u64).div_ceil(sector_size);
    for overlap in overlaps.iter_mut() {
        let sectors = probe_sectors
            .min(overlap.total)
            .min(readable.saturating_sub(overlap.first_lba));
        if sectors == 0 {
            continue;
        }
        let mut head = vec![0u8; (sectors * sector_size) as usize];
        agent.read(overlap.first_lba, &mut head).await?;
        overlap.holds = Some(contents::identify(&head));
    }
    Ok(())
}

/// Read the FIT a planned write covers at [`ROCKCHIP_UBOOT_SECTOR`], where the
/// partition holding that sector begins with a Rockchip ID block.
///
/// That partition holds a board's whole boot chain, as edk2-rk3576 lays its
/// firmware out, and its first sectors name only the ID block. The FIT is read
/// for at most [`contents::PROBE_LEN`] bytes, stopping short at the partition's
/// end, the flash's end and the backend's address ceiling. It returns `None` when
/// the write does not cover the sector, the device's sectors are not 512 bytes,
/// no such partition holds it, or what is there is no FIT. Only read commands are
/// sent.
async fn read_fit<T: Transport>(
    agent: &mut FlashAgent<T>,
    plan: &WritePlan,
    ceiling: AddressCeiling,
) -> Result<Option<FitInRange>> {
    let at = ROCKCHIP_UBOOT_SECTOR;
    let end = plan.lba.saturating_add(plan.sectors);
    if plan.flash.sector_size != 512 || !(plan.lba <= at && at < end) {
        return Ok(None);
    }
    // A DFU region is read from its start alone, so no sector inside one can be
    // looked at by itself.
    if !agent.caps().can_address_raw_lba {
        return Ok(None);
    }
    let Touches::Partitions(overlaps) = &plan.touches else {
        return Ok(None);
    };
    let Some(holder) = overlaps.iter().find(|overlap| {
        overlap.first_lba < at
            && at < overlap.first_lba.saturating_add(overlap.total)
            && matches!(
                overlap.holds,
                Some(Contents::Format(
                    Format::RockchipIdBlock | Format::RockchipLegacyIdBlock
                ))
            )
    }) else {
        return Ok(None);
    };
    let readable = readable_end(agent, &plan.flash, ceiling);
    // `holder` was found by the same saturating sum, so the difference cannot wrap.
    // A table's own numbers can reach the end of the sector address.
    let sectors = (contents::PROBE_LEN as u64 / 512)
        .min(holder.first_lba.saturating_add(holder.total) - at)
        .min(readable.saturating_sub(at));
    if sectors == 0 {
        return Ok(None);
    }
    let mut head = vec![0u8; (sectors * 512) as usize];
    agent.read(at, &mut head).await?;
    Ok(fit::read(&head).map(|fit| FitInRange { lba: at, fit }))
}

/// Work out which stretches of a planned write lie outside every partition, and
/// read what the write begins on where it begins in one.
///
/// Every such stretch is returned, so a write that runs out of a partition into a
/// gap says so. Only a stretch the write begins in is read. It is read from the
/// write's first sector to the next partition, for at most [`contents::PROBE_LEN`]
/// bytes, and stops short at [`readable_end`], as [`read_holdings`] does. That is
/// where a bootloader sits, ahead of the first partition.
///
/// A device with no table, or a damaged one, has no stretch to report, because only
/// a table says where the partitions begin. Neither does a DFU board, whose regions
/// are its whole address space.
async fn read_unpartitioned<T: Transport>(
    agent: &mut FlashAgent<T>,
    plan: &WritePlan,
    table: &Table,
    ceiling: AddressCeiling,
) -> Result<Vec<Unpartitioned>> {
    let Table::Read(read) = table else {
        return Ok(Vec::new());
    };
    if table.is_regions() {
        return Ok(Vec::new());
    }
    let mut stretches: Vec<Unpartitioned> = read
        .outside(plan.lba, plan.sectors)
        .into_iter()
        .map(|(first_lba, sectors)| Unpartitioned {
            first_lba,
            sectors,
            holds: None,
        })
        .collect();
    let Some(next_partition) = read.unpartitioned_from(plan.lba) else {
        return Ok(stretches);
    };
    let Some(leading) = stretches.first_mut() else {
        return Ok(stretches);
    };

    // `plan` refused a zero sector size before any caller reaches this.
    let sector_size = u64::from(plan.flash.sector_size);
    let readable = readable_end(agent, &plan.flash, ceiling);
    let probe_sectors = (contents::PROBE_LEN as u64).div_ceil(sector_size);
    let sectors = probe_sectors
        .min(next_partition.saturating_sub(plan.lba))
        .min(readable.saturating_sub(plan.lba));
    if sectors == 0 {
        return Ok(stretches);
    }
    let mut head = vec![0u8; (sectors * sector_size) as usize];
    agent.read(plan.lba, &mut head).await?;

    // What the stretch holds where the write begins. Failing that, the first
    // bootloader that begins at a sector the write reaches: a write from sector 0 of
    // an Allwinner card begins on its MBR, and its boot0 is at sector 16, in bytes
    // already read.
    leading.holds = match contents::identify(&head) {
        Contents::Format(format) => Some(Held {
            lba: plan.lba,
            format,
        }),
        _ => (1..sectors.min(leading.sectors)).find_map(|index| {
            let at = (index * sector_size) as usize;
            contents::boot_stage(&head[at..]).map(|format| Held {
                lba: plan.lba + index,
                format,
            })
        }),
    };
    Ok(stretches)
}

/// What the device's partition table says about the range a write covers.
///
/// It names what the write would overwrite. A write plan reads the device's
/// partition table to produce it, so the table is read before every write and not
/// only on request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Touches {
    /// The device has no partition table, so the plan cannot say what the range
    /// holds.
    ///
    /// The write is planned against the flash's geometry alone.
    NoTable,

    /// The device has a table that fails validation, so pyrographer cannot say what
    /// the range holds.
    ///
    /// The write is planned anyway, and is not refused, because writing a fresh
    /// table is how a damaged one is repaired. A person about to overwrite the
    /// board still needs to know that the partition map is missing. The plan
    /// therefore states that, rather than showing an empty map.
    UnreadableTable {
        /// The format the table announced itself as.
        format: &'static str,
        /// What failed validation.
        detail: String,
    },

    /// The table was read, and these are the partitions the range lands in.
    ///
    /// A plain write's plan also reads what each partition holds now, into
    /// [`Overlap::holds`].
    ///
    /// **An empty list does not mean the write is safe.** It means the range is in
    /// no partition. On a Rockchip board, the bootloader lives outside every
    /// partition. Such a write is therefore either exactly what was meant or a
    /// write into a gap. A caller presents it as a range outside every partition.
    Partitions(Vec<Overlap>),
}

/// One contiguous run of bytes that a multi-segment write lays down.
///
/// A table write can cover more than one range. Repairing a Rockchip parameter
/// rewrites every damaged copy of it. Authoring a GPT lays down the primary near
/// the front, and the backup in the last sector. Each of those runs is a segment,
/// such as a rebuilt GPT copy or a parameter block. A person consents to the whole
/// set at once. Each segment therefore carries a description for the plan to show,
/// where it lands, and the exact bytes that go there.
///
/// The bytes are held whole, in memory. A table copy is a header and a small entry
/// array, or a kilobyte of text, not a flash image. It therefore travels with the
/// plan. A clone's whole-flash source, by contrast, must be read from a device as
/// the write runs. The write pads the final sector, exactly as a single-image write
/// does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    /// What this run is, in words for a person, such as "the primary GPT (sector 1
    /// onward)" or "the parameter copy at sector 0x400".
    pub what: String,
    /// The first sector it lands on.
    pub lba: u64,
    /// The exact bytes written there.
    ///
    /// Their length is what the plan reports and what the write lays down before
    /// padding the final sector.
    pub bytes: Vec<u8>,
    /// Which of the device's partitions this range lands in, for the plan to show.
    ///
    /// It is the same [`Touches`] a plain write's plan carries, and it comes from the
    /// table the device has before the write. A repair restores that table, so it
    /// lands outside every partition, which is [`Touches::Partitions`] with an empty
    /// list. An authored table replaces it. A partition of the old table that runs to
    /// the last sector then loses its tail to a backup GPT, and this names it.
    pub touches: Touches,
}

/// What a write would do, in full, before any of it happens.
///
/// [`plan_write`] or [`plan_write_partition`] produces it. Both query the device
/// and send nothing that changes it. A caller renders the plan, and a person reads
/// it. Only then does [`WritePlan::confirm`] turn it into the [`ConfirmedWrite`]
/// that [`flash`] accepts. Producing a plan and stopping there is the dry run,
/// which is the write's own code path stopped one step short.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WritePlan {
    /// The first sector the write touches.
    pub lba: u64,
    /// How many bytes of the image are written.
    pub image_bytes: u64,
    /// How many bytes pad the final sector out to a whole one.
    ///
    /// The protocol addresses sectors, so an image that does not end on a sector
    /// boundary still occupies the whole of its last one.
    pub padding_bytes: u64,
    /// The byte the padding is made of, as [`FlashAgent::pad_byte`] gives it.
    pub pad_byte: u8,
    /// How many sectors the write touches, image and padding together.
    pub sectors: u64,
    /// The geometry of the flash that contains the range, as the device reports it.
    pub flash: FlashInfo,
    /// Which medium the range is on, in the loader's words. See [`MediumAnswer`].
    pub medium: MediumAnswer,
    /// The running loader's raw answer to which SoC it is on.
    ///
    /// The loader that answers this is the loader that would do the writing. This is
    /// the evidence the wrong-loader refusal compares, and the plan carries it for
    /// the person deciding whether to confirm. It stays raw with the gate armed.
    /// [`plan_refusal`] compares it against the exact reply pinned for
    /// [`soc`](WritePlan::soc). A front-end renders the same bytes, so a person sees
    /// what the gate compared.
    pub chip_version: Vec<u8>,
    /// The SoC the caller named this write for, or `None`.
    ///
    /// It is the other half of the wrong-loader comparison. `Some` means the name
    /// has a pinned reply, because [`Soc::parse`] refuses every other name. `None`
    /// means no SoC was named. A write to a board is then refused rather than
    /// guessing one. A block device has no loader, and the gate exempts it.
    /// The SoC travels with the plan, so the plan a person confirms is the plan the
    /// gate checks.
    pub soc: Option<Soc>,
    /// Which of the device's partitions the write would land in, how much of each,
    /// and what each holds now.
    ///
    /// This is the part of the plan a person checks against their intent.
    /// `LBA 16384, 8192 sectors` is a fact about arithmetic. *"The whole of `uboot`,
    /// and the first 100 sectors of `trust`"* is a fact about the board. A person
    /// who reads it before confirming can catch a write aimed at the wrong place.
    pub touches: Touches,
    /// When this write would be proved to have landed.
    ///
    /// The read-back is mandatory on every backend, but it runs at different points
    /// on different backends, and the point changes what a failure costs.
    /// [`PerWindow`](ReadBack::PerWindow) stops at the first bad window, so a
    /// mismatch costs one window. [`AfterCommit`](ReadBack::AfterCommit) cannot read
    /// back until the region is committed, so a mismatch is found with the whole
    /// region already written.
    ///
    /// The plan carries this so a person learns it before confirming. StarFive
    /// recovery shows its `can_verify: false` to the person confirming it for the
    /// same reason.
    pub read_back: ReadBack,
    /// How each window reaches the device, in one sentence, where the backend has
    /// more than one way and the person chose one, or `None`.
    /// [`FlashAgent::route`] gives it.
    pub route: Option<String>,
    /// The agent the plan was made over. A write through any other is refused, as
    /// [`AgentId`] describes.
    pub agent: AgentId,
    /// The stretches of the write that lie outside every partition, in their order
    /// on the flash.
    ///
    /// [`Touches`] names the partitions a write lands in, and a bootloader lies in
    /// none of them. On an Allwinner card, boot0 sits at sector 16, ahead of
    /// partition 1. A write there lands outside every partition, and the first
    /// stretch names the boot0 it destroys. A write that runs out of a partition
    /// into a gap has a stretch after it. [`plan_write`] describes the reading.
    pub unpartitioned: Vec<Unpartitioned>,
    /// Which copy of the partition table the plan was read from, where the primary
    /// is damaged, or `None`.
    ///
    /// [`touches`](Self::touches), and the range of a write aimed by name, come from
    /// the device's table. A table recovered from its backup can be older than the
    /// damaged primary, because a tool can have rewritten only the primary. The
    /// partitions it names can then be somewhere else. A front-end shows
    /// [`TableRecovery::describe`] where a person confirms the write.
    pub recovery: Option<TableRecovery>,
    /// The FIT the write covers at [`ROCKCHIP_UBOOT_SECTOR`], inside a partition
    /// that begins with a Rockchip ID block, or `None`.
    ///
    /// The firmware edk2-rk3576 builds is laid out that way. One partition from
    /// sector 64 holds the SPL, and from sector 16384 a FIT. The FIT's last image
    /// keeps the board's saved UEFI settings. The partition's first sectors name
    /// only the ID block, so the plan reads the FIT too.
    /// [`describe_fit`](Self::describe_fit) says which of its images the write
    /// covers.
    pub fit: Option<FitInRange>,
    /// The bootloader the image begins with, where this write starts it at a sector
    /// its BootROM does not read, or `None`.
    ///
    /// A plan is made from a length, and knows nothing of the image's bytes. This is
    /// `None` until [`note_placement`](Self::note_placement) is given the image's
    /// first bytes. It is a caution for the person confirming the write, and
    /// refuses nothing.
    pub misplaced: Option<Misplaced>,
}

/// A FIT a write covers, and the images its tree lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FitInRange {
    /// The sector the FIT begins at.
    pub lba: u64,
    /// The FIT's image list, as [`fit::read`] gives it.
    pub fit: fit::Fit,
}

/// The sector Rockchip's default storage map puts U-Boot at, where its SPL loads
/// U-Boot's FIT from. **\[DOC\]**
///
/// It is the map's convention and not a BootROM fact. The BootROM reads only the
/// ID block at sector 64, and the ID block's SPL decides where U-Boot is.
pub const ROCKCHIP_UBOOT_SECTOR: u64 = 16384;

/// A bootloader image aimed at a sector its BootROM does not read it from.
///
/// A BootROM reads its bootloader from a fixed place on an SD card or an eMMC,
/// ahead of every partition. An image that begins with such a bootloader boots
/// only when the write starts there. A bare `idbloader.img` written from sector 0
/// is the usual way to get it wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Misplaced {
    /// The bootloader the image begins with.
    pub holds: Format,
    /// The sector the write starts at, in the device's own sectors.
    pub lba: u64,
    /// The device's sector size in bytes.
    pub sector_size: u32,
}

/// Where a BootROM reads the bootloader `format` on an SD card or an eMMC's user
/// area: the 512-byte sectors, and the sentence that says so. `None` for a format
/// no BootROM reads from a fixed sector.
///
/// Each is from U-Boot's own board documentation. **\[DOC\]**
///
/// - A Rockchip ID block goes to sector 64 (`doc/board/rockchip/rockchip.rst`).
/// - An Allwinner boot0 goes to sector 16. SoCs from the H3 on also look at sector
///   256. On an eMMC boot partition it goes to sector 0
///   (`doc/board/allwinner/sunxi.rst`).
/// - An Amlogic boot image goes to sector 1 (`doc/board/amlogic/spl.rst`).
///
/// Other media differ. U-Boot's Rockchip image for SPI flash is written from
/// offset 0, so the table speaks only of a card.
fn card_boot_sectors(format: &Format) -> Option<(&'static [u64], &'static str)> {
    match format {
        Format::RockchipIdBlock | Format::RockchipLegacyIdBlock => Some((
            &[64],
            "A Rockchip BootROM reads an ID block from sector 64 of an eMMC or an SD card.",
        )),
        Format::AllwinnerBoot0(_) => Some((
            &[16, 256],
            "An Allwinner BootROM reads a boot0 from sector 16 of an SD card or an eMMC, and \
             SoCs from the H3 on also read sector 256. It reads sector 0 only on an eMMC boot \
             partition or SPI flash.",
        )),
        Format::AmlogicBoot => Some((
            &[1],
            "An Amlogic BootROM reads its boot image from sector 1 of an SD card or an eMMC.",
        )),
        _ => None,
    }
}

impl Misplaced {
    /// The caution, as sentences for a plan.
    ///
    /// For example, `The image begins with a Rockchip ID block (RKNS). A Rockchip
    /// BootROM reads an ID block from sector 64 of an eMMC or an SD card. This
    /// write starts at sector 0.`
    pub fn describe(&self) -> String {
        let rule = card_boot_sectors(&self.holds).map_or("", |(_, rule)| rule);
        let counted = if self.sector_size == 512 {
            String::new()
        } else {
            format!(
                " Those sectors are 512 bytes each, and this device's are {}, so the write \
                 starts at byte {}.",
                self.sector_size,
                self.lba.saturating_mul(u64::from(self.sector_size))
            )
        };
        format!(
            "The image begins with {}. {rule} This write starts at sector {}.{counted}",
            self.holds.describe(),
            self.lba
        )
    }
}

/// A stretch of a planned write that lies outside every partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unpartitioned {
    /// The stretch's first sector.
    pub first_lba: u64,
    /// How many of the write's sectors lie in the stretch.
    pub sectors: u64,
    /// The format the stretch holds, or `None` where nothing was recognized there.
    ///
    /// Only the stretch a write begins in is read, so it is `None` for every other.
    pub holds: Option<Held>,
}

/// A format found in an [`Unpartitioned`] stretch, and the sector it begins at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    /// The sector the format begins at. It can be past the stretch's first: an
    /// Allwinner boot0 sits at sector 16, after the card's MBR.
    pub lba: u64,
    /// The format.
    pub format: Format,
}

impl Unpartitioned {
    /// The stretch and what it holds, as a sentence for a plan.
    ///
    /// For example, `sectors 16-1023 lie outside every partition, and hold an
    /// Allwinner boot0 (eGON.BT0, checksum intact)`.
    pub fn describe(&self) -> String {
        let (place, hold) = match self.sectors {
            1 => (
                format!("sector {} lies outside every partition", self.first_lba),
                "holds",
            ),
            sectors => (
                format!(
                    "sectors {}-{} lie outside every partition",
                    self.first_lba,
                    self.first_lba.saturating_add(sectors.saturating_sub(1))
                ),
                "hold",
            ),
        };
        match &self.holds {
            None => place,
            Some(held) if held.lba == self.first_lba => {
                format!("{place}, and {hold} {}", held.format.describe())
            }
            Some(held) => format!(
                "{place}, and {hold} {} from sector {}",
                held.format.describe(),
                held.lba
            ),
        }
    }
}

/// Which storage medium the loader said it is addressing, as a plan carries it.
///
/// rockusb addresses one medium at a time, and every sector number in a plan is a
/// sector of that medium. On a board with an eMMC and a SPI NOR both populated, the
/// loader chooses which, and the same command writes either one. The plan carries
/// the loader's own answer, so the person confirming a write reads which medium it
/// lands on.
///
/// Every plan asks once, right after the loader names its SoC. A loader that
/// refuses the question is still in step with the device, and the plan says it
/// was not told. It can refuse with a failed status, or by stalling the reply and
/// then failing the command. A question that loses the exchange fails the plan,
/// before anything is written, and the error names the question. The
/// RK3588 usbplug answers `02 00 00 00`, eMMC, verified on hardware. Whether the
/// RK3576 SPL loader answers is not yet measured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediumAnswer {
    /// Nothing was asked, because the backend has no medium to be pointed away
    /// from. A DFU board's regions are named by its own U-Boot, and a block
    /// device is the medium.
    NotAsked,
    /// The loader answered.
    Answered(rockusb::StorageMedium),
    /// The loader refused the question, with the reason. The agent is still in
    /// step with the device.
    NotAnswered(String),
}

impl MediumAnswer {
    /// The answer as a plan's row says it, or `None` where nothing was asked.
    ///
    /// For example, `eMMC, the medium the loader is addressing`.
    pub fn describe(&self) -> Option<String> {
        match self {
            MediumAnswer::NotAsked => None,
            MediumAnswer::Answered(rockusb::StorageMedium::Unknown(index)) => Some(format!(
                "medium {index}, which the loader is addressing and pyrographer has no name for"
            )),
            MediumAnswer::Answered(medium) => Some(format!(
                "{}, the medium the loader is addressing",
                medium.name()
            )),
            MediumAnswer::NotAnswered(why) => Some(format!(
                "not reported. The loader refused the question ({why}), so the sectors are on \
                 whichever medium it chose"
            )),
        }
    }
}

impl WritePlan {
    /// Note in [`misplaced`](Self::misplaced) whether the image begins with a
    /// bootloader that this write starts at a sector its BootROM does not read.
    ///
    /// `first` is the image's first bytes, the [`IMAGE_HEAD_LEN`] a front-end
    /// already reads for [`image_refusal`]. [`contents::boot_stage`] names the
    /// bootloader, and the write's first byte is compared with the sectors its
    /// BootROM reads on an SD card or an eMMC.
    ///
    /// Nothing is noted where those sectors do not apply:
    ///
    /// - A device with no device-wide LBA space, by [`raw_lba_refusal`].
    /// - A vendor flash behind a U-Boot prompt, whose sectors are erase blocks of a
    ///   logical disk.
    /// - A loader that answered with a medium other than an eMMC or an SD card.
    ///   A loader that refused the question is treated as a card, and the sentence
    ///   names the media it speaks of.
    pub fn note_placement<T: Transport>(&mut self, agent: &FlashAgent<T>, first: &[u8]) {
        self.misplaced = None;
        if raw_lba_refusal(agent).is_some() || matches!(agent, FlashAgent::UBoot(_)) {
            return;
        }
        if let MediumAnswer::Answered(medium) = &self.medium
            && !matches!(
                medium,
                rockusb::StorageMedium::Emmc
                    | rockusb::StorageMedium::Sd0
                    | rockusb::StorageMedium::Sd1
            )
        {
            return;
        }
        let Some(holds) = contents::boot_stage(first) else {
            return;
        };
        let Some((sectors, _)) = card_boot_sectors(&holds) else {
            return;
        };
        let start = self.lba.saturating_mul(u64::from(self.flash.sector_size));
        if sectors.iter().any(|sector| sector * 512 == start) {
            return;
        }
        self.misplaced = Some(Misplaced {
            holds,
            lba: self.lba,
            sector_size: self.flash.sector_size,
        });
    }

    /// Whether an image write to the SoC this plan names has run on a board, as a
    /// sentence for the plan. `None` where the plan names no SoC.
    ///
    /// It is taken from the same record the book's hardware-support page keeps, as
    /// [`Soc::image_write_on_hardware`] describes. A SoC no write has run on is said
    /// so, and the write is not refused for it.
    pub fn hardware(&self) -> Option<String> {
        let soc = self.soc?;
        Some(match soc.image_write_on_hardware() {
            Some(sentence) => sentence.to_string(),
            None => format!(
                "No image write to an {} has run through pyrographer on a board yet. The \
                 write path is tested against a scripted loader.",
                soc.name().to_uppercase()
            ),
        })
    }

    /// What the write does to the FIT in [`fit`](Self::fit), as sentences for a
    /// plan, or `None` when the plan read no FIT.
    ///
    /// The first names the FIT and its images. A second follows where the FIT
    /// lists an `nvdata` image, and says whether the write reaches it. The firmware
    /// edk2-rk3576 builds keeps a board's saved UEFI settings there
    /// **\[COMMUNITY\]**.
    pub fn describe_fit(&self) -> Option<Vec<String>> {
        let found = self.fit.as_ref()?;
        let names: Vec<String> = found
            .fit
            .images
            .iter()
            .map(|image| format!("`{}`", image.name))
            .collect();
        let more = if found.fit.complete {
            ""
        } else {
            ", and more the plan did not read"
        };
        let mut said = vec![format!(
            "Sector {} holds a FIT image, which a Rockchip SPL loads U-Boot from. Its images \
             are {}{more}.",
            found.lba,
            if names.is_empty() {
                "none".to_string()
            } else {
                names.join(", ")
            }
        )];

        let sector = u64::from(self.flash.sector_size.max(1));
        if let Some(extent) = found.fit.image(fit::NVDATA).and_then(|image| image.data) {
            let first = found.lba + extent.offset / sector;
            let last =
                found.lba + (extent.offset + extent.size.unwrap_or(1).max(1)).div_ceil(sector) - 1;
            let end = self.lba.saturating_add(self.sectors);
            if end <= first {
                said.push(format!(
                    "This write ends at sector {}, before the FIT's `nvdata` image at sectors \
                     {first}-{last}, where edk2-rk3576 keeps the board's saved UEFI settings. \
                     The settings stay.",
                    end - 1
                ));
            } else if self.lba <= last {
                said.push(format!(
                    "This write covers the FIT's `nvdata` image at sectors {first}-{last}, where \
                     edk2-rk3576 keeps the board's saved UEFI settings. They are replaced by \
                     what the image holds at those sectors, and edk2-rk3576's own images hold \
                     the slot erased."
                ));
            }
        }
        Some(said)
    }

    /// Confirm this plan.
    ///
    /// It consumes the plan, so one confirmation permits one write and cannot be
    /// reused for a second.
    pub fn confirm(self) -> ConfirmedWrite {
        ConfirmedWrite(self)
    }
}

/// A [`WritePlan`] a caller has agreed to, and the only thing [`flash`] takes.
///
/// The library never reads stdin, so consent is a value. The caller produces it
/// from a plan the caller has seen. The CLI produces it from a terminal prompt or
/// `--yes`, and the GUI from its plan screen. The library does not distinguish the
/// two.
// Deliberately not `Clone`: a confirmation is consumed by `confirm()`, so one yes
// buys exactly one write. Cloning it would mint a second write from a single act of
// consent, which is the one thing the whole plan/confirm gate exists to prevent.
#[derive(Debug)]
pub struct ConfirmedWrite(WritePlan);

impl ConfirmedWrite {
    /// The plan that was confirmed.
    pub fn plan(&self) -> &WritePlan {
        &self.0
    }
}

/// Plan a write of `image_bytes` bytes starting at `lba`: the dry run.
///
/// It asks the device for its geometry, its loader's account of itself, and its
/// partition table. It checks the range against the geometry and the backend's
/// address ceiling. It records the loader's answer for the wrong-loader gate, and
/// reports what the range covers in the table. It sends nothing that changes the
/// device, so a caller may plan freely. A write that cannot be carried
/// out is refused here, with an error.
///
/// Last, it reads the start of each partition the range lands in, and records what
/// each holds in [`Overlap::holds`]. The plan then says what the write destroys as
/// well as where it lands. Each read is at most [`contents::PROBE_LEN`] bytes.
///
/// A range that begins outside every partition is read at its first sector the
/// same way, up to the next partition. A format found there goes in
/// [`WritePlan::unpartitioned`]. That is where a bootloader sits, and a person
/// reading the plan learns which one the write replaces. A run in no format names
/// nothing there, because the space before a table's first partition is mostly
/// padding. The reading needs a table to say where the partitions are, so a device
/// with none gets no reading.
///
/// A raw LBA is planned against the table, but not *gated* on it. The table is read
/// so the plan can say what the range holds, as [`Touches`] describes. A device
/// with no table, or a damaged one, is planned for all the same. Writing a fresh
/// table is how a damaged one is repaired.
///
/// A device with no device-wide LBA space is refused before it is asked anything,
/// as [`raw_lba_refusal`] describes. Its regions are written by name, through
/// [`plan_write_partition`].
pub async fn plan_write<T: Transport>(
    agent: &mut FlashAgent<T>,
    lba: u64,
    image_bytes: u64,
    soc: Option<Soc>,
) -> Result<WritePlan> {
    if let Some(why) = raw_lba_refusal(agent) {
        return Err(Error::InvalidRequest(format!(
            "{why}. Aim the write at a partition by name instead"
        )));
    }
    let read_back = agent.read_back();
    let ceiling = agent.address_ceiling();
    let (flash, chip_version, medium, table) = survey(agent).await?;
    let mut planned = plan(
        lba,
        image_bytes,
        flash,
        chip_version,
        soc,
        &table,
        read_back,
        ceiling,
    )?;
    planned.medium = medium;
    planned.pad_byte = agent.pad_byte();
    planned.route = agent.route();
    planned.agent = agent.id();
    read_holdings(agent, &mut planned.touches, &planned.flash, ceiling).await?;
    planned.unpartitioned = read_unpartitioned(agent, &planned, &table, ceiling).await?;
    planned.fit = read_fit(agent, &planned, ceiling).await?;
    Ok(planned)
}

/// Plan a write into the partition called `name`: the dry run.
///
/// The range comes from the device's own table, not from a number somebody worked
/// out. An image too big for the partition is refused, as [`Partition::must_hold`]
/// describes. A raw LBA cannot be checked that way, because it does not say where
/// the partition ends.
///
/// A name needs a table. Unlike [`plan_write`], this function therefore refuses a
/// device with no table, or one whose table fails validation.
pub async fn plan_write_partition<T: Transport>(
    agent: &mut FlashAgent<T>,
    name: &str,
    image_bytes: u64,
    soc: Option<Soc>,
) -> Result<WritePlan> {
    let read_back = agent.read_back();
    let ceiling = agent.address_ceiling();
    let (flash, chip_version, medium, table) = survey(agent).await?;

    let partition = table.require()?.find(name)?;
    partition.must_hold(image_bytes, flash.sector_size)?;
    let lba = partition.first_lba;

    let mut planned = plan(
        lba,
        image_bytes,
        flash,
        chip_version,
        soc,
        &table,
        read_back,
        ceiling,
    )?;
    planned.medium = medium;
    planned.pad_byte = agent.pad_byte();
    planned.route = agent.route();
    planned.agent = agent.id();
    read_holdings(agent, &mut planned.touches, &planned.flash, ceiling).await?;
    // A partition's first sector lies inside it, so this reads nothing. It is asked
    // all the same, so both ways of aiming a write build the same plan.
    planned.unpartitioned = read_unpartitioned(agent, &planned, &table, ceiling).await?;
    planned.fit = read_fit(agent, &planned, ceiling).await?;
    Ok(planned)
}

/// Ask the device everything a plan is made of, once.
///
/// It asks for the geometry, the loader's own answers to what it is running on and
/// which medium it is addressing, and the partition table. All of them are read
/// commands, so this function is on the
/// dry run's path and changes nothing. A plan built without asking the device
/// would be a guess, and the write path admits no guesses.
///
/// Every question that does not depend on the range is asked here, so that
/// [`plan`] can be a pure function of the answers. The two entry points, an LBA and
/// a partition name, therefore share one geometry check. What the partitions in the
/// range hold depends on the range, so [`read_holdings`] asks it once the plan has
/// one.
async fn survey<T: Transport>(
    agent: &mut FlashAgent<T>,
) -> Result<(FlashInfo, Vec<u8>, MediumAnswer, Table)> {
    let flash = geometry(agent).await?;
    let chip_version = agent.chip_version().await?;
    let medium = ask_medium(agent).await?;
    let table = read_table(agent, &flash).await?;
    Ok((flash, chip_version, medium, table))
}

/// Work out what a write would do, from what the device said.
///
/// It is pure. Every question was asked in [`survey`], and this function only
/// computes and checks over the answers. Both ways of aiming a write call it, so
/// the geometry check is written once and both make it the same way.
// A plan is a function of everything the device said, and every argument here is
// one of those answers. Grouping them behind a struct would be a type that exists
// to satisfy a count rather than to name anything.
#[allow(clippy::too_many_arguments)]
fn plan(
    lba: u64,
    image_bytes: u64,
    flash: FlashInfo,
    chip_version: Vec<u8>,
    soc: Option<Soc>,
    table: &Table,
    read_back: ReadBack,
    ceiling: AddressCeiling,
) -> Result<WritePlan> {
    let sector_size = u64::from(flash.sector_size);

    // A device reports a real sector size; a hand-built `FlashInfo` might not, and a
    // zero would panic the sector arithmetic below three divisions from here. Caught
    // at the plan, where the message points at the geometry rather than at a
    // division deep in the padding math.
    if sector_size == 0 {
        return Err(Error::InvalidRequest(
            "the device reports a sector size of zero, which is not a geometry a write can be \
             planned against"
                .to_string(),
        ));
    }

    // A zero-byte image writes nothing. It is a plausible shell accident -- a
    // truncated download, an empty file -- and reporting it as a successful no-op
    // (the CLI renders it as an inverted range, "LBA 64 through 63") hides the
    // mistake. Refused at the plan, before anything is confirmed.
    if image_bytes == 0 {
        return Err(Error::InvalidRequest(
            "the image is zero bytes, so there is nothing to write. A truncated or empty file \
             is refused rather than reported as a successful no-op"
                .to_string(),
        ));
    }

    // Checked, as `dump` checks the same shape: an image within a sector of
    // `u64::MAX` would make the padded byte count wrap. A file is never that
    // large, so this bites only a direct caller of the library, but the padding
    // is a promise the plan makes and a wrapped one is a lie -- so it is refused
    // rather than computed.
    let sectors = image_bytes.div_ceil(sector_size);
    let padded = sectors.checked_mul(sector_size).ok_or_else(|| {
        Error::InvalidRequest(format!(
            "an image of {image_bytes} bytes, padded to a whole sector, is more bytes than a byte \
             count can hold"
        ))
    })?;
    let padding_bytes = padded - image_bytes;

    // A write that runs off the end of the part is refused entire rather than
    // truncated to fit. A caller that asked for something impossible is a caller
    // whose intent is not known, and guessing at it over flash is how boards die.
    let flash_sectors = flash.size_bytes / sector_size;
    let end = lba.checked_add(sectors).ok_or_else(|| {
        Error::InvalidRequest(format!(
            "a write of {sectors} sectors from LBA {lba} runs past any sector that can be counted"
        ))
    })?;

    // How far the backend's own addressing reaches is the backend's answer, not
    // this function's: rockusb carries a 32-bit LBA, the DFU agent packs an
    // alt-setting index into the high bits, and a block device is bounded by
    // nothing but the geometry checked just below. A ceiling borrowed from one
    // backend and applied to another refuses writes the device could serve --
    // a disk past 2 TiB, a DFU partition past alt-setting 0 -- and says something
    // untrue about why. Asked here, so a range the wire cannot carry is refused
    // before the first window goes out rather than mid-write at the agent's own
    // range check, with earlier windows already overwritten.
    if end > ceiling.past_last {
        let why = ceiling.why;
        return Err(Error::InvalidRequest(format!(
            "a write ending at sector {end} runs past sector {}, and {why}",
            ceiling.past_last
        )));
    }

    // A DFU board's regions share no geometry. Each has a slice of the LBA space,
    // and the sum of their sizes bounds none of them, so a range there is bounded by
    // the region it was aimed at. `must_hold` made that check before this.
    if !table.is_regions() && end > flash_sectors {
        return Err(Error::InvalidRequest(format!(
            "a write of {sectors} sectors from LBA {lba} ends at sector {end}, past the \
             {flash_sectors} sectors the device reports"
        )));
    }

    // Worked out after the range is known to be possible, because a write that
    // cannot happen has nothing to land in.
    let touches = table.touches(lba, sectors);

    Ok(WritePlan {
        lba,
        image_bytes,
        padding_bytes,
        // Set by the caller, which holds the agent. Zero is every backend's but one.
        pad_byte: 0,
        route: None,
        // Set by the caller too. A run of a larger plan has none of its own, and one
        // left here by mistake matches no agent.
        agent: AgentId::next(),
        sectors,
        flash,
        chip_version,
        soc,
        touches,
        read_back,
        // Asked in the survey, and set by the caller. A firmware run is sized by
        // this function too, and its plan carries the medium once, not per run.
        medium: MediumAnswer::NotAsked,
        // Read by the caller once the plan has a range, as the holdings are.
        unpartitioned: Vec::new(),
        recovery: table.recovery(),
        fit: None,
        // Noted by a front-end, which holds the image's first bytes.
        misplaced: None,
    })
}

/// Copy what a confirmed write will overwrite to `out`, before the write: the whole
/// range of the plan, the padding's sectors included.
///
/// It reads through the agent the write will go through. The copy is therefore
/// what the device holds as the write is about to start. It writes nothing to the
/// device. Writing the copy back at the plan's first sector restores every sector
/// the write touched.
///
/// It is opt-in, because it costs a read of the whole range. That is little on a
/// NOR flash, and as long as the write itself on an eMMC. It takes the
/// confirmation by reference. The range copied is then the range a person agreed
/// to overwrite, and the write that follows takes the same confirmation.
///
/// The read is [`dump`]'s, and so is the [`FillReport`] it returns, for the erased
/// flash it names. A copy that reads back as any other constant fill can be a
/// loader's silent read failure. It is refused as a backup that did not finish.
///
/// A copy that does not finish is [`Error::BackupFailed`], around whatever stopped
/// it. The error says that nothing was written, because the write had not
/// started.
pub async fn back_up<T: Transport>(
    agent: &mut FlashAgent<T>,
    write: &ConfirmedWrite,
    out: &mut dyn ImageWriter,
    progress: ProgressSink<'_>,
    cancel: &Cancel,
) -> Result<FillReport> {
    let plan = write.plan();
    let fill = dump(agent, plan.lba, plan.sectors, out, progress, cancel)
        .await
        .map_err(|why| Error::BackupFailed(Box::new(why)))?;
    // A dump warns about constant fill and leaves the person to judge. Here the
    // write that follows destroys what the copy was to hold, so it does not start.
    if let Some(run) = fill.suspicious().next() {
        return Err(Error::BackupFailed(Box::new(Error::Protocol(format!(
            "{} bytes from sector {} read back as constant {:#04x}, which a loader that cannot \
             serve a read answers with, so the copy does not hold what is there",
            run.bytes(),
            run.first_lba(),
            run.byte()
        )))));
    }
    Ok(fill)
}

/// Write a confirmed image to flash, and read back every window of it.
///
/// It streams from `image`, which supplies exactly the `image_bytes` the plan names.
/// Memory holds one window, not one image, so the read-back holds for a 100 GiB
/// image. [`FlashAgent::read_back`] decides when it runs. Under
/// [`ReadBack::PerWindow`], each window is read back before the next one is
/// written, so a bad block surfaces at the window where it happened. Under
/// [`ReadBack::AfterCommit`], the region is committed first, then read back window
/// by window against a CRC-32 of each window sent.
///
/// The read-back cannot be turned off, and there is no flag for it. Without it, a
/// write reports success on a status the device sent before the block was
/// committed. Both eMMC and NAND can send such a status.
///
/// [`Progress`] counts image bytes. Under per-window read-back, a window counts
/// only once it is both written *and* verified. A rate rendered from it is
/// therefore roughly half the raw bus throughput, because the work is the write
/// and the read-back together.
///
/// A difference stops the write. Under per-window read-back it is
/// [`Error::VerifyMismatch`], at that window. After a commit it is
/// [`Error::CommitMismatch`], naming the window, with the whole region written.
/// Nothing is retried, because a silent retry can make a failing eMMC look healthy.
/// Nothing is rolled back, because the overwritten flash is gone. The caller
/// decides whether the cause is a bad block, the wrong image, or a board to
/// replace.
///
/// # The wrong-loader gate
///
/// A loader match is a precondition of every write to a board. A block device has
/// no loader, and the gate exempts it. The loader the host is talking to must have
/// said what it is running on. The answer must match the SoC the caller named
/// when the write was planned. The comparison is exact: the reply
/// against the bytes pinned for that SoC, as [`Soc`] describes.
///
/// It is enforced here, through the same check [`plan_refusal`] makes, so nothing
/// is written once it fails. Before the first window, the loader in hand is asked
/// again, and its answer is checked the same way. A plan that named no SoC is
/// [`Error::InvalidRequest`]. A loader answering as something else is
/// [`Error::LoaderMismatch`].
pub async fn flash<T: Transport>(
    agent: &mut FlashAgent<T>,
    write: ConfirmedWrite,
    image: &mut dyn ImageReader,
    progress: ProgressSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    plan_match(agent, write.plan())?;
    let plan = write.plan();

    // The image's first bytes, judged before anything is written. A file a tool
    // unpacks is refused here by the same function a front-end asks, and the bytes
    // read to judge it go to the flash first, so nothing is read twice.
    let head_len = plan.image_bytes.min(IMAGE_HEAD_LEN as u64) as usize;
    let mut head = [0u8; IMAGE_HEAD_LEN];
    image
        .read_exact(&mut head[..head_len])
        .await
        .map_err(|e| Error::Io(format!("cannot read the image at byte 0: {}", cause(e))))?;
    if let Some(refusal) = image_refusal(&head[..head_len]) {
        return Err(refusal);
    }
    let mut image = Replayed {
        head: &head[..head_len],
        rest: image,
    };

    // ...and again on the loader actually in hand, in case it is not the one that
    // planned. One read command before the first window.
    reverify_loader(agent, plan).await?;
    // The source names no device, so nothing constrains its transport parameter
    // and it is named here. `T` is as good as any type: `ImageSource::Local`
    // holds no agent, so no value of it is ever built. Its fill report is empty
    // by construction -- a local image crosses no transport -- so it is dropped:
    // a flash reads back the destination, and the source it wrote from is a file.
    write_verified::<T, T>(
        agent,
        plan.lba,
        plan.image_bytes,
        plan.sectors,
        ImageSource::Local(&mut image),
        progress,
        cancel,
    )
    .await?;
    Ok(())
}

/// What the plan of a write that nothing watches says about the board's power.
///
/// A board handed an image to write itself can keep writing for minutes after the
/// last block arrives. A power cut inside that window has left boards unable to
/// boot. A D-Link restarts its copy to the backup half when its power returns.
/// **\[COMMUNITY\]**
///
/// The plan of a TFTP push or serve with no console says it. So does the report
/// when such a transfer ends.
pub const LEAVE_POWERED: &str = "Leave the board powered until it reports a result or restarts \
     on its own. A board can keep writing its flash for minutes after the transfer ends, and a \
     power cut then can leave it unable to boot.";

/// How many of an image's first bytes [`image_refusal`] judges.
///
/// The deepest magic it reads is a tar archive's `ustar`, at byte 257.
pub const IMAGE_HEAD_LEN: usize = 512;

/// Why an image that begins with `first` would be refused, or `None`.
///
/// It refuses a file a tool unpacks before anything of it goes to the flash.
/// Written raw, none of these boots, and the write replaces what was there with
/// bytes that cannot run. [`contents::identify`] names the format, and these kinds
/// are refused:
///
/// - A Rockchip firmware package, its `RKAF` archive, or an RKBOOT loader
///   container.
/// - An Amlogic upgrade package, which holds a board's partition images.
/// - A compressed stream, in any format [`Compression`](contents::Compression)
///   names. A disk image is often published compressed, and is decompressed first.
/// - An Android sparse image, which fastboot expands on the device as it writes.
///   pyrographer writes an image's bytes as they are.
/// - A zip or tar archive, which holds files rather than being an image.
/// - A UF2 file, which a UF2 bootloader unpacks block by block as it is copied to
///   the bootloader's drive.
/// - An NXP Secure Binary 2 file, which a microcontroller's boot ROM receives,
///   checks and unpacks.
///
/// `first` is the image's first [`IMAGE_HEAD_LEN`] bytes, or the whole image when
/// it is shorter. An ID block, which begins `RKNS`, is written raw at sector 64
/// and is not refused. Neither is any other bootloader
/// [`contents::boot_stage`] names, nor a filesystem image, whatever its format.
///
/// [`flash`] enforces this answer on the image it is given, through this function,
/// before a byte goes out. A front-end asks it of a file's first bytes before it
/// plans. A person is then not asked to confirm a write that will be refused.
pub fn image_refusal(first: &[u8]) -> Option<Error> {
    let Contents::Format(format) = contents::identify(first) else {
        return None;
    };
    let why = match format {
        Format::Rockchip(container) => {
            let unpack = match container {
                rkfw::Container::Package | rkfw::Container::Archive => {
                    "A package is written as a whole: its partition images, its partition table \
                     and its ID block, each where it belongs"
                }
                rkfw::Container::Loader => {
                    "Its flash stages are laid out as an ID block, written at sector 64, and its \
                     USB stages are uploaded to a board in maskrom"
                }
            };
            format!(
                "the image is {}, which a tool unpacks before anything of it goes to the flash. \
                 Written raw, it does not boot. {unpack}",
                container.describe()
            )
        }
        Format::Compressed(compression) => format!(
            "the image is {}, which is decompressed before it is written. Written raw, the flash \
             holds the compressed bytes, and nothing boots from them. Decompress it first, with \
             `{}` for example, and write the file that produces",
            compression.describe(),
            compression.decompress_command()
        ),
        Format::AndroidSparse => "the image is an Android sparse image, which fastboot expands \
             on the device as it writes. pyrographer writes an image's bytes as they are, so the \
             flash would hold the sparse encoding. Expand it to a raw image first, with \
             `simg2img` for example"
            .to_string(),
        Format::Zip | Format::Tar => format!(
            "the image is {}, which holds files rather than being an image. Written raw, the \
             flash holds the archive, and nothing boots from it. Extract the image from the \
             archive first, and write that",
            format.describe()
        ),
        Format::AmlogicPackage { .. } => format!(
            "the image is {}, which a tool unpacks before anything of it goes to the flash. \
             Written raw, it does not boot. Its partition images are written one at a time, \
             each where it belongs, so extract them from the package first",
            format.describe()
        ),
        Format::Uf2 { .. } => format!(
            "the image is {}, which a UF2 bootloader unpacks: each block names the flash \
             address its bytes go to. Written raw, the flash holds the blocks with their \
             headers, and nothing runs from them. Copy the file to the drive the board's UF2 \
             bootloader presents, and the bootloader writes each block where it belongs",
            format.describe()
        ),
        Format::NxpSb2 { .. } => format!(
            "the image is {}, which a microcontroller's boot ROM receives, checks and unpacks \
             itself. Written raw, the flash holds the container, and nothing boots from it. \
             Send it to the boot ROM instead, with NXP's `blhost receive-sb-file` for example",
            format.describe()
        ),
        _ => return None,
    };
    Some(Error::InvalidRequest(why))
}

/// An image whose first bytes were already read, read again from the start.
///
/// [`flash`] reads an image's first bytes to judge them, and the image seam has no
/// way back. This serves those bytes first, then the rest of the image.
struct Replayed<'a, 'b> {
    head: &'a [u8],
    rest: &'b mut dyn ImageReader,
}

impl ImageReader for Replayed<'_, '_> {
    fn read_exact<'c>(&'c mut self, buf: &'c mut [u8]) -> BoxFuture<'c, Result<()>> {
        Box::pin(async move {
            let from_head = self.head.len().min(buf.len());
            buf[..from_head].copy_from_slice(&self.head[..from_head]);
            self.head = &self.head[from_head..];
            if from_head < buf.len() {
                self.rest.read_exact(&mut buf[from_head..]).await?;
            }
            Ok(())
        })
    }
}

/// Why a write to this device would be refused before a plan exists, or `None`.
///
/// It is the half of the wrong-loader gate a caller can ask with only an agent and
/// a SoC name. It asks whether a SoC has been named at all. [`Soc::parse`] has
/// already refused every name without a pinned reply, so `Some(soc)` here means
/// the gate can be armed. The comparison itself needs the device's answer, which a
/// plan carries, so a caller asks [`plan_refusal`] once a plan exists.
///
/// A DFU board that cannot be read back at all is also refused here. A block device
/// runs no loader, so the answer for one is the block agent's own
/// [`write_refusal`](crate::block::BlockAgent::write_refusal).
///
/// The GUI grays out the write button on this answer and shows the reason. The CLI
/// does not ask a person to confirm a write it already knows it will refuse.
///
/// `None` means the gate has what it needs. It does not promise that the write goes
/// through, because the loader still has to answer as the named SoC.
pub fn write_refusal<T: Transport>(agent: &FlashAgent<T>, soc: Option<Soc>) -> Option<String> {
    match agent {
        FlashAgent::Rockusb(_) => match soc {
            None => Some(
                "rockusb write: name the board's SoC. The write proceeds only when the loader's \
                 chip-version reply matches it"
                    .to_string(),
            ),
            Some(_) => None,
        },
        // The DFU write path is built -- one download session per region, committed
        // and then read back whole ([`ReadBack::AfterCommit`]). What refuses is the
        // gate in front of it, and it refuses for two different reasons that are
        // worth telling apart: a device that could not be read back at all, and a
        // board whose SoC nothing has pinned.
        FlashAgent::Dfu(_) => match agent.read_back() {
            // About the device, and true however the gate is armed, so it is
            // answered first.
            ReadBack::Impossible(why) => Some(format!(
                "DFU write: {why}. pyrographer does not write to a device it cannot read back"
            )),
            _ => match soc {
                None => Some(
                    "DFU write: every write requires a loader match, and the match requires a \
                     named SoC. No Ingenic SoC is pinned against hardware yet, so no SoC name can \
                     arm the gate. Pinning one requires reading a board's identity from its boot \
                     ROM on the bench, with chipver. Reading with dump, verify, and partitions \
                     works in the meantime"
                        .to_string(),
                ),
                // A named SoC is a pinned one by construction, and no Ingenic part
                // is. So this is a Rockchip name aimed at a DFU board, and the gate
                // settles it against the device's own answer rather than here. A
                // DFU board answers the chip-version query with the identity its
                // boot ROM gave before the bootstrap, where a front-end carried it,
                // and with no bytes otherwise. Neither matches a Rockchip reply.
                Some(_) => None,
            },
        },
        // A block device runs no loader, so the question this gate asks -- is
        // the program on the board the one for this SoC -- has no counterpart.
        // Its equivalent danger is writing the wrong *disk*, and the guard for
        // that is in [`crate::block::open`]: it refuses every device the running
        // system rests on with no override, and asks the kernel for exclusive use
        // before it hands back an agent at all.
        //
        // But an agent opened only to *read* was never asked those, because a read
        // has no such danger -- a write-protected card is the safest thing there
        // is to image, and refusing to open one would make this backend unable to
        // read the media it is most obviously for. So the agent carries what it was
        // opened for, and answers here in the sentence `block::write_refusal`
        // produced, which is what grays the button out and says why.
        FlashAgent::Block(agent) => agent.write_refusal(),
        // A medium gated on itself: the open pinned the part from the banner and
        // found both of the vendor's tables, and the write compares them again
        // before its first window. There is no SoC to name.
        FlashAgent::UBoot(agent) => agent.write_refusal(),
    }
}

/// Why an erase on this device would be refused, or `None`.
///
/// It is the counterpart of [`write_refusal`]. [`Caps::can_erase`] tells a caller
/// *whether* to gray out the erase button. This function gives the reason, in the
/// backend's own words, so a front-end quotes it rather than writing its own. A
/// front-end can therefore show a disabled `erase` with its reason, rather than
/// hiding the button.
///
/// [`Caps::can_erase`]: crate::agent::Caps::can_erase
pub fn erase_refusal<T: Transport>(agent: &FlashAgent<T>) -> Option<&'static str> {
    match agent {
        FlashAgent::Rockusb(_) => Some(
            "rockusb erase: no board has confirmed what the erase command does to a range. \
             Rockchip's rkdeveloptool names it ERASE_LBA, 0x25. An erase with the wrong range \
             semantics is not reported as a failed command, and it can destroy the board. \
             Settling it requires a probe through the write path on an expendable board, and \
             that probe is not written.",
        ),
        FlashAgent::Dfu(_) => Some(
            "DFU erase: DFU has no whole-region erase that pyrographer drives. The device erases \
             as needed during a download, so there is no separate erase to offer.",
        ),
        FlashAgent::Block(_) => Some(
            "block erase: the block layer presents storage that is always writable, with no erase \
             to drive. A write overwrites the data directly. A device that erases internally, \
             such as an SSD or an SD card, manages its own erasure.",
        ),
        FlashAgent::UBoot(_) => Some(
            "vendor flash erase: a block is erased only inside a write, just before the same \
             block is programmed and read back. An erase on its own would leave a block that \
             reads like one the vendor retired.",
        ),
    }
}

/// Why a write that addresses this device by raw LBA would be refused, or `None`.
///
/// Three kinds of write address a device-wide LBA space: a write aimed at a sector
/// number, a clone, and every partition-table write. A partition table sits at fixed
/// sectors of that space. A device whose [`Caps::can_address_raw_lba`] is false has
/// no such space. A DFU board is one. Its flash is reachable only as named regions,
/// so a sector number given to it names no sector of its flash.
///
/// [`plan_write`], [`plan_clone`], every table plan and [`write_table`] enforce this
/// answer through this function. A front-end that grays a control on it therefore
/// grays the same writes the verbs refuse. A write aimed at a partition by name
/// ([`plan_write_partition`]) asks nothing of it, because the device itself names
/// the region.
///
/// [`Caps::can_address_raw_lba`]: crate::agent::Caps::can_address_raw_lba
pub fn raw_lba_refusal<T: Transport>(agent: &FlashAgent<T>) -> Option<&'static str> {
    (!agent.caps().can_address_raw_lba).then_some(
        "this board has no device-wide LBA space. It reaches its flash only by named region \
         (its DFU alt-settings)",
    )
}

/// Why a device in this mode has no flash agent for the uniform verbs to drive, or
/// `None` for a mode that can have one.
///
/// An Android device is one. Fastboot writes named partitions and reads none back,
/// and ADB reaches no flash at all, so `info`, `dump`, `flash` and `verify` have
/// nothing to open. The front-ends ask this before opening a device for those
/// verbs, so a phone is turned away in the same words everywhere.
pub fn flash_agent_refusal(mode: crate::discovery::Mode) -> Option<&'static str> {
    match mode {
        crate::discovery::Mode::Fastboot => Some(
            "this Android device is in fastboot, which writes named partitions and reads none \
             back, so it has no flash agent for the block verbs to drive",
        ),
        crate::discovery::Mode::Adb => Some(
            "this Android device is serving ADB, which reaches no flash the block verbs could \
             drive",
        ),
        crate::discovery::Mode::Maskrom
        | crate::discovery::Mode::Loader
        | crate::discovery::Mode::BootRom
        | crate::discovery::Mode::Dfu
        | crate::discovery::Mode::MassStorage => None,
    }
}

/// The refusal a partition-table write meets on a device with no device-wide LBA
/// space, as [`raw_lba_refusal`] answers it.
fn table_without_raw_lba<T: Transport>(agent: &FlashAgent<T>) -> Result<()> {
    if !agent.caps().has_partitions {
        return Err(Error::InvalidRequest(
            "this board keeps no partition table on its flash. Its layout is in its kernel's \
             command line, so there is no table to repair or write"
                .to_string(),
        ));
    }
    match raw_lba_refusal(agent) {
        Some(why) => Err(Error::InvalidRequest(format!(
            "{why}. A partition table sits at fixed sectors of a device-wide LBA space, so this \
             board has nowhere to write one"
        ))),
        None => Ok(()),
    }
}

/// Why this planned write would be refused, plan in hand, or `None`.
///
/// This is the whole wrong-loader gate, which a caller can ask before any write.
/// A loader is a program for one SoC, running on whatever board it was uploaded to.
/// The wrong loader enumerates, answers, and writes to the wrong offsets, with a
/// plausible status behind every command. The gate therefore compares the loader's
/// own answer, [`WritePlan::chip_version`], against the exact reply pinned for the
/// SoC the caller named. It refuses on anything short of byte equality.
///
/// The USB descriptors cannot answer this question. A product ID names a family,
/// the family list is not exhaustive, and the bcdUSB flag can misreport the mode.
///
/// It asks first whether the plan was made over this agent, as [`AgentId`]
/// describes. Once the loader matches, it asks two more things. Whether the loader still
/// addresses the medium the plan was made against, which [`Error::MediumChanged`]
/// answers. And whether the range reaches the sector where that SoC's rockusb
/// reads stop being served, which [`Soc::read_limit`] gives and
/// [`Error::ReadLimit`] answers. A write there would land, and its read-back could
/// not confirm it.
///
/// [`flash`] and [`clone`] enforce this answer through the same function. The
/// refusal a front-end shows a person and the refusal the write makes therefore
/// cannot differ. `None` means the write would go ahead.
pub fn plan_refusal<T: Transport>(agent: &FlashAgent<T>, plan: &WritePlan) -> Option<Error> {
    other_agent_refusal(agent, plan.agent)
        .or_else(|| loader_refusal(agent, plan.soc, &plan.chip_version))
        .or_else(|| medium_refusal(agent, &plan.medium))
        .or_else(|| {
            read_limit_refusal(
                &plan.chip_version,
                "this write",
                plan.lba,
                plan.sectors,
                false,
            )
        })
}

/// Why this agent is not the one a plan was made over, or `None`.
///
/// A plan is a set of answers: the geometry, the table, the loader's own account of
/// itself. They are the answers of the device that was asked. Another device can give
/// the same ones, so nothing in the plan's answers catches a plan made over one board
/// and handed to another of the same kind.
fn other_agent_refusal<T: Transport>(agent: &FlashAgent<T>, planned: AgentId) -> Option<Error> {
    (agent.id() != planned).then(|| {
        Error::InvalidRequest(
            "this plan was made over another connection to a device, so what it describes is not \
             known to be what this device holds. Plan the write again over this one"
                .to_string(),
        )
    })
}

/// Why the loader's medium no longer matches the one a plan was made against, or
/// `None`.
///
/// A plan records the loader's answer to which medium it addresses, and every
/// sector number in the plan is a sector of that medium. The agent keeps the last
/// answer it was given, as [`KnownMedium`] describes. A plan that recorded one
/// medium, over an agent whose loader has since been switched to another, or sent
/// a switch nothing confirmed, is refused with [`Error::MediumChanged`]. A plan
/// whose loader did not report its medium has nothing to compare, and passes. It
/// asks the device nothing.
fn medium_refusal<T: Transport>(agent: &FlashAgent<T>, planned: &MediumAnswer) -> Option<Error> {
    let MediumAnswer::Answered(planned) = *planned else {
        return None;
    };
    match agent.known_medium() {
        KnownMedium::Known(now) if now != planned => Some(Error::MediumChanged {
            planned,
            now: Some(now),
        }),
        KnownMedium::Unconfirmed => Some(Error::MediumChanged { planned, now: None }),
        KnownMedium::Known(_) | KnownMedium::NotAsked => None,
    }
}

/// Why a range reaches the sector where the answering loader's reads stop being
/// served, or `None`.
///
/// `chip_version` is the loader's own answer to which SoC it runs on. Where its
/// digits name a pinned SoC with a [`read_limit`](Soc::read_limit), and the range
/// from `lba` reaches that sector, the answer is [`Error::ReadLimit`]. Every
/// rockusb loader measured on an RK3576 answers a read at or past sector 65536
/// with constant fill and a success status. A write there lands, and the
/// mandatory read-back cannot confirm it. A clone's source read there returns the
/// fill, and the clone would write it onto the destination. `read` says which of
/// the two the range is.
///
/// It is keyed on the loader's answer rather than on a SoC a person named,
/// because the limit belongs to the loader serving the reads. The digits alone are
/// compared, where the wrong-loader gate compares every pinned byte. A clone's
/// source is not gated, and a loader build whose other bytes differ still runs on
/// the SoC its digits name. A block device and
/// a DFU board answer with bytes no Rockchip entry matches, so it asks nothing of
/// them.
fn read_limit_refusal(
    chip_version: &[u8],
    what: &str,
    lba: u64,
    sectors: u64,
    read: bool,
) -> Option<Error> {
    let soc = crate::soc::by_digits(chip_version)?;
    let limit = soc.read_limit()?;
    let end = lba.saturating_add(sectors);
    (sectors > 0 && end > limit).then(|| Error::ReadLimit {
        what: what.to_string(),
        soc: soc.name(),
        limit,
        last: end - 1,
        read,
    })
}

/// The wrong-loader gate as a question, over the two fields it compares.
///
/// The fields are the SoC the caller named and the loader's own [`chip_version`]
/// answer. [`plan_refusal`] asks it over a [`WritePlan`]. A multi-segment write
/// asks it over its own gate fields, through [`segmented_refusal`]. The comparison
/// is in one function, so a table write and a plain write gate the same way on the
/// same board.
///
/// [`chip_version`]: WritePlan::chip_version
fn loader_refusal<T: Transport>(
    agent: &FlashAgent<T>,
    soc: Option<Soc>,
    chip_version: &[u8],
) -> Option<Error> {
    // The backend's own answer first, whatever SoC was named: an agent opened for
    // reading, a DFU device that cannot be read back, a board whose SoC nobody
    // named. The write path refuses on the same answer, so it is asked here before
    // anybody is asked to confirm.
    if let Some(why) = write_refusal(agent, soc) {
        return Some(Error::InvalidRequest(why));
    }
    match agent {
        // A block device has no loader to be wrong. Comparing its (empty) chip
        // version against a pinned SoC would refuse every block write for a reason
        // that does not apply, and naming a SoC for a disk is a category error rather
        // than a safety measure. A U-Boot prompt runs the board's own loader, and its
        // medium is gated on itself, as the write's re-check of the vendor's tables
        // does.
        FlashAgent::Block(_) | FlashAgent::UBoot(_) => None,
        FlashAgent::Rockusb(_) | FlashAgent::Dfu(_) => match soc {
            Some(soc) if soc.matches(chip_version) => None,
            Some(soc) => Some(Error::LoaderMismatch {
                named: soc.name(),
                expected: soc.pinned().to_vec(),
                length: soc.reply_length(),
                answered: chip_version.to_vec(),
            }),
            // `write_refusal` refuses this for both, in words that say what to name.
            None => Some(Error::InvalidRequest(
                "a write to a board requires its SoC to be named".to_string(),
            )),
        },
    }
}

/// The write's gate as the write path enforces it: the [`plan_refusal`] check,
/// returned as a `Result`.
fn plan_match<T: Transport>(agent: &FlashAgent<T>, plan: &WritePlan) -> Result<()> {
    match plan_refusal(agent, plan) {
        Some(refusal) => Err(refusal),
        None => Ok(()),
    }
}

/// Ask the loader about to be written through for its SoC again, and gate on that
/// answer rather than the one the plan recorded.
///
/// [`plan_refusal`] compares [`WritePlan::chip_version`], the reply [`survey`] read
/// when the plan was made, and checks that this is the agent that read it. That is
/// an answer from before a person confirmed, and a person can take as long as they
/// like.
///
/// Before the first window, the write therefore re-issues `chip_version`. It runs
/// the same byte-exact comparison against the SoC the plan named. This costs one
/// read command, and proves that the loader that answers now is the one the plan
/// was made through.
///
/// On a U-Boot prompt, the answer is the medium's identity, read again from the
/// vendor's tables. It must be the one the plan recorded, or the write is refused.
async fn reverify_loader<T: Transport>(agent: &mut FlashAgent<T>, plan: &WritePlan) -> Result<()> {
    if let FlashAgent::UBoot(_) = agent {
        let answered = agent.chip_version().await?;
        if answered != plan.chip_version {
            return Err(Error::InvalidRequest(format!(
                "the vendor flash no longer reads as the plan described it. The plan read: {}. \
                 Now it reads: {}. Nothing was written",
                String::from_utf8_lossy(&plan.chip_version),
                String::from_utf8_lossy(&answered)
            )));
        }
        // Asked once: the tables were just read, and the gate's own question has
        // no SoC in it for this backend.
        return match loader_refusal(agent, plan.soc, &answered) {
            Some(refusal) => Err(refusal),
            None => Ok(()),
        };
    }
    reverify_loader_soc(agent, plan.soc).await
}

/// [`reverify_loader`] over the SoC alone, so a multi-segment write re-checks the
/// loader in hand against the same pinned reply a plain write does.
async fn reverify_loader_soc<T: Transport>(
    agent: &mut FlashAgent<T>,
    soc: Option<Soc>,
) -> Result<()> {
    let answered = agent.chip_version().await?;
    // The same question `plan_refusal` answers, over the reply that just came back
    // rather than the one the plan recorded. It is asked through `loader_refusal`
    // rather than decided here, so that the refusal a front-end is shown and the
    // refusal the write makes come from one place and cannot say different
    // things. What makes that load-bearing rather than tidy is the backend that
    // has no loader: a block device answers the chip-version query with no bytes
    // and names no SoC by design, so a second opinion here would refuse a write
    // `plan_refusal` had just passed.
    match loader_refusal(agent, soc, &answered) {
        Some(refusal) => Err(refusal),
        None => Ok(()),
    }
}

/// Where the bytes a write puts on the flash come from.
///
/// To the write path, a local image and another board's flash are the same thing:
/// something that fills a window. This enum is the only difference between
/// [`flash`] and [`clone`]. The write-then-read-back loop is therefore written
/// once, and its read-back holds identically for both.
///
/// The source carries its own transport parameter, separate from the
/// destination's. A clone can copy a board on one bus to a board on another, and
/// the two need not share a transport type. A single parameter for both would rule
/// such a pairing out.
enum ImageSource<'a, S: Transport> {
    /// A local image, such as a file, a buffer, or a `Blob` in a browser tab.
    ///
    /// It never crosses a [`Transport`], so a silent read failure cannot reach a
    /// write through it. There is nothing to scan for constant fill.
    Local(&'a mut dyn ImageReader),
    /// Another device's flash: the source of a clone.
    Device {
        /// The board being copied.
        agent: &'a mut FlashAgent<S>,
        /// The sector the next window comes from.
        at: u64,
        /// Scans each window read from the source for constant fill, as [`dump`]
        /// scans its own reads.
        ///
        /// A clone reads the source over a [`Transport`], so it can hit the same
        /// silent read failure a dump can. In a clone, the fill byte is not only
        /// returned to the caller: it is *written onto the destination's flash*.
        /// The [`FillReport`] is returned so a caller can warn of fill copied onto
        /// the destination.
        scanner: FillScanner,
    },
}

impl<'a, S: Transport> ImageSource<'a, S> {
    /// A source that reads another board's flash from sector `at`.
    ///
    /// The scanner is sized to the source's own sectors, because the runs it
    /// reports are keyed to the source's own LBAs. The source is the board a person
    /// would read again another way, not the board just written.
    fn device(agent: &'a mut FlashAgent<S>, at: u64) -> Self {
        let scanner = FillScanner::new(agent.sector_size());
        ImageSource::Device { agent, at, scanner }
    }

    /// Fill `buf` with the source's next bytes, and return how many were the
    /// source's own.
    ///
    /// `taken` is how many bytes the write has consumed so far, and `total` is how
    /// many the plan says there are. Past the end of the source, the buffer is
    /// padding of `pad`, the destination's [`pad_byte`](FlashAgent::pad_byte). The protocol addresses sectors, so an image that does not end
    /// on a sector boundary still occupies the whole of its last sector. The tail
    /// of that sector is zeroed rather than left holding the buffer's old contents.
    async fn fill(&mut self, taken: u64, total: u64, buf: &mut [u8], pad: u8) -> Result<usize> {
        let wanted = (total - taken).min(buf.len() as u64) as usize;

        match self {
            ImageSource::Local(image) => {
                // An image that differs from the one its plan read says so in its own
                // error, which names the byte. Any other failure is the image running
                // out, or the file failing to read.
                image
                    .read_exact(&mut buf[..wanted])
                    .await
                    .map_err(|e| match e {
                        Error::ImageChanged { .. } => e,
                        e => Error::Io(format!(
                            "cannot read the image at byte {taken}: {}. It is shorter than the \
                             {total} bytes the plan was made against",
                            cause(e)
                        )),
                    })?;
            }
            ImageSource::Device { agent, at, scanner } => {
                // A clone's plan refuses a sector-size mismatch, so a window is a
                // whole number of the source's sectors as well as the
                // destination's, and `wanted` is the whole buffer.
                agent.read(*at, buf).await?;
                // Watched before the tail is zeroed below, so the scanner sees
                // exactly what the source returned rather than padding this side
                // added -- and keyed on the source's LBA, so a run it finds
                // names where on the *source* the fill is.
                scanner.observe(*at, buf);
                *at += buf.len() as u64 / u64::from(agent.sector_size());
            }
        }

        buf[wanted..].fill(pad);
        Ok(wanted)
    }

    /// The constant fill the source read back, once the write is over.
    ///
    /// It is empty for a [`Local`](Self::Local) source, which crosses no transport
    /// and so cannot fail this way. For a [`Device`](Self::Device) source, it is
    /// what the scanner accumulated window by window, and a clone returns it.
    fn into_report(self) -> FillReport {
        match self {
            ImageSource::Local(_) => FillReport::default(),
            ImageSource::Device { scanner, .. } => scanner.finish(),
        }
    }
}

/// Write the plan's image one window at a time, reading back each window before
/// the next one goes out.
///
/// This is the write path itself, run after the gate has passed. [`flash`] and
/// [`clone`] are both this function with a different [`ImageSource`]. It
/// overwrites flash only through [`write_windows`], the one loop in the crate that
/// does.
///
/// It is a separate function so that tests can reach it while the gate in front
/// of the verbs refuses. Otherwise the write path could not run until a board
/// arrived, and it would be unchecked the first time it ran on one.
///
/// The returned [`FillReport`] is the source's, not the destination's. A
/// [`Device`](ImageSource::Device) source is read over a transport, and can return
/// constant fill the same way a [`dump`] can. A clone that copied the fill wrote it
/// onto real flash. The report is empty for a [`Local`](ImageSource::Local)
/// source. A run that ends early, on a mismatch or a cancellation, returns that
/// error and no report.
async fn write_verified<T: Transport, S: Transport>(
    agent: &mut FlashAgent<T>,
    lba: u64,
    image_bytes: u64,
    sectors: u64,
    source: ImageSource<'_, S>,
    progress: ProgressSink<'_>,
    cancel: &Cancel,
) -> Result<FillReport> {
    progress(Progress::Started {
        total_bytes: image_bytes,
    });
    // One run, so the bytes done in it are the bytes done overall: the callback
    // hands `done` straight through as the absolute progress.
    let report = write_windows(
        agent,
        lba,
        image_bytes,
        sectors,
        source,
        &mut |done| {
            progress(Progress::Advanced {
                done_bytes: done,
                total_bytes: image_bytes,
            })
        },
        cancel,
    )
    .await?;
    progress(Progress::Finished {
        done_bytes: image_bytes,
    });
    Ok(report)
}

/// Write each of `segments` in turn, reading back every window, as one operation.
///
/// It is the multi-segment counterpart of [`write_verified`], with the same safety
/// properties. Each segment goes through the same [`write_windows`] loop, so each
/// is read back exactly as a single image is. The first window that fails
/// verification stops the whole write at that window. The only difference is that
/// several runs are laid down in sequence under one consent. A repair rewrites
/// several damaged copies, and an authored table lays down each of its copies.
///
/// Progress covers the segments together. [`Started`](Progress::Started) names the
/// image bytes across all of them, [`Advanced`](Progress::Advanced) counts them
/// cumulatively, and [`Finished`](Progress::Finished) is sent once. A person
/// watching a progress bar sees one write for one confirmation, not a series of
/// separate ones.
///
/// The caller must enforce the gate first, exactly as [`flash`] enforces it before
/// [`write_verified`]. This function overwrites flash and does not gate. The loader
/// match therefore stays in the verb, [`write_table`], which makes the same check
/// [`segmented_refusal`] answers for a front-end, so the two cannot differ. Each
/// segment's bytes are a local image, so nothing here crosses a transport to be
/// scanned for fill.
async fn write_segments<T: Transport>(
    agent: &mut FlashAgent<T>,
    segments: &[Segment],
    progress: ProgressSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    let sector_size = u64::from(agent.sector_size());
    let total_bytes: u64 = segments.iter().map(|s| s.bytes.len() as u64).sum();

    progress(Progress::Started { total_bytes });

    let mut done_before = 0u64;
    for segment in segments {
        let image_bytes = segment.bytes.len() as u64;
        let sectors = image_bytes.div_ceil(sector_size);
        let mut image = SyncReader::new(segment.bytes.as_slice());
        // The runs before this one are already on the flash, so their bytes are
        // added to whatever this run reports to keep the bar cumulative.
        write_windows::<T, T>(
            agent,
            segment.lba,
            image_bytes,
            sectors,
            ImageSource::Local(&mut image),
            &mut |done| {
                progress(Progress::Advanced {
                    done_bytes: done_before + done,
                    total_bytes,
                })
            },
            cancel,
        )
        .await?;
        done_before += image_bytes;
    }

    progress(Progress::Finished {
        done_bytes: total_bytes,
    });
    Ok(())
}

/// Read a committed region back and check it against the digests of what was
/// sent.
///
/// It is the second half of [`ReadBack::AfterCommit`]. It reads the region back in
/// the same windows the write used, so window `i` read back is window `i` sent. It
/// compares a four-byte CRC-32 per window rather than the window itself. The image
/// was streamed once and never held, so no copy of it is left to compare against.
///
/// **Cancellation is not honored here, deliberately.** The bytes are already on the
/// flash when this runs. Stopping now would leave a written board unchecked, which
/// is the outcome the mandatory read-back exists to prevent. A caller that wants to
/// stop has to wait for the check. Each transfer it makes carries the transport's
/// own deadline, so a wedged device still ends the check instead of hanging it.
async fn verify_committed<T: Transport>(
    agent: &mut FlashAgent<T>,
    start: u64,
    sectors: u64,
    window_sectors: u64,
    sector_size: u64,
    sent: &[u32],
    buffer: &mut [u8],
) -> Result<()> {
    // The region the device says it committed and the region the write produced
    // digests for have to be the same region, and that is settled before a byte is
    // read back. Checked in both directions on purpose: a device that committed
    // *more* than was sent leaves digests to spare, and one that committed *less*
    // would otherwise run the digests out and return having checked a prefix --
    // and a partial check is not a check. Nothing above this can cause either, so
    // whichever way it falls it is the device disagreeing about what it was told.
    let windows = sectors.div_ceil(window_sectors);
    if windows != sent.len() as u64 {
        return Err(Error::Protocol(format!(
            "the device committed {sectors} sectors, which is {windows} windows, but the write \
             produced digests for {}. The region to be checked is not the region that was \
             written",
            sent.len()
        )));
    }

    let mut at = start;
    let mut remaining = sectors;
    let mut offset = 0u64;

    for expected in sent {
        let n = remaining.min(window_sectors);
        let bytes = (n * sector_size) as usize;
        let back = &mut buffer[..bytes];
        agent.read(at, back).await?;

        if crc32(back) != *expected {
            return Err(Error::CommitMismatch {
                offset,
                window_bytes: bytes as u64,
            });
        }

        at += n;
        remaining -= n;
        offset += bytes as u64;
    }

    Ok(())
}

/// The window-by-window write-then-read-back loop, without the
/// [`Started`](Progress::Started) and [`Finished`](Progress::Finished) events.
///
/// It is the one place in the crate where flash is overwritten, and the one place
/// the mandatory read-back runs. Both kinds of write share it: a single image
/// ([`write_verified`]) and each run of a multi-segment table write
/// ([`write_segments`]). The read-back therefore holds identically for both.
///
/// It reports the image bytes done *in this run* to `advanced` as each window
/// lands verified. The caller turns that into absolute progress: a single write
/// passes it through, and a segmented write adds the runs before it. The
/// [`FillReport`] is the source's, as in [`write_verified`]. It is empty for a
/// [`Local`](ImageSource::Local) source, which every table segment is.
async fn write_windows<T: Transport, S: Transport>(
    agent: &mut FlashAgent<T>,
    lba: u64,
    image_bytes: u64,
    sectors: u64,
    source: ImageSource<'_, S>,
    advanced: &mut dyn FnMut(u64),
    cancel: &Cancel,
) -> Result<FillReport> {
    let outcome =
        write_windows_inner(agent, lba, image_bytes, sectors, source, advanced, cancel).await;

    // A backend that holds a write until it is told to commit -- DFU, and only DFU
    // -- is left holding one by any failure above, and the session it is holding
    // outlives the error: a later write aimed at another region would be refused
    // for a reason nobody could act on short of reopening the device. So the
    // session is abandoned here, blind, on every backend.
    //
    // The abandon's own failure is dropped on purpose. The error being unwound
    // from is what happened to the write, and replacing it with whatever went
    // wrong tidying up afterwards would hide it. A session tidied away is not a
    // write that succeeded.
    if outcome.is_err() && agent.holds_uncommitted_write() {
        let _ = agent.abandon_write().await;
    }

    outcome
}

/// [`write_windows`] without the cleanup on failure.
///
/// The loop can therefore use `?` throughout. [`write_windows`] abandons a held
/// session once, in the one place that sees every error this loop returns.
async fn write_windows_inner<T: Transport, S: Transport>(
    agent: &mut FlashAgent<T>,
    lba: u64,
    image_bytes: u64,
    sectors: u64,
    mut source: ImageSource<'_, S>,
    advanced: &mut dyn FnMut(u64),
    cancel: &Cancel,
) -> Result<FillReport> {
    // Asked once, before a byte goes out, and never matched on again: the
    // difference between the protocols is this value, not a second copy of this
    // loop.
    let read_back = agent.read_back();
    if let ReadBack::Impossible(why) = read_back {
        return Err(Error::Unsupported(why));
    }

    let sector_size = u64::from(agent.sector_size());
    let window_sectors = agent.window_sectors(WINDOW_BYTES);
    let pad = agent.pad_byte();

    // Two buffers, one window each: what we mean to write, and what the flash
    // says it holds. Never an image, at either end.
    let mut window = vec![0u8; (window_sectors * sector_size) as usize];
    let mut readback = vec![0u8; (window_sectors * sector_size) as usize];
    // One digest per window written, kept only where the check has to wait for a
    // commit. Four bytes a window: a 100 GiB image at a 1 MiB window is 400 KiB of
    // them, which is the price of a check this backend can make no earlier.
    let mut sent_digests: Vec<u32> = Vec::new();
    let mut at = lba;
    let mut done_bytes = 0u64;
    let mut remaining = sectors;

    while remaining > 0 {
        // Between windows, never inside one: a canceled write stops at a
        // command boundary and never leaves the device partway through a
        // command. What is already written stays written -- cancellation is not
        // an undo, and the report says how far it got.
        if cancel.is_canceled() {
            return Err(Error::Canceled);
        }

        let n = remaining.min(window_sectors);
        let out = &mut window[..(n * sector_size) as usize];

        // The source's bytes for this window, and then the padding. Only the
        // final sector of the final window can be short, so `done_bytes` is the
        // count of image bytes and the offset into the write alike.
        let from_image = source.fill(done_bytes, image_bytes, out, pad).await?;

        agent.write(at, out).await?;

        match read_back {
            // The read-back, in the same window, before the next one goes out. The
            // padding is compared too: core knows exactly what it put there, so
            // there is no reason to verify less than it wrote.
            ReadBack::PerWindow => {
                let back = &mut readback[..out.len()];
                agent.read(at, back).await?;
                if let Some(offset) = back.iter().zip(out.iter()).position(|(a, b)| a != b) {
                    return Err(mismatch(
                        done_bytes,
                        offset,
                        back,
                        out,
                        sector_size as usize,
                    ));
                }
            }
            // Nothing is on the flash to read yet, so what is kept is a digest of
            // what went out -- four bytes a window, whatever the window's size, so
            // this stays bounded for an image larger than memory the way the
            // buffers above do. The comparison happens below, once the device has
            // committed.
            ReadBack::AfterCommit => sent_digests.push(crc32(out)),
            // The board reads the window back and compares it there. Only the
            // verdict crosses the line, and a difference comes back as its offset
            // and the byte found, as the comparison above reports one.
            ReadBack::PerWindowOnBoard => {
                if let Some(difference) = agent.compare_on_board(at, out).await? {
                    let offset = difference.offset as usize;
                    return Err(Error::VerifyMismatch {
                        offset: done_bytes + difference.offset,
                        found: difference.found,
                        expected: out[offset],
                    });
                }
            }
            // Refused before the loop.
            ReadBack::Impossible(_) => unreachable!("refused before any byte went out"),
        }

        at += n;
        remaining -= n;
        done_bytes += from_image as u64;
        advanced(done_bytes);
    }

    // The write is sent; on a backend that holds it, this is what puts it on the
    // flash, and it reports the region the device was actually told about.
    let committed = agent.finish_write().await?;

    if read_back == ReadBack::AfterCommit {
        let Some((start, written_sectors)) = committed else {
            return Err(Error::Protocol(
                "the backend reads back only after committing, but it committed no region, so \
                 there is nothing to check the write against"
                    .to_string(),
            ));
        };
        verify_committed(
            agent,
            start,
            written_sectors,
            window_sectors,
            sector_size,
            &sent_digests,
            &mut readback,
        )
        .await?;
    }

    Ok(source.into_report())
}

/// The error for a window that read back different from what was expected.
///
/// `offset` is the first difference, within the window that starts `done_bytes`
/// into the range. Where everything read back from the sector holding that
/// difference to the end of the window is one byte, and the byte is neither
/// `0x00` nor `0xff`, the read has the shape of a silent read failure, and the
/// error is [`Error::ConstantReadBack`]. A loader that cannot serve a read
/// answers this way, and saying only that the flash differs would blame the
/// flash for what the read did. `0x00` and `0xff` are what erased or zeroed flash
/// looks like, as [`FillRun::is_blank`](crate::fill::FillRun::is_blank) draws the
/// line, so a window of either is a plain [`Error::VerifyMismatch`].
fn mismatch(
    done_bytes: u64,
    offset: usize,
    back: &[u8],
    expected: &[u8],
    sector_size: usize,
) -> Error {
    let start = offset - offset % sector_size.max(1);
    let run = &back[start..];
    let byte = run[0];
    if byte != 0x00 && byte != 0xff && run.iter().all(|&b| b == byte) {
        return Error::ConstantReadBack {
            offset: done_bytes + start as u64,
            byte,
            bytes: run.len() as u64,
        };
    }
    Error::VerifyMismatch {
        offset: done_bytes + offset as u64,
        found: back[offset],
        expected: expected[offset],
    }
}

/// Read the flash back from `lba` and compare it against `image`.
///
/// It is windowed, like [`dump`]. One window is read from the device and compared
/// with the next `image` bytes, so neither side is ever held whole in memory.
/// `image_bytes` is how much of the image to compare, and it is what [`Progress`]
/// counts.
///
/// A difference is [`Error::VerifyMismatch`], not a protocol error. The exchange
/// with the device worked as designed, and the flash's contents are the answer.
/// [`flash`]'s mandatory read-back relies on the same distinction. Flash that
/// differs from the image is a result. A failed exchange with the device produces
/// no result, and is reported as a different error.
///
/// The device addresses sectors. An image that ends partway through a sector
/// therefore has its last sector read in full, and compared only over the bytes the
/// image has.
///
/// Like [`dump`], it scans what the device returns for constant fill, and returns a
/// [`FillReport`]. A verify that *passes* over a filled region can mislead. It means
/// only that the image agrees with the device there. If the image was itself dumped
/// across the same silent read failure, two copies of the same fill agree. No data
/// is confirmed, as [`crate::fill`] explains.
///
/// A mismatch returns before the report is finished, because the verify has already
/// failed.
///
/// A backend whose read-back is [`ReadBack::PerWindowOnBoard`] compares each window
/// on the board, as its write does. Only the verdict crosses the line, so a verify
/// over a slow console takes as long as the flash takes to read. Nothing comes back
/// to scan for fill, and its report is empty.
pub async fn verify<T: Transport>(
    agent: &mut FlashAgent<T>,
    lba: u64,
    image: &mut dyn ImageReader,
    image_bytes: u64,
    progress: ProgressSink<'_>,
    cancel: &Cancel,
) -> Result<FillReport> {
    if image_bytes == 0 {
        return Err(nothing_to_read());
    }
    let sector_size = u64::from(agent.sector_size());
    let window_bytes = agent.window_sectors(WINDOW_BYTES) * sector_size;
    let on_board = agent.read_back() == ReadBack::PerWindowOnBoard;

    progress(Progress::Started {
        total_bytes: image_bytes,
    });

    let mut from_flash = vec![0u8; window_bytes as usize];
    let mut from_image = vec![0u8; window_bytes as usize];
    let mut scanner = FillScanner::new(agent.sector_size());
    let mut at = lba;
    let mut done_bytes = 0u64;

    while done_bytes < image_bytes {
        if cancel.is_canceled() {
            return Err(Error::Canceled);
        }

        // The image's bytes in this window, and the whole sectors that hold them.
        let want = (image_bytes - done_bytes).min(window_bytes);
        let sectors = want.div_ceil(sector_size);

        if on_board {
            let expected = &mut from_image[..want as usize];
            image.read_exact(expected).await.map_err(|e| {
                Error::Io(format!(
                    "cannot read the image at byte {done_bytes}: {}. It is shorter than the \
                     {image_bytes} bytes it was said to hold",
                    cause(e)
                ))
            })?;
            if let Some(difference) = agent.compare_on_board(at, expected).await? {
                return Err(Error::VerifyMismatch {
                    offset: done_bytes + difference.offset,
                    found: difference.found,
                    expected: expected[difference.offset as usize],
                });
            }
            at += sectors;
            done_bytes += want;
            progress(Progress::Advanced {
                done_bytes,
                total_bytes: image_bytes,
            });
            continue;
        }

        let read = &mut from_flash[..(sectors * sector_size) as usize];
        agent.read(at, read).await?;
        scanner.observe(at, read);

        let expected = &mut from_image[..want as usize];
        image.read_exact(expected).await.map_err(|e| {
            Error::Io(format!(
                "cannot read the image at byte {done_bytes}: {}. It is shorter than the \
                 {image_bytes} bytes it was said to hold",
                cause(e)
            ))
        })?;

        // `zip` stops at the image's bytes, which is what leaves the padding of a
        // final part-sector out of the comparison: it is flash we never claimed
        // anything about.
        if let Some(offset) = read.iter().zip(expected.iter()).position(|(a, b)| a != b) {
            return Err(mismatch(
                done_bytes,
                offset,
                read,
                expected,
                sector_size as usize,
            ));
        }

        at += sectors;
        done_bytes += want;
        progress(Progress::Advanced {
            done_bytes,
            total_bytes: image_bytes,
        });
    }

    progress(Progress::Finished { done_bytes });
    Ok(scanner.finish())
}

/// What a clone would do, in full, before any of it happens.
///
/// A clone is a write, so it is gated like one. [`plan_clone`] produces this plan
/// by querying both devices and changing neither. A caller renders the plan, and a
/// person reads it. Only then does [`ClonePlan::confirm`] turn it into the
/// [`ConfirmedClone`] that [`clone`] accepts. Producing a plan and stopping there
/// is the dry run.
///
/// It reports both ends, because a person can get either one wrong. A clone with
/// the source and the destination swapped destroys the board that was meant to be
/// copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClonePlan {
    /// The flash being copied, as the source device reports it.
    ///
    /// No command a clone sends to the source changes it.
    pub source: FlashInfo,
    /// The agent the source was read over. The destination's is
    /// [`WritePlan::agent`]. A clone handed its two ends the other way round is
    /// refused on either.
    pub source_agent: AgentId,
    /// Which medium is read, in the source loader's words.
    ///
    /// A clone copies whichever medium the source's loader is addressing. A SPI NOR
    /// copied onto an eMMC is a clone that ran without an error. The plan says which
    /// medium each end is on, so a person sees it before the clone runs. The
    /// destination's is [`WritePlan::medium`].
    pub source_medium: MediumAnswer,
    /// The source loader's raw answer to which SoC it is on.
    ///
    /// Nothing gates the source on it, because reading a board cannot hurt it. It
    /// says whether the source's reads can be trusted across the whole range. A
    /// source whose answer matches a SoC with a [`read_limit`](Soc::read_limit) is
    /// refused by [`clone_refusal`] when the clone would reach that limit. The
    /// clone would otherwise copy the limit's fill onto the destination. A block
    /// device answers with no bytes.
    pub source_chip_version: Vec<u8>,
    /// The write the destination would take: where the bytes land, how many
    /// there are, and which loader is answering for them.
    pub destination: WritePlan,
}

impl ClonePlan {
    /// Confirm this plan.
    ///
    /// It consumes the plan, so one confirmation permits one clone and cannot be
    /// reused for a second.
    pub fn confirm(self) -> ConfirmedClone {
        ConfirmedClone(self)
    }
}

/// A [`ClonePlan`] a caller has agreed to, and the only thing [`clone`] takes.
// Not `Clone`, for the same reason [`ConfirmedWrite`] is not: one confirmation, one
// clone.
#[derive(Debug)]
pub struct ConfirmedClone(ClonePlan);

impl ConfirmedClone {
    /// The plan that was confirmed.
    pub fn plan(&self) -> &ClonePlan {
        &self.0
    }
}

/// Plan a clone of the whole of `src`'s flash onto `dst`: the dry run.
///
/// It queries both devices, and sends nothing that changes either. The destination
/// is planned exactly as [`plan_write`] plans any other write, with the source's
/// flash as the image. A source larger than the destination is refused there, not
/// truncated to fit. Two devices with different sector sizes are also refused.
///
/// A clone reads and writes a whole device by raw LBA. A device on either end with
/// no device-wide LBA space is therefore refused first, before either is asked
/// anything, as [`raw_lba_refusal`] describes.
pub async fn plan_clone<S: Transport, D: Transport>(
    src: &mut FlashAgent<S>,
    dst: &mut FlashAgent<D>,
    soc: Option<Soc>,
) -> Result<ClonePlan> {
    for (end, refusal) in [
        ("source", raw_lba_refusal(src)),
        ("destination", raw_lba_refusal(dst)),
    ] {
        if let Some(why) = refusal {
            return Err(Error::InvalidRequest(format!(
                "a clone copies a whole device by raw LBA, and the {end} cannot take part: {why}. \
                 Copy a partition with a dump and a write instead"
            )));
        }
    }

    // A clone copies bytes, and bytes do not care what size sector they came
    // from -- but the source is read a window at a time, and a window that is a
    // whole number of the destination's sectors need not be a whole number of
    // the source's. Rather than quietly misalign the tail of a clone, this
    // refuses. A rockusb board addresses 512-byte sectors and a 4Kn disk 4096-byte
    // ones, so a clone between the two meets it.
    if src.sector_size() != dst.sector_size() {
        return Err(Error::InvalidRequest(format!(
            "the source addresses {}-byte sectors and the destination {}-byte sectors. A \
             clone requires both devices to use the same sector size",
            src.sector_size(),
            dst.sector_size()
        )));
    }

    let source = geometry(src).await?;
    let source_chip_version = src.chip_version().await?;
    let source_medium = ask_medium(src).await?;
    let destination = plan_write(dst, 0, source.size_bytes, soc).await?;

    Ok(ClonePlan {
        source,
        source_agent: src.id(),
        source_medium,
        source_chip_version,
        destination,
    })
}

/// Why this planned clone would be refused, plan in hand, or `None`.
///
/// It asks the destination's gate, [`plan_refusal`], because the destination is
/// what gets written. Then it asks whether the source's reads can be trusted
/// across the range the clone copies. A source loader whose answer matches a SoC
/// with a [`read_limit`](Soc::read_limit) returns constant fill past it. The clone
/// would write that fill onto the destination, and read it back as a match.
/// Such a clone is refused with [`Error::ReadLimit`], as [`Soc::read_limit`]
/// describes.
///
/// [`clone`] enforces this answer through this function.
pub fn clone_refusal<T: Transport>(dst: &FlashAgent<T>, plan: &ClonePlan) -> Option<Error> {
    plan_refusal(dst, &plan.destination).or_else(|| {
        let sectors = plan.source.size_bytes / u64::from(plan.source.sector_size.max(1));
        read_limit_refusal(
            &plan.source_chip_version,
            "the clone's source",
            0,
            sectors,
            true,
        )
    })
}

/// Copy the whole of one board's flash onto another, verifying every window as
/// it lands.
///
/// Each device has its own transport type parameter, so a board on one bus can be
/// cloned to a board on another. One type parameter for both would tie the two
/// ends to one transport type.
///
/// This is [`flash`] with the source's flash in place of the image, and it runs
/// the same code. It shares the windowing, the mandatory read-back of the
/// destination, and cancellation at a window boundary. A destination that does not
/// hold what was sent to it is the same [`Error::VerifyMismatch`]. Memory holds one
/// window, so a 100 GiB part clones in a megabyte of RAM.
///
/// The read-back reads the *destination*. The source is read once and compared
/// with nothing, because it is what is being copied. The source is read over a
/// transport, so it is scanned for constant fill. The returned [`FillReport`]
/// describes the source's constant fill, as [`dump`] does for its own reads.
///
/// A silent read failure on a dump produces an image a person can still choose not
/// to trust. On a clone, the fill byte is written onto the destination's flash
/// before anyone sees it. The report is a caution, not a failure: the clone
/// succeeded, in that the destination holds what the source returned. Over a
/// filled region, both boards then hold the same fill and no data. The report is
/// empty on a healthy read.
///
/// # The wrong-loader gate
///
/// A clone writes, so it is gated exactly as [`flash`] is. The gate checks the
/// *destination's* loader, because the destination is what gets written. The SoC
/// named to [`plan_clone`] names the destination. [`clone_refusal`] asks that gate,
/// and also refuses a source whose reads stop being served inside the range.
pub async fn clone<S: Transport, D: Transport>(
    src: &mut FlashAgent<S>,
    dst: &mut FlashAgent<D>,
    confirmed: ConfirmedClone,
    progress: ProgressSink<'_>,
    cancel: &Cancel,
) -> Result<FillReport> {
    let plan = confirmed.plan();

    // The destination's loader, because the destination is what gets written.
    // Nothing gates the source's loader: reading a board cannot hurt it. Both ends
    // are held to the agents the plan was made over, so the two boards passed
    // the other way round are refused even where they are alike in every answer.
    if let Some(refusal) = clone_refusal(dst, plan) {
        return Err(refusal);
    }
    if let Some(refusal) = other_agent_refusal(src, plan.source_agent) {
        return Err(refusal);
    }
    // The source's medium, which no front-end can reach between the plan and the
    // confirmation, because a plan screen holds both boards until it is answered.
    // A switch made through the library in between would copy another medium.
    if let Some(refusal) = medium_refusal(src, &plan.source_medium) {
        return Err(refusal);
    }
    reverify_loader(dst, &plan.destination).await?;

    let dest = &plan.destination;
    write_verified(
        dst,
        dest.lba,
        dest.image_bytes,
        dest.sectors,
        ImageSource::device(src, 0),
        progress,
        cancel,
    )
    .await
}

/// Plan a repair of the device's GPT: the dry run.
///
/// It reads the device's geometry, the loader's account of itself, both GPT copies
/// and sector 0. It then plans to rewrite whichever copy is damaged from the intact
/// one. A primary that is damaged, or whose signature is gone, is rebuilt from the
/// backup. A stale, damaged or missing backup is rebuilt from the primary. It sends
/// nothing that changes the device, so a caller may plan freely.
///
/// The plan is a [`SegmentedPlan`], the type a parameter repair and an authoring
/// also produce. Every table write is therefore gated, confirmed and executed
/// through one path, [`write_table`]. A GPT repair has a segment for the rebuilt
/// copy, with its [`what`](Segment::what) naming which copy it is. Where the primary
/// names another sector as the backup's, a segment for the primary's header sector
/// follows. An image written to a larger card leaves such a primary.
///
/// Where sector 0 has lost its protective MBR, a segment for it comes last, beside
/// either direction or alone. It changes bytes 446 to 511 and keeps every other byte
/// of the sector. A sector 0 that holds something else is left as it is, and the
/// rest of the repair goes ahead. The plan then says why
/// ([`describe_sector_zero`](SegmentedPlan::describe_sector_zero)).
/// [`partition::read_gpt_repair_source`] gives the rules.
///
/// It refuses the states it cannot act on, each with its own reason:
///
/// - The device has no device-wide LBA space, so it has no fixed sectors for a
///   table, as [`raw_lba_refusal`] describes. Nothing is asked of it.
/// - There is nothing to repair. Both copies pass validation and agree, the primary
///   names the last sector as the backup's, and sector 0 needs nothing written. A
///   sector 0 left without a protective MBR is named in the refusal.
/// - The device has no GPT, so there is no table to repair. The refusal says what the
///   device holds instead, or that the device could not say whether a backup is
///   there. Writing a fresh table from a layout is authoring.
/// - The primary is damaged and the backup is gone too, so the device holds no copy
///   to repair from. That is [`Error::CorruptTable`].
/// - A rebuilt primary would overwrite a bootloader. An Allwinner boot0 written over
///   a disk that had a GPT reads as a damaged primary with an intact backup.
///   Repairing the primary would destroy the boot0.
///
/// A repair rebuilds a damaged copy from an intact one, and never invents a table.
///
/// The parameter counterpart is [`plan_repair_param`], and authoring is
/// [`plan_author_param`].
pub async fn plan_repair_table<T: Transport>(
    agent: &mut FlashAgent<T>,
    soc: Option<Soc>,
) -> Result<SegmentedPlan> {
    table_without_raw_lba(agent)?;
    let ceiling = agent.address_ceiling();
    let read_back = agent.read_back();
    let flash = geometry(agent).await?;
    let chip_version = agent.chip_version().await?;
    let medium = ask_medium(agent).await?;

    let source = match partition::read_gpt_repair_source(agent, &flash).await? {
        GptRepair::Repairable(source) => source,
        GptRepair::Healthy {
            sector_zero_left: None,
        } => {
            return Err(Error::InvalidRequest(
                "both copies of this device's GPT are intact and agree, so there is nothing \
                     to repair"
                    .to_string(),
            ));
        }
        GptRepair::Healthy {
            sector_zero_left: Some(why),
        } => {
            return Err(Error::InvalidRequest(format!(
                "sector 0 of this device has no protective MBR, and a repair leaves it as it \
                     is, because {why}. Both copies of the GPT are intact and agree, so there is \
                     nothing else to repair"
            )));
        }
        GptRepair::NoGpt { detail } => {
            return Err(Error::InvalidRequest(format!(
                "this device has no GPT to repair: {detail}. A repair rewrites a damaged copy \
                     from an intact one. To write a fresh table from a partition layout, author a \
                     GPT instead"
            )));
        }
        GptRepair::Unrepairable { detail } => {
            return Err(Error::CorruptTable {
                format: "GPT",
                detail: format!(
                    "the primary GPT is damaged and the backup cannot repair it: {detail}"
                ),
            });
        }
    };

    // The write lands in the GPT metadata region, outside every partition, so this
    // table -- the intact copy's -- is what says the write touches no partition,
    // honestly, rather than a `NoTable` that would deny the very table the repair
    // restores. The geometry and range checks every write gets are made all the same.
    let table = Table::Read(PartitionTable {
        format: TableFormat::Gpt,
        partitions: source.partitions.clone(),
        recovery: None,
    });
    let writes =
        |wanted: &[GptRepairPart]| source.runs.iter().any(|(part, _)| wanted.contains(part));
    let leaves = if writes(&[GptRepairPart::PrimaryHeader]) {
        "The primary's partition entries are not touched. Only its header sector is rewritten, \
         so that it names the backup where the backup is."
    } else if writes(&[GptRepairPart::Primary, GptRepairPart::Backup]) {
        INTACT_COPY_LEFT
    } else {
        "Neither copy of the GPT is touched."
    };
    let mut segments = Vec::new();
    let mut boot_fixup = None;
    for (part, mut run) in source.runs {
        // A rebuilt primary rewrites the sectors after sector 1, where a bootloader
        // can sit. A rebuilt backup lies at the end of the disk, where none does, and
        // the header sector alone is one that held an intact GPT header. Sector 0 was
        // judged where it was read, and one that begins a bootloader has no run here.
        if part == GptRepairPart::Primary {
            refuse_overwritten_boot_stage(agent, &run, GptWrite::Repair, &flash, ceiling).await?;
        }
        // A primary's header sector is rewritten past the header too. Sector 0's run
        // already carries the disk's own bytes, and is asked so that the plan says
        // what it keeps. A rebuilt backup lies at the end of the disk, and the helper
        // reads nothing for it.
        let kept = keep_boot_fixup(agent, &mut run, flash.sector_size as usize).await?;
        boot_fixup = boot_fixup.or(kept);
        let what = match part {
            GptRepairPart::Primary => "the primary GPT (sector 1 onward)",
            GptRepairPart::Backup => "the backup GPT in the device's last sector",
            GptRepairPart::PrimaryHeader => {
                "the primary GPT's header at sector 1, to name the backup in the last sector"
            }
            GptRepairPart::ProtectiveMbr => {
                "the protective MBR in sector 0, changing bytes 446-511 and no others"
            }
        };
        segments.push(table_segment(
            what.to_string(),
            run.lba,
            run.bytes,
            &flash,
            &table,
            ceiling,
        )?);
    }

    Ok(SegmentedPlan {
        format: TableFormat::Gpt,
        action: TableAction::Repair {
            source: source.source,
            leaves,
        },
        partitions: source.partitions,
        flash,
        medium,
        chip_version,
        soc,
        read_back,
        segments,
        boot_fixup,
        recovery: source.recovery,
        sector_zero_left: source.sector_zero_left,
        agent: agent.id(),
    })
}

/// What a repair that rewrites a damaged copy whole leaves as it was.
const INTACT_COPY_LEFT: &str = "The intact copy is not touched.";

/// What a table write would do, in full, before any of it happens.
///
/// A table write repairs damaged copies of a table, or authors a fresh one. This is
/// the multi-segment counterpart of [`WritePlan`], for a write that can cover more
/// than one range. A caller renders the plan, and a person reads it. Only then does
/// [`SegmentedPlan::confirm`] turn it into the [`ConfirmedSegmentedWrite`] that
/// [`write_table`] accepts. Producing a plan and stopping there is the dry run.
///
/// It carries the loader evidence the wrong-loader gate compares. That is the same
/// gate [`flash`] runs, asked here by [`segmented_refusal`]. It also carries what a
/// person decides on: the [`segments`](Self::segments), with what each is and where
/// it lands, and the partitions the resulting table holds.
///
/// Every table sits at fixed sectors of a device-wide LBA space. A device without
/// one is refused before any table plan asks it anything, and again by
/// [`write_table`], as [`raw_lba_refusal`] describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentedPlan {
    /// The format of the table being written.
    pub format: TableFormat,
    /// Whether this repairs a table the board has or authors a fresh one, and the
    /// detail a person reads to tell which.
    pub action: TableAction,
    /// The partitions the written table will hold, in table order, which is how a
    /// person recognizes the table.
    ///
    /// For a repair, these are the intact copy's. For an authoring, they are the
    /// supplied layout's.
    pub partitions: Vec<Partition>,
    /// The geometry of the flash that contains the segments, as the device reports
    /// it.
    pub flash: FlashInfo,
    /// Which medium the segments are on, in the loader's words. See
    /// [`MediumAnswer`].
    pub medium: MediumAnswer,
    /// The loader's raw answer to which SoC it is on.
    ///
    /// It is the evidence the wrong-loader gate compares, exactly as
    /// [`WritePlan::chip_version`] is.
    pub chip_version: Vec<u8>,
    /// When this write can be proved to have landed, in the backend's own words.
    ///
    /// It is the same fact [`WritePlan::read_back`] carries, for the same reason.
    /// The read-back is mandatory, and the protocol decides *when* it happens. The
    /// plan a person confirms states which, so no screen or progress panel has to
    /// assume the rockusb answer.
    pub read_back: ReadBack,
    /// The SoC the caller named this write for, or `None`.
    ///
    /// It is the other half of the wrong-loader comparison. A write to a board with
    /// none is refused rather than guessed. A block device has no loader, and the
    /// gate exempts it.
    pub soc: Option<Soc>,
    /// The runs the write lays down, in the order it writes them.
    ///
    /// A repair has one per damaged copy, and an authored table has one per copy. A
    /// GPT repair can also have one for the primary's header sector, and one for the
    /// protective MBR in sector 0, which goes last.
    pub segments: Vec<Segment>,
    /// The JH7110 boot ROM's eMMC fix-up that the runs carry over, or `None`.
    ///
    /// A GPT write whose runs cover the first bytes of the disk reads those bytes
    /// first. Where the disk carries the fix-up, the runs carry it too, so the ROM
    /// still finds its SPL after the table is rewritten. It is `Some` only when a
    /// run covers the fix-up. [`describe_boot_fixup`](Self::describe_boot_fixup)
    /// states it for a plan.
    pub boot_fixup: Option<splhdr::DiskFixup>,
    /// How the table the device has now was recovered from its backup GPT, or `None`
    /// where its primary is intact or it has no GPT.
    ///
    /// It is the fact [`WritePlan::recovery`] carries. For a repair, the partitions it
    /// restores are the backup's. For an authoring, the backup is what names the
    /// partitions the segments land on.
    /// [`describe_recovery`](Self::describe_recovery) states it for a plan.
    pub recovery: Option<TableRecovery>,
    /// Why a GPT repair leaves sector 0 without a protective MBR, as a clause whose
    /// subject is the sector. It is `None` where the sector has one, or this plan
    /// writes it.
    /// [`describe_sector_zero`](Self::describe_sector_zero) states it for a plan.
    pub sector_zero_left: Option<String>,
    /// The agent the plan was made over, as [`WritePlan::agent`] is.
    pub agent: AgentId,
}

/// Whether a [`SegmentedPlan`] repairs a table or authors one, with the detail a
/// person reads to tell which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableAction {
    /// Rewrite the damaged copies from an intact one.
    ///
    /// The intact copy is described in words, such as "an intact parameter copy
    /// (offsets from sector 0x2000)".
    Repair {
        /// The intact copy the damaged ones are rebuilt from.
        source: String,
        /// What the repair leaves as it was, as a sentence for a plan.
        ///
        /// Mostly it is the whole of the intact copy. A GPT repair that points the
        /// primary at a backup written somewhere else rewrites the primary's header
        /// sector, and leaves its partition entries.
        leaves: &'static str,
    },
    /// Lay down a fresh table from a supplied layout, on a device with no table or
    /// over the table it has.
    Author,
}

impl SegmentedPlan {
    /// Confirm this plan.
    ///
    /// It consumes the plan, so one confirmation permits one write and cannot be
    /// reused for a second.
    pub fn confirm(self) -> ConfirmedSegmentedWrite {
        ConfirmedSegmentedWrite(self)
    }

    /// The [`boot_fixup`](Self::boot_fixup) this write keeps, as sentences for a
    /// plan, or `None`.
    ///
    /// Both front-ends show these words, so a person reads the same account in
    /// either. They name the backup address the ROM loads its SPL from, and the
    /// partition of the written table it falls in.
    pub fn describe_boot_fixup(&self) -> Option<String> {
        boot_fixup_words(self.boot_fixup?, &self.partitions, self.flash.sector_size)
    }

    /// The caution on partitions read from a backup GPT, as
    /// [`TableRecovery::describe`] words it, or `None`.
    ///
    /// Both front-ends show these words. A repair always shows them, because the
    /// backup's partitions are what it writes. An authoring shows them only where a
    /// segment lands on one of the device's partitions, because its plan names those
    /// partitions nowhere else.
    pub fn describe_recovery(&self) -> Option<String> {
        let named = match self.action {
            TableAction::Repair { .. } => true,
            TableAction::Author => names_a_partition(self.segments.iter().map(|s| &s.touches)),
        };
        self.recovery
            .as_ref()
            .filter(|_| named)
            .map(TableRecovery::describe)
    }

    /// Why the repair leaves sector 0 as it is, as sentences for a plan. It is `None`
    /// where the disk has a protective MBR once the repair is done.
    ///
    /// Both front-ends show these words. The repaired GPT is sound, and firmware that
    /// looks for the protective MBR first still finds no table.
    pub fn describe_sector_zero(&self) -> Option<String> {
        self.sector_zero_left.as_ref().map(|why| {
            format!(
                "Sector 0 has no protective MBR, and this repair leaves it as it is, because \
                 {why}. Firmware and disk tools that look for a protective MBR first will not \
                 find the GPT."
            )
        })
    }
}

/// Whether any of `touches` names a partition the write lands on.
fn names_a_partition<'a>(mut touches: impl Iterator<Item = &'a Touches>) -> bool {
    touches.any(|touches| matches!(touches, Touches::Partitions(over) if !over.is_empty()))
}

/// The words a plan keeping `fixup` says it in, naming the partition of the
/// written table the ROM's SPL address falls in.
fn boot_fixup_words(
    fixup: splhdr::DiskFixup,
    partitions: &[Partition],
    sector_size: u32,
) -> Option<String> {
    let offset = u64::from(fixup.backup_offset);
    let sector = offset / u64::from(sector_size.max(1));
    let place = partitions
        .iter()
        .find(|part| part.first_lba <= sector && sector < part.end_lba())
        .map_or_else(
            || "outside every partition of the table".to_string(),
            |part| format!("inside partition '{}'", part.name),
        );
    Some(format!(
        "This write keeps the JH7110 boot ROM's eMMC fix-up that the disk carries. The ROM \
         loads its SPL from byte {offset:#x}, {place}."
    ))
}

/// A [`SegmentedPlan`] a caller has agreed to, and the only thing [`write_table`]
/// takes.
// Not `Clone`, for the reason [`ConfirmedWrite`] is not: one yes, one write.
#[derive(Debug)]
pub struct ConfirmedSegmentedWrite(SegmentedPlan);

impl ConfirmedSegmentedWrite {
    /// The plan that was confirmed.
    pub fn plan(&self) -> &SegmentedPlan {
        &self.0
    }
}

/// Why this planned table write would be refused, plan in hand, or `None`.
///
/// It is the wrong-loader gate over a [`SegmentedPlan`]: the multi-segment
/// counterpart of [`plan_refusal`], making the same comparison through the same
/// code. A loader that would lay a GPT or a parameter block at the wrong offsets is
/// refused. So is one that would write a boot image there. A segment that reaches
/// the sector where the loader's reads stop being served is refused too, as
/// [`plan_refusal`] refuses a plain write there. `None` means the write would go
/// ahead. [`write_table`] enforces this answer.
pub fn segmented_refusal<T: Transport>(
    agent: &FlashAgent<T>,
    plan: &SegmentedPlan,
) -> Option<Error> {
    other_agent_refusal(agent, plan.agent)
        .or_else(|| loader_refusal(agent, plan.soc, &plan.chip_version))
        .or_else(|| medium_refusal(agent, &plan.medium))
        .or_else(|| {
            let sector_size = u64::from(plan.flash.sector_size.max(1));
            plan.segments.iter().find_map(|segment| {
                read_limit_refusal(
                    &plan.chip_version,
                    &segment.what,
                    segment.lba,
                    (segment.bytes.len() as u64).div_ceil(sector_size),
                    false,
                )
            })
        })
}

/// Plan a repair of the device's Rockchip parameter table: the dry run.
///
/// It is the parameter counterpart of [`plan_repair_table`], which repairs a GPT.
/// It reads the device's geometry, the loader's account of itself, and every
/// parameter copy. Where a damaged copy has an intact sibling, it plans to rewrite
/// each damaged copy from the intact one. It sends nothing that changes the device.
///
/// It refuses the states it cannot act on, each with its reason:
///
/// - The device has no device-wide LBA space, so it has no fixed sectors for a
///   table, as [`raw_lba_refusal`] describes. Nothing is asked of it.
/// - Every copy passes validation, so there is nothing to repair.
/// - The device has no parameter table, so there is none to repair. Authoring one
///   is a different operation.
/// - Copies are damaged, and no intact copy is left. That is
///   [`Error::CorruptTable`]. On an eMMC, this is the usual form of a damaged
///   parameter, because an eMMC keeps a single copy.
///
/// [`ParamRepair`] describes the cases.
pub async fn plan_repair_param<T: Transport>(
    agent: &mut FlashAgent<T>,
    soc: Option<Soc>,
) -> Result<SegmentedPlan> {
    table_without_raw_lba(agent)?;
    let ceiling = agent.address_ceiling();
    let read_back = agent.read_back();
    let flash = geometry(agent).await?;
    let chip_version = agent.chip_version().await?;
    let medium = ask_medium(agent).await?;

    let source = match partition::read_param_repair_source(agent, &flash).await? {
        ParamRepair::Repairable(source) => source,
        ParamRepair::Healthy => {
            return Err(Error::InvalidRequest(
                "every copy of this device's Rockchip parameter is intact, so there is nothing \
                 to repair"
                    .to_string(),
            ));
        }
        ParamRepair::NoTable => {
            return Err(Error::InvalidRequest(
                "this device has no Rockchip parameter table to repair. To write a fresh table \
             from a layout, author a parameter table instead"
                    .to_string(),
            ));
        }
        ParamRepair::Unrepairable { detail } => {
            return Err(Error::CorruptTable {
                format: "Rockchip parameter",
                detail: format!("the parameter cannot be repaired from its own copies: {detail}"),
            });
        }
    };

    // The table the repaired copies restore -- for the plan a person reads, and
    // for the touches each segment reports.
    let table = Table::Read(PartitionTable {
        format: TableFormat::RockchipParam,
        partitions: source.partitions.clone(),
        recovery: None,
    });

    let segments = source
        .damaged_lbas
        .iter()
        .map(|&lba| {
            table_segment(
                format!("the Rockchip parameter copy at sector {lba:#x}"),
                lba,
                source.block.clone(),
                &flash,
                &table,
                ceiling,
            )
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(SegmentedPlan {
        format: TableFormat::RockchipParam,
        action: TableAction::Repair {
            source: format!(
                "an intact Rockchip parameter copy (offsets counted from sector {:#x})",
                source.base_lba
            ),
            leaves: INTACT_COPY_LEFT,
        },
        partitions: source.partitions,
        flash,
        medium,
        chip_version,
        soc,
        read_back,
        segments,
        boot_fixup: None,
        recovery: None,
        sector_zero_left: None,
        agent: agent.id(),
    })
}

/// Which medium a Rockchip parameter table is authored for.
///
/// It decides both the base the table's offsets are counted from, and where its
/// copies are written. A legacy parameter's offsets count from sector `0x2000` on an
/// eMMC, and from zero on raw NAND. Authoring writes a fresh table, so the person
/// chooses the medium. A loader is not certain to say which medium it addresses. Where
/// it does, a choice that contradicts it is refused.
///
/// StarFive recovery asks for NOR or eMMC for the same reason: the medium cannot be
/// inferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamMedium {
    /// An eMMC: one copy at [`EMMC_BASE_LBA`](rkparam::EMMC_BASE_LBA), with
    /// offsets counted from there.
    Emmc,
    /// Raw NAND: the block is written several times, starting at sector zero, with
    /// offsets counted from zero.
    Nand,
}

impl ParamMedium {
    /// The base a parameter's offsets are counted from on this medium:
    /// [`EMMC_BASE_LBA`](rkparam::EMMC_BASE_LBA) for an eMMC, and zero for NAND.
    ///
    /// A front-end that reads an `mtdparts` line needs it to resolve the layout's
    /// offsets to absolute sectors on this medium.
    pub fn base_lba(self) -> u64 {
        match self {
            ParamMedium::Emmc => rkparam::EMMC_BASE_LBA,
            ParamMedium::Nand => 0,
        }
    }

    /// Why the device is known not to be on this medium, or `None`.
    ///
    /// The loader names the medium it addresses, and a disk is never raw NAND. Where
    /// that contradicts the choice, the copies and the offsets would both be wrong. A
    /// NAND layout on an eMMC writes eight copies across the sectors that hold the ID
    /// block and the loader. A medium that is neither, or a loader that did not say,
    /// contradicts nothing.
    fn contradicted_by<T: Transport>(
        self,
        agent: &FlashAgent<T>,
        addressed: &MediumAnswer,
    ) -> Option<String> {
        use rockusb::StorageMedium as Medium;
        let (managed, found) = match (agent, addressed) {
            (FlashAgent::Block(_), _) => (true, "this device is a disk".to_string()),
            (_, MediumAnswer::Answered(medium)) => {
                let managed = match medium {
                    Medium::Emmc | Medium::Sd0 | Medium::Sd1 => true,
                    Medium::Nand | Medium::SpiNand | Medium::MtdBlkNand | Medium::MtdBlkSpiNand => {
                        false
                    }
                    _ => return None,
                };
                (
                    managed,
                    format!("the loader is addressing {}", medium.name()),
                )
            }
            _ => return None,
        };
        match (self, managed) {
            (ParamMedium::Nand, true) => Some(format!(
                "{found}, and the NAND form of a parameter table writes its copies from sector 0, \
                 over the sectors that hold the ID block and the loader. Author the eMMC form"
            )),
            (ParamMedium::Emmc, false) => Some(format!(
                "{found}, and the eMMC form of a parameter table keeps one copy at sector \
                 {:#x}, where nothing on a NAND looks for it. Author the NAND form",
                rkparam::EMMC_BASE_LBA
            )),
            _ => None,
        }
    }

    /// The base the offsets are counted from, and the sectors each copy is written
    /// to, on a part of `flash_sectors` sectors.
    ///
    /// A copy that would begin past the end of a small part is dropped, because
    /// there was never room for it. One that begins inside the part and runs past its
    /// end fails the plan, as any write past the end does.
    fn base_and_copies(self, flash_sectors: u64) -> (u64, Vec<u64>) {
        match self {
            ParamMedium::Emmc => {
                let base = rkparam::EMMC_BASE_LBA;
                let copies = rkparam::LOCATIONS
                    .iter()
                    .filter(|location| location.base_lba == base && location.lba < flash_sectors)
                    .map(|location| location.lba)
                    .collect();
                (base, copies)
            }
            ParamMedium::Nand => {
                let copies = rkparam::LOCATIONS
                    .iter()
                    .filter(|location| location.base_lba == 0 && location.lba < flash_sectors)
                    .map(|location| location.lba)
                    .collect();
                (0, copies)
            }
        }
    }
}

/// Where the parameter block an authoring lays down comes from.
///
/// The two sources differ in what the block carries beyond its partitions. A
/// [`Layout`](Self::Layout) is a partition list a person supplied, and the block
/// built from it is *minimal*: a `CMDLINE` and nothing else. [`Text`](Self::Text)
/// is an existing parameter's whole text, framed verbatim, so `FIRMWARE_VER`,
/// `MACHINE_MODEL` and every other key it carries are kept.
///
/// A layout authors a table from scratch. Text writes back a board's own table with
/// all its keys, as a `dump` of the parameter region would return it.
pub enum ParamAuthorSource<'a> {
    /// A partition layout: a fresh, minimal block is built from it.
    Layout(&'a Layout),
    /// An existing parameter's text, framed verbatim: the `KEY: value` lines, with
    /// `CMDLINE` among them.
    Text(&'a str),
}

/// Plan authoring a Rockchip parameter table from `source`: the dry run.
///
/// It builds a parameter block from a partition layout or from an existing
/// parameter's text, as [`ParamAuthorSource`] describes. It plans a write of the
/// block to every copy the `medium` keeps: one on an eMMC, several on raw NAND. It
/// sends nothing that changes the device. The block carries Rockchip's checksum,
/// so the planned table is one the board's own loader will read, as
/// [`rkparam::frame`] describes.
///
/// For either source, the partitions are validated against the geometry first.
/// Partitions that overlap or run off the end are refused before the write, rather
/// than found by the device during it. So is a partition that covers a sector the
/// medium keeps a copy of the block in, and a `medium` the loader's own answer
/// contradicts.
///
/// From a layout, the offsets are rendered against the medium's base
/// ([`rkparam::render_mtdparts`]). A partition placed before that base cannot be
/// expressed, and is refused. From text, the block is parsed back at the medium's
/// base, to read out and check the partitions it names. Text whose offsets do not
/// suit the medium is therefore refused here, not discovered on the board.
///
/// A layout builds a *minimal* block: the partition list and nothing else. A
/// parameter's other keys belong to the board, not to a layout. Authoring from text
/// keeps them.
pub async fn plan_author_param<T: Transport>(
    agent: &mut FlashAgent<T>,
    source: ParamAuthorSource<'_>,
    medium: ParamMedium,
    soc: Option<Soc>,
) -> Result<SegmentedPlan> {
    table_without_raw_lba(agent)?;
    let ceiling = agent.address_ceiling();
    let read_back = agent.read_back();
    let flash = geometry(agent).await?;
    let chip_version = agent.chip_version().await?;
    let addressed = ask_medium(agent).await?;
    if let Some(why) = medium.contradicted_by(agent, &addressed) {
        return Err(Error::InvalidRequest(why));
    }
    let existing = read_table(agent, &flash).await?;
    let flash_sectors = flash.size_bytes / u64::from(flash.sector_size);

    let (base_lba, copy_lbas) = medium.base_and_copies(flash_sectors);
    if copy_lbas.is_empty() {
        return Err(Error::InvalidRequest(format!(
            "the device has {flash_sectors} sectors, too few to hold a parameter copy anywhere its \
             medium keeps one"
        )));
    }

    // The block to write, and the partitions it holds -- from whichever source.
    let (block, partitions) = match source {
        ParamAuthorSource::Layout(layout) => {
            layout.validate(flash_sectors)?;

            // The layout's partitions, in the codec's shape, rendered to an
            // `mtdparts` line against the base and framed into a minimal block.
            let parts: Vec<rkparam::Partition> = layout
                .partitions
                .iter()
                .map(|part| rkparam::Partition {
                    name: part.name.clone(),
                    first_lba: part.first_lba,
                    sectors: part.sectors,
                    bootable: part.bootable,
                    other_flags: Vec::new(),
                })
                .collect();
            let mtdparts = rkparam::render_mtdparts(&parts, base_lba)?;
            let block = rkparam::frame(&format!("CMDLINE: mtdparts={mtdparts}\n"))?;

            let partitions = parts
                .into_iter()
                .map(|part| Partition {
                    name: part.name,
                    first_lba: part.first_lba,
                    sectors: part.sectors,
                    bootable: part.bootable,
                })
                .collect();
            (block, partitions)
        }
        ParamAuthorSource::Text(text) => {
            // Frame the text verbatim, then read it back at the medium's base to
            // check its checksum and offsets and to show what it holds. A block
            // whose text has no partition list, or whose offsets do not suit the
            // medium, is refused here by the same parse a board's own block gets.
            let block = rkparam::frame(text)?;
            let param = rkparam::parse(&block, base_lba, flash_sectors)?;
            let partitions: Vec<Partition> = param
                .partitions
                .into_iter()
                .map(|part| Partition {
                    name: part.name,
                    first_lba: part.first_lba,
                    sectors: part.sectors,
                    bootable: part.bootable,
                })
                .collect();

            // The same placement check the layout path gets, for a text a person
            // may have edited by hand. Asked of the partitions directly: the check
            // is about where they sit, and there is no layout here to ask it of.
            crate::layout::check_placement(&partitions, flash_sectors)?;
            (block, partitions)
        }
    };

    // A copy belongs outside every partition of the table it describes. One inside a
    // partition is destroyed by the next write to that partition.
    let block_sectors = (block.len() as u64).div_ceil(u64::from(flash.sector_size));
    let authored = PartitionTable {
        format: TableFormat::RockchipParam,
        partitions: partitions.clone(),
        recovery: None,
    };
    for &lba in &copy_lbas {
        if let Some(over) = authored.overlaps(lba, block_sectors).first() {
            return Err(Error::InvalidRequest(format!(
                "partition '{}' covers sector {lba:#x}, where this medium keeps a copy of the \
                 parameter. The next write to '{}' would destroy that copy. Move the partition \
                 clear of sectors {lba:#x} to {:#x}",
                over.name,
                over.name,
                lba + block_sectors - 1
            )));
        }
    }

    let segments = copy_lbas
        .iter()
        .map(|&lba| {
            table_segment(
                format!("the Rockchip parameter copy at sector {lba:#x}"),
                lba,
                block.clone(),
                &flash,
                &existing,
                ceiling,
            )
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(SegmentedPlan {
        format: TableFormat::RockchipParam,
        action: TableAction::Author,
        partitions,
        flash,
        medium: addressed,
        chip_version,
        soc,
        read_back,
        segments,
        boot_fixup: None,
        recovery: existing.recovery(),
        sector_zero_left: None,
        agent: agent.id(),
    })
}

/// The [`gpt::derive_guid`] domain that synthesizes a disk GUID.
///
/// It is kept apart from the partition domain, so a disk GUID and a partition's
/// unique GUID cannot coincide, whatever material each is derived from.
const GPT_DOMAIN_DISK: u8 = 0;

/// The [`gpt::derive_guid`] domain that synthesizes a partition's unique GUID.
const GPT_DOMAIN_PARTITION: u8 = 1;

/// Resolve a partition layout into a fresh GPT.
///
/// Each type token maps to a type GUID. Each unique GUID, and the disk GUID, is
/// taken from the layout or synthesized. The table is then laid out. This is the
/// pure core of [`plan_author_gpt`]. It consults no device, so a caller can author
/// the bytes from geometry alone, for a preview or a test.
///
/// `flash_sectors` and `sector_size` are the device's. The layout is validated
/// against them before a byte is laid out: each partition must fit, and must not
/// overlap another. The GPT-specific checks are [`gpt::author`]'s: the reserved
/// front and back, the 128-entry ceiling, and the name field.
///
/// **The GUIDs are deterministic unless the layout pins them.** A partition's
/// unique GUID and the table's disk GUID are the person's where the layout pins
/// them ([`disk_guid`](Layout::disk_guid), [`unique_guid`]). Otherwise
/// [`gpt::derive_guid`] synthesizes them from the layout. An unpinned table
/// therefore authors the same bytes every time, and a pinned one carries exactly
/// the GUIDs asked for.
///
/// The disk GUID is resolved first, because a synthesized partition GUID mixes it
/// in. The same partition name in two different tables therefore gets two different
/// unique GUIDs.
///
/// [`unique_guid`]: crate::layout::LayoutPartition::unique_guid
pub fn author_gpt(
    layout: &Layout,
    flash_sectors: u64,
    sector_size: usize,
) -> Result<gpt::AuthoredGpt> {
    // Fit and overlap first: the same checks a parameter authoring makes. The
    // reserved-region checks gpt::author adds are the GPT's own.
    layout.validate(flash_sectors)?;

    // The disk GUID: the person's override, or synthesized from the whole layout so
    // different tables get different disk GUIDs.
    let disk_guid = match &layout.disk_guid {
        Some(text) => gpt::Guid::parse(text).map_err(|error| {
            Error::InvalidRequest(format!("the layout's disk-guid is invalid: {error}"))
        })?,
        None => {
            let mut material = Vec::new();
            for part in &layout.partitions {
                material.extend_from_slice(part.name.as_bytes());
                material.extend_from_slice(&part.first_lba.to_le_bytes());
                material.extend_from_slice(&part.sectors.to_le_bytes());
            }
            gpt::derive_guid(GPT_DOMAIN_DISK, &material)
        }
    };

    // Each partition: its type from the token, its unique GUID the person's override
    // or a synthesis mixing in the disk GUID and its own place in the table.
    let partitions = layout
        .partitions
        .iter()
        .enumerate()
        .map(|(index, part)| {
            let type_guid = gpt::type_guid_for(part.kind.as_deref())?;
            let unique_guid = match &part.unique_guid {
                Some(text) => gpt::Guid::parse(text).map_err(|error| {
                    Error::InvalidRequest(format!(
                        "the uuid= for partition '{}' is invalid: {error}",
                        part.name
                    ))
                })?,
                None => {
                    let mut material = Vec::new();
                    material.extend_from_slice(&disk_guid.0);
                    material.extend_from_slice(&(index as u32).to_le_bytes());
                    material.extend_from_slice(part.name.as_bytes());
                    material.extend_from_slice(&part.first_lba.to_le_bytes());
                    material.extend_from_slice(&part.sectors.to_le_bytes());
                    gpt::derive_guid(GPT_DOMAIN_PARTITION, &material)
                }
            };
            Ok(gpt::AuthoredPartition {
                name: part.name.clone(),
                first_lba: part.first_lba,
                sectors: part.sectors,
                type_guid,
                unique_guid,
                bootable: part.bootable,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    gpt::author(&partitions, disk_guid, flash_sectors, sector_size)
}

/// Plan authoring a fresh GPT from `layout`: the dry run.
///
/// It is the GPT counterpart of [`plan_author_param`], and the authoring
/// counterpart of [`plan_repair_table`]. It reads the device's geometry and the
/// loader's account of itself. It authors the table from the layout with
/// [`author_gpt`], and plans a write of its two copies. The primary (protective MBR,
/// header, and entry array) goes from sector 0, and the backup at the end of the
/// device. It sends nothing that changes the device.
///
/// The backup is written first, as the UEFI specification requires **\[DOC\]**. A
/// write that stops between the two leaves the primary the board boots from as it
/// was.
///
/// The plan is a [`SegmentedPlan`] with [`TableAction::Author`]. It is gated,
/// confirmed and written through [`write_table`], the one path every table write
/// takes. An authored GPT is therefore read back window by window, as every table
/// write is.
pub async fn plan_author_gpt<T: Transport>(
    agent: &mut FlashAgent<T>,
    layout: &Layout,
    soc: Option<Soc>,
) -> Result<SegmentedPlan> {
    table_without_raw_lba(agent)?;
    let ceiling = agent.address_ceiling();
    let read_back = agent.read_back();
    let flash = geometry(agent).await?;
    let chip_version = agent.chip_version().await?;
    let medium = ask_medium(agent).await?;
    let sector_size = flash.sector_size as usize;
    let flash_sectors = flash.size_bytes / u64::from(flash.sector_size);

    let mut authored = author_gpt(layout, flash_sectors, sector_size)?;

    // The partitions the authored table holds, in the layout's order, which is what a
    // person recognizes it by. What each segment lands on is the table the device has
    // now: a card partitioned by an MBR to its last sector loses the tail of that
    // partition to the backup.
    let partitions = layout.as_partitions();
    let existing = read_table(agent, &flash).await?;

    // The primary covers the sectors a BootROM reads a bootloader from, and a GPT
    // written over one destroys it, so a bootloader there refuses the plan.
    refuse_overwritten_boot_stage(agent, &authored.primary, GptWrite::Author, &flash, ceiling)
        .await?;
    // The primary's protective MBR and header sector are where the disk keeps the
    // JH7110 ROM's fix-up, if it has one.
    let boot_fixup = keep_boot_fixup(agent, &mut authored.primary, sector_size).await?;
    let primary = table_segment(
        "the primary GPT (protective MBR, header, and entry array from sector 0)".to_string(),
        authored.primary.lba,
        authored.primary.bytes,
        &flash,
        &existing,
        ceiling,
    )?;
    let backup = table_segment(
        "the backup GPT in the device's last sectors".to_string(),
        authored.backup.lba,
        authored.backup.bytes,
        &flash,
        &existing,
        ceiling,
    )?;

    Ok(SegmentedPlan {
        format: TableFormat::Gpt,
        action: TableAction::Author,
        partitions,
        flash,
        medium,
        chip_version,
        soc,
        read_back,
        // The backup first, as the UEFI specification requires (2.10, section
        // 5.3.2): a write cut short between the two leaves the primary the board
        // boots from as it was, and the copy that changed is the one the
        // specification has a reader recover from.
        segments: vec![backup, primary],
        boot_fixup,
        recovery: existing.recovery(),
        sector_zero_left: None,
        agent: agent.id(),
    })
}

/// Build one segment of a table write, validating its range and reading what it
/// lands in from `table`.
///
/// A table segment gets exactly the geometry checks a plain write gets. The range
/// covers whole sectors, starts at an addressable sector, and ends inside both the
/// flash and the backend's own [`AddressCeiling`]. This function therefore runs
/// each segment through [`plan`], as [`plan_write`] does, and keeps its
/// [`touches`](WritePlan::touches).
///
/// The gate fields [`plan`] also takes do not apply to a segment, because a
/// segmented write gates once, on the device. An empty chip version and no SoC
/// therefore go in, and the loader fields of the result are dropped.
fn table_segment(
    what: String,
    lba: u64,
    bytes: Vec<u8>,
    flash: &FlashInfo,
    table: &Table,
    ceiling: AddressCeiling,
) -> Result<Segment> {
    let image_bytes = bytes.len() as u64;
    let sized = plan(
        lba,
        image_bytes,
        flash.clone(),
        Vec::new(),
        None,
        table,
        ReadBack::PerWindow,
        ceiling,
    )?;
    Ok(Segment {
        what,
        lba,
        bytes,
        touches: sized.touches,
    })
}

/// Which GPT write a bootloader check is for, so its refusal says what that write
/// would do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GptWrite {
    /// A primary rebuilt from the backup.
    Repair,
    /// A fresh table from a layout.
    Author,
}

/// Refuse a GPT run that would overwrite a bootloader where it lands.
///
/// A rebuilt primary rewrites sector 1 up to the table's first usable sector, and
/// an authored one sector 0 onward. An Allwinner boot0 sits at sector 16, inside a
/// 128-entry array. Written over a disk that had a GPT, it fails the primary's
/// entry CRC and leaves the backup intact. The disk then reads as a damaged primary
/// that a repair would rebuild, over the boot0. `action` says which write it is, so
/// the refusal says what that write would do.
///
/// It asks [`boot_stage_under`]. A bootloader in any sector of the run refuses the
/// plan, before a byte is written.
async fn refuse_overwritten_boot_stage<T: Transport>(
    agent: &mut FlashAgent<T>,
    run: &gpt::RebuiltGpt,
    action: GptWrite,
    flash: &FlashInfo,
    ceiling: AddressCeiling,
) -> Result<()> {
    let Some(BootStage { sector, holds }) = boot_stage_under(agent, run, flash, ceiling).await?
    else {
        return Ok(());
    };
    let sector_size = u64::from(flash.sector_size);
    let first = run.lba;
    let last = run.lba + (run.bytes.len() as u64).div_ceil(sector_size) - 1;
    let holds = holds.describe();
    Err(Error::InvalidRequest(match action {
        GptWrite::Repair => format!(
            "sector {sector} holds {holds}. Repairing the primary GPT rewrites sectors \
                 {first}-{last} from the backup, so the repair would destroy it. The likely cause \
                 is a bootloader written over a disk that had a GPT. It overwrote part of the \
                 primary's entry array, and the backup in the last sector still describes the old \
                 table. Dump the disk before you change its table"
        ),
        GptWrite::Author => format!(
            "sector {sector} holds {holds}. The new GPT is written over sectors {first}-{last}, \
             so writing it would destroy the bootloader. A board that boots from this disk \
             reads its bootloader from that sector, and a GPT's entry array cannot share it. \
             Dump the disk before you change its table. To replace the bootloader with a GPT, \
             overwrite it with a plain write first"
        ),
    }))
}

/// A bootloader a GPT run would be written over: the first sector of the run that
/// begins one, and what it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootStage {
    /// The sector the bootloader begins at.
    pub sector: u64,
    /// What it is, as [`contents::boot_stage`] names it.
    pub holds: Format,
}

/// The first bootloader a GPT run would be written over, or `None`.
///
/// It asks [`contents::boot_stage`] of the start of every sector the run covers.
/// The read runs past the run's end, to [`contents::PROBE_LEN`] bytes, so a boot0
/// that begins inside the run is judged by its own checksum. It stops short at the
/// flash's end and the backend's address ceiling.
async fn boot_stage_under<T: Transport>(
    agent: &mut FlashAgent<T>,
    run: &gpt::RebuiltGpt,
    flash: &FlashInfo,
    ceiling: AddressCeiling,
) -> Result<Option<BootStage>> {
    let sector_size = u64::from(flash.sector_size);
    let run_sectors = (run.bytes.len() as u64).div_ceil(sector_size);
    let readable = (flash.size_bytes / sector_size).min(ceiling.past_last);
    let sectors = run_sectors
        .max((contents::PROBE_LEN as u64).div_ceil(sector_size))
        .min(readable.saturating_sub(run.lba));
    if sectors == 0 {
        return Ok(None);
    }
    let mut current = vec![0u8; (sectors * sector_size) as usize];
    agent.read(run.lba, &mut current).await?;
    Ok((0..run_sectors.min(sectors)).find_map(|index| {
        let at = (index * sector_size) as usize;
        contents::boot_stage(&current[at..]).map(|holds| BootStage {
            sector: run.lba + index,
            holds,
        })
    }))
}

/// Carry the JH7110 boot ROM's eMMC fix-up into a GPT run bound for the front of
/// the disk.
///
/// A run that begins past the fix-up's bytes reads nothing and is left as it is.
/// Otherwise the disk's first sectors are read. Where they carry the fix-up
/// ([`splhdr::DiskFixup`]), its two words are written into the run, and the fix-up
/// comes back for the plan to state.
///
/// A standard GPT header ends long before the sentinel. A header that declares
/// itself long enough to reach it cannot hold both, and the plan is refused rather
/// than lay down a table that fails its own check or drop the fix-up unseen.
async fn keep_boot_fixup<T: Transport>(
    agent: &mut FlashAgent<T>,
    run: &mut gpt::RebuiltGpt,
    sector_size: usize,
) -> Result<Option<splhdr::DiskFixup>> {
    let span = splhdr::DiskFixup::SPAN;
    let at = run.lba.saturating_mul(sector_size as u64);
    if at >= span as u64 {
        return Ok(None);
    }

    let mut front = vec![0u8; span.div_ceil(sector_size) * sector_size];
    agent.read(0, &mut front).await?;
    let Some(fixup) = splhdr::DiskFixup::find(&front) else {
        return Ok(None);
    };
    if !fixup.apply(at, &mut run.bytes) {
        return Ok(None);
    }

    // The header sector, wherever it falls in the run, must still pass its check
    // with the fix-up's bytes in it.
    let header_at = gpt::HEADER_LBA
        .checked_sub(run.lba)
        .map(|sectors| sectors as usize * sector_size);
    if let Some(index) = header_at
        && let Some(header) = run.bytes.get(index..index + sector_size)
        && let Err(error) = gpt::parse_header(header)
    {
        return Err(Error::InvalidRequest(format!(
            "this disk carries the JH7110 boot ROM's eMMC fix-up, and its sentinel at byte \
             {:#x} lies inside the GPT header this write lays down ({error}). The header and the \
             fix-up cannot both be kept",
            splhdr::DiskFixup::SENTINEL_AT
        )));
    }
    Ok(Some(fixup))
}

/// Write a confirmed table, either a repair's copies or an authored table's, and
/// read back every window it writes.
///
/// It runs the same write path as every other destructive verb. Its wrong-loader
/// gate is [`segmented_refusal`], enforced here and checked again on the loader in
/// hand. The mandatory window-by-window read-back is made by the loop every write
/// shares. The bytes travel on the confirmed plan, so what lands is exactly the
/// table a person saw. A [`Error::VerifyMismatch`] stops the write at that window,
/// as it does any other write.
pub async fn write_table<T: Transport>(
    agent: &mut FlashAgent<T>,
    confirmed: ConfirmedSegmentedWrite,
    progress: ProgressSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    let plan = confirmed.plan();
    table_without_raw_lba(agent)?;

    // The same gate `flash` runs, against the recorded answer and then the loader
    // in hand -- a table write puts bytes on the flash, and the wrong loader puts
    // them at the wrong offsets as readily for a table as for anything else.
    if let Some(refusal) = segmented_refusal(agent, plan) {
        return Err(refusal);
    }
    reverify_loader_soc(agent, plan.soc).await?;

    write_segments(agent, &plan.segments, progress, cancel).await
}

/// What a firmware write lays down, in full, before any of it happens.
///
/// It is the plan for writing a Rockchip firmware package ([`plan_firmware`]), or a
/// loader's ID block alone ([`plan_write_id_block`]). A package write lays down
/// many runs under one consent: every partition image, a fresh GPT, and the ID
/// block. Each run is written and read back window by window, by the loop every
/// write shares. The first window that fails stops the whole write there.
///
/// It carries the loader evidence the wrong-loader gate compares, as [`WritePlan`]
/// does. It also carries two answers that gate an ID block. One is the loader
/// container's own claim about its SoC, and the other is the running loader's
/// capability reply. [`firmware_refusal`] asks all of them, and [`write_firmware`]
/// enforces the same answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwarePlan {
    /// What is being written.
    pub what: FirmwareWrite,
    /// The runs, in the order the write lays them down.
    pub runs: Vec<Run>,
    /// The partitions the device's table holds once the write is done.
    ///
    /// For a package, these are the parameter's, and the write lays the table down.
    /// For an ID block alone, they are the device's own, which the write leaves as
    /// they are.
    pub partitions: Vec<Partition>,
    /// The package's entries the write does not lay down, each with the reason.
    pub skipped: Vec<firmware::Skipped>,
    /// The bootloader the package's primary GPT is written over, where one begins
    /// in its sectors. A package replaces the boot chain, so it is not refused, and
    /// the plan names it ([`describe_boot_stage`](Self::describe_boot_stage)).
    pub boot_stage: Option<BootStage>,
    /// The JH7110 boot ROM's eMMC fix-up the disk carries, kept in the primary GPT
    /// as every GPT write keeps it ([`SegmentedPlan::boot_fixup`]).
    pub boot_fixup: Option<splhdr::DiskFixup>,
    /// How the table the device has now was recovered from its backup GPT, as
    /// [`WritePlan::recovery`] carries it, or `None`. The runs' `touches` name that
    /// table's partitions, and so does the plan for an ID block alone.
    pub recovery: Option<TableRecovery>,
    /// The flash stage the ID block's `RKNS` header came from.
    pub id_block_header: String,
    /// The images the ID block holds, as its header lists them.
    pub id_block_images: Vec<IdbImage>,
    /// The loader container's own claim about which SoC it was built for, raw.
    ///
    /// [`loader_blob_refusal`] judges a container's claim before an upload. A
    /// firmware plan judges it the same way, before the ID block built from that
    /// container is written.
    pub loader_chip: Option<[u8; 4]>,
    /// What the running loader said it can do, as far as an ID block is concerned.
    pub capability: LoaderCapability,
    /// The geometry of the flash, as the device reports it.
    pub flash: FlashInfo,
    /// Which medium the runs are on, in the loader's words. See [`MediumAnswer`].
    pub medium: MediumAnswer,
    /// The loader's raw answer to which SoC it is on. The wrong-loader gate
    /// compares it, as it compares [`WritePlan::chip_version`].
    pub chip_version: Vec<u8>,
    /// The SoC the caller named this write for, or `None`.
    pub soc: Option<Soc>,
    /// When the write is proved to have landed, in the backend's own words.
    pub read_back: ReadBack,
    /// The agent the plan was made over, as [`WritePlan::agent`] is.
    pub agent: AgentId,
}

/// What a [`FirmwarePlan`] writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirmwareWrite {
    /// A whole firmware package: its partition images, a GPT from its parameter,
    /// and the ID block from its loader.
    Package {
        /// The board model the package names.
        model: String,
        /// The manufacturer the package names.
        manufacturer: String,
        /// The package's version, as stored.
        /// [`version_text`](rkfw::version_text) renders it.
        version: u32,
    },
    /// A loader's ID block alone, at sector 64, with the partition table left as
    /// it is.
    IdBlock,
}

/// One contiguous run a [`FirmwarePlan`] lays down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// What the run is, in words for a person, such as "partition 'boot' from
    /// Image/boot.img".
    pub what: String,
    /// The first sector it lands on.
    pub lba: u64,
    /// How many bytes it writes, before the last sector is padded.
    pub bytes: u64,
    /// How many sectors it touches, padding included.
    pub sectors: u64,
    /// Where its bytes come from.
    pub source: RunSource,
    /// Which of the device's partitions the run lands in, as the device is now,
    /// and what each holds: what the write destroys.
    pub touches: Touches,
}

/// Where a [`Run`]'s bytes come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunSource {
    /// Bytes the plan holds: a GPT copy, or the ID block. They are small and travel
    /// with the plan, so what lands is exactly what a person saw.
    Held(Vec<u8>),
    /// A range of the firmware package, streamed from the file as the write runs.
    /// A partition image is gigabytes and is never held.
    Package {
        /// Where the range begins, counted from the start of the file.
        offset: u64,
        /// The checksums the plan's read of the range gave. [`write_firmware`]
        /// refuses a range whose bytes no longer give them, before writing them.
        fingerprint: firmware::Fingerprint,
    },
}

/// What the running loader said it can do, as far as writing an ID block goes.
///
/// Rockchip's rkdeveloptool writes an `RKNS` ID block only through a loader that
/// claims `NEW_IDB`. That is byte 1 bit 0 of the `K_FW_READ_CAPABILITY` reply, and
/// the tool refuses the write without it. **\[DOC\]**
///
/// [`firmware_refusal`] asks the same question, and refuses on the same answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoaderCapability {
    /// The device runs no loader, so there is nothing to ask. A block device is one.
    NoLoader,
    /// The loader answered.
    Answered(rockusb::Capability),
    /// The loader failed the query, with the reason. The agent is still in step
    /// with the device.
    NotAnswered(String),
}

impl FirmwarePlan {
    /// Confirm this plan.
    ///
    /// It consumes the plan, so one confirmation permits one write.
    pub fn confirm(self) -> ConfirmedFirmwareWrite {
        ConfirmedFirmwareWrite(self)
    }

    /// The bytes every run writes, together.
    pub fn total_bytes(&self) -> u64 {
        self.runs.iter().map(|run| run.bytes).sum()
    }

    /// Whether a run streams from the package, so the write needs the file again.
    pub fn needs_package(&self) -> bool {
        self.runs
            .iter()
            .any(|run| matches!(run.source, RunSource::Package { .. }))
    }

    /// The bootloader the package's primary GPT is written over, in words, or
    /// `None` when there is none. Both front-ends show these words.
    pub fn describe_boot_stage(&self) -> Option<String> {
        let BootStage { sector, holds } = self.boot_stage?;
        Some(format!(
            "Sector {sector} holds {}, and the package's primary GPT is written over it. The \
             board then boots the loader in the package's ID block.",
            holds.describe()
        ))
    }

    /// The fix-up this write keeps, in the words [`SegmentedPlan::describe_boot_fixup`]
    /// gives, or `None` when the disk carries none.
    pub fn describe_boot_fixup(&self) -> Option<String> {
        boot_fixup_words(self.boot_fixup?, &self.partitions, self.flash.sector_size)
    }

    /// The caution on partitions read from a backup GPT, as
    /// [`TableRecovery::describe`] words it, or `None` where the plan names none of
    /// them. Both front-ends show these words.
    pub fn describe_recovery(&self) -> Option<String> {
        let named = match self.what {
            FirmwareWrite::IdBlock => !self.partitions.is_empty(),
            FirmwareWrite::Package { .. } => {
                names_a_partition(self.runs.iter().map(|run| &run.touches))
            }
        };
        self.recovery
            .as_ref()
            .filter(|_| named)
            .map(TableRecovery::describe)
    }
}

/// A [`FirmwarePlan`] a caller has agreed to, and the only thing [`write_firmware`]
/// takes.
// Not `Clone`, for the reason [`ConfirmedWrite`] is not: one yes, one write.
#[derive(Debug)]
pub struct ConfirmedFirmwareWrite(FirmwarePlan);

impl ConfirmedFirmwareWrite {
    /// The plan that was confirmed.
    pub fn plan(&self) -> &FirmwarePlan {
        &self.0
    }
}

/// Plan writing the firmware `package` to the device: the dry run.
///
/// It reads the device's geometry, the loader's account of itself, and the
/// loader's capability reply. It sends nothing that changes the device. From the
/// package it lays out the runs, in the order [`write_firmware`] writes them:
///
/// 1. Every partition image, aimed at the partition the parameter names for it, in
///    the order the file holds them. The write streams them from the file, which
///    reads forward and never seeks, so the order is the file's.
/// 2. The backup GPT and then the primary, authored from the parameter by
///    [`Package::layout`] and [`author_gpt`]. The backup goes first, as the UEFI
///    specification requires **\[DOC\]**.
/// 3. The ID block, at sector 64, last.
///
/// Each of these is refused here, before anything is confirmed:
///
/// - A device with no device-wide LBA space, as [`raw_lba_refusal`] describes, or
///   one whose sectors are not 512 bytes, which every offset in a package counts
/// - A parameter that is not a GPT one, or a layout the device cannot hold
/// - An image entry that names no partition, or that is larger than its partition
/// - Two runs that overlap, and an ID block that lands inside a partition
///
/// The package's table places the runs. Each run's
/// [`touches`](Run::touches) are read from the table the device has now, with what
/// each partition holds, because that is what the write destroys. A package
/// replaces the boot chain, so a bootloader under the primary GPT is named on the
/// plan rather than refused ([`FirmwarePlan::boot_stage`]). The JH7110 fix-up is
/// kept, as every GPT write keeps it.
pub async fn plan_firmware<T: Transport>(
    agent: &mut FlashAgent<T>,
    package: &Package,
    soc: Option<Soc>,
) -> Result<FirmwarePlan> {
    firmware_needs_raw_lba(agent)?;
    firmware_needs_512_byte_sectors(agent)?;
    let read_back = agent.read_back();
    let ceiling = agent.address_ceiling();
    let flash = geometry(agent).await?;
    let chip_version = agent.chip_version().await?;
    let medium = ask_medium(agent).await?;
    let capability = ask_capability(agent).await?;
    let flash_sectors = flash.size_bytes / u64::from(flash.sector_size);

    let layout = package.layout(flash_sectors)?;
    let mut authored = author_gpt(&layout, flash_sectors, firmware::SECTOR_LEN as usize)?;
    let partitions = layout.as_partitions();
    let existing = read_table(agent, &flash).await?;
    let boot_stage = boot_stage_under(agent, &authored.primary, &flash, ceiling).await?;
    let boot_fixup =
        keep_boot_fixup(agent, &mut authored.primary, firmware::SECTOR_LEN as usize).await?;
    let table = Table::Read(PartitionTable {
        format: TableFormat::Gpt,
        partitions: partitions.clone(),
        recovery: None,
    });
    let resulting = table.require()?;

    let mut runs = Vec::with_capacity(package.images.len() + 3);
    for image in &package.images {
        let partition = resulting.find(&image.name).map_err(|_| {
            Error::InvalidRequest(format!(
                "firmware package: entry '{}' ({}) names no partition in the package's parameter, \
                 so it has nowhere to go. Its partitions are {}",
                image.name,
                image.path,
                resulting.names().join(", ")
            ))
        })?;
        partition.must_hold(image.bytes, flash.sector_size)?;
        runs.push(run(
            format!("partition '{}' from {}", image.name, image.path),
            partition.first_lba,
            image.bytes,
            RunSource::Package {
                offset: image.offset,
                fingerprint: image.fingerprint.clone(),
            },
            &flash,
            &table,
            ceiling,
        )?);
    }
    // The backup before the primary, as the UEFI specification requires (2.10,
    // section 5.3.2), and both before the ID block.
    runs.push(run(
        "the backup GPT in the device's last sectors".to_string(),
        authored.backup.lba,
        authored.backup.bytes.len() as u64,
        RunSource::Held(authored.backup.bytes),
        &flash,
        &table,
        ceiling,
    )?);
    runs.push(run(
        "the primary GPT (protective MBR, header, and entry array from sector 0)".to_string(),
        authored.primary.lba,
        authored.primary.bytes.len() as u64,
        RunSource::Held(authored.primary.bytes),
        &flash,
        &table,
        ceiling,
    )?);
    runs.push(id_block_run(&package.id_block, &flash, &table, ceiling)?);
    runs_apart(&runs)?;

    // What each run lands in on the device as it is now, and what that holds.
    for run in &mut runs {
        let mut touches = plan(
            run.lba,
            run.bytes,
            flash.clone(),
            Vec::new(),
            None,
            &existing,
            ReadBack::PerWindow,
            ceiling,
        )?
        .touches;
        read_holdings(agent, &mut touches, &flash, ceiling).await?;
        run.touches = touches;
    }

    Ok(FirmwarePlan {
        what: FirmwareWrite::Package {
            model: package.archive.model.clone(),
            manufacturer: package.archive.manufacturer.clone(),
            version: package.header.version,
        },
        runs,
        partitions,
        skipped: package.skipped.clone(),
        boot_stage,
        boot_fixup,
        recovery: existing.recovery(),
        id_block_header: package.id_block.header_stage.clone(),
        id_block_images: package.id_block.images.clone(),
        loader_chip: package.loader.chip,
        capability,
        flash,
        medium,
        chip_version,
        soc,
        read_back,
        agent: agent.id(),
    })
}

/// Plan writing the ID block built from `loader` at sector 64, and nothing else:
/// the dry run.
///
/// It is pyrographer's form of rkdeveloptool's `ul`. The block is laid out from the
/// container's `RKNS` header and checked against every hash it records, as [`idb`]
/// describes. The block written is therefore the one its header describes. The
/// device's partition table is read so the plan can say the block lands in no
/// partition, and is left as it is. A block that would land inside a partition is
/// refused.
pub async fn plan_write_id_block<T: Transport>(
    agent: &mut FlashAgent<T>,
    loader: &LoaderImage,
    soc: Option<Soc>,
) -> Result<FirmwarePlan> {
    firmware_needs_raw_lba(agent)?;
    firmware_needs_512_byte_sectors(agent)?;
    let id_block = idb::build(loader)?;
    let read_back = agent.read_back();
    let ceiling = agent.address_ceiling();
    let (flash, chip_version, medium, table) = survey(agent).await?;
    let capability = ask_capability(agent).await?;

    let partitions = match &table {
        Table::Read(read) => read.partitions.clone(),
        Table::Absent | Table::Damaged { .. } => Vec::new(),
    };
    let runs = vec![id_block_run(&id_block, &flash, &table, ceiling)?];

    Ok(FirmwarePlan {
        what: FirmwareWrite::IdBlock,
        runs,
        partitions,
        skipped: Vec::new(),
        boot_stage: None,
        boot_fixup: None,
        recovery: table.recovery(),
        id_block_header: id_block.header_stage,
        id_block_images: id_block.images,
        loader_chip: loader.chip,
        capability,
        flash,
        medium,
        chip_version,
        soc,
        read_back,
        agent: agent.id(),
    })
}

/// Why this planned firmware write would be refused, plan in hand, or `None`.
///
/// It asks, in order:
///
/// 1. The wrong-loader gate, as [`plan_refusal`] asks it of a [`WritePlan`], and
///    whether any run reaches the sector where the loader's reads stop being
///    served.
/// 2. Whether the loader container claims the SoC the caller named, as
///    [`loader_blob_refusal`] asks it before an upload. The ID block is built from
///    that container, and the wrong one writes another SoC's first stage.
/// 3. Whether the running loader claims `NEW_IDB`, as the reference tool asks
///    before it writes an `RKNS` ID block. A loader that answers without it, or
///    fails the query, is refused. A device that runs no loader is not asked.
///
/// [`write_firmware`] enforces this answer through this function, so the refusal a
/// person is shown and the refusal the write makes cannot differ.
pub fn firmware_refusal<T: Transport>(agent: &FlashAgent<T>, plan: &FirmwarePlan) -> Option<Error> {
    if let Some(refusal) = other_agent_refusal(agent, plan.agent) {
        return Some(refusal);
    }
    if let Some(refusal) = loader_refusal(agent, plan.soc, &plan.chip_version) {
        return Some(refusal);
    }
    if let Some(refusal) = medium_refusal(agent, &plan.medium) {
        return Some(refusal);
    }
    if let Some(refusal) = plan.runs.iter().find_map(|run| {
        read_limit_refusal(&plan.chip_version, &run.what, run.lba, run.sectors, false)
    }) {
        return Some(refusal);
    }
    if let Some(refusal) = container_claim_refusal(plan.soc, plan.loader_chip) {
        return Some(refusal);
    }
    match &plan.capability {
        LoaderCapability::NoLoader => None,
        LoaderCapability::Answered(capability) if capability.new_idb() => None,
        LoaderCapability::Answered(_) => Some(Error::InvalidRequest(
            "the running loader's capability reply does not set NEW_IDB, and an RKNS ID block is \
             written only through a loader that claims it. Rockchip's own tool refuses the same \
             write for the same reason"
                .to_string(),
        )),
        LoaderCapability::NotAnswered(why) => Some(Error::InvalidRequest(format!(
            "the running loader did not answer the capability query ({why}), so it has not \
             claimed NEW_IDB. An RKNS ID block is written only through a loader that claims it"
        ))),
    }
}

/// Write a confirmed firmware plan, and read back every window it writes.
///
/// It runs the same write path as every other destructive verb. Its gate is
/// [`firmware_refusal`], enforced here, and the loader in hand is asked again for
/// its SoC before the first window. Each run goes through the loop every write
/// shares, so each is read back exactly as a single image is. The first window that
/// fails stops the whole write there. Nothing is retried and nothing is
/// rolled back, as [`flash`] explains.
///
/// `package` is the firmware package the plan was made from, read again from its
/// first byte. The partition images stream from it, forward.
///
/// Each mebibyte is compared with the checksum the plan's read recorded, before any
/// of it is written ([`firmware::Checked`]). A file that changed since the plan is
/// [`Error::ImageChanged`]. Nothing at or after the first differing mebibyte is
/// written. The partition table and the ID block go last, so neither is written. A
/// plan that writes an ID block alone needs no package, and takes `None`. Progress
/// covers every run as one write.
pub async fn write_firmware<T: Transport>(
    agent: &mut FlashAgent<T>,
    confirmed: ConfirmedFirmwareWrite,
    package: Option<&mut dyn ImageReader>,
    progress: ProgressSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    let plan = confirmed.plan();
    firmware_needs_raw_lba(agent)?;
    if let Some(refusal) = firmware_refusal(agent, plan) {
        return Err(refusal);
    }
    if plan.needs_package() && package.is_none() {
        return Err(Error::InvalidRequest(
            "this plan streams partition images from a firmware package, and no package was \
             given to the write"
                .to_string(),
        ));
    }
    reverify_loader_soc(agent, plan.soc).await?;

    let total_bytes = plan.total_bytes();
    progress(Progress::Started { total_bytes });

    let mut reader = package.map(ForwardReader::new);
    let mut done_before = 0u64;
    for run in &plan.runs {
        let mut advanced = |done| {
            progress(Progress::Advanced {
                done_bytes: done_before + done,
                total_bytes,
            })
        };
        match &run.source {
            RunSource::Held(bytes) => {
                let mut image = SyncReader::new(bytes.as_slice());
                write_windows::<T, T>(
                    agent,
                    run.lba,
                    run.bytes,
                    run.sectors,
                    ImageSource::Local(&mut image),
                    &mut advanced,
                    cancel,
                )
                .await?;
            }
            RunSource::Package {
                offset,
                fingerprint,
            } => {
                // Checked before the gate; the plan's runs are its own.
                let Some(reader) = reader.as_mut() else {
                    unreachable!("a plan that streams from the package was given one");
                };
                reader.skip_to(*offset, cancel).await?;
                // Every mebibyte is held to the checksum the plan's read gave it
                // before any of it reaches the board, so a file changed since the
                // plan is refused rather than written.
                let mut checked = firmware::Checked::new(reader, *offset, run.bytes, fingerprint);
                write_windows::<T, T>(
                    agent,
                    run.lba,
                    run.bytes,
                    run.sectors,
                    ImageSource::Local(&mut checked),
                    &mut advanced,
                    cancel,
                )
                .await?;
            }
        }
        done_before += run.bytes;
    }

    progress(Progress::Finished {
        done_bytes: total_bytes,
    });
    Ok(())
}

/// Refuse a firmware write on a device with no device-wide LBA space.
fn firmware_needs_raw_lba<T: Transport>(agent: &FlashAgent<T>) -> Result<()> {
    match raw_lba_refusal(agent) {
        Some(why) => Err(Error::InvalidRequest(format!(
            "{why}. Firmware lays a partition table and an ID block at fixed sectors of a \
             device-wide LBA space, so this board has nowhere to write them"
        ))),
        None => Ok(()),
    }
}

/// Refuse a firmware write on a device whose sectors are not 512 bytes.
///
/// An `mtdparts` list counts 512-byte sectors, and so does an ID block, and the
/// BootROM reads the ID block from byte 32768. On a device with larger sectors,
/// every one of those numbers would land somewhere else.
fn firmware_needs_512_byte_sectors<T: Transport>(agent: &FlashAgent<T>) -> Result<()> {
    let sector = agent.sector_size();
    if sector != firmware::SECTOR_LEN {
        return Err(Error::InvalidRequest(format!(
            "this device's sectors are {sector} bytes. Firmware counts 512-byte sectors, in its \
             partition offsets and its ID block, so on this device each would land somewhere \
             else"
        )));
    }
    Ok(())
}

/// Ask which storage medium the loader is addressing, keeping a refusal as an answer.
///
/// A loader that refuses the question with a failed status is still in step with
/// the device, and its refusal is the answer [`MediumAnswer::NotAnswered`] carries.
/// A backend with no medium to be pointed at is [`MediumAnswer::NotAsked`]. A
/// question that leaves the agent out of step fails the plan, before anything is
/// written, and the error names the question. `pyrographer storage` asks it alone.
async fn ask_medium<T: Transport>(agent: &mut FlashAgent<T>) -> Result<MediumAnswer> {
    match agent.storage_medium().await {
        Ok(Some(medium)) => Ok(MediumAnswer::Answered(medium)),
        Ok(None) => Ok(MediumAnswer::NotAsked),
        Err(error) if !agent.is_desynchronized() => {
            Ok(MediumAnswer::NotAnswered(error.to_string()))
        }
        Err(error) => Err(Error::Protocol(format!(
            "the loader lost the exchange when asked which storage medium it is addressing \
             ({error}). No plan is made without that question. Reopen the board, and run \
             `storage` against it to ask the question alone"
        ))),
    }
}

/// Ask the running loader what it can do, keeping a failed query as an answer.
///
/// A loader that fails the query and stays in step with the device is an answer:
/// [`firmware_refusal`] refuses on it. A query that leaves the agent out of step is
/// a failure of the plan itself, and is returned as one.
async fn ask_capability<T: Transport>(agent: &mut FlashAgent<T>) -> Result<LoaderCapability> {
    match agent.capability().await {
        Ok(Some(capability)) => Ok(LoaderCapability::Answered(capability)),
        Ok(None) => Ok(LoaderCapability::NoLoader),
        Err(error) if !agent.is_desynchronized() => {
            Ok(LoaderCapability::NotAnswered(error.to_string()))
        }
        Err(error) => Err(error),
    }
}

/// Build one [`Run`], with the geometry checks every write gets, and what it lands
/// in from `table`.
fn run(
    what: String,
    lba: u64,
    bytes: u64,
    source: RunSource,
    flash: &FlashInfo,
    table: &Table,
    ceiling: AddressCeiling,
) -> Result<Run> {
    // The same pure `plan` every write is sized by, so a run gets exactly the range
    // and ceiling checks a single write gets. The gate fields do not apply: a
    // firmware write gates once, on the device.
    let sized = plan(
        lba,
        bytes,
        flash.clone(),
        Vec::new(),
        None,
        table,
        ReadBack::PerWindow,
        ceiling,
    )?;
    Ok(Run {
        what,
        lba,
        bytes,
        sectors: sized.sectors,
        source,
        touches: sized.touches,
    })
}

/// The ID block's run, at sector 64. A block that would land inside a partition is
/// refused: the write would destroy what the partition holds, and the partition's
/// next write would destroy the block.
fn id_block_run(
    id_block: &idb::IdBlock,
    flash: &FlashInfo,
    table: &Table,
    ceiling: AddressCeiling,
) -> Result<Run> {
    let run = run(
        format!(
            "the ID block, {} images laid out by its RKNS header",
            id_block.images.len()
        ),
        idb::LBA,
        id_block.bytes.len() as u64,
        RunSource::Held(id_block.bytes.clone()),
        flash,
        table,
        ceiling,
    )?;
    if let Touches::Partitions(overlaps) = &run.touches
        && let Some(first) = overlaps.first()
    {
        return Err(Error::InvalidRequest(format!(
            "the ID block fills sectors {} to {}, and partition '{}' lies across them. The block \
             belongs outside every partition",
            idb::LBA,
            idb::LBA + run.sectors - 1,
            first.name
        )));
    }
    Ok(run)
}

/// Refuse a plan whose runs overlap: one would overwrite another.
fn runs_apart(runs: &[Run]) -> Result<()> {
    let mut order: Vec<&Run> = runs.iter().collect();
    order.sort_by_key(|run| run.lba);
    for pair in order.windows(2) {
        let (before, after) = (pair[0], pair[1]);
        if after.lba < before.lba + before.sectors {
            return Err(Error::InvalidRequest(format!(
                "{} and {} overlap at sector {}, so one would overwrite the other",
                before.what, after.what, after.lba
            )));
        }
    }
    Ok(())
}

/// End a connected device's session the way `mode` asks for.
///
/// [`ResetMode::Reset`](rockusb::ResetMode::Reset) is the plain reboot, and the
/// only mode a board has answered. The other three are corroborated and untried.
/// Each mode leaves the device in a state this connection cannot reach. Each
/// therefore has a name of its own, rather than being folded into one verb that
/// reboots.
///
/// The agent does not survive any of them. A caller holding one drops it and
/// rediscovers the device, as after a device leaves the bus on its own.
pub async fn reset<T: Transport>(
    agent: &mut FlashAgent<T>,
    mode: rockusb::ResetMode,
) -> Result<()> {
    agent.reset(mode).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::RockusbAgent;
    use crate::image::{SyncReader, SyncWriter};
    use crate::testing::{
        CHIP_VERSION, FLASH_SECTORS, RK3588_CHIP_VERSION, a_boards_partitions, gpt_entry,
        param_block, partition_head, scripted_chip_version, scripted_chip_version_of, scripted_gpt,
        scripted_holdings, scripted_info, scripted_info_of, scripted_no_table, scripted_plan,
        scripted_plan_with_gpt, scripted_protective_mbr, scripted_read, scripted_storage_medium,
        scripted_transfer, scripted_write, sector,
    };
    use crate::transport::testing::{ScriptedTransport, Step};

    /// A plan on a board with [`a_boards_partitions`], and the probe reads it makes
    /// of each partition its range lands in, at those partitions' first sectors.
    fn scripted_plan_reading(heads: &[(u64, Vec<u8>)]) -> Vec<Step> {
        let mut steps = scripted_plan_with_gpt(1, &a_boards_partitions());
        let mut tag = 7; // after the geometry, the loader's two answers and the two table reads
        for (lba, head) in heads {
            let (reads, next) = scripted_holdings(tag, *lba, head);
            steps.extend(reads);
            tag = next;
        }
        steps
    }

    /// The ceiling a rockusb agent answers, for the `plan` tests that call the
    /// pure function directly rather than through an agent.
    const ROCKUSB_CEILING: AddressCeiling = AddressCeiling {
        past_last: 1u64 << 32,
        why: "the 32-bit LBA the rockusb command block carries cannot address it",
    };

    /// A scratch file standing in for a block device, and the agent over it.
    ///
    /// See [`crate::block::agent_over_file`] for what this does and does not
    /// prove. The file is named for the test that asked for it, so a failed test
    /// leaves an identifiable file behind rather than a bare number.
    #[cfg(target_os = "linux")]
    fn a_block_agent(
        what: &str,
        sectors: u64,
    ) -> (
        std::path::PathBuf,
        FlashAgent<crate::transport::testing::ScriptedTransport>,
    ) {
        a_block_agent_for(what, sectors, crate::block::Access::Write)
    }

    /// [`a_block_agent`] over a chosen access, for the read-only half.
    #[cfg(target_os = "linux")]
    fn a_block_agent_for(
        what: &str,
        sectors: u64,
        access: crate::block::Access,
    ) -> (
        std::path::PathBuf,
        FlashAgent<crate::transport::testing::ScriptedTransport>,
    ) {
        let path =
            std::env::temp_dir().join(format!("pyrographer-{what}-{}.img", std::process::id()));
        std::fs::write(&path, vec![0u8; (sectors * 512) as usize]).expect("a scratch file");
        let agent =
            crate::block::agent_over_file(&path, sectors * 512, 512, access).expect("an agent");
        (path, FlashAgent::Block(agent))
    }

    /// An image whose bytes are recognizable at a glance and differ from blank
    /// flash in every sector.
    #[cfg(target_os = "linux")]
    fn an_image(bytes: usize) -> Vec<u8> {
        (0..bytes).map(|i| (i % 251) as u8).collect()
    }

    /// A UF2 bootloader's drive opened for writing is refused at the question a
    /// front-end asks before it plans, in the block agent's sentence.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_uf2_drive_is_refused_before_a_write_is_planned() {
        use crate::testing::{fat_entry, uf2_drive};
        let drive = uf2_drive(true, &[fat_entry(b"INFO_UF2TXT", 0x01)]);
        let path =
            std::env::temp_dir().join(format!("pyrographer-uf2-verbs-{}.img", std::process::id()));
        std::fs::write(&path, &drive).expect("a scratch file");
        let agent = crate::block::agent_over_file(
            &path,
            drive.len() as u64,
            512,
            crate::block::Access::Write,
        )
        .expect("an agent");
        let agent: FlashAgent<crate::transport::testing::ScriptedTransport> =
            FlashAgent::Block(agent);
        let why = write_refusal(&agent, None).expect("the drive is refused");
        assert!(why.contains("INFO_UF2.TXT"), "{why}");
        std::fs::remove_file(&path).ok();
    }

    /// A disk opened for reading reads, and refuses a write with the reason.
    ///
    /// A card with its lock switch on is the safest thing there is to image, and a
    /// common reason to use this backend. The open therefore does not ask a read
    /// the write refusals. Instead, the agent carries what it was opened for.
    /// `write_refusal` answers from it before anything is confirmed, and `flash`
    /// refuses from the same answer.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_disk_opened_for_reading_dumps_and_refuses_the_write() {
        let (path, mut agent) = a_block_agent_for("read-only", 256, crate::block::Access::Read);

        // The read half works: this is the whole point of opening at all.
        let mut out = Vec::new();
        pollster::block_on(dump(
            &mut agent,
            0,
            8,
            &mut SyncWriter::new(&mut out),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("a disk opened for reading is one that reads");
        assert_eq!(out.len(), 8 * 512);

        // The write half is refused, asked and enforced from the same answer.
        let why = write_refusal(&agent, None).expect("a read-only agent will not take a write");
        assert!(why.contains("reading"), "{why}");

        let plan = pollster::block_on(plan_write(&mut agent, 0, 4096, None))
            .expect("a plan is a read, and reads are what this agent does");
        let refused = plan_refusal(&agent, &plan).expect("the gate refuses before confirmation");
        assert!(matches!(refused, Error::InvalidRequest(_)), "{refused:?}");

        let image = an_image(4096);
        let error = pollster::block_on(flash(
            &mut agent,
            plan.confirm(),
            &mut SyncReader::new(std::io::Cursor::new(image)),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("and the write path refuses it too");
        assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");

        let _ = std::fs::remove_file(&path);
    }

    /// A block write names no SoC, and neither the plan nor the write refuses it
    /// for that.
    ///
    /// A block device is exempt from the gate. It has no loader to be the wrong
    /// one, and the guard that replaces the gate ran at the open. This test pins
    /// that the exemption holds in *both* places the question is asked. If the
    /// write path agreed with `plan_refusal` and then refused anyway, the plan a
    /// front-end shows a person would be a guess.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_block_write_that_names_no_soc_is_planned_and_carried_out() {
        let (path, mut agent) = a_block_agent("no-soc", 256);
        let image = an_image(4096);

        let plan = pollster::block_on(plan_write(&mut agent, 8, image.len() as u64, None))
            .expect("a block device plans a write");
        assert!(
            plan_refusal(&agent, &plan).is_none(),
            "a block write names no SoC by design"
        );

        pollster::block_on(flash(
            &mut agent,
            plan.confirm(),
            &mut SyncReader::new(image.as_slice()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the write the plan promised");

        pollster::block_on(verify(
            &mut agent,
            8,
            &mut SyncReader::new(image.as_slice()),
            image.len() as u64,
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("what was written is what is there");

        let on_disk = std::fs::read(&path).expect("the file");
        assert_eq!(&on_disk[8 * 512..8 * 512 + image.len()], &image[..]);
        assert!(
            on_disk[..8 * 512].iter().all(|b| *b == 0),
            "the write landed where the plan said and nowhere else"
        );
        std::fs::remove_file(&path).ok();
    }

    /// A backup that does not finish says so in an error of its own, which says
    /// that nothing was written and carries what stopped it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_backup_that_stops_says_nothing_was_written() {
        let (path, mut agent) = a_block_agent("backup-stopped", 64);
        let plan = pollster::block_on(plan_write(&mut agent, 8, 1000, None)).expect("a plan");
        let write = plan.confirm();
        let cancel = Cancel::new();
        cancel.cancel();

        let error = pollster::block_on(back_up(
            &mut agent,
            &write,
            &mut SyncWriter::new(Vec::new()),
            &mut |_| {},
            &cancel,
        ))
        .expect_err("a canceled copy does not finish");
        assert!(
            matches!(&error, Error::BackupFailed(why) if matches!(**why, Error::Canceled)),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "the copy of what the write overwrites did not finish, so nothing was written to \
             the flash: canceled"
        );
        std::fs::remove_file(&path).ok();
    }

    /// A copy that reads back as constant fill is not a copy, and the write it was
    /// for would destroy what it did not hold. So it is a backup that failed.
    /// Erased flash is constant too, and a copy of it is whole.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_backup_that_reads_as_fill_stops_the_write() {
        for (byte, whole) in [(0xccu8, false), (0xff, true)] {
            let disk = vec![byte; 2 << 20];
            let (path, mut agent) = a_block_agent_holding("backup-fill", &disk);
            let plan = pollster::block_on(plan_write(&mut agent, 0, 2 << 20, None)).expect("plan");
            let write = plan.confirm();
            let mut out = SyncWriter::new(Vec::new());
            let copied = pollster::block_on(back_up(
                &mut agent,
                &write,
                &mut out,
                &mut |_| {},
                &Cancel::new(),
            ));
            if whole {
                copied.expect("erased flash is copied as it is");
            } else {
                let error = copied.expect_err("a run of 0xcc is not a copy");
                assert!(matches!(error, Error::BackupFailed(_)), "{error:?}");
                assert!(error.to_string().contains("0xcc"), "{error}");
            }
            let _ = std::fs::remove_file(&path);
        }
    }

    /// A range past the end is refused from the device's own size, and a range of
    /// nothing by every reader: a verify of no bytes would match any flash.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_read_past_the_end_or_of_nothing_is_refused_first() {
        let (path, mut agent) = a_block_agent("read-range", 64);
        let mut check =
            |lba, sectors| pollster::block_on(check_read_range(&mut agent, lba, sectors));
        assert!(check(0, 64).is_ok(), "the whole device");
        assert!(check(63, 1).is_ok());
        for (lba, sectors) in [(0, 65), (64, 1), (u64::MAX, 2), (0, 0)] {
            assert!(
                matches!(check(lba, sectors), Err(Error::InvalidRequest(_))),
                "{lba}, {sectors}"
            );
        }

        let mut out = SyncWriter::new(Vec::new());
        let cancel = Cancel::new();
        assert!(
            pollster::block_on(dump(&mut agent, 0, 0, &mut out, &mut |_| {}, &cancel)).is_err()
        );
        let mut nothing = SyncReader::new(&[][..]);
        assert!(
            pollster::block_on(verify(&mut agent, 0, &mut nothing, 0, &mut |_| {}, &cancel))
                .is_err()
        );
        let _ = std::fs::remove_file(&path);
    }

    /// A backup copies exactly the range a confirmed write overwrites, the last
    /// sector's padding included, and writing the copy back restores it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_backup_holds_what_the_write_overwrites_and_puts_it_back() {
        let (path, mut agent) = a_block_agent("backup", 64);
        let before: Vec<u8> = (0..64 * 512).map(|i| (i % 7 + 100) as u8).collect();
        std::fs::write(&path, &before).expect("what the device holds");

        // 1000 bytes: two sectors, the second padded.
        let image = an_image(1000);
        let plan = pollster::block_on(plan_write(&mut agent, 8, image.len() as u64, None))
            .expect("a plan");
        let write = plan.confirm();

        let mut copy = SyncWriter::new(Vec::new());
        pollster::block_on(back_up(
            &mut agent,
            &write,
            &mut copy,
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the backup");
        let copy = copy.into_inner();
        assert_eq!(
            copy,
            before[8 * 512..10 * 512],
            "the two sectors the write covers, padding included"
        );

        pollster::block_on(flash(
            &mut agent,
            write,
            &mut SyncReader::new(image.as_slice()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the write");
        assert_ne!(std::fs::read(&path).expect("the file"), before);

        let restore = pollster::block_on(plan_write(&mut agent, 8, copy.len() as u64, None))
            .expect("a plan for the copy");
        pollster::block_on(flash(
            &mut agent,
            restore.confirm(),
            &mut SyncReader::new(copy.as_slice()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the copy written back");
        assert_eq!(
            std::fs::read(&path).expect("the file"),
            before,
            "every sector the write touched is as it was"
        );
        std::fs::remove_file(&path).ok();
    }

    /// The comparison the read-back makes catches a device that disagrees with the
    /// image.
    ///
    /// `flash` reads every window back before the next goes out. Observing that
    /// needs a device that returns the wrong bytes, and a file cannot. This test
    /// therefore makes the same comparison through `verify`, over a region in which
    /// one sector was overwritten after the write.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_block_verify_fails_when_the_device_disagrees_with_the_image() {
        let (path, mut agent) = a_block_agent("mismatch", 256);
        let image = an_image(4096);

        let plan = pollster::block_on(plan_write(&mut agent, 0, image.len() as u64, None))
            .expect("a plan");
        pollster::block_on(flash(
            &mut agent,
            plan.confirm(),
            &mut SyncReader::new(image.as_slice()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the write");

        let poison = vec![0xA5u8; 512];
        pollster::block_on(agent.write(2, &poison)).expect("a raw write, no gate and no read-back");

        let error = pollster::block_on(verify(
            &mut agent,
            0,
            &mut SyncReader::new(image.as_slice()),
            image.len() as u64,
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the device no longer holds the image");
        assert!(
            matches!(error, Error::VerifyMismatch { offset, .. } if offset == 2 * 512),
            "{error:?}"
        );
        std::fs::remove_file(&path).ok();
    }

    /// A write that runs past the end of the device is refused at the plan,
    /// against the geometry the device itself reported.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_block_write_past_the_end_of_the_device_is_refused_before_anything_is_written() {
        let (path, mut agent) = a_block_agent("past-the-end", 64);
        let error = pollster::block_on(plan_write(&mut agent, 60, 8 * 512, None))
            .expect_err("60 + 8 sectors is past a 64-sector device");
        assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");
        std::fs::remove_file(&path).ok();
    }

    /// A scripted answer to one 32-sector LBA read, filled with one byte.
    ///
    /// Thirty-two sectors is the most one command moves, so a longer read is split
    /// into units of this size.
    fn scripted_chunk(tag: u32, lba: u64, fill: u8) -> Vec<Step> {
        scripted_read(tag, lba, vec![fill; 32 * 512])
    }

    /// A loader file built for another SoC is refused, and nothing goes on the
    /// wire.
    ///
    /// The gate checks the file rather than the device, because once the upload
    /// starts there is no maskrom board left to ask.
    #[test]
    fn a_loader_file_for_another_soc_is_refused_before_any_transfer() {
        let mut loader = crate::codec::rkboot::LoaderImage::from_raw(
            Some(("471".to_string(), vec![1, 2, 3])),
            Some(("472".to_string(), vec![4, 5])),
        );
        loader.chip = Some(*b"8853");
        let soc = Soc::parse("rk3576").expect("pinned");

        let refusal = loader_blob_refusal(Some(soc), &loader).expect("it refuses");
        assert!(
            matches!(
                refusal,
                Error::LoaderBlobMismatch {
                    named: "rk3576",
                    ..
                }
            ),
            "it names the SoC the upload was aimed at: {refusal}"
        );

        // An empty script: any transfer at all is a test failure, and
        // `assert_drained` confirms none was even attempted.
        let mut transport = ScriptedTransport::new(vec![]);
        let error = pollster::block_on(download_boot(
            &mut transport,
            &loader,
            Some(soc),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the upload is refused");
        assert!(matches!(error, Error::LoaderBlobMismatch { .. }));
        transport.assert_drained();
    }

    /// The three ways the gate answers "go ahead", which are not all a check that
    /// passed.
    ///
    /// Each is a separate case, because turning any of them into a refusal would
    /// break a workflow that has nothing wrong with it.
    #[test]
    fn the_loader_gate_passes_a_match_and_everything_it_cannot_judge() {
        let soc = Soc::parse("rk3576").expect("pinned");
        let raw = || {
            crate::codec::rkboot::LoaderImage::from_raw(
                Some(("471".to_string(), vec![1])),
                Some(("472".to_string(), vec![2])),
            )
        };

        let mut claims_rk3576 = raw();
        claims_rk3576.chip = Some(*b"6753");
        assert!(
            loader_blob_refusal(Some(soc), &claims_rk3576).is_none(),
            "the container claims the SoC that was named"
        );

        assert!(
            loader_blob_refusal(None, &claims_rk3576).is_none(),
            "no SoC named: the upload stays the explicit ungated act it has always been"
        );

        assert!(
            loader_blob_refusal(Some(soc), &raw()).is_none(),
            "bare stage files carry no container and so make no claim to check"
        );

        // A container claiming a SoC nothing has pinned is judged against the SoC
        // that *was* named, and that comparison is real: it is a mismatch, not an
        // unjudgeable case. The unjudgeable case is a named SoC with no pinned
        // container value, which no pinned entry currently has -- so it is
        // covered in `soc`, over `claimed_by_container` directly.
        let mut claims_stranger = raw();
        claims_stranger.chip = Some([0x50, 0x00, 0x00, 0x00]);
        assert!(
            loader_blob_refusal(Some(soc), &claims_stranger).is_some(),
            "an unrecognized claim is still not the claim that was named"
        );
    }

    /// A dump of `windows` MiB, scripted chunk by chunk.
    ///
    /// One 1 MiB window is 64 LBA reads of 32 sectors each.
    fn scripted_dump(windows: u32) -> ScriptedTransport {
        let chunks_per_window = 64;
        let steps = (0..windows * chunks_per_window)
            .flat_map(|i| scripted_chunk(i + 1, u64::from(i) * 32, i as u8))
            .collect();
        ScriptedTransport::new(steps)
    }

    #[test]
    fn dump_streams_to_the_sink_and_reports_progress_per_window() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(scripted_dump(2)));
        let mut out = SyncWriter::new(Vec::new());
        let mut events = Vec::new();

        let report = pollster::block_on(dump(
            &mut agent,
            0,
            2 * 2048, // two 1 MiB windows, in 512-byte sectors
            &mut out,
            &mut |event| events.push(event),
            &Cancel::new(),
        ))
        .expect("dump should succeed");

        // Each 16 KiB chunk is a different byte, so nothing reaches the 1 MiB
        // fill threshold: varied data is not flagged.
        assert!(report.is_empty());
        assert_eq!(out.into_inner().len(), 2 * 1024 * 1024);
        assert_eq!(
            events,
            vec![
                Progress::Started {
                    total_bytes: 2 * 1024 * 1024
                },
                Progress::Advanced {
                    done_bytes: 1024 * 1024,
                    total_bytes: 2 * 1024 * 1024
                },
                Progress::Advanced {
                    done_bytes: 2 * 1024 * 1024,
                    total_bytes: 2 * 1024 * 1024
                },
                Progress::Finished {
                    done_bytes: 2 * 1024 * 1024
                },
            ]
        );
    }

    #[test]
    fn a_dump_canceled_mid_flight_stops_at_the_next_window() {
        // The script has only one window's worth of steps. The token is flipped
        // once that window lands, so if cancellation were ignored the transport
        // would panic on running out of script -- which makes this a real test
        // and not a tautology.
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(scripted_dump(1)));
        let cancel = Cancel::new();
        let mut out = SyncWriter::new(Vec::new());

        let error = pollster::block_on(dump(
            &mut agent,
            0,
            100 * 2048, // ask for 100 MiB
            &mut out,
            &mut |event| {
                if let Progress::Advanced { .. } = event {
                    cancel.cancel();
                }
            },
            &cancel,
        ))
        .expect_err("the dump was canceled");

        assert!(matches!(error, Error::Canceled));
        // The window that had already landed is still written out.
        assert_eq!(out.into_inner().len(), 1024 * 1024);
    }

    #[test]
    fn a_canceled_token_stops_a_dump_before_it_touches_the_device() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(vec![])));
        let cancel = Cancel::new();
        cancel.cancel();

        let error = pollster::block_on(dump(
            &mut agent,
            0,
            2048,
            &mut SyncWriter::new(Vec::new()),
            &mut |_| {},
            &cancel,
        ))
        .expect_err("the dump was canceled before it began");

        assert!(matches!(error, Error::Canceled));
    }

    /// A scripted dump that reads back as `byte` across all `sectors`.
    ///
    /// This is the read wall in miniature. The device answers every read with a
    /// success status and a buffer of fill, so a dump that trusted the status would
    /// look complete. The dump returns the finding, so a caller can report it.
    fn scripted_constant_dump(sectors: u32, byte: u8) -> ScriptedTransport {
        let chunks = sectors / 32;
        let steps = (0..chunks)
            .flat_map(|i| scripted_chunk(i + 1, u64::from(i) * 32, byte))
            .collect();
        ScriptedTransport::new(steps)
    }

    #[test]
    fn a_dump_across_constant_fill_reports_it_as_suspicious() {
        // 2 MiB, all 0xcc: past the 1 MiB threshold, and not a blank value.
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(scripted_constant_dump(4096, 0xcc)));
        let mut out = SyncWriter::new(Vec::new());

        let report = pollster::block_on(dump(
            &mut agent,
            0,
            4096,
            &mut out,
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the dump itself succeeds -- the fill is a finding, not a failure");

        assert!(report.has_suspicious());
        let run = *report.suspicious().next().expect("one suspicious run");
        assert_eq!(run.first_lba(), 0);
        assert_eq!(run.sectors(), 4096);
        assert_eq!(run.byte(), 0xcc);
        assert_eq!(run.bytes(), 2 * 1024 * 1024);

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    #[test]
    fn a_dump_of_blank_flash_is_reported_as_blank_not_suspicious() {
        // 2 MiB of 0x00: past the threshold, but the ordinary look of unallocated
        // flash, so it is noted and not warned about.
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(scripted_constant_dump(4096, 0x00)));

        let report = pollster::block_on(dump(
            &mut agent,
            0,
            4096,
            &mut SyncWriter::new(Vec::new()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the dump succeeds");

        assert!(!report.has_suspicious());
        assert_eq!(report.blank().count(), 1);
        assert_eq!(report.blank().next().unwrap().byte(), 0x00);

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A difference is reported as a `VerifyMismatch`, with the three facts a
    /// caller needs to act on it.
    ///
    /// The offset is into the image, not into the window the difference landed in.
    /// A protocol error would say the exchange with the device failed, but the
    /// exchange is what produced the answer. The write path's read-back depends on
    /// telling those two apart.
    #[test]
    fn verify_reports_a_difference_as_a_mismatch_and_names_the_byte() {
        // Varied bytes on the flash: a read of one repeated byte has the shape of a
        // silent read failure, which `verify_names_a_constant_read_as_fill` pins.
        let flash: Vec<u8> = (0..32 * 512).map(|i| (i % 251) as u8).collect();
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_read(1, 0, flash.clone()),
        )));

        let mut image = flash.clone();
        image[1234] = 0xff;
        let found = flash[1234];

        let error = pollster::block_on(verify(
            &mut agent,
            0,
            &mut SyncReader::new(image.as_slice()),
            image.len() as u64,
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the image does not match the flash");

        assert!(
            matches!(
                error,
                Error::VerifyMismatch {
                    offset: 1234,
                    found: f,
                    expected: 0xff,
                } if f == found
            ),
            "{error:?}"
        );
    }

    /// A verify whose read comes back as one repeated byte, where the image holds
    /// other bytes, says so rather than saying the flash differs.
    #[test]
    fn verify_names_a_constant_read_as_fill() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_chunk(1, 0, 0xcc),
        )));
        let image: Vec<u8> = (0..32 * 512).map(|i| (i % 251) as u8).collect();

        let error = pollster::block_on(verify(
            &mut agent,
            0,
            &mut SyncReader::new(image.as_slice()),
            image.len() as u64,
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the image does not match what came back");

        assert!(
            matches!(
                error,
                Error::ConstantReadBack {
                    offset: 0,
                    byte: 0xcc,
                    bytes: 16384,
                }
            ),
            "{error:?}"
        );
        assert!(error.hint().is_some(), "it says where to read instead");
    }

    /// Two windows are compared one at a time, never both in memory, with progress
    /// reported the way `dump` reports it.
    ///
    /// The script pins this. A `verify` that read the whole range in one command
    /// would put a different CBW on the wire, and the transport would fail the test.
    #[test]
    fn verify_streams_window_by_window_and_reports_progress() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(scripted_dump(2)));
        let mut events = Vec::new();

        // What `scripted_dump` answers with: chunk `i` comes back filled with
        // `i`, and there are 64 chunks to a 1 MiB window.
        let image: Vec<u8> = (0..2 * 64u32)
            .flat_map(|i| std::iter::repeat_n(i as u8, 32 * 512))
            .collect();
        assert_eq!(image.len(), 2 * 1024 * 1024);

        let report = pollster::block_on(verify(
            &mut agent,
            0,
            &mut SyncReader::new(image.as_slice()),
            image.len() as u64,
            &mut |event| events.push(event),
            &Cancel::new(),
        ))
        .expect("the image matches the flash");

        // The device returned varied data, chunk by chunk, so there is no fill
        // finding to sit beside the match.
        assert!(report.is_empty());
        assert_eq!(
            events,
            vec![
                Progress::Started {
                    total_bytes: 2 * 1024 * 1024
                },
                Progress::Advanced {
                    done_bytes: 1024 * 1024,
                    total_bytes: 2 * 1024 * 1024
                },
                Progress::Advanced {
                    done_bytes: 2 * 1024 * 1024,
                    total_bytes: 2 * 1024 * 1024
                },
                Progress::Finished {
                    done_bytes: 2 * 1024 * 1024
                },
            ]
        );

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// The device addresses sectors, and an image need not end on a sector boundary.
    ///
    /// The last sector is read in full, because no read can be shorter, and compared
    /// only over the bytes the image has. The image makes no claim about the flash
    /// beyond them. Here that flash differs deliberately, so a comparison that ran
    /// to the end of the sector would fail.
    #[test]
    fn verify_of_an_image_that_ends_mid_sector_compares_only_the_image() {
        let mut sector = vec![0xaa; 512];
        sector[412..].fill(0xff); // flash past the image, and unlike it

        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_read(1, 0, sector),
        )));

        let image = vec![0xaa; 412];
        pollster::block_on(verify(
            &mut agent,
            0,
            &mut SyncReader::new(image.as_slice()),
            image.len() as u64,
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the image matches every byte it claims");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// An image shorter than its stated length means the caller's file is wrong, not
    /// that the flash disagrees with it.
    ///
    /// A `VerifyMismatch` here would blame the board for the host's arithmetic.
    #[test]
    fn verify_against_an_image_that_runs_out_is_an_io_error_not_a_mismatch() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_read(1, 0, vec![0xaa; 512]),
        )));

        let image = vec![0xaa; 100];
        let error = pollster::block_on(verify(
            &mut agent,
            0,
            &mut SyncReader::new(image.as_slice()),
            512, // it is not 512 bytes long
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the image ran out");

        assert!(matches!(error, Error::Io(_)), "{error:?}");
    }

    /// The plan is the dry run: it asks the device, works out what the write would
    /// touch, and stops.
    ///
    /// A person reads what it reports before confirming, so this test checks every
    /// field. That includes the loader's own answer to what it is running on, which
    /// is the evidence the person is confirming against.
    #[test]
    fn a_plan_says_exactly_what_the_write_would_touch() {
        let mut agent =
            FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(scripted_plan(1))));

        let plan = pollster::block_on(plan_write(&mut agent, 100, 1000, None)).expect("a plan");

        assert_eq!(plan.lba, 100);
        assert_eq!(plan.image_bytes, 1000);
        // 1000 bytes is two sectors, the second of them 24 bytes short of full.
        assert_eq!(plan.sectors, 2);
        assert_eq!(plan.padding_bytes, 24);
        assert_eq!(plan.flash.size_bytes, FLASH_SECTORS * 512);
        assert_eq!(plan.chip_version, CHIP_VERSION);

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A write that runs off the end of the part is refused whole, not truncated to
    /// fit.
    ///
    /// A caller that asked for something impossible has an intent that is not known.
    #[test]
    fn a_plan_that_runs_past_the_end_of_the_flash_is_refused() {
        let mut agent =
            FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(scripted_plan(1))));

        let error = pollster::block_on(plan_write(&mut agent, FLASH_SECTORS - 1, 4096, None))
            .expect_err("eight sectors do not fit in the one that is left");
        assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");
    }

    /// A zero-byte image writes nothing, and is refused at the plan rather than
    /// rendered as a successful no-op over an inverted range.
    #[test]
    fn a_zero_byte_image_is_refused_at_the_plan() {
        let mut agent =
            FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(scripted_plan(1))));

        let error = pollster::block_on(plan_write(&mut agent, 0, 0, None))
            .expect_err("zero bytes is nothing to write");
        assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");
    }

    /// The gate, end to end.
    ///
    /// A plan is the only source of a `ConfirmedWrite`, and a `ConfirmedWrite` is
    /// the only thing `flash` takes, so the compiler enforces that somebody
    /// confirmed. A plan that named no SoC is refused, because the gate does not
    /// guess.
    ///
    /// It refuses having written nothing. The script holds only the plan's
    /// commands. A `flash` that reached the write would run past the end of the
    /// script and panic.
    #[test]
    fn a_write_that_named_no_soc_refuses_having_written_nothing() {
        let mut agent =
            FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(scripted_plan(1))));

        let plan = pollster::block_on(plan_write(&mut agent, 0, 1024, None)).expect("a plan");
        let confirmed = plan.confirm();
        assert_eq!(confirmed.plan().sectors, 2);

        let image = vec![0u8; 1024];
        let error = pollster::block_on(flash(
            &mut agent,
            confirmed,
            &mut SyncReader::new(image.as_slice()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("no SoC was named, so the gate has nothing to compare");

        assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// The armed gate, refusing: a loader that answers as a different SoC than the
    /// plan named writes nothing.
    ///
    /// The script ends at the plan's commands, so a write that got past the gate
    /// would run past the end and panic. The error carries both byte strings,
    /// because the person who sees it needs to see what the gate compared.
    #[test]
    fn a_write_refuses_a_loader_that_answers_as_a_different_soc() {
        // "8853": the answer an RK3588's loader gives -- a real loader, on the
        // wrong board.
        let stranger = [0x38, 0x38, 0x35, 0x33];
        let mut steps = scripted_info(1);
        steps.extend(scripted_chip_version_of(3, &stranger));
        steps.extend(scripted_storage_medium(4)); // the medium
        steps.extend(scripted_no_table(5));
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let soc = Soc::parse("rk3576").expect("pinned");
        let plan = pollster::block_on(plan_write(&mut agent, 0, 1024, Some(soc))).expect("a plan");

        let image = vec![0u8; 1024];
        let error = pollster::block_on(flash(
            &mut agent,
            plan.confirm(),
            &mut SyncReader::new(image.as_slice()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the loader answered as an RK3588, and the plan named rk3576");

        match error {
            Error::LoaderMismatch {
                named,
                expected,
                length,
                answered,
            } => {
                assert_eq!(named, "rk3576");
                assert_eq!(expected, soc.pinned());
                assert_eq!(length, soc.reply_length());
                assert_eq!(answered, stranger);
            }
            other => panic!("the gate refuses with the comparison it made: {other:?}"),
        }

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// The armed gate, passing: the loader answers as the SoC the plan named, and
    /// the write goes through.
    ///
    /// It is still written, read back and compared, because passing the gate permits
    /// the write and does not replace the read-back.
    #[test]
    fn a_write_planned_for_the_soc_the_loader_answers_as_goes_through() {
        let image = vec![0x5a; 2 * 512];
        // The plan's commands run the agent's tag counter to 15. Then `flash`
        // re-asks the loader (command 16) before writing, so the write is command
        // 17 and its read-back 18.
        let mut steps = scripted_plan(1);
        steps.extend(scripted_chip_version(16));
        steps.extend(scripted_write(17, 0, image.clone()));
        steps.extend(scripted_read(18, 0, image.clone()));
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let soc = Soc::parse("rk3576").expect("pinned");
        let plan = pollster::block_on(plan_write(&mut agent, 0, image.len() as u64, Some(soc)))
            .expect("a plan");

        pollster::block_on(flash(
            &mut agent,
            plan.confirm(),
            &mut SyncReader::new(image.as_slice()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the loader is the one the write was planned for");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// What a caller is told before it asks a person to confirm, and what the
    /// write does after confirmation, are one answer from one call.
    ///
    /// A front-end grays out its write button on the first answer, and produces
    /// its `ConfirmedWrite` against the second. If the two came from different
    /// rules, a person could type a confirmation for a write that was never going
    /// to happen. Worse, a person might not be asked to confirm a write that was.
    #[test]
    fn the_refusal_a_caller_is_shown_is_the_refusal_the_write_makes() {
        let mut agent =
            FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(scripted_plan(1))));
        let refused = write_refusal(&agent, None).expect("no SoC named is a standing refusal");

        let plan = pollster::block_on(plan_write(&mut agent, 0, 1024, None)).expect("a plan");
        let image = vec![0u8; 1024];
        let error = pollster::block_on(flash(
            &mut agent,
            plan.confirm(),
            &mut SyncReader::new(image.as_slice()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("and refuses on the same answer when the write is attempted");

        assert!(
            matches!(&error, Error::InvalidRequest(why) if why == &refused),
            "the write refused for a different reason than the caller was shown: {error:?}"
        );
    }

    /// A local-image source, as `flash` builds one.
    ///
    /// The source names no device, so nothing constrains its transport parameter,
    /// and the caller must name one. `flash` names its own, and a test names the
    /// scripted one.
    fn local<'a>(image: &'a mut dyn ImageReader) -> ImageSource<'a, ScriptedTransport> {
        ImageSource::Local(image)
    }

    /// Drive [`write_verified`] from a whole [`WritePlan`].
    ///
    /// [`write_verified`] takes the plan's three write fields as separate
    /// parameters. The tests that pin the shared window loop say where and how much
    /// to write with a plan, so this helper unpacks one.
    async fn write_verified_from_plan<S: Transport>(
        agent: &mut FlashAgent<ScriptedTransport>,
        plan: &WritePlan,
        source: ImageSource<'_, S>,
        progress: ProgressSink<'_>,
        cancel: &Cancel,
    ) -> Result<FillReport> {
        write_verified(
            agent,
            plan.lba,
            plan.image_bytes,
            plan.sectors,
            source,
            progress,
            cancel,
        )
        .await
    }

    // --- The DFU write path: one session, committed, then read back whole -----

    use crate::codec::dfu;
    use crate::codec::dfu_alt::AltSetting;
    use std::io::Cursor;

    /// The transfer size the DFU write tests drive, which is also the DFU
    /// backend's sector size.
    const DFU_XFER: u16 = 64;
    const DFU_IFACE: u16 = 0;

    /// A scripted DFU board exposing one alt-setting of `blocks` blocks.
    fn dfu_board(blocks: u64, attributes: u8, steps: Vec<Step>) -> FlashAgent<ScriptedTransport> {
        FlashAgent::Dfu(crate::agent::DfuAgent::new(
            ScriptedTransport::new(steps),
            DFU_IFACE,
            crate::testing::dfu_functional(DFU_XFER, attributes),
            vec![AltSetting {
                index: 0,
                name: "boot".to_string(),
                size: Some(blocks * u64::from(DFU_XFER)),
            }],
        ))
    }

    /// The steps a DFU write of `image` puts on the wire.
    ///
    /// The write selects the region, then sends a `DNLOAD` and a ready poll per
    /// block. It ends with the zero-length block and manifestation.
    fn dfu_write_steps(image: &[u8]) -> Vec<Step> {
        let mut steps = vec![
            crate::testing::dfu_set_interface(DFU_IFACE, 0),
            crate::testing::dfu_ok(DFU_IFACE, dfu::State::DfuIdle),
        ];
        for (index, block) in image.chunks(DFU_XFER as usize).enumerate() {
            steps.push(crate::testing::dfu_out(
                dfu::download(DFU_IFACE, index as u16, block.len() as u16),
                block.to_vec(),
            ));
            steps.push(crate::testing::dfu_ok(DFU_IFACE, dfu::State::DownloadIdle));
        }
        let last = image.len().div_ceil(DFU_XFER as usize) as u16;
        steps.push(crate::testing::dfu_out(
            dfu::download(DFU_IFACE, last, 0),
            Vec::new(),
        ));
        steps.push(crate::testing::dfu_ok(DFU_IFACE, dfu::State::DfuIdle));
        steps
    }

    /// The steps the post-commit read-back puts on the wire: select the region
    /// again, then an `UPLOAD` per block answering with `served`.
    fn dfu_readback_steps(served: &[u8]) -> Vec<Step> {
        let mut steps = vec![
            crate::testing::dfu_set_interface(DFU_IFACE, 0),
            crate::testing::dfu_ok(DFU_IFACE, dfu::State::DfuIdle),
        ];
        for (index, block) in served.chunks(DFU_XFER as usize).enumerate() {
            steps.push(crate::testing::dfu_in(
                dfu::upload(DFU_IFACE, index as u16, DFU_XFER),
                block.to_vec(),
            ));
        }
        steps
    }

    /// The whole DFU write.
    ///
    /// The blocks stream into one download session, and the zero-length block
    /// commits it. Only then is the region read back and checked, which is
    /// [`ReadBack::AfterCommit`] in the order it happens. The script asserts every
    /// byte. It therefore pins that the read-back comes *after* the commit and
    /// covers the *whole* region, not only that some check ran.
    #[test]
    fn a_dfu_write_commits_the_session_and_then_reads_the_region_back() {
        let image = vec![0x5a; 4 * DFU_XFER as usize];

        let mut steps = dfu_write_steps(&image);
        steps.extend(dfu_readback_steps(&image));
        let mut agent = dfu_board(4, crate::testing::DFU_FULLY_CAPABLE, steps);

        let mut reader = SyncReader::new(Cursor::new(image.clone()));
        pollster::block_on(write_verified(
            &mut agent,
            0,
            image.len() as u64,
            4,
            ImageSource::<ScriptedTransport>::Local(&mut reader),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the region reads back as it was written");
    }

    /// A region that reads back different is a
    /// [`CommitMismatch`](Error::CommitMismatch), which names the window rather than
    /// the byte.
    ///
    /// The image was streamed once and never held, so no byte is left to point at.
    /// The whole region **was** written, which a per-window mismatch does not imply,
    /// and the error has to say so.
    #[test]
    fn a_dfu_region_that_reads_back_different_is_a_commit_mismatch() {
        let image = vec![0x5a; 4 * DFU_XFER as usize];
        let mut wrong = image.clone();
        wrong[200] ^= 0xff; // one bit, in the third block

        let mut steps = dfu_write_steps(&image);
        steps.extend(dfu_readback_steps(&wrong));
        let mut agent = dfu_board(4, crate::testing::DFU_FULLY_CAPABLE, steps);

        let mut reader = SyncReader::new(Cursor::new(image.clone()));
        let error = pollster::block_on(write_verified(
            &mut agent,
            0,
            image.len() as u64,
            4,
            ImageSource::<ScriptedTransport>::Local(&mut reader),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the flash does not hold what was sent");

        let Error::CommitMismatch {
            offset,
            window_bytes,
        } = error
        else {
            panic!("a post-commit difference is a CommitMismatch, not {error:?}");
        };
        assert_eq!(offset, 0, "the whole region is one window here");
        assert_eq!(window_bytes, image.len() as u64);
    }

    /// A device that detaches as it commits is refused before a byte goes out.
    ///
    /// The script is empty, so a write that sent anything would fail on the
    /// transport rather than on the assertion. pyrographer does not start a write
    /// it cannot check.
    #[test]
    fn a_dfu_device_that_cannot_be_read_back_is_refused_before_it_is_written() {
        let image = vec![0x5a; 4 * DFU_XFER as usize];
        let mut agent = dfu_board(4, crate::testing::DFU_DETACHES_ON_COMMIT, Vec::new());

        let mut reader = SyncReader::new(Cursor::new(image.clone()));
        let error = pollster::block_on(write_verified(
            &mut agent,
            0,
            image.len() as u64,
            4,
            ImageSource::<ScriptedTransport>::Local(&mut reader),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("an unverifiable write is not made");
        assert!(matches!(error, Error::Unsupported(_)), "{error:?}");
    }

    /// The DFU write refusal names the gate that is shut.
    ///
    /// The write path is built, so the refusal names the gate rather than missing
    /// code. The two reasons a DFU write is refused are told apart, because they
    /// need different remedies. An unpinned SoC needs bench work. A device that
    /// cannot be read back is a property of that device.
    #[test]
    fn the_dfu_write_refusal_names_which_gate_is_shut() {
        let capable = dfu_board(4, crate::testing::DFU_FULLY_CAPABLE, Vec::new());
        let why = write_refusal(&capable, None).expect("no Ingenic SoC is pinned");
        assert!(
            why.contains("No Ingenic SoC is pinned"),
            "the gate that is actually shut: {why}"
        );
        assert!(
            !why.contains("not wired in"),
            "the write path is built now: {why}"
        );

        let detaches = dfu_board(4, crate::testing::DFU_DETACHES_ON_COMMIT, Vec::new());
        let why = write_refusal(&detaches, None).expect("it could not be read back");
        assert!(
            why.contains("manifestation-tolerant"),
            "the device's own limit comes first: {why}"
        );
        assert!(
            why.contains("cannot read back"),
            "and what pyrographer does about it: {why}"
        );
    }

    /// The plan a person reads carries when the check happens, because that decides
    /// whether a mismatch costs one window or the whole region.
    ///
    /// A rockusb plan says per window, and a DFU plan says after the commit.
    #[test]
    fn a_plan_says_when_the_write_would_be_checked() {
        // The plan reads the region's four blocks to say what it holds.
        let mut dfu = dfu_board(
            4,
            crate::testing::DFU_FULLY_CAPABLE,
            dfu_readback_steps(&[0u8; 4 * DFU_XFER as usize]),
        );
        let plan = pollster::block_on(plan_write_partition(&mut dfu, "boot", 64, None))
            .expect("a DFU plan");
        assert_eq!(plan.read_back, ReadBack::AfterCommit);

        let rockusb = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(Vec::new())));
        assert_eq!(rockusb.read_back(), ReadBack::PerWindow);
    }

    /// The raw-LBA refusal answers from the capability, so the two cannot disagree.
    ///
    /// A front-end grays a control on one and the verbs refuse on the other. A board
    /// that a raw-LBA write could reach, refused anyway, or the reverse, is the drift
    /// this pins.
    #[test]
    fn the_raw_lba_refusal_follows_the_capability() {
        let rockusb = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(Vec::new())));
        assert!(rockusb.caps().can_address_raw_lba);
        assert_eq!(raw_lba_refusal(&rockusb), None);

        let dfu = dfu_board(4, crate::testing::DFU_FULLY_CAPABLE, Vec::new());
        assert!(!dfu.caps().can_address_raw_lba);
        let why = raw_lba_refusal(&dfu).expect("a DFU board has no device-wide LBA space");
        assert!(why.contains("named region"), "{why}");

        #[cfg(target_os = "linux")]
        {
            let (path, disk) = a_block_agent("raw-lba-refusal", 8);
            assert!(disk.caps().can_address_raw_lba);
            assert_eq!(raw_lba_refusal(&disk), None);
            std::fs::remove_file(&path).ok();
        }
    }

    /// A board with no device-wide LBA space refuses every write that addresses one,
    /// before it is asked anything.
    ///
    /// A DFU board reaches its flash only by named region. A sector number and a
    /// partition table both address a device-wide LBA space. Without this refusal,
    /// pyrographer's packed DFU addressing would land a GPT authored for the board
    /// inside its first alt-setting. The script is empty, so a single question to
    /// the device would fail on the transport rather than on the assertion.
    ///
    /// A write aimed at a region by name still plans, because the device names the
    /// region.
    #[test]
    fn a_board_with_no_device_wide_lba_space_refuses_every_write_that_addresses_one() {
        let board = || dfu_board(4, crate::testing::DFU_FULLY_CAPABLE, Vec::new());
        let refused = |result: Result<SegmentedPlan>, what: &str| {
            let error = result.expect_err(what);
            assert!(
                matches!(error, Error::InvalidRequest(_)),
                "{what}: {error:?}"
            );
            assert!(
                error.to_string().contains("nowhere to write one"),
                "{what}: {error}"
            );
        };
        let layout = Layout::parse_native("boot 0x2000 0x100\n", FLASH_SECTORS).unwrap();

        let error =
            pollster::block_on(plan_write(&mut board(), 0, 64, None)).expect_err("a raw-LBA write");
        assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");
        assert!(error.to_string().contains("by name"), "{error}");

        refused(
            pollster::block_on(plan_repair_table(&mut board(), None)),
            "a GPT repair",
        );
        refused(
            pollster::block_on(plan_repair_param(&mut board(), None)),
            "a parameter repair",
        );
        refused(
            pollster::block_on(plan_author_param(
                &mut board(),
                ParamAuthorSource::Layout(&layout),
                ParamMedium::Emmc,
                None,
            )),
            "a parameter authoring",
        );
        refused(
            pollster::block_on(plan_author_gpt(&mut board(), &layout, None)),
            "a GPT authoring",
        );

        let mut named = dfu_board(
            4,
            crate::testing::DFU_FULLY_CAPABLE,
            dfu_readback_steps(&[0u8; 4 * DFU_XFER as usize]),
        );
        pollster::block_on(plan_write_partition(&mut named, "boot", 64, None))
            .expect("a write aimed by name still plans");
    }

    /// A confirmed table write is refused on a board with no device-wide LBA space,
    /// even though no plan for one could have been made.
    ///
    /// The plan is the front door, and `write_table` is where the write itself is
    /// enforced. A plan made on one board and handed to another would otherwise
    /// write its table into whatever the second board's addressing makes of it.
    #[test]
    fn a_table_write_handed_to_a_board_with_no_device_wide_lba_space_is_refused() {
        let plan = SegmentedPlan {
            format: TableFormat::Gpt,
            action: TableAction::Author,
            partitions: Vec::new(),
            flash: FlashInfo {
                size_bytes: FLASH_SECTORS * 512,
                sector_size: 512,
                chip_id: None,
            },
            medium: MediumAnswer::NotAsked,
            chip_version: CHIP_VERSION.to_vec(),
            soc: None,
            read_back: ReadBack::PerWindow,
            segments: vec![Segment {
                what: "the primary GPT".to_string(),
                lba: 0,
                bytes: vec![0u8; 512],
                touches: Touches::NoTable,
            }],
            boot_fixup: None,
            recovery: None,
            sector_zero_left: None,
            agent: AgentId::unattached(),
        };
        let mut dfu = dfu_board(4, crate::testing::DFU_FULLY_CAPABLE, Vec::new());

        let error = pollster::block_on(write_table(
            &mut dfu,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("nothing is written");
        assert!(
            error.to_string().contains("nowhere to write one"),
            "{error}"
        );
    }

    /// A clone with a board on either end that has no device-wide LBA space is
    /// refused, and the refusal names which end.
    ///
    /// The two scripts are empty, so neither board is asked anything. The DFU
    /// board's 64-byte sector also differs from the rockusb board's 512. The
    /// refusal is about the addressing and not the sector size, which pins that it
    /// is asked first.
    #[test]
    fn a_clone_with_a_board_that_has_no_device_wide_lba_space_is_refused() {
        let dfu = || dfu_board(4, crate::testing::DFU_FULLY_CAPABLE, Vec::new());
        let rockusb = || FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(Vec::new())));

        let error = pollster::block_on(plan_clone(&mut dfu(), &mut rockusb(), None))
            .expect_err("a DFU source");
        let words = error.to_string();
        assert!(
            words.contains("the source cannot take part") && words.contains("named region"),
            "{words}"
        );

        let error = pollster::block_on(plan_clone(&mut rockusb(), &mut dfu(), None))
            .expect_err("a DFU destination");
        let words = error.to_string();
        assert!(
            words.contains("the destination cannot take part") && words.contains("named region"),
            "{words}"
        );
    }

    /// A plan for the image the write tests use: eight sectors at LBA 64.
    fn plan_for(image_bytes: u64) -> WritePlan {
        plan_at(64, image_bytes)
    }

    /// The same, at whatever LBA the test needs.
    ///
    /// A clone writes from LBA 0.
    ///
    /// The plan says the device has no partition table. The write path does not
    /// mind, because nothing in `write_verified` consults the table. The table
    /// serves the plan a person reads, and the tests of that plan build it from a
    /// device rather than by hand.
    fn plan_at(lba: u64, image_bytes: u64) -> WritePlan {
        WritePlan {
            lba,
            image_bytes,
            padding_bytes: image_bytes.div_ceil(512) * 512 - image_bytes,
            pad_byte: 0,
            route: None,
            sectors: image_bytes.div_ceil(512),
            flash: FlashInfo {
                size_bytes: FLASH_SECTORS * 512,
                sector_size: 512,
                chip_id: None,
            },
            medium: MediumAnswer::NotAsked,
            chip_version: CHIP_VERSION.to_vec(),
            soc: None,
            touches: Touches::NoTable,
            read_back: ReadBack::PerWindow,
            unpartitioned: Vec::new(),
            recovery: None,
            agent: AgentId::unattached(),
            fit: None,
            misplaced: None,
        }
    }

    /// A rockusb agent that is asked nothing, for a check that reads only what
    /// kind of agent it is.
    fn a_loader() -> FlashAgent<ScriptedTransport> {
        FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(vec![])))
    }

    /// The first bytes of an image that begins with an Amlogic boot image.
    fn an_amlogic_head() -> Vec<u8> {
        let mut head = vec![0u8; IMAGE_HEAD_LEN];
        head[16..20].copy_from_slice(b"@AML");
        head
    }

    /// The first bytes of an image that begins with a Rockchip ID block.
    fn an_id_block_head() -> Vec<u8> {
        let mut head = vec![0u8; IMAGE_HEAD_LEN];
        head[..4].copy_from_slice(b"RKNS");
        head
    }

    /// What a plan from `lba` notes of an image beginning `head`, on a loader that
    /// gave `medium`.
    fn placed(lba: u64, medium: MediumAnswer, head: &[u8]) -> Option<Misplaced> {
        let mut plan = plan_at(lba, 64 * 1024);
        plan.medium = medium;
        plan.note_placement(&a_loader(), head);
        plan.misplaced
    }

    /// **A bare ID block written from sector 0 is said on the plan.** A Rockchip
    /// BootROM reads it at sector 64 of an eMMC or an SD card, so the same image
    /// started there is noted as nothing.
    #[test]
    fn an_id_block_aimed_off_sector_64_is_noted_and_one_at_it_is_not() {
        let emmc = MediumAnswer::Answered(rockusb::StorageMedium::Emmc);
        let head = an_id_block_head();

        let misplaced = placed(0, emmc.clone(), &head).expect("sector 0 is not sector 64");
        assert_eq!(misplaced.holds, Format::RockchipIdBlock);
        assert_eq!(
            misplaced.describe(),
            "The image begins with a Rockchip ID block (RKNS). A Rockchip BootROM reads an ID \
             block from sector 64 of an eMMC or an SD card. This write starts at sector 0."
        );
        assert_eq!(placed(64, emmc.clone(), &head), None);
        // Where U-Boot goes, which is where a wrong `--partition` would put it.
        assert!(placed(ROCKCHIP_UBOOT_SECTOR, emmc, &head).is_some());
    }

    /// The table speaks of a card. A loader addressing SPI flash is told nothing,
    /// because U-Boot's own SPI image is written from offset 0. A loader that
    /// refused the question is treated as a card, and the sentence names the media.
    #[test]
    fn the_placement_rule_follows_the_medium_the_loader_names() {
        let head = an_id_block_head();
        for elsewhere in [
            rockusb::StorageMedium::SpiNor,
            rockusb::StorageMedium::SpiNand,
            rockusb::StorageMedium::Nand,
            rockusb::StorageMedium::Unknown(40),
        ] {
            assert_eq!(placed(0, MediumAnswer::Answered(elsewhere), &head), None);
        }
        for card in [
            MediumAnswer::Answered(rockusb::StorageMedium::Sd0),
            MediumAnswer::Answered(rockusb::StorageMedium::Sd1),
            MediumAnswer::NotAnswered("the loader failed the command".to_string()),
            MediumAnswer::NotAsked,
        ] {
            assert!(placed(0, card, &head).is_some());
        }
    }

    /// An Allwinner boot0 belongs at sector 16, or at 256 on a newer SoC, and an
    /// Amlogic boot image at sector 1. Each is noted anywhere else, and the boot0's
    /// sentence says where sector 0 is right.
    #[test]
    fn a_boot0_and_an_amlogic_image_each_have_their_own_sectors() {
        let card = MediumAnswer::NotAsked;
        let boot0 = crate::testing::allwinner_boot0(24 * 1024);
        assert_eq!(placed(16, card.clone(), &boot0), None);
        assert_eq!(placed(256, card.clone(), &boot0), None);
        let said = placed(0, card.clone(), &boot0)
            .expect("sector 0 of a card is not read")
            .describe();
        assert!(
            said.contains("from sector 16 of an SD card or an eMMC"),
            "{said}"
        );
        assert!(
            said.contains("sector 0 only on an eMMC boot partition or SPI flash"),
            "{said}"
        );

        let amlogic = an_amlogic_head();
        assert_eq!(placed(1, card.clone(), &amlogic), None);
        let said = placed(0, card.clone(), &amlogic)
            .expect("sector 0 is not sector 1")
            .describe();
        assert!(said.contains("from sector 1 of an SD card"), "{said}");

        // An image that begins with no bootloader is noted as nothing, wherever
        // it goes.
        assert_eq!(placed(0, card, &[0x55; IMAGE_HEAD_LEN]), None);
    }

    /// The table's sectors are 512 bytes. A device with 4096-byte sectors is
    /// compared by the byte the write starts at, and the caution says so.
    #[test]
    fn the_placement_rule_counts_in_bytes_on_a_device_with_larger_sectors() {
        let head = an_id_block_head();
        let on_4k = |lba| {
            let mut plan = plan_at(lba, 64 * 1024);
            plan.flash.sector_size = 4096;
            plan.note_placement(&a_loader(), &head);
            plan.misplaced
        };
        assert_eq!(on_4k(8), None, "sector 8 of 4096 bytes is byte 32768");
        let said = on_4k(64)
            .expect("sector 64 of 4096 bytes is not")
            .describe();
        assert!(
            said.contains("this device's are 4096, so the write starts at byte 262144"),
            "{said}"
        );
    }

    /// A DFU board has no device-wide sectors, so nothing is noted of it, and a
    /// note left from an earlier call is cleared.
    #[test]
    fn a_board_with_no_device_wide_sectors_is_told_nothing() {
        let dfu = dfu_board(8, 0b0000_0011, vec![]);
        let mut plan = plan_at(0, 64 * 1024);
        plan.note_placement(&a_loader(), &an_id_block_head());
        assert!(plan.misplaced.is_some());
        plan.note_placement(&dfu, &an_id_block_head());
        assert_eq!(plan.misplaced, None);
    }

    /// The write path, end to end and in order.
    ///
    /// The image goes out, and then the same range is read back and compared before
    /// anything else is written. The script pins the order. A write that verified
    /// later, or not at all, would put different bytes on the wire, and the
    /// transport would fail the test.
    #[test]
    fn a_write_reads_back_every_window_before_the_next_one_goes_out() {
        let image = vec![0x5a; 8 * 512];
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            [
                scripted_write(1, 64, image.clone()),
                scripted_read(2, 64, image.clone()),
            ]
            .concat(),
        )));

        let mut events = Vec::new();
        pollster::block_on(write_verified_from_plan(
            &mut agent,
            &plan_for(image.len() as u64),
            local(&mut SyncReader::new(image.as_slice())),
            &mut |event| events.push(event),
            &Cancel::new(),
        ))
        .expect("the flash returned what was written");

        assert_eq!(
            events,
            vec![
                Progress::Started { total_bytes: 4096 },
                Progress::Advanced {
                    done_bytes: 4096,
                    total_bytes: 4096,
                },
                Progress::Finished { done_bytes: 4096 },
            ]
        );

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// The device addresses sectors, and an image need not end on a sector boundary,
    /// so the final sector is padded with zeros.
    ///
    /// The read-back compares that sector in full, padding included. Core knows
    /// exactly what it put there, so it verifies everything it wrote.
    ///
    /// The scripted write asserts the padded bytes. This pins that the tail of the
    /// last sector is zeroed, not left holding the buffer's old contents.
    #[test]
    fn an_image_that_ends_mid_sector_is_padded_with_zeros_and_verified_in_full() {
        let image = vec![0xaa; 1000];

        // What must actually land: the image, then 24 zero bytes to fill out the
        // second sector.
        let mut on_the_wire = image.clone();
        on_the_wire.resize(1024, 0);

        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            [
                scripted_write(1, 64, on_the_wire.clone()),
                scripted_read(2, 64, on_the_wire),
            ]
            .concat(),
        )));

        let plan = plan_for(1000);
        assert_eq!(plan.padding_bytes, 24);

        let mut events = Vec::new();
        pollster::block_on(write_verified_from_plan(
            &mut agent,
            &plan,
            local(&mut SyncReader::new(image.as_slice())),
            &mut |event| events.push(event),
            &Cancel::new(),
        ))
        .expect("the flash returned what was written, padding and all");

        // Progress counts image bytes, so the padding is not in the total: it is
        // work the caller did not ask for and should not be billed for.
        assert_eq!(
            events.first(),
            Some(&Progress::Started { total_bytes: 1000 })
        );
        assert_eq!(
            events.last(),
            Some(&Progress::Finished { done_bytes: 1000 })
        );

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// The read-back catches a wrong byte.
    ///
    /// The flash reads back holding one byte other than what was sent, and that is a
    /// `VerifyMismatch`. It names the byte, as an offset from the start of the
    /// write. It is not a protocol error, because the exchange with the device
    /// worked and its answer is the result.
    ///
    /// The write stops there. The script has nothing after the failing window,
    /// so a write that carried on would panic the transport.
    #[test]
    fn a_read_back_that_disagrees_with_the_image_stops_the_write_and_names_the_byte() {
        let image = vec![0x5a; 8 * 512];

        let mut from_flash = image.clone();
        from_flash[777] = 0xff; // a bad block, or the wrong image, or a dying part

        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            [
                scripted_write(1, 64, image.clone()),
                scripted_read(2, 64, from_flash),
            ]
            .concat(),
        )));

        let error = pollster::block_on(write_verified_from_plan(
            &mut agent,
            &plan_for(image.len() as u64),
            local(&mut SyncReader::new(image.as_slice())),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the flash does not hold what was written to it");

        assert!(
            matches!(
                error,
                Error::VerifyMismatch {
                    offset: 777,
                    found: 0xff,
                    expected: 0x5a,
                }
            ),
            "{error:?}"
        );

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// The read-back holds across a window boundary.
    ///
    /// A 2 MiB image is two 1 MiB windows, and each is written and read back
    /// *before the next goes out*. The script is therefore window 1's writes, then
    /// its reads, then window 2's writes, then its reads. A write that read back
    /// late, or verified one window against another's bytes, would send the
    /// commands in a different order. The transport would then fail the test. Only
    /// a second window shows this, so the single-window test cannot.
    #[test]
    fn a_write_across_two_windows_reads_each_back_before_the_next_goes_out() {
        let fill = 0xcc;
        let window = 1usize << 20; // WINDOW_BYTES
        let image = vec![fill; 2 * window];

        // Window 1 at LBA 64 (tags 1..=128), window 2 at LBA 64 + 2048 (tags
        // 129..=256): the second window follows the first by exactly one window of
        // sectors.
        let mut steps = scripted_write_window(1, 64, fill);
        steps.extend(scripted_write_window(129, 64 + 2048, fill));

        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let mut events = Vec::new();
        pollster::block_on(write_verified_from_plan(
            &mut agent,
            &plan_at(64, image.len() as u64),
            local(&mut SyncReader::new(image.as_slice())),
            &mut |event| events.push(event),
            &Cancel::new(),
        ))
        .expect("both windows landed and read back");

        let total = 2 * window as u64;
        assert_eq!(
            events.first(),
            Some(&Progress::Started { total_bytes: total })
        );
        assert!(
            events.contains(&Progress::Advanced {
                done_bytes: window as u64,
                total_bytes: total,
            }),
            "the first window's completion is reported before the second's: {events:?}"
        );
        assert_eq!(
            events.last(),
            Some(&Progress::Finished { done_bytes: total })
        );

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A mismatch in the *second* window names an absolute offset, not one
    /// relative to the window.
    ///
    /// The first window lands clean. The second window's read-back disagrees five
    /// bytes in, and the reported offset is `1 MiB + 5`, not `5`. This pins the
    /// `done_bytes + offset` arithmetic, which a single-window test cannot, because
    /// `done_bytes` is still zero there.
    #[test]
    fn a_mismatch_in_the_second_window_names_the_absolute_offset() {
        let fill = 0xcc;
        let window = 1usize << 20;
        let image = vec![fill; 2 * window];

        // Window 1 clean.
        let mut steps = scripted_write_window(1, 64, fill);

        // Window 2: the writes all land, but the read-back of its first chunk comes
        // back with byte 5 flipped. The whole window is read (all 64 chunks) into
        // one buffer before the compare, so every read is still consumed.
        let w2_lba = 64 + 2048;
        let chunk = || vec![fill; 32 * 512];
        let at = |i: u32| w2_lba + u64::from(i) * 32;
        steps.extend((0..64u32).flat_map(|i| scripted_write(129 + i, at(i), chunk())));
        let mut bad = chunk();
        bad[5] = 0xff;
        steps.extend(scripted_read(193, at(0), bad));
        steps.extend((1..64u32).flat_map(|i| scripted_read(193 + i, at(i), chunk())));

        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let error = pollster::block_on(write_verified_from_plan(
            &mut agent,
            &plan_at(64, image.len() as u64),
            local(&mut SyncReader::new(image.as_slice())),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the second window did not read back what was written");

        assert!(
            matches!(
                error,
                Error::VerifyMismatch {
                    offset,
                    found: 0xff,
                    expected: 0xcc,
                } if offset == window as u64 + 5
            ),
            "the offset must be absolute (1 MiB + 5), not window-relative: {error:?}"
        );

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// One 1 MiB window of a write: the 64 commands the agent splits it into,
    /// and then the 64 reads that check them.
    fn scripted_write_window(first_tag: u32, first_lba: u64, fill: u8) -> Vec<Step> {
        let chunk = || vec![fill; 32 * 512];
        let at = |i: u32| first_lba + u64::from(i) * 32;
        let writes = (0..64u32).flat_map(|i| scripted_write(first_tag + i, at(i), chunk()));
        let reads = (0..64u32).flat_map(|i| scripted_read(first_tag + 64 + i, at(i), chunk()));
        writes.chain(reads).collect()
    }

    /// A canceled write stops at a window boundary, between commands, never partway
    /// through one.
    ///
    /// The script holds a single window, so a write that ignored the token would run
    /// past the end of the script and panic.
    ///
    /// What was written stays written, because cancellation is not an undo. The
    /// flash is partly written, and the progress the caller saw says how far the
    /// write got.
    #[test]
    fn a_canceled_write_stops_at_the_next_window_boundary() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_write_window(1, 64, 0xcc),
        )));

        let cancel = Cancel::new();
        let image = vec![0xcc; 4 * 1024 * 1024]; // four windows asked for
        let mut done = 0u64;

        let error = pollster::block_on(write_verified_from_plan(
            &mut agent,
            &plan_for(image.len() as u64),
            local(&mut SyncReader::new(image.as_slice())),
            &mut |event| {
                if let Progress::Advanced { done_bytes, .. } = event {
                    done = done_bytes;
                    cancel.cancel();
                }
            },
            &cancel,
        ))
        .expect_err("the write was canceled");

        assert!(matches!(error, Error::Canceled), "{error:?}");
        assert_eq!(
            done,
            1024 * 1024,
            "the window that landed is the window that counted"
        );

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// An image shorter than the plan was made against means the caller's file is
    /// wrong, not that the flash disagrees with it.
    ///
    /// A `VerifyMismatch` would blame the board for the host's arithmetic. On a
    /// write, that is the difference between "your image is truncated" and "your
    /// board is failing".
    #[test]
    fn a_write_whose_image_runs_out_is_an_io_error_not_a_mismatch() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(Vec::new())));

        let image = vec![0xaa; 100];
        let error = pollster::block_on(write_verified_from_plan(
            &mut agent,
            &plan_for(4096), // the plan says 4096 bytes; the image has 100
            local(&mut SyncReader::new(image.as_slice())),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the image ran out");

        assert!(matches!(error, Error::Io(_)), "{error:?}");
    }

    /// The image is read before anything is written.
    ///
    /// An image that is too short is therefore caught before the first command goes
    /// out, not after the flash has been half overwritten. The empty script proves
    /// it, because a write that reached the transport would panic.
    #[test]
    fn an_image_that_runs_out_is_caught_before_the_flash_is_touched() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(Vec::new())));

        let image: Vec<u8> = Vec::new();
        pollster::block_on(write_verified_from_plan(
            &mut agent,
            &plan_for(512),
            local(&mut SyncReader::new(image.as_slice())),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("there is no image at all");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A clone plan reports both ends, because a person can get them backwards.
    ///
    /// A clone with the source and destination swapped destroys the board that was
    /// meant to be copied. The source is read, and the destination is planned
    /// exactly as any other write is.
    /// A plan carries the loader's answer to which medium it is addressing, asked
    /// after the loader names its SoC. The script answers as the R6S's usbplug did.
    #[test]
    fn a_plan_carries_the_medium_the_loader_is_addressing() {
        let mut agent =
            FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(scripted_plan(1))));
        let plan = pollster::block_on(plan_write(&mut agent, 0, 1024, None)).expect("a plan");
        assert_eq!(
            plan.medium,
            MediumAnswer::Answered(rockusb::StorageMedium::Emmc)
        );
        assert_eq!(
            plan.medium.describe().as_deref(),
            Some("eMMC, the medium the loader is addressing")
        );
    }

    /// A loader that refuses the question with a failed status is still in step,
    /// and the plan goes ahead and says it was not told.
    #[test]
    fn a_loader_that_refuses_the_medium_question_still_gets_a_plan() {
        let mut steps = scripted_info(1);
        steps.extend(scripted_chip_version(3));
        steps.extend(crate::testing::scripted_storage_medium_refused(4));
        steps.extend(scripted_no_table(5));
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let plan = pollster::block_on(plan_write(&mut agent, 0, 1024, None)).expect("a plan");
        assert!(
            matches!(plan.medium, MediumAnswer::NotAnswered(_)),
            "{:?}",
            plan.medium
        );
        let said = plan.medium.describe().expect("a refusal is said");
        assert!(said.starts_with("not reported."), "{said}");
        assert!(!agent.is_desynchronized());
    }

    /// The other way a loader refuses: it stalls the reply, then fails the command.
    /// That is a refusal too, so the plan still comes.
    #[test]
    fn a_loader_that_stalls_the_medium_question_still_gets_a_plan() {
        let mut steps = scripted_info(1);
        steps.extend(scripted_chip_version(3));
        steps.push(crate::testing::cbw(
            4,
            rockusb::STORAGE_MEDIA_LEN as u32,
            crate::codec::bot::Direction::In,
            rockusb::Opcode::GetStorageMedia,
            0,
            0,
        ));
        steps.push(Step::StallBulkIn);
        steps.push(crate::testing::csw_failed(4));
        steps.extend(scripted_no_table(5));
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let plan = pollster::block_on(plan_write(&mut agent, 0, 1024, None)).expect("a plan");
        assert!(matches!(plan.medium, MediumAnswer::NotAnswered(_)));
    }

    /// A question that loses the exchange fails the plan, before anything is
    /// written, and the error names the question so a person can ask it alone.
    #[test]
    fn a_lost_medium_question_fails_the_plan_and_names_the_question() {
        let mut steps = scripted_info(1);
        steps.extend(scripted_chip_version(3));
        steps.push(crate::testing::cbw(
            4,
            rockusb::STORAGE_MEDIA_LEN as u32,
            crate::codec::bot::Direction::In,
            rockusb::Opcode::GetStorageMedia,
            0,
            0,
        ));
        steps.push(Step::Timeout);
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let error = pollster::block_on(plan_write(&mut agent, 0, 1024, None))
            .expect_err("no plan without the question");
        let said = error.to_string();
        assert!(said.contains("which storage medium"), "{said}");
        assert!(said.contains("`storage`"), "{said}");
    }

    /// A clone says which medium each end is on. A SPI NOR copied onto an eMMC
    /// runs without an error, so the plan is where a person sees it.
    #[test]
    fn a_clone_plan_says_which_medium_each_end_is_on() {
        let mut src = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            [
                scripted_info_of(1, 8),
                scripted_chip_version(3),
                // Bit 4: SPI NOR.
                crate::testing::scripted_storage_medium_of(4, &[0x10, 0, 0, 0]),
            ]
            .concat(),
        )));
        let mut dst =
            FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(scripted_plan(1))));

        let plan = pollster::block_on(plan_clone(&mut src, &mut dst, None)).expect("a plan");
        assert_eq!(
            plan.source_medium,
            MediumAnswer::Answered(rockusb::StorageMedium::SpiNor)
        );
        assert_eq!(
            plan.destination.medium,
            MediumAnswer::Answered(rockusb::StorageMedium::Emmc)
        );
    }

    /// The four answers, in the words a plan's row says them.
    #[test]
    fn a_medium_answer_says_itself_in_a_plans_words() {
        assert_eq!(MediumAnswer::NotAsked.describe(), None);
        assert_eq!(
            MediumAnswer::Answered(rockusb::StorageMedium::SpiNor)
                .describe()
                .as_deref(),
            Some("SPI NOR, the medium the loader is addressing")
        );
        assert_eq!(
            MediumAnswer::Answered(rockusb::StorageMedium::Unknown(13))
                .describe()
                .as_deref(),
            Some("medium 13, which the loader is addressing and pyrographer has no name for")
        );
        let refused = MediumAnswer::NotAnswered("the command failed".to_string())
            .describe()
            .expect("said");
        assert!(refused.contains("(the command failed)"), "{refused}");
        assert!(refused.contains("whichever medium it chose"), "{refused}");
    }

    /// A block device is the medium, so nothing is asked and the plan has no row
    /// for it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_plan_on_a_block_device_asks_no_medium() {
        let (path, mut agent) = a_block_agent("plan-medium", 64);
        let plan = pollster::block_on(plan_write(&mut agent, 0, 1024, None)).expect("a plan");
        assert_eq!(plan.medium, MediumAnswer::NotAsked);
        drop(agent);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_clone_plan_reports_the_source_it_reads_and_the_write_it_would_make() {
        // A small source: eight sectors, which is 4 KiB.
        let mut src = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            [
                scripted_info_of(1, 8),
                scripted_chip_version(3),
                scripted_storage_medium(4),
            ]
            .concat(),
        )));
        let mut dst =
            FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(scripted_plan(1))));

        let plan = pollster::block_on(plan_clone(&mut src, &mut dst, None)).expect("a plan");

        assert_eq!(plan.source.size_bytes, 8 * 512);
        // The whole source, from the first sector of the destination.
        assert_eq!(plan.destination.lba, 0);
        assert_eq!(plan.destination.image_bytes, 8 * 512);
        assert_eq!(plan.destination.sectors, 8);
        assert_eq!(plan.destination.padding_bytes, 0);
        // And it is the destination's loader that answered, because the
        // destination is the board that would be written to.
        assert_eq!(plan.destination.chip_version, CHIP_VERSION);

        let FlashAgent::Rockusb(src) = &src else {
            unreachable!("the test built a Rockusb agent")
        };
        let FlashAgent::Rockusb(dst) = &dst else {
            unreachable!("the test built a Rockusb agent")
        };
        src.transport().assert_drained();
        dst.transport().assert_drained();
    }

    /// A source that does not fit in the destination is refused whole, never
    /// truncated.
    ///
    /// A caller who asked to copy a part into one too small to hold it has an intent
    /// that is not known. Half a clone is not a bootable board.
    #[test]
    fn a_clone_into_a_part_too_small_to_hold_the_source_is_refused() {
        let mut src = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            [
                scripted_info_of(1, FLASH_SECTORS as u32 + 1),
                scripted_chip_version(3),
                scripted_storage_medium(4),
            ]
            .concat(),
        )));
        let mut dst =
            FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(scripted_plan(1))));

        let error = pollster::block_on(plan_clone(&mut src, &mut dst, None))
            .expect_err("one sector more than the destination holds");
        assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");
    }

    /// The clone itself.
    ///
    /// The source's flash is read a window at a time and written to the destination.
    /// The *destination* is then read back and compared. The source is what is being
    /// copied, so there is nothing to check it against.
    ///
    /// The test uses two scripted transports, so it also pins that the two devices
    /// are driven independently. The second transport parameter exists for that,
    /// and a board on one bus cloned to a board on another needs it.
    #[test]
    fn a_clone_streams_the_source_into_the_destination_and_reads_the_destination_back() {
        let content = vec![0x77; 8 * 512];

        let mut src = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_read(1, 0, content.clone()),
        )));
        let mut dst = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            [
                scripted_write(1, 0, content.clone()),
                scripted_read(2, 0, content.clone()),
            ]
            .concat(),
        )));

        let mut events = Vec::new();
        pollster::block_on(write_verified_from_plan(
            &mut dst,
            &plan_at(0, content.len() as u64),
            ImageSource::device(&mut src, 0),
            &mut |event| events.push(event),
            &Cancel::new(),
        ))
        .expect("the destination holds what the source held");

        assert_eq!(
            events,
            vec![
                Progress::Started { total_bytes: 4096 },
                Progress::Advanced {
                    done_bytes: 4096,
                    total_bytes: 4096,
                },
                Progress::Finished { done_bytes: 4096 },
            ]
        );

        let FlashAgent::Rockusb(src) = &src else {
            unreachable!("the test built a Rockusb agent")
        };
        let FlashAgent::Rockusb(dst) = &dst else {
            unreachable!("the test built a Rockusb agent")
        };
        src.transport().assert_drained();
        dst.transport().assert_drained();
    }

    /// A clone that does not land is a `VerifyMismatch` against the destination,
    /// exactly as a `flash` would be.
    ///
    /// There is one write path, so the read-back is the same one.
    #[test]
    fn a_clone_whose_destination_does_not_hold_what_was_sent_is_a_mismatch() {
        let content = vec![0x77; 8 * 512];

        let mut landed = content.clone();
        landed[9] = 0x00; // the destination disagrees

        let mut src = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_read(1, 0, content.clone()),
        )));
        let mut dst = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            [
                scripted_write(1, 0, content.clone()),
                scripted_read(2, 0, landed),
            ]
            .concat(),
        )));

        let error = pollster::block_on(write_verified_from_plan(
            &mut dst,
            &plan_at(0, content.len() as u64),
            ImageSource::device(&mut src, 0),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the destination does not hold what was written to it");

        assert!(
            matches!(
                error,
                Error::VerifyMismatch {
                    offset: 9,
                    found: 0x00,
                    expected: 0x77,
                }
            ),
            "{error:?}"
        );
    }

    /// A clone scans its source for constant fill.
    ///
    /// A clone reads its source over a transport, so it can hit the same silent
    /// read failure a [`dump`] can. A clone that did writes the fill byte onto the
    /// destination. The source is therefore scanned, and the [`FillReport`] is
    /// returned.
    ///
    /// The source reads back 2 MiB of constant `0xcc`. That is past the 1 MiB
    /// threshold and not a blank value, so the run is reported as suspicious. The
    /// run is keyed to the **source's** LBA. The destination is written at LBA 64
    /// and the source is read from LBA 0. A run reported at 0 is therefore keyed to
    /// the board that was read, which a person would check another way. The clone
    /// itself succeeds, because the fill is a caution, not a failure.
    #[test]
    fn a_clone_across_constant_fill_on_the_source_reports_it_keyed_to_the_source() {
        // 2 MiB of 0xcc off the source: two 1 MiB windows, 4096 sectors, tags
        // 1..=128 at LBAs 0, 32, ... on the source's own transport.
        let mut src = FlashAgent::Rockusb(RockusbAgent::new(scripted_constant_dump(4096, 0xcc)));

        // The destination takes that fill at LBA 64: two windows written and read
        // back, since the source is whole sectors of one byte there is no padding.
        let mut steps = scripted_write_window(1, 64, 0xcc);
        steps.extend(scripted_write_window(129, 64 + 2048, 0xcc));
        let mut dst = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let report = pollster::block_on(write_verified_from_plan(
            &mut dst,
            &plan_at(64, 2 * 1024 * 1024),
            ImageSource::device(&mut src, 0),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the clone lands -- the fill is a finding, not a failure");

        assert!(report.has_suspicious());
        let run = *report.suspicious().next().expect("one suspicious run");
        assert_eq!(run.byte(), 0xcc);
        assert_eq!(run.sectors(), 4096);
        assert_eq!(
            run.first_lba(),
            0,
            "the run is keyed to the source's LBA (0), not the destination's (64)"
        );

        let FlashAgent::Rockusb(src) = &src else {
            unreachable!("the test built a Rockusb agent")
        };
        let FlashAgent::Rockusb(dst) = &dst else {
            unreachable!("the test built a Rockusb agent")
        };
        src.transport().assert_drained();
        dst.transport().assert_drained();
    }

    /// A local-image source crosses no transport, so a `flash` cannot fail this way
    /// and its source is not scanned.
    ///
    /// The report a local source returns is empty, even across a region that a
    /// device read would have flagged. The bytes here are 2 MiB of `0xcc`, which is
    /// suspicious from a device and ordinary from a file.
    #[test]
    fn a_local_source_is_not_scanned_for_fill() {
        let image = vec![0xcc; 2 * 1024 * 1024];

        let mut steps = scripted_write_window(1, 64, 0xcc);
        steps.extend(scripted_write_window(129, 64 + 2048, 0xcc));
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let report = pollster::block_on(write_verified_from_plan(
            &mut agent,
            &plan_at(64, image.len() as u64),
            local(&mut SyncReader::new(image.as_slice())),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the write lands");

        assert!(
            report.is_empty(),
            "a file is not a device; there is no read failure to find in it"
        );

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A clone is a write, so it is gated like one, on the *destination's* loader.
    ///
    /// The destination is the board that gets overwritten. A clone that named no SoC
    /// is refused where `flash` is, and for the same reason. It is refused having
    /// read nothing and written nothing. Both scripts hold only the plan's commands.
    /// A clone that reached either device would run a transport past the end of its
    /// script and panic.
    #[test]
    fn a_clone_that_named_no_soc_refuses_having_touched_neither_board() {
        let mut src = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            [
                scripted_info_of(1, 8),
                scripted_chip_version(3),
                scripted_storage_medium(4),
            ]
            .concat(),
        )));
        let mut dst =
            FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(scripted_plan(1))));

        let plan = pollster::block_on(plan_clone(&mut src, &mut dst, None)).expect("a plan");

        let error = pollster::block_on(clone(
            &mut src,
            &mut dst,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("no SoC was named for the destination, so the gate has nothing to compare");

        assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");

        let FlashAgent::Rockusb(src) = &src else {
            unreachable!("the test built a Rockusb agent")
        };
        let FlashAgent::Rockusb(dst) = &dst else {
            unreachable!("the test built a Rockusb agent")
        };
        src.transport().assert_drained();
        dst.transport().assert_drained();
    }

    /// The plan names the partitions a write lands in.
    ///
    /// A write to sector 16384 is a fact about arithmetic. "The whole of `uboot`"
    /// is a fact about the board. The plan carries the second, because a person
    /// reads the plan before confirming, and can recognize the second as wrong.
    #[test]
    fn a_plan_says_which_partitions_the_write_would_destroy() {
        // `uboot` holds a FIT image, which begins with a devicetree's magic.
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_plan_reading(&[(16384, partition_head(&[0xd0, 0x0d, 0xfe, 0xed]))]),
        )));

        // 4 MiB at sector 16384: the whole of `uboot`, and nothing else.
        let plan =
            pollster::block_on(plan_write(&mut agent, 16384, 8192 * 512, None)).expect("a plan");

        let Touches::Partitions(overlaps) = &plan.touches else {
            panic!("the device has a table: {:?}", plan.touches);
        };
        assert_eq!(overlaps.len(), 1);
        assert_eq!(overlaps[0].name, "uboot");
        assert!(overlaps[0].is_whole());
        assert_eq!(
            overlaps[0].holds,
            Some(Contents::Format(Format::DeviceTree)),
            "what the write destroys, read from the partition's start"
        );

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// The probe stops at the flash's end, even where a table claims more.
    ///
    /// The last partition here says it runs 1000 sectors past the device's last
    /// one. Reading its full probe length would ask for sectors that do not exist,
    /// so the probe asks for the eight that do.
    #[test]
    fn the_probe_of_a_partition_stops_at_the_end_of_the_flash() {
        let first = FLASH_SECTORS - 8;
        let entries = vec![gpt_entry(first, first + 1000, "tail")];
        let mut steps = scripted_plan_with_gpt(1, &entries);
        steps.extend(scripted_holdings(7, first, &[0u8; 8 * 512]).0);
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let plan =
            pollster::block_on(plan_write(&mut agent, first, 8 * 512, None)).expect("a plan");

        let Touches::Partitions(overlaps) = &plan.touches else {
            panic!("the device has a table: {:?}", plan.touches);
        };
        assert_eq!(
            overlaps[0].holds,
            Some(Contents::Uniform {
                byte: 0,
                len: 8 * 512
            })
        );
        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// The plan shows an image that runs past the end of the partition it was
    /// aimed at.
    ///
    /// The device does not object, because the sectors after `uboot` are valid
    /// sectors. Only the table says that they belong to `trust`.
    #[test]
    fn a_plan_says_when_a_write_would_run_out_of_one_partition_and_into_the_next() {
        // `uboot` holds a FIT image and `trust` reads as erased flash. The probe
        // reads the start of `trust`, though the write covers only its front.
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_plan_reading(&[
                (16384, partition_head(&[0xd0, 0x0d, 0xfe, 0xed])),
                (24576, vec![0xff; contents::PROBE_LEN]),
            ]),
        )));

        // A hundred sectors more than `uboot` holds.
        let plan =
            pollster::block_on(plan_write(&mut agent, 16384, 8292 * 512, None)).expect("a plan");

        let Touches::Partitions(overlaps) = &plan.touches else {
            panic!("the device has a table: {:?}", plan.touches);
        };
        assert_eq!(overlaps.len(), 2);
        assert_eq!(overlaps[0].name, "uboot");
        assert!(overlaps[0].is_whole());
        assert_eq!(overlaps[1].name, "trust");
        assert_eq!(overlaps[1].covered, 100);
        assert!(
            !overlaps[1].is_whole(),
            "the front of it, and not the whole"
        );
        assert_eq!(
            overlaps[1].holds,
            Some(Contents::Uniform {
                byte: 0xff,
                len: contents::PROBE_LEN
            })
        );

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// An image within a sector of `u64::MAX` would wrap the padded byte count.
    ///
    /// The padding is a figure the plan reports, and a wrapped one would be false. A
    /// file is never that large, so only a direct library caller can hit this. The
    /// check is the one `dump` makes, so the plan is no weaker than the dump.
    #[test]
    fn a_plan_whose_padded_byte_count_cannot_be_counted_is_refused() {
        // No device is asked: the check is arithmetic, ahead of any I/O.
        let table = Table::Absent;
        let flash = FlashInfo {
            size_bytes: FLASH_SECTORS * 512,
            sector_size: 512,
            chip_id: None,
        };

        let error = plan(
            0,
            u64::MAX,
            flash,
            Vec::new(),
            None,
            &table,
            ReadBack::PerWindow,
            ROCKUSB_CEILING,
        )
        .expect_err("padding u64::MAX to a whole sector overflows");
        assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");
    }

    /// The 32-bit ceiling is rockusb's, not the plan's.
    ///
    /// A block device is addressed by a `u64` byte offset, so a disk larger than 2
    /// TiB is bounded only by its own geometry. A plan that borrowed rockusb's
    /// ceiling would refuse the write, with a reason about a protocol that is not in
    /// use.
    #[test]
    fn a_backend_that_addresses_past_two_tebibytes_is_planned_past_it() {
        let table = Table::Absent;
        // 4 TB of 512-byte sectors: past 2^32 of them.
        let flash_sectors = 8_000_000_000u64;
        let flash = FlashInfo {
            size_bytes: flash_sectors * 512,
            sector_size: 512,
            chip_id: None,
        };
        let lba = 6_000_000_000u64;

        let plan_over_block = plan(
            lba,
            4096,
            flash.clone(),
            Vec::new(),
            None,
            &table,
            ReadBack::PerWindow,
            AddressCeiling {
                past_last: u64::MAX,
                why: "no sector address can name it",
            },
        )
        .expect("a block device addresses this sector, so the plan stands");
        assert_eq!(plan_over_block.lba, lba);

        let refused = plan(
            lba,
            4096,
            flash,
            Vec::new(),
            None,
            &table,
            ReadBack::PerWindow,
            ROCKUSB_CEILING,
        )
        .expect_err("rockusb cannot name this sector");
        let Error::InvalidRequest(why) = &refused else {
            panic!("{refused:?}");
        };
        assert!(why.contains("32-bit LBA"), "{why}");
    }

    /// A DFU board exposing `boot`, `rootfs` and a region it names without a length.
    fn a_board_of_dfu_regions(steps: Vec<Step>) -> FlashAgent<ScriptedTransport> {
        let region = |index, name: &str, blocks: Option<u64>| AltSetting {
            index,
            name: name.to_string(),
            size: blocks.map(|blocks| blocks * u64::from(DFU_XFER)),
        };
        FlashAgent::Dfu(crate::agent::DfuAgent::new(
            ScriptedTransport::new(steps),
            DFU_IFACE,
            crate::testing::dfu_functional(DFU_XFER, 0x07),
            vec![
                region(0, "boot", Some(4)),
                region(1, "rootfs", Some(2)),
                region(2, "flash", None),
            ],
        ))
    }

    /// The DFU agent packs an alt-setting index into an LBA's high bits, so every
    /// partition past the first is addressed above 2^40, far past the sum of the
    /// regions' sizes. Each is bounded by its own region, and what it holds is read
    /// from its own start.
    #[test]
    fn a_dfu_region_past_the_first_is_planned_and_bounded_by_its_own_length() {
        let steps = vec![
            crate::testing::dfu_set_interface(DFU_IFACE, 1),
            crate::testing::dfu_ok(DFU_IFACE, dfu::State::DfuIdle),
            crate::testing::dfu_in(
                dfu::upload(DFU_IFACE, 0, DFU_XFER),
                vec![0x5a; DFU_XFER as usize],
            ),
            crate::testing::dfu_in(
                dfu::upload(DFU_IFACE, 1, DFU_XFER),
                vec![0x5a; DFU_XFER as usize],
            ),
        ];
        let mut agent = a_board_of_dfu_regions(steps);

        let plan = pollster::block_on(plan_write_partition(
            &mut agent,
            "rootfs",
            2 * u64::from(DFU_XFER),
            None,
        ))
        .expect("the image fills the region");
        assert_eq!(plan.lba, crate::codec::dfu_alt::alt_base_lba(1));
        let Touches::Partitions(overlaps) = &plan.touches else {
            panic!("the board names its regions: {:?}", plan.touches);
        };
        assert_eq!(overlaps.len(), 1);
        assert!(overlaps[0].is_whole());
        assert_eq!(
            overlaps[0].holds,
            Some(Contents::Uniform {
                byte: 0x5a,
                len: 2 * usize::from(DFU_XFER)
            }),
            "what the region holds is read"
        );

        // One byte more does not fit, though the board's regions hold it together.
        let error = pollster::block_on(plan_write_partition(
            &mut agent,
            "rootfs",
            2 * u64::from(DFU_XFER) + 1,
            None,
        ))
        .expect_err("longer than the region");
        assert!(
            error.to_string().contains("overrun the end of 'rootfs'"),
            "{error}"
        );

        let FlashAgent::Dfu(agent) = &agent else {
            unreachable!("the test built a DFU agent")
        };
        agent.transport().assert_drained();
    }

    /// A region the board names without its length is refused for that, and not as a
    /// partition of no sectors.
    #[test]
    fn a_dfu_region_of_unknown_length_is_refused_for_that() {
        let mut agent = a_board_of_dfu_regions(Vec::new());
        let error = pollster::block_on(plan_write_partition(&mut agent, "flash", 64, None))
            .expect_err("nothing can say whether the image fits");
        assert!(
            error.to_string().contains("without saying how long it is"),
            "{error}"
        );
    }

    /// The gate asks the backend's own refusal whatever SoC was named. A DFU device
    /// that cannot be read back is refused before a confirmation, with the words the
    /// write would refuse in.
    #[test]
    fn a_dfu_device_that_cannot_be_read_back_is_refused_with_a_soc_named_too() {
        let agent = dfu_board(4, 0x01, Vec::new()); // DNLOAD, and no UPLOAD
        let mut plan = plan_at(0, 64);
        plan.agent = agent.id();
        plan.soc = Some(Soc::parse("rk3576").expect("pinned"));
        let refused = plan_refusal(&agent, &plan).expect("nothing could be read back");
        assert!(
            refused.to_string().contains("cannot read back"),
            "{refused}"
        );
    }

    /// A plan is refused by every agent but the one it was made over, even one whose
    /// board answers every question the same way.
    #[test]
    fn a_plan_is_refused_over_another_agent() {
        let one = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(Vec::new())));
        let mut other = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(Vec::new())));
        let mut plan = plan_at(64, 512);
        plan.agent = one.id();
        plan.soc = Some(Soc::parse("rk3576").expect("pinned"));
        assert!(plan_refusal(&one, &plan).is_none(), "the gate passes");
        let refused = plan_refusal(&other, &plan).expect("another agent");
        assert!(
            refused.to_string().contains("another connection"),
            "{refused}"
        );

        let image = vec![0x5a; 512];
        let error = pollster::block_on(flash(
            &mut other,
            plan.confirm(),
            &mut SyncReader::new(image.as_slice()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("and nothing is sent");
        assert!(error.to_string().contains("another connection"), "{error}");
    }

    /// A clone handed its two boards the wrong way round is refused, though both are
    /// the same SoC and give the same answers.
    #[test]
    fn a_clone_with_its_ends_swapped_is_refused() {
        let soc = Soc::parse("rk3588").expect("pinned");
        let mut source = scripted_info(1);
        source.extend(scripted_chip_version_of(3, &RK3588_CHIP_VERSION));
        source.extend(scripted_storage_medium(4));
        let mut destination = source.clone();
        destination.extend(scripted_no_table(5));
        let mut src = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(source)));
        let mut dst = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(destination)));

        let plan = pollster::block_on(plan_clone(&mut src, &mut dst, Some(soc))).expect("a plan");
        assert!(clone_refusal(&dst, &plan).is_none());
        let error = pollster::block_on(clone(
            &mut dst,
            &mut src,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the board to copy would be overwritten");
        assert!(error.to_string().contains("another connection"), "{error}");
        for agent in [&src, &dst] {
            let FlashAgent::Rockusb(agent) = agent else {
                unreachable!("the test built Rockusb agents")
            };
            agent.transport().assert_drained();
        }
    }

    /// A clone's source whose digits are an RK3576's, and whose other bytes are not
    /// the pinned ones, still stops serving reads at sector 65536.
    #[test]
    fn the_read_limit_follows_the_digits_of_the_reply() {
        let mut other_tail = CHIP_VERSION;
        other_tail[14] = 0xef;
        assert!(read_limit_refusal(&other_tail, "a read", 65535, 2, true).is_some());
        assert!(read_limit_refusal(&other_tail, "a read", 65535, 1, true).is_none());
        assert!(read_limit_refusal(&RK3588_CHIP_VERSION, "a read", 65535, 2, true).is_none());
        assert!(read_limit_refusal(&[], "a read", 65535, 2, true).is_none());
    }

    /// A write that runs out of a partition into a gap says so, and so does one that
    /// runs across a gap into the next partition.
    #[test]
    fn a_write_that_runs_out_of_its_partition_into_a_gap_names_the_gap() {
        let entries = vec![
            gpt_entry(16384, 24575, "uboot"),
            gpt_entry(32768, 40959, "boot"),
        ];
        let mut steps = scripted_plan_with_gpt(1, &entries);
        let (reads, next) = scripted_holdings(7, 16384, &partition_head(b""));
        steps.extend(reads);
        steps.extend(scripted_holdings(next, 32768, &partition_head(b"")).0);
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let plan =
            pollster::block_on(plan_write(&mut agent, 16384, 40_000 * 512, None)).expect("a plan");
        let described: Vec<String> = plan
            .unpartitioned
            .iter()
            .map(Unpartitioned::describe)
            .collect();
        assert_eq!(
            described,
            [
                "sectors 24576-32767 lie outside every partition",
                "sectors 40960-56383 lie outside every partition",
            ]
        );
    }

    /// A table whose last partition claims every sector there is does not overflow
    /// the reading of a FIT inside it.
    #[test]
    fn a_partition_that_claims_every_sector_is_still_planned() {
        let entries = vec![gpt_entry(64, u64::MAX, "loader")];
        let mut steps = scripted_plan_with_gpt(1, &entries);
        let (reads, next) = scripted_holdings(7, 64, &partition_head(b"RKNS"));
        steps.extend(reads);
        steps.extend(scripted_holdings(next, ROCKCHIP_UBOOT_SECTOR, &partition_head(b"")).0);
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));
        let plan =
            pollster::block_on(plan_write(&mut agent, 64, 20_000 * 512, None)).expect("a plan");
        assert_eq!(plan.fit, None);
        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A device with no table is planned for against its geometry alone.
    ///
    /// The plan says the table is missing, rather than showing an empty list of
    /// partitions. An empty list would read as "this write touches nothing", on a
    /// board where the write can touch everything.
    #[test]
    fn a_plan_on_a_device_with_no_table_says_there_is_no_table() {
        let mut agent =
            FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(scripted_plan(1))));

        let plan = pollster::block_on(plan_write(&mut agent, 64, 4096, None)).expect("a plan");
        assert_eq!(plan.touches, Touches::NoTable);
        assert_eq!(plan.lba, 64, "and the write is planned all the same");
    }

    /// A damaged table does not refuse the write.
    ///
    /// Writing a fresh table is how a damaged one is repaired. A refusal here would
    /// leave the tool able to diagnose the damage and unable to repair it. The plan
    /// says the map is missing instead, and the person decides.
    #[test]
    fn a_plan_on_a_device_whose_table_is_damaged_says_so_and_plans_the_write_anyway() {
        let mut steps = scripted_info(1);
        steps.extend(scripted_chip_version(3));
        steps.extend(scripted_storage_medium(4)); // the medium

        // A GPT whose signature is intact and whose CRC is not: damage, and not
        // absence.
        let (mut header, _) = crate::testing::gpt_table(&[gpt_entry(16384, 24575, "uboot")]);
        header[0x28] ^= 0xff;
        steps.extend(scripted_read(5, crate::codec::gpt::HEADER_LBA, header));
        // The damaged primary sends the read to the backup in the last sector,
        // which here is blank -- so the backup does not save it and the table
        // stays unreadable, which is what this test is about.
        steps.extend(scripted_read(6, FLASH_SECTORS - 1, vec![0u8; 512]));

        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let plan = pollster::block_on(plan_write(&mut agent, 0, 4096, None))
            .expect("a broken table does not stop a write; it is how one gets fixed");

        let Touches::UnreadableTable { format, detail } = &plan.touches else {
            panic!("the table is damaged: {:?}", plan.touches);
        };
        assert_eq!(*format, "GPT");
        assert!(detail.contains("CRC"), "{detail}");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A write aimed by name takes its range from the device's own table, so there
    /// is no LBA for anybody to get wrong.
    #[test]
    fn a_write_into_a_named_partition_takes_its_range_from_the_device() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_plan_reading(&[(24576, partition_head(b""))]),
        )));

        let plan = pollster::block_on(plan_write_partition(&mut agent, "trust", 4096, None))
            .expect("the device has a `trust`");

        assert_eq!(plan.lba, 24576, "where the device says `trust` begins");
        assert_eq!(plan.sectors, 8);

        let Touches::Partitions(overlaps) = &plan.touches else {
            panic!("the device has a table");
        };
        assert_eq!(overlaps.len(), 1);
        assert_eq!(overlaps[0].name, "trust");
        assert!(!overlaps[0].is_whole(), "8 sectors of its 8192");
    }

    /// Naming a partition lets the plan refuse an image too big for it.
    ///
    /// Such an image would run past the end of the partition and into whatever
    /// follows it. A raw LBA cannot catch that, because it does not say where the
    /// partition ends. The image is refused, not truncated. An image that does not
    /// fit is the wrong image or the wrong partition. Writing as much as fits would
    /// leave a board broken in a way that is harder to find.
    #[test]
    fn an_image_too_big_for_the_partition_it_names_is_refused() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_plan_with_gpt(1, &a_boards_partitions()),
        )));

        // `uboot` is 8192 sectors. This is one sector more.
        let error = pollster::block_on(plan_write_partition(&mut agent, "uboot", 8193 * 512, None))
            .expect_err("it does not fit in `uboot`");

        assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");
        assert!(error.to_string().contains("uboot"), "{error}");

        // And exactly filling it is not too big: the refusal is a bound, not a
        // blanket.
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_plan_reading(&[(16384, partition_head(b""))]),
        )));
        pollster::block_on(plan_write_partition(&mut agent, "uboot", 8192 * 512, None))
            .expect("an image that exactly fills the partition fits it");
    }

    /// A name that matches no partition is refused, and the error lists the names
    /// the device does have.
    ///
    /// A person can then correct the name without searching for it.
    #[test]
    fn a_name_that_names_no_partition_is_refused_and_the_real_names_are_offered() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_plan_with_gpt(1, &a_boards_partitions()),
        )));

        let error = pollster::block_on(plan_write_partition(&mut agent, "rootfs", 4096, None))
            .expect_err("this board has no `rootfs`");

        let Error::NoSuchPartition { wanted, available } = &error else {
            panic!("a name that names nothing: {error:?}");
        };
        assert_eq!(wanted, "rootfs");
        assert_eq!(available, &["uboot", "trust", "boot"]);
    }

    /// Naming a partition on a device that has no table asks for a place that cannot
    /// be found.
    ///
    /// Unlike a plan against a raw LBA, which goes ahead, this plan is refused.
    #[test]
    fn naming_a_partition_on_a_device_with_no_table_is_refused() {
        let mut agent =
            FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(scripted_plan(1))));

        let error = pollster::block_on(plan_write_partition(&mut agent, "boot", 4096, None))
            .expect_err("there is no table to find a `boot` in");
        assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");
    }

    /// `partitions` reports the table, and reports a missing table as an absence,
    /// not as a failure.
    ///
    /// A board holding a raw image has no table and is not broken.
    #[test]
    fn partitions_reports_the_table_and_reports_no_table_as_no_table() {
        let mut steps = scripted_info(1);
        steps.extend(scripted_gpt(3, &a_boards_partitions()));
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let table = pollster::block_on(partitions(&mut agent))
            .expect("nothing failed")
            .expect("the device has a table");
        assert_eq!(table.names(), ["uboot", "trust", "boot"]);

        let mut steps = scripted_info(1);
        steps.extend(scripted_no_table(3));
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        assert!(
            pollster::block_on(partitions(&mut agent))
                .expect("nothing failed")
                .is_none()
        );
    }

    /// A clone overwrites the whole of the destination, so its plan names every
    /// partition on the board, whole.
    ///
    /// The largest possible write gets the same account as any other.
    #[test]
    fn a_clone_plan_says_it_would_destroy_every_partition_on_the_destination() {
        let mut src = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            [
                scripted_info_of(1, FLASH_SECTORS as u32),
                scripted_chip_version(3),
                scripted_storage_medium(4),
            ]
            .concat(),
        )));
        // The clone begins at sector 0, outside every partition, so the plan reads
        // the front of the disk last. It reads as zeros, which names nothing.
        let mut dst = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_plan_reading(&[
                (16384, partition_head(b"")),
                (24576, partition_head(b"")),
                (32768, partition_head(b"ANDROID!")),
                (0, partition_head(b"")),
            ]),
        )));

        let plan = pollster::block_on(plan_clone(&mut src, &mut dst, None)).expect("a plan");
        assert_eq!(
            plan.destination.unpartitioned[0].describe(),
            "sectors 0-16383 lie outside every partition"
        );

        let Touches::Partitions(overlaps) = &plan.destination.touches else {
            panic!("the destination has a table");
        };
        assert_eq!(overlaps.len(), 3);
        assert!(
            overlaps.iter().all(Overlap::is_whole),
            "all of all of them: {overlaps:?}"
        );
        assert_eq!(
            overlaps[2].holds,
            Some(Contents::Format(Format::AndroidBoot(Some(0)))),
            "every partition is read, the last as much as the first"
        );
    }

    /// A write into the bootloader region of a Rockchip board names the ID block it
    /// replaces. The stretch runs from the write's first sector, and the plan reads
    /// it there.
    #[test]
    fn a_write_that_begins_outside_every_partition_names_the_bootloader_there() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_plan_reading(&[(64, partition_head(b"RKNS"))]),
        )));

        // 8000 sectors at sector 64, all of them before `uboot` at 16384.
        let plan =
            pollster::block_on(plan_write(&mut agent, 64, 8000 * 512, None)).expect("a plan");

        assert_eq!(plan.touches, Touches::Partitions(Vec::new()));
        let [stretch] = plan.unpartitioned.as_slice() else {
            panic!("one stretch: {:?}", plan.unpartitioned);
        };
        assert_eq!((stretch.first_lba, stretch.sectors), (64, 8000));
        assert_eq!(
            stretch.holds,
            Some(Held {
                lba: 64,
                format: Format::RockchipIdBlock
            })
        );
        assert_eq!(
            stretch.describe(),
            "sectors 64-8063 lie outside every partition, and hold a Rockchip ID block (RKNS)"
        );

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A write that runs from the bootloader region into a partition is reported
    /// in both halves. The stretch outside every partition ends where `uboot`
    /// begins, and `uboot` is read as any partition is.
    #[test]
    fn a_write_from_the_bootloader_region_into_a_partition_reports_both() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_plan_reading(&[
                (16384, partition_head(&[0xd0, 0x0d, 0xfe, 0xed])),
                (64, partition_head(b"RKNS")),
            ]),
        )));

        let plan =
            pollster::block_on(plan_write(&mut agent, 64, 16384 * 512, None)).expect("a plan");

        let Touches::Partitions(overlaps) = &plan.touches else {
            panic!("the device has a table: {:?}", plan.touches);
        };
        assert_eq!(overlaps.len(), 1);
        assert_eq!(overlaps[0].name, "uboot");
        assert_eq!(overlaps[0].covered, 64);
        assert_eq!(plan.unpartitioned.len(), 1, "{:?}", plan.unpartitioned);
        assert_eq!(
            plan.unpartitioned[0].sectors,
            16384 - 64,
            "the stretch stops where uboot begins"
        );

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// An Allwinner card, end to end: its MBR names partition 1 at sector 2048,
    /// and a write at sector 16 lands on the boot0 there.
    #[test]
    fn a_write_over_an_allwinner_boot0_names_it_and_its_checksum() {
        let sector_zero = crate::testing::mbr_sector(&[
            crate::testing::mbr_entry(0x80, 0x0c, 2048, 100_000),
            crate::testing::mbr_entry(0x00, 0x83, 102_048, 1_000_000),
        ]);
        let mut boot0 = crate::testing::allwinner_boot0(24 * 1024);
        boot0.resize(contents::PROBE_LEN, 0);

        // The geometry, the loader, no GPT, the parameter search with the MBR in
        // its probe of sector 0, and then the boot0 the write begins on.
        let mut steps = scripted_info(1);
        steps.extend(scripted_chip_version(3));
        steps.extend(scripted_storage_medium(4)); // the medium
        steps.extend(scripted_read(5, gpt::HEADER_LBA, vec![0u8; 512]));
        for (index, location) in rkparam::LOCATIONS.iter().enumerate() {
            let body = match location.lba {
                0 => sector_zero.clone(),
                _ => vec![0u8; 512],
            };
            steps.extend(scripted_read(6 + index as u32, location.lba, body));
        }
        steps.extend(scripted_holdings(15, 16, &boot0).0);
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let plan =
            pollster::block_on(plan_write(&mut agent, 16, 1008 * 512, None)).expect("a plan");

        assert_eq!(plan.touches, Touches::Partitions(Vec::new()));
        assert_eq!(
            plan.unpartitioned[0].describe(),
            "sectors 16-1023 lie outside every partition, and hold an Allwinner boot0 \
             (eGON.BT0, checksum intact)"
        );

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// `total_bytes` is what `Progress::Started` announces, and what a caller
    /// renders a percentage against.
    ///
    /// A sector count whose byte count does not fit in a `u64` is refused. Wrapping
    /// it would make every later progress event false.
    #[test]
    fn a_dump_whose_byte_count_cannot_be_counted_is_refused_before_any_io() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(vec![])));
        let mut events = Vec::new();

        let error = pollster::block_on(dump(
            &mut agent,
            0,
            u64::MAX, // at 512 bytes a sector, this wraps
            &mut SyncWriter::new(Vec::new()),
            &mut |event| events.push(event),
            &Cancel::new(),
        ))
        .expect_err("more bytes than a byte count holds");

        assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");
        assert!(
            events.is_empty(),
            "no total is announced when the total is the thing that is wrong"
        );
    }

    /// A board with a damaged primary and an intact backup, and the reads a repair
    /// plan makes to establish that.
    ///
    /// The reads are the geometry, the loader's two answers, the damaged primary, the
    /// backup, and sector 0, which holds its protective MBR.
    /// Then come the sectors the rebuilt primary would overwrite, which hold no
    /// bootloader, and the disk's first two sectors, where a JH7110 eMMC keeps its
    /// boot ROM's fix-up. This board's carry none. It returns the steps and the
    /// backup bytes a repair rebuilds from. A test computes from them the exact
    /// primary the write is expected to lay down.
    fn scripted_repairable(entries: &[Vec<u8>]) -> (Vec<Step>, Vec<u8>, Vec<u8>, u64) {
        let (mut primary, _) = crate::testing::gpt_table(entries);
        primary[0x28] ^= 0xff; // the primary's own header CRC no longer holds

        let backup_lba = FLASH_SECTORS - 1;
        let backup_array_lba = backup_lba - 1;
        let (backup_header, backup_array) =
            crate::testing::gpt_copy(entries, backup_lba, backup_array_lba);
        let backup_array_sector = crate::testing::sector(&backup_array);

        let mut steps = scripted_info(1); // 1, 2
        steps.extend(scripted_chip_version(3)); // 3
        steps.extend(scripted_storage_medium(4)); // the medium
        steps.extend(scripted_read(5, crate::codec::gpt::HEADER_LBA, primary));
        steps.extend(scripted_read(6, backup_lba, backup_header.clone()));
        steps.extend(scripted_read(
            7,
            backup_array_lba,
            backup_array_sector.clone(),
        ));
        steps.extend(scripted_protective_mbr(8)); // sector 0 is as it should be
        // The sectors from 1, where the rebuilt primary lands, read as far as a
        // probe reaches for a bootloader before the repair is planned (9-13).
        let (scan, next) = crate::testing::scripted_holdings(9, 1, &vec![0u8; contents::PROBE_LEN]);
        steps.extend(scan);
        steps.extend(scripted_read(next, 0, vec![0u8; 1024])); // the disk's front (14)

        (steps, backup_header, backup_array_sector, backup_lba)
    }

    /// The plan reads the device and reports the repair it would make.
    ///
    /// It names the copy it rewrites, the copy it rebuilds from, and the partitions
    /// it restores. The partitions are the backup's, and a person recognizes the
    /// table by them.
    #[test]
    fn a_repair_plan_reports_the_copy_it_would_rewrite_and_what_it_restores() {
        let entries = a_boards_partitions();
        let (steps, ..) = scripted_repairable(&entries);
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let soc = Soc::parse("rk3576").expect("pinned");
        let plan = pollster::block_on(plan_repair_table(&mut agent, Some(soc))).expect("a plan");

        assert_eq!(plan.format, TableFormat::Gpt);
        assert!(matches!(plan.action, TableAction::Repair { .. }));
        assert_eq!(
            plan.partitions
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["uboot", "trust", "boot"]
        );
        assert_eq!(plan.segments.len(), 1, "a GPT repair is one segment");
        assert_eq!(plan.segments[0].lba, crate::codec::gpt::HEADER_LBA);
        // The segment is whole sectors -- a header and its array.
        assert_eq!(plan.segments[0].bytes.len() % 512, 0);
        // And the gate has what it needs: the loader answered as the SoC named.
        assert!(segmented_refusal(&agent, &plan).is_none());

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// The repair, end to end: plan, confirm, and the rebuilt primary is written at
    /// sector 1 and read back before the call returns.
    ///
    /// The scripted write asserts the exact bytes. This pins that a repair puts the
    /// primary the codec rebuilt on the flash, and reads it back as every write
    /// does.
    #[test]
    fn a_repair_writes_the_rebuilt_primary_and_reads_it_back() {
        let entries = a_boards_partitions();
        let (mut steps, backup_header, backup_array, backup_lba) = scripted_repairable(&entries);

        // The very bytes the codec will rebuild, so the scripted write and its
        // read-back assert them. The plan's tags run to 14. `write_table` re-asks
        // the loader (15), then writes (16) and reads it back (17).
        let rebuilt = crate::codec::gpt::rebuild_primary_from_backup(
            &backup_header,
            &backup_array,
            backup_lba,
            512,
        )
        .expect("a well-formed backup")
        .bytes;

        steps.extend(scripted_chip_version(15));
        steps.extend(scripted_write(16, 1, rebuilt.clone()));
        steps.extend(scripted_read(17, 1, rebuilt.clone()));
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let soc = Soc::parse("rk3576").expect("pinned");
        let plan = pollster::block_on(plan_repair_table(&mut agent, Some(soc))).expect("a plan");
        assert_eq!(plan.segments[0].bytes.len(), rebuilt.len());

        pollster::block_on(write_table(
            &mut agent,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the loader is the one the repair was planned for");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A device whose copies both pass validation and agree has nothing to repair.
    ///
    /// The plan says so, rather than rewriting a table that was already good. Both
    /// copies are read, the backup included, because a repair looks for a stale
    /// backup as well as a damaged primary.
    #[test]
    fn repairing_a_healthy_table_is_refused_with_nothing_to_do() {
        let entries = a_boards_partitions();
        let backup_lba = FLASH_SECTORS - 1;
        let backup_array_lba = backup_lba - 1;
        let (backup_header, backup_array) =
            crate::testing::gpt_copy(&entries, backup_lba, backup_array_lba);

        let mut steps = scripted_info(1);
        steps.extend(scripted_chip_version(3));
        steps.extend(scripted_storage_medium(4)); // the medium
        steps.extend(scripted_gpt(5, &entries)); // a healthy primary: header, then array
        steps.extend(scripted_read(7, backup_lba, backup_header)); // and an agreeing backup
        steps.extend(scripted_read(
            8,
            backup_array_lba,
            crate::testing::sector(&backup_array),
        ));
        steps.extend(scripted_protective_mbr(9)); // and sector 0 as it should be
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let soc = Soc::parse("rk3576").expect("pinned");
        let error = pollster::block_on(plan_repair_table(&mut agent, Some(soc)))
            .expect_err("both copies are intact and agree");
        assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// The repair in the other direction, end to end.
    ///
    /// A healthy primary with an absent backup rewrites the *backup* from the
    /// primary. The write lands at the end of the disk, not at sector 1, and is
    /// read back like any other. The scripted write asserts the exact bytes, so
    /// this pins that a backup repair puts the codec's rebuilt backup where the
    /// backup goes.
    #[test]
    fn a_backup_repair_writes_the_rebuilt_backup_at_the_end_and_reads_it_back() {
        let entries = a_boards_partitions();
        let (primary_header, primary_array) = crate::testing::gpt_table(&entries);
        let backup_lba = FLASH_SECTORS - 1;
        let backup_array_lba = backup_lba - 1;

        let rebuilt = crate::codec::gpt::rebuild_backup_from_primary(
            &primary_header,
            &primary_array,
            FLASH_SECTORS,
            512,
        )
        .expect("a well-formed primary")
        .bytes;

        // Plan reads: info (1, 2), loader (3), medium (4), healthy primary (5, 6),
        // absent backup (7), sector 0 (8). Then write_table re-asks the loader (9)
        // and writes (10) and reads back (11) at the backup's own sector.
        //
        // The board is an RK3588, whose loader serves reads at the end of the
        // disk. An RK3576's would not, and its plan is refused, as
        // `an_rk3576_table_write_past_the_read_limit_is_refused` pins.
        let mut steps = scripted_info(1);
        steps.extend(scripted_chip_version_of(3, &RK3588_CHIP_VERSION));
        steps.extend(scripted_storage_medium(4)); // the medium
        steps.extend(scripted_gpt(5, &entries));
        steps.extend(scripted_read(7, backup_lba, vec![0u8; 512])); // backup absent
        steps.extend(scripted_protective_mbr(8));
        steps.extend(scripted_chip_version_of(9, &RK3588_CHIP_VERSION));
        steps.extend(scripted_write(10, backup_array_lba, rebuilt.clone()));
        steps.extend(scripted_read(11, backup_array_lba, rebuilt.clone()));
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let soc = Soc::parse("rk3588").expect("pinned");
        let plan = pollster::block_on(plan_repair_table(&mut agent, Some(soc))).expect("a plan");
        assert_eq!(
            plan.segments[0].lba, backup_array_lba,
            "the backup lands at the end of the disk, not sector 1"
        );
        assert!(
            plan.segments[0].what.contains("backup"),
            "the plan names the backup as the copy rewritten: {}",
            plan.segments[0].what
        );

        pollster::block_on(write_table(
            &mut agent,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the loader is the one the repair was planned for");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A repair is a write, so it is gated like one.
    ///
    /// A plan that named no SoC is refused by `write_table` with the same answer a
    /// front-end is shown, and nothing is written. The plan's reads drain the
    /// script, and the write's commands never begin.
    #[test]
    fn a_repair_that_named_no_soc_refuses_having_written_nothing() {
        let entries = a_boards_partitions();
        let (steps, ..) = scripted_repairable(&entries);
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let plan = pollster::block_on(plan_repair_table(&mut agent, None)).expect("a plan");
        let shown = write_refusal(&agent, plan.soc).expect("no SoC named is a refusal");

        let error = pollster::block_on(write_table(
            &mut agent,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("a repair with no SoC named refuses like any other write");
        assert!(
            matches!(&error, Error::InvalidRequest(why) if why == &shown),
            "{error:?}"
        );

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A repair also refuses a loader that answers as a different SoC than the plan
    /// named.
    ///
    /// The wrong loader writes a GPT to the wrong offsets as readily as anything
    /// else. `reverify_loader_soc` asks again before the first byte, so nothing is
    /// written.
    #[test]
    fn a_repair_refuses_a_loader_that_answers_as_a_different_soc() {
        let entries = a_boards_partitions();
        let (mut steps, ..) = scripted_repairable(&entries);
        // The re-ask before the write answers as an RK3588, not the RK3576 the
        // plan named. It is command 15, and the write never reaches command 16.
        let rk3588 = [0x38, 0x38, 0x35, 0x33, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        steps.extend(scripted_chip_version_of(15, &rk3588));
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let soc = Soc::parse("rk3576").expect("pinned");
        let plan = pollster::block_on(plan_repair_table(&mut agent, Some(soc))).expect("a plan");

        let error = pollster::block_on(write_table(
            &mut agent,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the loader is not the one the repair was planned for");
        assert!(matches!(error, Error::LoaderMismatch { .. }), "{error:?}");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    // ---- A FIT inside a Rockchip boot partition ----

    /// The sector edk2-rk3576 keeps the board's saved UEFI settings at.
    const NVDATA_LBA: u64 = 43648;

    /// A FIT whose `nvdata` image begins at [`NVDATA_LBA`] when the FIT sits at
    /// sector 16384, as edk2-rk3576 lays it out, padded to a probe's length.
    fn an_edk2_fit() -> Vec<u8> {
        use crate::codec::fit::testing::{External, fit};
        let images = |nvdata: u32| {
            fit(&[
                External {
                    name: "uboot",
                    offset: 0,
                    size: 0x10_0000,
                },
                External {
                    name: "nvdata",
                    offset: nvdata,
                    size: 192 * 1024,
                },
            ])
        };
        // The offset counts from the end of the tree, and the tree's length does
        // not depend on the offset's value, so the first build gives the base.
        let base = (images(0).len() as u64 + 3) & !3;
        let nvdata = (NVDATA_LBA - ROCKCHIP_UBOOT_SECTOR) * 512 - base;
        let mut bytes = images(nvdata as u32);
        bytes.resize(contents::PROBE_LEN, 0);
        bytes
    }

    /// The plan reads of an edk2-rk3576 eMMC: one `firmware` partition from sector
    /// 64 holding the ID block, and the FIT at 16384 inside it.
    fn scripted_edk2_plan() -> Vec<Step> {
        let mut steps = scripted_plan_with_gpt(
            1,
            &[
                gpt_entry(64, 131071, "firmware"),
                gpt_entry(131072, 1_000_000, "data"),
            ],
        );
        let (head, tag) = scripted_holdings(7, 64, &partition_head(b"RKNS"));
        steps.extend(head);
        let (fit, _) = scripted_holdings(tag, ROCKCHIP_UBOOT_SECTOR, &an_edk2_fit());
        steps.extend(fit);
        steps
    }

    /// A firmware write that stops where `nvdata` begins says the settings stay,
    /// and names the FIT's images.
    #[test]
    fn a_write_that_stops_before_nvdata_says_the_settings_stay() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_edk2_plan(),
        )));
        let soc = Soc::parse("rk3576").expect("pinned");

        let plan = pollster::block_on(plan_write(
            &mut agent,
            64,
            (NVDATA_LBA - 64) * 512,
            Some(soc),
        ))
        .expect("a plan");
        let found = plan.fit.as_ref().expect("the FIT at 16384 was read");
        assert_eq!(found.lba, ROCKCHIP_UBOOT_SECTOR);

        let said = plan.describe_fit().expect("sentences").join(" ");
        assert!(said.contains("Its images are `uboot`, `nvdata`."), "{said}");
        assert!(said.contains("ends at sector 43647"), "{said}");
        assert!(said.contains("sectors 43648-44031"), "{said}");
        assert!(said.contains("The settings stay."), "{said}");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A write over the whole firmware partition covers `nvdata`, and the plan
    /// says the settings are replaced.
    #[test]
    fn a_write_over_nvdata_says_the_settings_are_replaced() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(
            scripted_edk2_plan(),
        )));

        let plan = pollster::block_on(plan_write(&mut agent, 64, (131072 - 64) * 512, None))
            .expect("a plan");
        let said = plan.describe_fit().expect("sentences").join(" ");
        assert!(said.contains("covers the FIT's `nvdata` image"), "{said}");
        assert!(said.contains("replaced"), "{said}");
    }

    // ---- Switching the loader's storage medium ----

    /// A switch sends the medium's index as the command's subcode, then asks which
    /// medium the loader addresses, and returns the answer that confirms it.
    #[test]
    fn a_switch_of_storage_is_confirmed_by_asking_again() {
        let steps = [
            crate::testing::scripted_switch_storage(1, 2),
            crate::testing::scripted_storage_medium_of(2, &[0x04, 0, 0, 0]),
        ]
        .concat();
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let answered = pollster::block_on(switch_storage(&mut agent, rockusb::StorageMedium::Sd0))
            .expect("the loader confirms the SD card");
        assert_eq!(answered, rockusb::StorageMedium::Sd0);
        assert_eq!(
            agent.known_medium(),
            KnownMedium::Known(rockusb::StorageMedium::Sd0)
        );

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A loader that answers with another medium after the switch has not switched,
    /// and the error names both. One that refuses the question leaves the medium
    /// unknown, and the error says so.
    #[test]
    fn a_switch_the_loader_does_not_confirm_is_an_error_naming_the_answer() {
        let steps = [
            crate::testing::scripted_switch_storage(1, 2),
            scripted_storage_medium(2), // still eMMC
        ]
        .concat();
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));
        let error = pollster::block_on(switch_storage(&mut agent, rockusb::StorageMedium::Sd0))
            .expect_err("the loader still addresses its eMMC");
        assert!(
            matches!(
                error,
                Error::StorageNotSwitched {
                    asked: rockusb::StorageMedium::Sd0,
                    answered: Some(rockusb::StorageMedium::Emmc),
                }
            ),
            "{error:?}"
        );

        let steps = [
            crate::testing::scripted_switch_storage(1, 2),
            crate::testing::scripted_storage_medium_refused(2),
        ]
        .concat();
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));
        let error = pollster::block_on(switch_storage(&mut agent, rockusb::StorageMedium::Sd0))
            .expect_err("nothing confirms the switch");
        assert!(
            matches!(error, Error::StorageNotSwitched { answered: None, .. }),
            "{error:?}"
        );
        assert_eq!(agent.known_medium(), KnownMedium::Unconfirmed);
        assert!(error.to_string().contains("unknown"));
    }

    /// A plan made against one medium is refused once the loader is switched to
    /// another, by the refusal a front-end asks and by the write itself. A plan
    /// made after the switch names the new medium and passes.
    #[test]
    fn a_plan_made_before_a_switch_is_refused_after_it() {
        let mut steps = scripted_plan(1); // the medium: eMMC
        steps.extend(crate::testing::scripted_switch_storage(16, 2));
        steps.extend(crate::testing::scripted_storage_medium_of(
            17,
            &[0x04, 0, 0, 0],
        ));
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));
        let soc = Soc::parse("rk3576").expect("pinned");

        let plan = pollster::block_on(plan_write(&mut agent, 64, 512, Some(soc))).expect("a plan");
        assert_eq!(
            plan.medium,
            MediumAnswer::Answered(rockusb::StorageMedium::Emmc)
        );
        assert!(plan_refusal(&agent, &plan).is_none());

        pollster::block_on(switch_storage(&mut agent, rockusb::StorageMedium::Sd0))
            .expect("switched");
        let refused = plan_refusal(&agent, &plan).expect("the plan's sectors were the eMMC's");
        assert!(
            matches!(
                refused,
                Error::MediumChanged {
                    planned: rockusb::StorageMedium::Emmc,
                    now: Some(rockusb::StorageMedium::Sd0),
                }
            ),
            "{refused:?}"
        );

        let image = vec![0x5a; 512];
        let error = pollster::block_on(flash(
            &mut agent,
            plan.confirm(),
            &mut SyncReader::new(image.as_slice()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("refused before anything is written");
        assert!(matches!(error, Error::MediumChanged { .. }), "{error:?}");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A DFU board and a block device have no medium to switch.
    #[test]
    fn a_dfu_board_has_no_medium_to_switch() {
        let mut agent = dfu_board(1, 0, Vec::new());
        let error = pollster::block_on(switch_storage(&mut agent, rockusb::StorageMedium::Sd0))
            .expect_err("nothing to switch");
        assert!(matches!(error, Error::Unsupported(_)), "{error:?}");
        assert_eq!(agent.known_medium(), KnownMedium::NotAsked);
    }

    // ---- The read limit, and a read-back of constant fill ----

    /// An RK3576 plan whose range reaches sector 65536 is refused by the gate, and
    /// one whose last sector is 65535 is not.
    ///
    /// Every RK3576 loader measured answers a read at or past sector 65536 with
    /// constant fill, so nothing written there could be read back.
    #[test]
    fn an_rk3576_write_reaching_sector_65536_is_refused_at_the_plan() {
        let agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(Vec::new())));
        let soc = Some(Soc::parse("rk3576").expect("pinned"));

        let mut below = plan_at(65536 - 2048, 1 << 20);
        below.soc = soc;
        below.agent = agent.id();
        assert!(
            plan_refusal(&agent, &below).is_none(),
            "the last sector is 65535"
        );

        let mut reaching = plan_at(65536 - 2048, (1 << 20) + 1);
        reaching.soc = soc;
        reaching.agent = agent.id();
        let refused = plan_refusal(&agent, &reaching).expect("one sector past the limit");
        assert!(
            matches!(
                refused,
                Error::ReadLimit {
                    soc: "rk3576",
                    limit: 65536,
                    last: 65536,
                    read: false,
                    ..
                }
            ),
            "{refused:?}"
        );
        let said = refused.to_string();
        assert!(said.contains("this write runs to sector 65536"), "{said}");
        assert!(said.contains("mass-storage gadget"), "{said}");
        assert!(
            refused
                .hint()
                .is_some_and(|hint| hint.contains("below sector 65536"))
        );
    }

    /// The limit is the loader's, so an RK3588 loader, which serves reads across
    /// the whole medium, is not refused at the same range.
    #[test]
    fn an_rk3588_write_past_sector_65536_is_not_refused() {
        let agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(Vec::new())));
        let mut plan = plan_at(1 << 20, 1 << 20);
        plan.agent = agent.id();
        plan.chip_version = RK3588_CHIP_VERSION.to_vec();
        plan.soc = Some(Soc::parse("rk3588").expect("pinned"));
        assert!(plan_refusal(&agent, &plan).is_none());
    }

    /// `flash` enforces the refusal, through the same function, before it reads the
    /// image or sends a command.
    #[test]
    fn flash_refuses_an_rk3576_write_past_the_read_limit_with_nothing_sent() {
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(Vec::new())));
        let mut plan = plan_at(65536, 512);
        plan.agent = agent.id();
        plan.soc = Some(Soc::parse("rk3576").expect("pinned"));
        let image = vec![0x5a; 512];

        let error = pollster::block_on(flash(
            &mut agent,
            plan.confirm(),
            &mut SyncReader::new(image.as_slice()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("past the read limit");
        assert!(matches!(error, Error::ReadLimit { .. }), "{error:?}");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// An authored GPT on a large RK3576 disk puts its backup past the limit. The
    /// plan is made, and the gate refuses it naming the backup, before a byte is
    /// written.
    #[test]
    fn an_rk3576_table_write_past_the_read_limit_is_refused() {
        let layout = Layout::parse_native(
            "uboot 0x8000 0x2000 linux\nrootfs 0xa000 0x40000 linux\n",
            FLASH_SECTORS,
        )
        .unwrap();
        let mut steps = scripted_info(1);
        steps.extend(scripted_chip_version(3));
        steps.extend(scripted_storage_medium(4));
        steps.extend(scripted_no_table(5)); // the table the device has: none (5-15)
        let (scan, tag) = crate::testing::scripted_holdings(16, 0, &vec![0u8; contents::PROBE_LEN]);
        steps.extend(scan);
        steps.extend(scripted_read(tag, 0, vec![0u8; 1024]));
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));
        let soc = Soc::parse("rk3576").expect("pinned");

        let plan = pollster::block_on(plan_author_gpt(&mut agent, &layout, Some(soc)))
            .expect("the plan is made; the refusal is the gate's");
        let refused = segmented_refusal(&agent, &plan).expect("the backup is past 65536");
        let Error::ReadLimit { what, last, .. } = &refused else {
            panic!("{refused:?}");
        };
        assert!(what.contains("backup"), "{what}");
        assert_eq!(*last, FLASH_SECTORS - 1);

        let error = pollster::block_on(write_table(
            &mut agent,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("refused before the loader is asked again");
        assert!(matches!(error, Error::ReadLimit { .. }), "{error:?}");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A clone whose source answers as an RK3576 loader, and is larger than the
    /// limit, would copy the fill onto the destination. It is refused, whatever the
    /// destination is. A source that ends at the limit is not.
    #[test]
    fn a_clone_from_an_rk3576_source_past_the_read_limit_is_refused() {
        let rk3588 = |tag| {
            let mut steps = scripted_info(tag);
            steps.extend(scripted_chip_version_of(tag + 2, &RK3588_CHIP_VERSION));
            steps.extend(scripted_storage_medium(tag + 3));
            steps.extend(scripted_no_table(tag + 4));
            steps
        };
        let source = |sectors| {
            [
                scripted_info_of(1, sectors),
                scripted_chip_version(3),
                scripted_storage_medium(4),
            ]
            .concat()
        };
        let soc = Soc::parse("rk3588").expect("pinned");

        let mut src = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(source(65536))));
        let mut dst = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(rk3588(1))));
        let plan = pollster::block_on(plan_clone(&mut src, &mut dst, Some(soc))).expect("a plan");
        assert_eq!(plan.source_chip_version, CHIP_VERSION);
        assert!(
            clone_refusal(&dst, &plan).is_none(),
            "65536 sectors end at 65535"
        );

        let mut src = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(source(65537))));
        let mut dst = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(rk3588(1))));
        let plan = pollster::block_on(plan_clone(&mut src, &mut dst, Some(soc))).expect("a plan");
        let refused = clone_refusal(&dst, &plan).expect("the source reaches sector 65536");
        assert!(
            matches!(
                refused,
                Error::ReadLimit {
                    read: true,
                    last: 65536,
                    ..
                }
            ),
            "{refused:?}"
        );
        assert!(refused.to_string().contains("onto the destination"));

        let error = pollster::block_on(clone(
            &mut src,
            &mut dst,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("refused before either board is touched again");
        assert!(matches!(error, Error::ReadLimit { read: true, .. }));
        for agent in [&src, &dst] {
            let FlashAgent::Rockusb(agent) = agent else {
                unreachable!("the test built Rockusb agents")
            };
            agent.transport().assert_drained();
        }
    }

    /// A firmware run past the limit is refused by `firmware_refusal`, the gate
    /// both the front-ends and the write ask.
    #[test]
    fn an_rk3576_firmware_run_past_the_read_limit_is_refused() {
        let agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(Vec::new())));
        let mut plan = FirmwarePlan {
            what: FirmwareWrite::IdBlock,
            runs: vec![Run {
                what: "partition 'rootfs' from Image/rootfs.img".to_string(),
                lba: 0x10000,
                bytes: 512,
                sectors: 1,
                source: RunSource::Held(vec![0; 512]),
                touches: Touches::NoTable,
            }],
            partitions: Vec::new(),
            skipped: Vec::new(),
            boot_stage: None,
            boot_fixup: None,
            recovery: None,
            id_block_header: String::new(),
            id_block_images: Vec::new(),
            loader_chip: None,
            capability: LoaderCapability::NoLoader,
            flash: FlashInfo {
                size_bytes: FLASH_SECTORS * 512,
                sector_size: 512,
                chip_id: None,
            },
            medium: MediumAnswer::NotAsked,
            chip_version: CHIP_VERSION.to_vec(),
            soc: Some(Soc::parse("rk3576").expect("pinned")),
            read_back: ReadBack::PerWindow,
            agent: agent.id(),
        };
        let refused = firmware_refusal(&agent, &plan).expect("the run starts at 65536");
        assert!(
            matches!(&refused, Error::ReadLimit { what, .. } if what.contains("rootfs")),
            "{refused:?}"
        );
        plan.runs[0].lba = 64;
        assert!(firmware_refusal(&agent, &plan).is_none());
    }

    /// A window whose read-back is one repeated byte, where the image differs, is
    /// named as fill, from the start of the sector that first differs.
    ///
    /// The first sector here reads back as written, and the rest as `0xcc`: the
    /// shape a loader that flips to fill partway through a read gives.
    #[test]
    fn a_window_that_reads_back_as_constant_fill_is_named_as_fill() {
        let image: Vec<u8> = (0..32 * 512).map(|i| (i % 251) as u8).collect();
        let mut back = vec![0xcc; 32 * 512];
        back[..512].copy_from_slice(&image[..512]);
        let steps = [
            scripted_write(1, 64, image.clone()),
            scripted_read(2, 64, back),
        ]
        .concat();
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let error = pollster::block_on(write_verified_from_plan(
            &mut agent,
            &plan_at(64, image.len() as u64),
            local(&mut SyncReader::new(image.as_slice())),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the read-back is fill");
        assert!(
            matches!(
                error,
                Error::ConstantReadBack {
                    offset: 512,
                    byte: 0xcc,
                    bytes: 15872,
                }
            ),
            "{error:?}"
        );
    }

    /// A read-back of `0xff` is what erased flash looks like, so it is a plain
    /// mismatch: the write did not land, as far as the flash says.
    #[test]
    fn a_window_that_reads_back_erased_is_a_plain_mismatch() {
        let image: Vec<u8> = (0..32 * 512).map(|i| (i % 251) as u8).collect();
        let steps = [
            scripted_write(1, 64, image.clone()),
            scripted_read(2, 64, vec![0xff; 32 * 512]),
        ]
        .concat();
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let error = pollster::block_on(write_verified_from_plan(
            &mut agent,
            &plan_at(64, image.len() as u64),
            local(&mut SyncReader::new(image.as_slice())),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the flash reads back erased");
        assert!(
            matches!(
                error,
                Error::VerifyMismatch {
                    offset: 0,
                    found: 0xff,
                    expected: 0x00,
                }
            ),
            "{error:?}"
        );
    }

    // ---- Multi-segment table writes: parameter repair and authoring ----

    /// The parameter block `plan_author_param` frames from a layout, so a test can
    /// script the write and read-back of it.
    fn authored_param_block(layout: &Layout, base: u64) -> Vec<u8> {
        let parts: Vec<rkparam::Partition> = layout
            .partitions
            .iter()
            .map(|part| rkparam::Partition {
                name: part.name.clone(),
                first_lba: part.first_lba,
                sectors: part.sectors,
                bootable: part.bootable,
                other_flags: Vec::new(),
            })
            .collect();
        let mtdparts = rkparam::render_mtdparts(&parts, base).unwrap();
        rkparam::frame(&format!("CMDLINE: mtdparts={mtdparts}\n")).unwrap()
    }

    /// The reads a parameter scan makes across every copy location, in
    /// [`rkparam::LOCATIONS`] order.
    ///
    /// A location that `blocks` does not name reads as a blank sector. A location
    /// it names gets a probe and a full read.
    fn scripted_param_scan(first_tag: u32, blocks: &[(u64, Vec<u8>)]) -> Vec<Step> {
        let mut steps = Vec::new();
        let mut tag = first_tag;
        for location in rkparam::LOCATIONS {
            match blocks.iter().find(|(lba, _)| *lba == location.lba) {
                Some((_, block)) => {
                    steps.extend(scripted_read(tag, location.lba, sector(block)));
                    steps.extend(scripted_read(tag + 1, location.lba, sector(block)));
                    tag += 2;
                }
                None => {
                    steps.extend(scripted_read(tag, location.lba, vec![0u8; 512]));
                    tag += 1;
                }
            }
        }
        steps
    }

    /// Authoring a parameter on an eMMC.
    ///
    /// A layout becomes a block, planned and written to the one copy an eMMC keeps.
    /// Like every write, it is read back before the call returns.
    #[test]
    fn authoring_a_parameter_on_emmc_plans_and_writes_one_verified_copy() {
        let layout =
            Layout::parse_native("uboot 0x4000 0x2000\ntrust 0x6000 0x2000\n", FLASH_SECTORS)
                .unwrap();
        let block = authored_param_block(&layout, rkparam::EMMC_BASE_LBA);

        let mut steps = scripted_info(1);
        steps.extend(scripted_chip_version(3));
        steps.extend(scripted_storage_medium(4)); // the medium
        steps.extend(scripted_no_table(5)); // the table the device has: none (5-15)
        // confirm -> write_table: reverify the loader, then write and read back the
        // one eMMC copy.
        steps.extend(scripted_chip_version(16));
        steps.extend(scripted_write(17, rkparam::EMMC_BASE_LBA, sector(&block)));
        steps.extend(scripted_read(18, rkparam::EMMC_BASE_LBA, sector(&block)));

        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));
        let soc = Soc::parse("rk3576").expect("pinned");

        let plan = pollster::block_on(plan_author_param(
            &mut agent,
            ParamAuthorSource::Layout(&layout),
            ParamMedium::Emmc,
            Some(soc),
        ))
        .expect("a plan");

        assert_eq!(plan.format, TableFormat::RockchipParam);
        assert!(matches!(plan.action, TableAction::Author));
        assert_eq!(plan.segments.len(), 1, "an eMMC keeps one copy");
        assert_eq!(plan.segments[0].lba, rkparam::EMMC_BASE_LBA);
        assert_eq!(plan.partitions.len(), 2);
        assert!(segmented_refusal(&agent, &plan).is_none());

        pollster::block_on(write_table(
            &mut agent,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the copy was written and read back");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// Authoring a parameter on raw NAND writes every copy.
    ///
    /// The format relies on its redundancy, so authoring lays the block down eight
    /// times, and verifies each copy.
    #[test]
    fn authoring_a_parameter_on_nand_writes_every_copy() {
        let layout = Layout::parse_native("boot 0x2000 0x100\n", FLASH_SECTORS).unwrap();
        let block = authored_param_block(&layout, 0);

        let mut steps = scripted_info(1);
        steps.extend(scripted_chip_version(3));
        steps.extend(crate::testing::scripted_storage_medium_of(4, &[1, 0, 0, 0])); // raw NAND
        steps.extend(scripted_no_table(5)); // the table the device has: none (5-15)
        steps.extend(scripted_chip_version(16)); // reverify
        let mut tag = 17;
        for location in &rkparam::LOCATIONS[1..] {
            steps.extend(scripted_write(tag, location.lba, sector(&block)));
            steps.extend(scripted_read(tag + 1, location.lba, sector(&block)));
            tag += 2;
        }

        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));
        let soc = Soc::parse("rk3576").expect("pinned");

        let plan = pollster::block_on(plan_author_param(
            &mut agent,
            ParamAuthorSource::Layout(&layout),
            ParamMedium::Nand,
            Some(soc),
        ))
        .expect("a plan");
        assert_eq!(
            plan.segments.len(),
            8,
            "rkflashtool writes the block eight times"
        );

        pollster::block_on(write_table(
            &mut agent,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("every copy written and read back");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// Authoring a parameter from text keeps its other keys.
    ///
    /// A block built from an existing parameter's whole text carries
    /// `FIRMWARE_VER` and the other keys across verbatim. Authoring from a layout
    /// builds a minimal block instead. The partitions are still read out and shown,
    /// at the medium's base.
    #[test]
    fn authoring_a_parameter_from_text_preserves_its_keys() {
        let text = "FIRMWARE_VER: 8.1\n\
                    MACHINE_MODEL: RK3399\n\
                    CMDLINE: mtdparts=rk29xxnand:0x2000@0x2000(uboot)\n";
        let block = rkparam::frame(text).unwrap();

        let mut steps = scripted_info(1);
        steps.extend(scripted_chip_version(3));
        steps.extend(scripted_storage_medium(4)); // the medium
        steps.extend(scripted_no_table(5)); // the table the device has: none (5-15)
        steps.extend(scripted_chip_version(16)); // reverify
        steps.extend(scripted_write(17, rkparam::EMMC_BASE_LBA, sector(&block)));
        steps.extend(scripted_read(18, rkparam::EMMC_BASE_LBA, sector(&block)));

        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));
        let soc = Soc::parse("rk3576").expect("pinned");

        let plan = pollster::block_on(plan_author_param(
            &mut agent,
            ParamAuthorSource::Text(text),
            ParamMedium::Emmc,
            Some(soc),
        ))
        .expect("a plan");

        // The partitions are read out of the text, at the eMMC base: uboot's
        // 0x2000 offset resolves to 0x4000 absolute.
        assert_eq!(plan.partitions.len(), 1);
        assert_eq!(plan.partitions[0].name, "uboot");
        assert_eq!(plan.partitions[0].first_lba, 0x4000);
        // And the block carries the other keys, which a layout could not.
        assert!(
            plan.segments[0]
                .bytes
                .windows(b"FIRMWARE_VER".len())
                .any(|window| window == b"FIRMWARE_VER"),
            "the block kept the parameter's other keys"
        );

        pollster::block_on(write_table(
            &mut agent,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the copy was written and read back");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// Repairing a parameter rewrites the damaged copy from the intact one.
    ///
    /// The board is NAND, with one good copy and one damaged copy. The good block
    /// is written verbatim to the damaged copy's sector, and read back.
    #[test]
    fn repairing_a_parameter_rewrites_the_damaged_copy_from_the_intact_one() {
        let good = param_block("CMDLINE: mtdparts=rk29xxnand:0x100@0x200(boot)\n");
        let mut damaged = good.clone();
        damaged[rkparam::HEADER_LEN + 1] ^= 0xff;

        let mut steps = scripted_info(1);
        steps.extend(scripted_chip_version(3));
        steps.extend(scripted_storage_medium(4)); // the medium
        // The scan: an intact copy at 0, a damaged one at 0x400.
        steps.extend(scripted_param_scan(
            5,
            &[(0x0000, good.clone()), (0x0400, damaged)],
        ));
        // confirm -> write_table: reverify, then rewrite 0x400 from the intact block.
        steps.extend(scripted_chip_version(16));
        steps.extend(scripted_write(17, 0x0400, good.clone()));
        steps.extend(scripted_read(18, 0x0400, good.clone()));

        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));
        let soc = Soc::parse("rk3576").expect("pinned");

        let plan = pollster::block_on(plan_repair_param(&mut agent, Some(soc))).expect("a plan");
        assert!(matches!(plan.action, TableAction::Repair { .. }));
        assert_eq!(plan.segments.len(), 1);
        assert_eq!(plan.segments[0].lba, 0x0400);

        pollster::block_on(write_table(
            &mut agent,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the damaged copy was rewritten and read back");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// A table write that named no SoC is refused by the gate before a confirmation
    /// is collected, exactly as a plain write is.
    ///
    /// The plan is made, but [`segmented_refusal`] says it will not go through, so
    /// nobody is asked to confirm a write that cannot happen.
    #[test]
    fn a_table_write_that_named_no_soc_is_refused_before_it_is_confirmed() {
        let layout = Layout::parse_native("boot 0x2000 0x100\n", FLASH_SECTORS).unwrap();

        let mut steps = scripted_info(1);
        steps.extend(scripted_chip_version(3));
        steps.extend(crate::testing::scripted_storage_medium_of(4, &[1, 0, 0, 0])); // raw NAND
        steps.extend(scripted_no_table(5)); // the table the device has: none (5-15)
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));

        let plan = pollster::block_on(plan_author_param(
            &mut agent,
            ParamAuthorSource::Layout(&layout),
            ParamMedium::Nand,
            None,
        ))
        .expect("a plan is still produced");
        assert!(segmented_refusal(&agent, &plan).is_some());

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    // ---- GPT authoring ----

    /// Authoring a GPT is deterministic, and pinned GUIDs override it.
    ///
    /// The test pins four properties:
    ///
    /// - The same layout authors the same table twice, so an authored table
    ///   verifies against a re-author of its layout.
    /// - The type token picks the type GUID.
    /// - An unpinned partition gets a synthesized unique GUID, distinct from its
    ///   neighbor's.
    /// - A pinned disk GUID and unique GUID come through verbatim.
    #[test]
    fn authoring_a_gpt_is_deterministic_and_honors_overrides() {
        let layout = Layout::parse_native(
            "uboot 0x8000 0x2000 esp\nrootfs 0xa000 0x2000\n",
            FLASH_SECTORS,
        )
        .unwrap();

        let once = author_gpt(&layout, FLASH_SECTORS, 512).expect("a well-formed layout");
        let twice = author_gpt(&layout, FLASH_SECTORS, 512).unwrap();
        assert_eq!(once, twice, "the same layout authors the same table");

        let header = gpt::parse_header(&once.primary.bytes[512..1024]).unwrap();
        let entries = gpt::parse_entries(&header, &once.primary.bytes[1024..]).unwrap();
        assert_eq!(entries[0].type_guid, gpt::EFI_SYSTEM, "esp -> EFI system");
        assert_eq!(
            entries[1].type_guid,
            gpt::LINUX_DATA,
            "no type -> the default"
        );
        assert_ne!(
            entries[0].unique_guid, entries[1].unique_guid,
            "each partition gets its own synthesized GUID"
        );

        // Overrides come through untouched.
        let pinned = Layout::parse_native(
            "disk-guid 01234567-89AB-CDEF-0123-456789ABCDEF\n\
             uboot 0x8000 0x2000 uuid=0FC63DAF-8483-4772-8E79-3D69D8477DE4\n",
            FLASH_SECTORS,
        )
        .unwrap();
        let table = author_gpt(&pinned, FLASH_SECTORS, 512).unwrap();
        assert_eq!(
            table.disk_guid,
            gpt::Guid::parse("01234567-89AB-CDEF-0123-456789ABCDEF").unwrap()
        );
        let header = gpt::parse_header(&table.primary.bytes[512..1024]).unwrap();
        let entries = gpt::parse_entries(&header, &table.primary.bytes[1024..]).unwrap();
        assert_eq!(
            entries[0].unique_guid,
            gpt::Guid::parse("0FC63DAF-8483-4772-8E79-3D69D8477DE4").unwrap()
        );
    }

    /// Authoring a GPT plans and writes both copies, and reads each back.
    ///
    /// A layout becomes a fresh table: a protective MBR, a primary, and a backup.
    /// It is planned as two segments and written through the one table-write path,
    /// with every window verified. The segments span more than one 32-sector
    /// command. This also pins that a table write is split into commands and read
    /// back exactly as a boot-image write is.
    #[test]
    fn authoring_a_gpt_plans_and_writes_both_copies_verified() {
        let layout = Layout::parse_native(
            "uboot 0x8000 0x2000 linux\nrootfs 0xa000 0x40000 linux\n",
            FLASH_SECTORS,
        )
        .unwrap();

        // Reproduce the authoring the plan will do, to script its exact bytes.
        let authored = author_gpt(&layout, FLASH_SECTORS, 512).expect("a well-formed layout");

        // An RK3588, whose loader serves reads at the end of the disk, where the
        // backup goes.
        let mut steps = scripted_info(1);
        steps.extend(scripted_chip_version_of(3, &RK3588_CHIP_VERSION));
        steps.extend(scripted_storage_medium(4)); // the medium
        steps.extend(scripted_no_table(5)); // the table the device has: none (5-15)
        // The sectors the primary covers, read for a bootloader before the table is
        // planned: blank, so nothing is there.
        let (scan, tag) = crate::testing::scripted_holdings(16, 0, &vec![0u8; contents::PROBE_LEN]);
        steps.extend(scan);
        steps.extend(scripted_read(tag, 0, vec![0u8; 1024])); // the disk's front: no fix-up
        // Reverify on the confirmed write.
        steps.extend(scripted_chip_version_of(tag + 1, &RK3588_CHIP_VERSION));
        // The backup first, then the primary, each read back before the next.
        let (writes, tag) =
            scripted_transfer(tag + 2, authored.backup.lba, &authored.backup.bytes, true);
        steps.extend(writes);
        let (reads, tag) =
            scripted_transfer(tag, authored.backup.lba, &authored.backup.bytes, false);
        steps.extend(reads);
        let (writes, tag) =
            scripted_transfer(tag, authored.primary.lba, &authored.primary.bytes, true);
        steps.extend(writes);
        let (reads, _tag) =
            scripted_transfer(tag, authored.primary.lba, &authored.primary.bytes, false);
        steps.extend(reads);

        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));
        let soc = Soc::parse("rk3588").expect("pinned");

        let plan =
            pollster::block_on(plan_author_gpt(&mut agent, &layout, Some(soc))).expect("a plan");

        assert_eq!(plan.format, TableFormat::Gpt);
        assert!(matches!(plan.action, TableAction::Author));
        assert_eq!(plan.segments.len(), 2, "a backup and a primary");
        assert_eq!(
            plan.segments[0].lba, authored.backup.lba,
            "the backup goes first, as the UEFI specification requires"
        );
        assert_eq!(
            plan.segments[1].lba, 0,
            "the primary carries the protective MBR from sector 0, and goes last"
        );
        assert_eq!(plan.partitions.len(), 2);
        assert_eq!(plan.boot_fixup, None, "the disk carries no fix-up to keep");
        assert!(segmented_refusal(&agent, &plan).is_none());

        pollster::block_on(write_table(
            &mut agent,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("both copies written and read back");

        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    // ---- The JH7110 boot ROM's eMMC fix-up, kept across a table write ----

    /// The sectors of the scratch disk the fix-up tests write to: 4 MiB, room for
    /// an `spl` partition at the 2 MiB the fix-up's backup address names.
    #[cfg(target_os = "linux")]
    const FIXUP_DISK_SECTORS: u64 = 0x2000;

    /// The layout the fix-up tests author: StarFive's `spl` partition at 2 MiB,
    /// then a root partition after it.
    #[cfg(target_os = "linux")]
    fn a_jh7110_layout() -> Layout {
        Layout::parse_native(
            "spl 0x1000 0x800 jh7110-spl\nroot 0x1800 0x700\n",
            FIXUP_DISK_SECTORS,
        )
        .expect("a well-formed layout")
    }

    /// A disk image holding the JH7110 layout's table, with the fix-up
    /// `spl_tool -i` adds to it.
    #[cfg(target_os = "linux")]
    fn a_jh7110_disk() -> Vec<u8> {
        let table =
            author_gpt(&a_jh7110_layout(), FIXUP_DISK_SECTORS, 512).expect("a well-formed table");
        let mut disk = vec![0u8; (FIXUP_DISK_SECTORS * 512) as usize];
        disk[..table.primary.bytes.len()].copy_from_slice(&table.primary.bytes);
        let at = (table.backup.lba * 512) as usize;
        disk[at..at + table.backup.bytes.len()].copy_from_slice(&table.backup.bytes);
        splhdr::DiskFixup {
            backup_offset: splhdr::DEFAULT_BOFS,
        }
        .apply(0, &mut disk);
        disk
    }

    /// A block agent over a scratch file holding `disk`, in sectors of 512 bytes.
    #[cfg(target_os = "linux")]
    fn a_block_agent_holding(
        what: &str,
        disk: &[u8],
    ) -> (
        std::path::PathBuf,
        FlashAgent<crate::transport::testing::ScriptedTransport>,
    ) {
        a_block_agent_of(what, disk, 512)
    }

    /// A block agent over a scratch file holding `disk`, in sectors of
    /// `sector_size` bytes.
    #[cfg(target_os = "linux")]
    fn a_block_agent_of(
        what: &str,
        disk: &[u8],
        sector_size: u32,
    ) -> (
        std::path::PathBuf,
        FlashAgent<crate::transport::testing::ScriptedTransport>,
    ) {
        let path =
            std::env::temp_dir().join(format!("pyrographer-{what}-{}.img", std::process::id()));
        std::fs::write(&path, disk).expect("a scratch file");
        let agent = crate::block::agent_over_file(
            &path,
            disk.len() as u64,
            sector_size,
            crate::block::Access::Write,
        )
        .expect("an agent");
        (path, FlashAgent::Block(agent))
    }

    /// Authoring a GPT over a disk that carries the JH7110 fix-up keeps it.
    ///
    /// The plan reads the disk's front, finds the fix-up, and states it in the
    /// words both front-ends show. The written disk carries the backup address and
    /// the sentinel where `spl_tool -i` put them. Its protective MBR and primary
    /// header are whole, and `spl` carries the type the ROM's SD mode looks for.
    #[cfg(target_os = "linux")]
    #[test]
    fn authoring_a_gpt_keeps_the_jh7110_fixup_the_disk_carries() {
        let (path, mut agent) = a_block_agent_holding("fixup-author", &a_jh7110_disk());
        let kept = splhdr::DiskFixup {
            backup_offset: splhdr::DEFAULT_BOFS,
        };

        let plan = pollster::block_on(plan_author_gpt(&mut agent, &a_jh7110_layout(), None))
            .expect("a plan");
        assert_eq!(plan.boot_fixup, Some(kept));
        let said = plan.describe_boot_fixup().expect("the plan states it");
        assert!(
            said.contains("byte 0x200000") && said.contains("inside partition 'spl'"),
            "{said}"
        );

        pollster::block_on(write_table(
            &mut agent,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("written and read back");
        drop(agent);

        let disk = std::fs::read(&path).expect("the disk");
        assert_eq!(splhdr::DiskFixup::find(&disk), Some(kept));
        assert_eq!(disk[0x1be + 4], 0xee, "the protective partition record");
        assert_eq!(&disk[510..512], &[0x55, 0xaa], "the MBR signature");
        let header = gpt::parse_header(&disk[512..1024]).expect("the primary checks");
        let entries = gpt::parse_entries(&header, &disk[1024..34 * 512]).expect("its array");
        assert_eq!(entries[0].name, "spl");
        assert_eq!(entries[0].type_guid, gpt::JH7110_SPL);

        let _ = std::fs::remove_file(&path);
    }

    /// A GPT authored from a parameter line whose root filesystem is marked
    /// `:bootable` carries the legacy BIOS bootable attribute on that entry and on
    /// no other. The plan lists the mark, the GPT codec reads bit 2 back, and
    /// `partitions` reports it, so U-Boot finds `rootfs` where it looks.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_bootable_flag_reaches_the_authored_gpt() {
        let (path, mut agent) = a_block_agent("bootable-author", FIXUP_DISK_SECTORS);
        let grow_end = gpt::grow_end(FIXUP_DISK_SECTORS, 512).expect("a GPT fits");
        let layout = Layout::parse_mtdparts(
            "TYPE: GPT\n\
             CMDLINE:mtdparts=rk29xxnand:0x800@0x800(uboot),-@0x1000(rootfs:grow:bootable)\n",
            crate::layout::ListTarget::Gpt { grow_end },
            FIXUP_DISK_SECTORS,
        )
        .expect("a parameter file");

        let plan = pollster::block_on(plan_author_gpt(&mut agent, &layout, None)).expect("a plan");
        let marks: Vec<(&str, bool)> = plan
            .partitions
            .iter()
            .map(|p| (p.name.as_str(), p.bootable))
            .collect();
        assert_eq!(marks, [("uboot", false), ("rootfs", true)]);

        pollster::block_on(write_table(
            &mut agent,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("written and read back");

        let table = pollster::block_on(partitions(&mut agent))
            .expect("a table")
            .expect("the authored one");
        let marks: Vec<bool> = table.partitions.iter().map(|p| p.bootable).collect();
        assert_eq!(marks, [false, true], "partitions reports the mark");
        drop(agent);

        let disk = std::fs::read(&path).expect("the disk");
        let header = gpt::parse_header(&disk[512..1024]).expect("the primary checks");
        let entries = gpt::parse_entries(&header, &disk[1024..34 * 512]).expect("its array");
        assert_eq!(entries[0].attributes, 0, "uboot carries no attribute");
        assert_eq!(
            entries[1].attributes,
            gpt::LEGACY_BIOS_BOOTABLE,
            "bit 2 alone"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// Authoring over a disk with no fix-up writes none. The two words stay zero,
    /// as the specification reserves them, and the plan states nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn authoring_a_gpt_over_a_disk_with_no_fixup_adds_none() {
        let (path, mut agent) = a_block_agent("fixup-none", FIXUP_DISK_SECTORS);

        let plan = pollster::block_on(plan_author_gpt(&mut agent, &a_jh7110_layout(), None))
            .expect("a plan");
        assert_eq!(plan.boot_fixup, None);
        assert_eq!(plan.describe_boot_fixup(), None);

        pollster::block_on(write_table(
            &mut agent,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("written and read back");
        drop(agent);

        let disk = std::fs::read(&path).expect("the disk");
        assert_eq!(splhdr::DiskFixup::find(&disk), None);
        assert_eq!(&disk[4..8], &[0u8; 4], "no backup address");

        let _ = std::fs::remove_file(&path);
    }

    /// Repairing a damaged primary keeps the fix-up's sentinel, which lies in the
    /// sector the repair rewrites. Sector 0, with the backup address in it, is not
    /// written at all.
    #[cfg(target_os = "linux")]
    #[test]
    fn repairing_the_primary_keeps_the_jh7110_fixup() {
        let mut disk = a_jh7110_disk();
        disk[512 + 0x28] ^= 0xff; // the primary's own header CRC no longer holds
        let (path, mut agent) = a_block_agent_holding("fixup-repair", &disk);

        let plan = pollster::block_on(plan_repair_table(&mut agent, None)).expect("a plan");
        assert_eq!(plan.segments[0].lba, gpt::HEADER_LBA);
        assert_eq!(
            plan.boot_fixup,
            Some(splhdr::DiskFixup {
                backup_offset: splhdr::DEFAULT_BOFS
            })
        );

        pollster::block_on(write_table(
            &mut agent,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("written and read back");
        drop(agent);

        let repaired = std::fs::read(&path).expect("the disk");
        gpt::parse_header(&repaired[512..1024]).expect("the primary checks again");
        assert_eq!(
            splhdr::DiskFixup::find(&repaired),
            splhdr::DiskFixup::find(&disk),
            "the fix-up is where it was"
        );
        assert_eq!(&repaired[..512], &disk[..512], "sector 0 is not written");

        let _ = std::fs::remove_file(&path);
    }

    /// A GPT header that declares itself long enough to reach the sentinel cannot
    /// hold the fix-up as well. A repair that would rebuild one is refused at the
    /// plan, rather than lay down a header that fails its own check.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_header_reaching_the_fixup_sentinel_refuses_the_repair() {
        let mut disk = a_jh7110_disk();
        // The backup header claims its whole sector, with its CRC taken over it.
        let at = ((FIXUP_DISK_SECTORS - 1) * 512) as usize;
        let backup = &mut disk[at..at + 512];
        backup[0x0c..0x10].copy_from_slice(&512u32.to_le_bytes());
        backup[0x10..0x14].fill(0);
        let crc = crc32(backup);
        backup[0x10..0x14].copy_from_slice(&crc.to_le_bytes());
        disk[512 + 0x28] ^= 0xff; // and the primary is damaged
        let (path, mut agent) = a_block_agent_holding("fixup-long-header", &disk);

        let error = pollster::block_on(plan_repair_table(&mut agent, None))
            .expect_err("the header and the fix-up cannot both be kept");
        assert!(
            matches!(&error, Error::InvalidRequest(why) if why.contains("fix-up")),
            "{error:?}"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// An Allwinner boot0 written at sector 16 of a disk that had a GPT reads as a
    /// damaged primary with an intact backup. Repairing the primary would put the
    /// old entry array back over the boot0, so the plan refuses, and nothing is
    /// written.
    #[cfg(target_os = "linux")]
    #[test]
    fn repairing_a_primary_gpt_over_an_allwinner_boot0_is_refused() {
        let layout = Layout::parse_native("boot 2048 2048\nroot 4096 2048\n", FIXUP_DISK_SECTORS)
            .expect("a well-formed layout");
        let table = author_gpt(&layout, FIXUP_DISK_SECTORS, 512).expect("a well-formed table");
        let mut disk = vec![0u8; (FIXUP_DISK_SECTORS * 512) as usize];
        disk[..table.primary.bytes.len()].copy_from_slice(&table.primary.bytes);
        let at = (table.backup.lba * 512) as usize;
        disk[at..at + table.backup.bytes.len()].copy_from_slice(&table.backup.bytes);
        let boot0 = crate::testing::allwinner_boot0(24 * 1024);
        disk[16 * 512..16 * 512 + boot0.len()].copy_from_slice(&boot0);
        let (path, mut agent) = a_block_agent_holding("boot0-repair", &disk);

        let error = pollster::block_on(plan_repair_table(&mut agent, None))
            .expect_err("the repair would overwrite the boot0");
        let Error::InvalidRequest(why) = &error else {
            panic!("a refusal: {error:?}");
        };
        assert!(
            why.starts_with(
                "sector 16 holds an Allwinner boot0 (eGON.BT0, checksum intact). Repairing the \
                 primary GPT rewrites sectors 1-33"
            ),
            "{why}"
        );
        drop(agent);

        assert_eq!(
            std::fs::read(&path).expect("the disk"),
            disk,
            "nothing written"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// An Allwinner card: an MBR in sector 0, a boot0 at sector 16, and its first
    /// partition at sector 2048.
    #[cfg(target_os = "linux")]
    fn an_allwinner_card() -> Vec<u8> {
        let mut disk = vec![0u8; (FIXUP_DISK_SECTORS * 512) as usize];
        let sector_zero =
            crate::testing::mbr_sector(&[crate::testing::mbr_entry(0x80, 0x0c, 2048, 2048)]);
        disk[..512].copy_from_slice(&sector_zero);
        let boot0 = crate::testing::allwinner_boot0(24 * 1024);
        disk[16 * 512..16 * 512 + boot0.len()].copy_from_slice(&boot0);
        disk
    }

    /// A card partitioned by an MBR to its last sector loses the tail of that
    /// partition to the backup GPT, and the plan names it.
    #[cfg(target_os = "linux")]
    #[test]
    fn authoring_a_gpt_names_the_old_partition_the_backup_lands_in() {
        let mut disk = vec![0u8; (FIXUP_DISK_SECTORS * 512) as usize];
        let rest = (FIXUP_DISK_SECTORS - 2048) as u32;
        disk[..512].copy_from_slice(&crate::testing::mbr_sector(&[crate::testing::mbr_entry(
            0, 0x83, 2048, rest,
        )]));
        let (path, mut agent) = a_block_agent_holding("author-over-mbr", &disk);
        let layout =
            Layout::parse_native("boot 2048 2048\n", FIXUP_DISK_SECTORS).expect("a layout");

        let plan = pollster::block_on(plan_author_gpt(&mut agent, &layout, None)).expect("a plan");
        let backup = &plan.segments[0];
        assert!(backup.what.contains("backup"), "{}", backup.what);
        let Touches::Partitions(overlaps) = &backup.touches else {
            panic!("the card has a table: {:?}", backup.touches);
        };
        assert_eq!(overlaps.len(), 1);
        assert_eq!((overlaps[0].name.as_str(), overlaps[0].covered), ("1", 33));
        assert_eq!(
            plan.segments[1].touches,
            Touches::Partitions(Vec::new()),
            "the primary ends before the old partition"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// A GPT disk image of `sectors` sectors, holding one 1 MiB partition, `boot`.
    #[cfg(target_os = "linux")]
    fn a_gpt_disk(sectors: u64) -> Vec<u8> {
        let layout = Layout::parse_native("boot 2048 2048\n", sectors).expect("a layout");
        let table = author_gpt(&layout, sectors, 512).expect("a table");
        let mut disk = vec![0u8; (sectors * 512) as usize];
        disk[..table.primary.bytes.len()].copy_from_slice(&table.primary.bytes);
        let at = (table.backup.lba * 512) as usize;
        disk[at..at + table.backup.bytes.len()].copy_from_slice(&table.backup.bytes);
        disk
    }

    /// An image written to a larger card leaves its backup short of the card's end,
    /// and a primary that names it there. The repair writes a backup at the end and
    /// points the primary at it, in that order, and a second run finds nothing left
    /// to do.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_repair_on_a_larger_card_moves_the_backup_and_points_the_primary_at_it() {
        let mut disk = a_gpt_disk(8192);
        disk.resize((FIXUP_DISK_SECTORS * 2 * 512) as usize, 0);
        let last = FIXUP_DISK_SECTORS * 2 - 1;
        let (path, mut agent) = a_block_agent_holding("repair-larger", &disk);

        let plan = pollster::block_on(plan_repair_table(&mut agent, None)).expect("a plan");
        let [backup, header] = plan.segments.as_slice() else {
            panic!("two runs: {:?}", plan.segments);
        };
        assert!(backup.what.contains("backup GPT in"), "{}", backup.what);
        let TableAction::Repair { leaves, .. } = &plan.action else {
            panic!("a repair: {:?}", plan.action);
        };
        assert!(leaves.contains("header sector is rewritten"), "{leaves}");
        assert!(
            header.what.contains("header at sector 1"),
            "{}",
            header.what
        );
        assert_eq!((header.lba, header.bytes.len()), (1, 512));
        pollster::block_on(write_table(
            &mut agent,
            plan.confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("written and read back");

        let error = pollster::block_on(plan_repair_table(&mut agent, None))
            .expect_err("nothing is left to repair");
        assert!(error.to_string().contains("nothing to repair"), "{error}");
        drop(agent);
        let written = std::fs::read(&path).expect("the disk");
        let primary = gpt::parse_header(&written[512..1024]).expect("the primary checks");
        assert_eq!(primary.backup_lba, last);
        assert_eq!(
            &written[1024..34 * 512],
            &disk[1024..34 * 512],
            "its array is untouched"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// A GPT disk image of `sectors` sectors of `sector_size` bytes, as a board with
    /// boot code and the JH7110 fix-up in its first bytes holds one.
    #[cfg(target_os = "linux")]
    fn a_gpt_disk_with_boot_code(sectors: u64, sector_size: usize) -> Vec<u8> {
        let layout = Layout::parse_native("boot 2048 2048\n", sectors).expect("a layout");
        let table = author_gpt(&layout, sectors, sector_size).expect("a table");
        let mut disk = vec![0u8; sectors as usize * sector_size];
        disk[..table.primary.bytes.len()].copy_from_slice(&table.primary.bytes);
        let at = table.backup.lba as usize * sector_size;
        disk[at..at + table.backup.bytes.len()].copy_from_slice(&table.backup.bytes);
        disk[8..440].fill(0x90); // boot code
        disk[440..444].copy_from_slice(&[1, 2, 3, 4]); // the disk signature
        if sector_size > 0x300 {
            disk[0x300..sector_size].fill(0x5c); // the rest of a longer sector
        }
        splhdr::DiskFixup {
            backup_offset: splhdr::DEFAULT_BOFS,
        }
        .apply(0, &mut disk);
        disk
    }

    /// Plan a repair of `disk`, write it, and return the plan with what the disk
    /// then holds. The repaired disk has nothing left to repair, unless the plan said
    /// that sector 0 is left, and reads as its primary's table.
    #[cfg(target_os = "linux")]
    fn repaired(what: &str, disk: &[u8], sector_size: u32) -> (SegmentedPlan, Vec<u8>) {
        let (path, mut agent) = a_block_agent_of(what, disk, sector_size);
        let plan = pollster::block_on(plan_repair_table(&mut agent, None)).expect("a plan");
        pollster::block_on(write_table(
            &mut agent,
            plan.clone().confirm(),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("written and read back");

        let table = pollster::block_on(partitions(&mut agent))
            .expect("the repaired table reads")
            .expect("and is there");
        assert_eq!(table.recovery, None, "from the primary");
        let error = pollster::block_on(plan_repair_table(&mut agent, None))
            .expect_err("nothing is left to repair");
        let left = plan.sector_zero_left.is_some();
        let expected = if left {
            "has no protective MBR"
        } else {
            "nothing to repair"
        };
        assert!(error.to_string().contains(expected), "{error}");
        drop(agent);
        let written = std::fs::read(&path).expect("the disk");
        let _ = std::fs::remove_file(&path);
        (plan, written)
    }

    /// Both copies intact and sector 0 zeroed: the repair is sector 0 alone, and the
    /// disk is then what it was.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_lost_protective_mbr_alone_is_one_segment() {
        let whole = a_gpt_disk(FIXUP_DISK_SECTORS);
        let mut disk = whole.clone();
        disk[..512].fill(0);
        let (plan, written) = repaired("sector-zero-alone", &disk, 512);

        let [segment] = plan.segments.as_slice() else {
            panic!("one run: {:?}", plan.segments);
        };
        assert_eq!((segment.lba, segment.bytes.len()), (0, 512));
        assert!(
            segment.what.contains("protective MBR in sector 0"),
            "{}",
            segment.what
        );
        assert_eq!(plan.describe_recovery(), None, "the primary is intact");
        assert_eq!(plan.describe_sector_zero(), None);
        assert_eq!(
            crate::codec::mbr::parse(&written[..512], FIXUP_DISK_SECTORS).expect("no damage"),
            crate::codec::mbr::Probe::Absent(crate::codec::mbr::Absence::Protective)
        );
        assert!(written == whole, "the disk is what it was");
    }

    /// The first mebibyte zeroed: the primary and sector 0 are both rebuilt, in that
    /// order, at either sector size, and the disk is then what it was.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_disk_whose_first_mebibyte_is_gone_is_repaired_whole() {
        for sector_size in [512usize, 4096] {
            let layout =
                Layout::parse_native("boot 2048 2048\n", FIXUP_DISK_SECTORS).expect("a layout");
            let table = author_gpt(&layout, FIXUP_DISK_SECTORS, sector_size).expect("a table");
            let mut whole = vec![0u8; FIXUP_DISK_SECTORS as usize * sector_size];
            whole[..table.primary.bytes.len()].copy_from_slice(&table.primary.bytes);
            let at = table.backup.lba as usize * sector_size;
            whole[at..at + table.backup.bytes.len()].copy_from_slice(&table.backup.bytes);
            let mut disk = whole.clone();
            disk[..1024 * 1024].fill(0);

            let (plan, written) = repaired("first-mebibyte", &disk, sector_size as u32);
            let [primary, sector_zero] = plan.segments.as_slice() else {
                panic!("two runs: {:?}", plan.segments);
            };
            assert!(primary.what.contains("the primary GPT"), "{}", primary.what);
            assert_eq!((primary.lba, sector_zero.lba), (1, 0), "sector 0 goes last");
            let said = plan.describe_recovery().expect("the backup was the source");
            assert!(said.contains("older than what was on the disk"), "{said}");
            assert!(written == whole, "the disk is what it was");
        }
    }

    /// Restoring sector 0 beside a rebuilt primary changes the entries, the MBR
    /// signature and the primary, and nothing else: boot code, the disk signature,
    /// the JH7110 fix-up and the rest of a longer sector stay.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_restored_sector_zero_keeps_every_other_byte() {
        for sector_size in [512usize, 4096] {
            let whole = a_gpt_disk_with_boot_code(FIXUP_DISK_SECTORS, sector_size);
            let mut disk = whole.clone();
            disk[446..512].fill(0);
            let alone = repaired("sector-zero-kept", &disk, sector_size as u32);
            assert_eq!(alone.0.segments.len(), 1);
            assert!(alone.1 == whole, "sector 0 alone, at {sector_size}");

            disk[sector_size + 0x28] ^= 0xff; // the primary header's CRC fails too
            let (plan, written) = repaired("sector-zero-and-primary", &disk, sector_size as u32);
            assert_eq!(plan.segments.len(), 2);
            assert!(plan.boot_fixup.is_some(), "the plan says the fix-up stays");
            assert!(written == whole, "both, at {sector_size}");
        }
    }

    /// Whatever sector 0 holds, a damaged GPT copy is still repaired, in either
    /// direction. A sector that already has a protective MBR, or that holds anything
    /// else, is not written, and the plan says why wherever the disk is left without
    /// one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_repair_leaves_a_sector_zero_that_holds_something() {
        use crate::testing::{allwinner_boot0, mbr_entry, mbr_sector};
        let mut fat = vec![0u8; 512];
        fat[..3].copy_from_slice(&[0xeb, 0x3c, 0x90]);
        fat[11..13].copy_from_slice(&512u16.to_le_bytes());
        fat[13] = 4; // sectors per cluster
        fat[14..16].copy_from_slice(&1u16.to_le_bytes()); // reserved sectors
        fat[16] = 2; // FATs
        fat[17..19].copy_from_slice(&512u16.to_le_bytes()); // root entries
        fat[19..21].copy_from_slice(&8192u16.to_le_bytes()); // sectors
        fat[21] = 0xf8;
        fat[22..24].copy_from_slice(&8u16.to_le_bytes()); // sectors per FAT
        fat[510..].copy_from_slice(&[0x55, 0xaa]);
        let mut unknown = vec![0u8; 512];
        unknown[470] = 0x77;

        let protective = mbr_entry(0x00, 0xee, 1, 8191);
        let fat_partition = mbr_entry(0x80, 0x0c, 2048, 2048);
        for (what, sector_zero, left) in [
            (
                "protective",
                mbr_sector(std::slice::from_ref(&protective)),
                None,
            ),
            ("hybrid", mbr_sector(&[protective, fat_partition]), None),
            (
                "mbr",
                mbr_sector(&[fat_partition]),
                Some("an MBR partition table"),
            ),
            ("fat", fat, Some("a FAT")),
            ("boot0", allwinner_boot0(512), Some("an Allwinner boot0")),
            ("unknown", unknown, Some("does not recognize")),
        ] {
            let mut disk = a_gpt_disk(FIXUP_DISK_SECTORS);
            disk[..512].copy_from_slice(&sector_zero);
            let whole = disk.clone();
            for damaged in [512 + 0x28, disk.len() - 512 + 0x28] {
                disk[damaged] ^= 0xff;
                let (plan, written) = repaired(&format!("holds-{what}"), &disk, 512);
                assert_eq!(plan.segments.len(), 1, "{what}: the damaged copy alone");
                assert_ne!(plan.segments[0].lba, 0, "{what}");
                assert!(written == whole, "{what}: sector 0 stays, the copy is back");
                match (left, plan.describe_sector_zero()) {
                    (None, None) => {}
                    (Some(named), Some(said)) => assert!(said.contains(named), "{said}"),
                    (_, said) => panic!("{what}: {said:?}"),
                }
                disk[damaged] ^= 0xff;
            }
        }
    }

    /// A disk given another format keeps the old GPT's backup at its end. The table,
    /// or the filesystem at sector 0, is what the disk holds, so the repair refuses
    /// and writes nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_old_backup_behind_another_format_is_not_repaired_from() {
        use crate::testing::{mbr_entry, mbr_sector, param_block};
        let old = a_gpt_disk(FIXUP_DISK_SECTORS);
        let holding = |at: usize, bytes: &[u8]| {
            let mut disk = old.clone();
            disk[..1024 * 1024].fill(0);
            disk[at..at + bytes.len()].copy_from_slice(bytes);
            disk
        };
        let mbr = mbr_sector(&[mbr_entry(0x80, 0x0c, 2048, 2048)]);
        let param = param_block("CMDLINE: mtdparts=rk29xxnand:0x100@0x200(boot)\n");
        for (what, disk, named) in [
            ("mbr", holding(0, &mbr), "MBR"),
            ("param", holding(0, &param), "Rockchip parameter"),
            ("ext4", holding(0x438, &[0x53, 0xef]), "ext"),
            ("btrfs", holding(0x10040, b"_BHRfS_M"), "btrfs"),
        ] {
            let (path, mut agent) = a_block_agent_holding(&format!("old-backup-{what}"), &disk);
            let table = pollster::block_on(partitions(&mut agent)).expect("nothing failed");
            assert!(
                table.is_none_or(|table| table.format != TableFormat::Gpt),
                "{what}: the old backup is not the table"
            );
            let error = pollster::block_on(plan_repair_table(&mut agent, None))
                .expect_err("the disk's GPT is not what it holds now");
            let said = error.to_string();
            assert!(said.contains("no GPT to repair"), "{said}");
            assert!(said.contains(named), "{said}");
            drop(agent);
            assert!(std::fs::read(&path).expect("the disk") == disk);
            let _ = std::fs::remove_file(&path);
        }
    }

    /// A disk that lost its GPT signature to a bootloader written over the primary is
    /// not repaired over that bootloader.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_recovered_primary_over_a_boot0_is_refused() {
        let mut disk = a_gpt_disk(FIXUP_DISK_SECTORS);
        disk[..1024 * 1024].fill(0);
        let boot0 = crate::testing::allwinner_boot0(24 * 1024);
        disk[16 * 512..16 * 512 + boot0.len()].copy_from_slice(&boot0);
        let (path, mut agent) = a_block_agent_holding("boot0-recovered", &disk);
        let error = pollster::block_on(plan_repair_table(&mut agent, None))
            .expect_err("the repair would overwrite the boot0");
        assert!(
            error
                .to_string()
                .contains("sector 16 holds an Allwinner boot0"),
            "{error}"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// A whole-disk image is still written from sector 0 over a disk whose table was
    /// read from the backup. The plan names the old partitions with the caution, and
    /// so do the plans that author a GPT and write an ID block there.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_whole_disk_image_is_written_over_a_recovered_table() {
        let mut disk = a_gpt_disk(FIXUP_DISK_SECTORS);
        disk[..1024 * 1024].fill(0);
        let (path, mut agent) = a_block_agent_holding("whole-disk", &disk);

        let layout =
            Layout::parse_native("root 4096 2048\n", FIXUP_DISK_SECTORS).expect("a layout");
        let author =
            pollster::block_on(plan_author_gpt(&mut agent, &layout, None)).expect("a plan");
        assert!(author.recovery.is_some());
        assert_eq!(author.describe_recovery(), None, "it lands on no partition");
        let loader =
            crate::codec::rkboot::parse(&crate::firmware::tests::a_loader()).expect("a container");
        let id_block = pollster::block_on(plan_write_id_block(&mut agent, &loader, None))
            .expect("an ID block plans");
        let said = id_block.describe_recovery().expect("it lists partitions");
        assert!(said.contains("can be older"), "{said}");

        let image = a_gpt_disk_with_boot_code(FIXUP_DISK_SECTORS, 512);
        let plan = pollster::block_on(plan_write(&mut agent, 0, image.len() as u64, None))
            .expect("a plan");
        assert!(plan_refusal(&agent, &plan).is_none());
        let said = plan.recovery.as_ref().expect("the backup's").describe();
        assert!(said.contains("signature at sector 1 is gone"), "{said}");
        let Touches::Partitions(over) = &plan.touches else {
            panic!("the old partition is named: {:?}", plan.touches);
        };
        assert_eq!(over[0].name, "boot");
        pollster::block_on(flash(
            &mut agent,
            plan.confirm(),
            &mut SyncReader::new(image.as_slice()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("written and read back");
        drop(agent);
        assert!(std::fs::read(&path).expect("the disk") == image);
        let _ = std::fs::remove_file(&path);
    }

    /// A primary whose entry array is damaged and whose header is intact still says
    /// where the backup is. On a card larger than its image, that is where it is
    /// found, and a write planned from it says which copy the names came from.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_write_aimed_by_a_recovered_table_says_so() {
        let mut disk = a_gpt_disk(8192);
        disk[1024 + 0x38] ^= 0xff; // the first entry's name, in the primary's array
        disk.resize((FIXUP_DISK_SECTORS * 2 * 512) as usize, 0);
        let (path, mut agent) = a_block_agent_holding("recovered-elsewhere", &disk);

        let plan = pollster::block_on(plan_write_partition(&mut agent, "boot", 512, None))
            .expect("the backup names it");
        let said = plan.recovery.as_ref().expect("the plan says so").describe();
        assert!(said.contains("at sector 8191"), "{said}");
        assert!(said.contains("can be older"), "{said}");
        let _ = std::fs::remove_file(&path);
    }

    /// A header whose CRC holds can still name an entry array past the end of the
    /// device. That is damage, and damage does not end the plan of a raw write.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_entry_array_past_the_end_is_damage_and_not_a_failed_plan() {
        let mut disk = vec![0u8; (FIXUP_DISK_SECTORS * 512) as usize];
        let (header, _) =
            crate::testing::gpt_copy(&[gpt_entry(2048, 4095, "boot")], 1, FIXUP_DISK_SECTORS + 9);
        disk[512..1024].copy_from_slice(&header);
        let (path, mut agent) = a_block_agent_holding("array-past-the-end", &disk);
        let plan = pollster::block_on(plan_write(&mut agent, 0, 512, None)).expect("a plan");
        let Touches::UnreadableTable { detail, .. } = &plan.touches else {
            panic!("{:?}", plan.touches);
        };
        assert!(detail.contains("entry array at sector"), "{detail}");
        let _ = std::fs::remove_file(&path);
    }

    /// A parameter layout whose partition covers a sector the medium keeps a copy in
    /// is refused, and so is a medium the loader's answer contradicts.
    #[test]
    fn a_parameter_is_not_authored_under_a_partition_or_on_the_wrong_medium() {
        let author = |medium_reply: &[u8; 4], scanned: bool, text: &str, medium| {
            let mut steps = scripted_info(1);
            steps.extend(scripted_chip_version(3));
            steps.extend(crate::testing::scripted_storage_medium_of(4, medium_reply));
            if scanned {
                steps.extend(scripted_no_table(5));
            }
            let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));
            let layout = Layout::parse_native(text, FLASH_SECTORS).expect("a layout");
            let error = pollster::block_on(plan_author_param(
                &mut agent,
                ParamAuthorSource::Layout(&layout),
                medium,
                None,
            ))
            .expect_err("refused");
            error.to_string()
        };
        let (emmc, nand) = ([2, 0, 0, 0], [1, 0, 0, 0]);

        let why = author(&emmc, true, "uboot 0x2000 0x2000\n", ParamMedium::Emmc);
        assert!(why.contains("'uboot' covers sector 0x2000"), "{why}");
        let why = author(&emmc, false, "uboot 0x4000 0x2000\n", ParamMedium::Nand);
        assert!(why.contains("the loader is addressing eMMC"), "{why}");
        let why = author(&nand, false, "uboot 0x4000 0x2000\n", ParamMedium::Emmc);
        assert!(why.contains("Author the NAND form"), "{why}");
    }

    /// Authoring a GPT over an Allwinner boot0 would destroy the bootloader the
    /// board reads from sector 16, so the plan refuses, and nothing is written.
    #[cfg(target_os = "linux")]
    #[test]
    fn authoring_a_gpt_over_an_allwinner_boot0_is_refused() {
        let disk = an_allwinner_card();
        let (path, mut agent) = a_block_agent_holding("boot0-author", &disk);
        let layout = Layout::parse_native("boot 2048 2048\n", FIXUP_DISK_SECTORS)
            .expect("a well-formed layout");

        let error = pollster::block_on(plan_author_gpt(&mut agent, &layout, None))
            .expect_err("the new table would overwrite the boot0");
        let Error::InvalidRequest(why) = &error else {
            panic!("a refusal: {error:?}");
        };
        assert!(
            why.starts_with(
                "sector 16 holds an Allwinner boot0 (eGON.BT0, checksum intact). The new GPT is \
                 written over sectors 0-33"
            ),
            "{why}"
        );
        drop(agent);
        assert_eq!(
            std::fs::read(&path).expect("the disk"),
            disk,
            "nothing written"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// A write from sector 0 of an Allwinner card begins on its MBR, and reaches the
    /// boot0 at sector 16. The plan names the boot0 by the sector it begins at.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_write_from_sector_zero_names_the_boot0_it_reaches() {
        let disk = an_allwinner_card();
        let (path, mut agent) = a_block_agent_holding("boot0-reach", &disk);

        let plan = pollster::block_on(plan_write(&mut agent, 0, 1024 * 512, None)).expect("a plan");
        assert_eq!(
            plan.unpartitioned[0].describe(),
            "sectors 0-1023 lie outside every partition, and hold an Allwinner boot0 \
             (eGON.BT0, checksum intact) from sector 16"
        );

        // A write that ends before sector 16 does not reach it, and names nothing.
        let short = pollster::block_on(plan_write(&mut agent, 0, 8 * 512, None)).expect("a plan");
        assert_eq!(
            short.unpartitioned[0].describe(),
            "sectors 0-7 lie outside every partition"
        );
        drop(agent);
        let _ = std::fs::remove_file(&path);
    }

    // A firmware package small enough for a scratch file.
    fn a_small_package() -> Vec<u8> {
        crate::testing::firmware_package_for_a_small_disk()
    }

    /// The sectors of the scratch disk a firmware test writes to: 4 MiB.
    #[cfg(target_os = "linux")]
    const FIRMWARE_DISK_SECTORS: u64 = 0x2000;

    /// A whole package, planned and written onto a disk, lands where its parameter
    /// says: each image in its partition, a GPT the codec reads back with the
    /// pinned GUID and the growing partition ending at the last usable sector, and
    /// an ID block at sector 64 that checks against its own header.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_firmware_package_lands_where_its_parameter_says_and_reads_back() {
        let (path, mut agent) = a_block_agent("firmware", FIRMWARE_DISK_SECTORS);
        let bytes = a_small_package();
        let package = crate::firmware::tests::read_package(&bytes).expect("intact");

        let plan = pollster::block_on(plan_firmware(&mut agent, &package, None))
            .expect("a package that fits plans");
        assert!(
            firmware_refusal(&agent, &plan).is_none(),
            "a disk has no loader to refuse"
        );
        assert_eq!(plan.capability, LoaderCapability::NoLoader);
        let order: Vec<(u64, bool)> = plan
            .runs
            .iter()
            .map(|run| (run.lba, matches!(run.source, RunSource::Package { .. })))
            .collect();
        assert_eq!(
            order,
            [
                (0x800, true),
                (0xc00, true),
                (FIRMWARE_DISK_SECTORS - 33, false),
                (0, false),
                (64, false),
            ],
            "the images in file order, then the backup GPT and the primary, then the ID \
             block last"
        );
        assert_eq!(plan.skipped.len(), 1, "the packing tool's list");

        let mut source = SyncReader::new(bytes.as_slice());
        pollster::block_on(write_firmware(
            &mut agent,
            plan.confirm(),
            Some(&mut source),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the write lands and reads back");
        drop(agent);

        let disk = std::fs::read(&path).expect("the disk");
        let at = |lba: u64| (lba * 512) as usize;
        assert!(disk[at(0x800)..at(0x800) + 5000].iter().all(|&b| b == 0x55));
        assert!(
            disk[at(0x800) + 5000..at(0x800) + 5120]
                .iter()
                .all(|&b| b == 0),
            "padding"
        );
        assert!(disk[at(0xc00)..at(0xc00) + 3000].iter().all(|&b| b == 0x66));

        let id_block = &disk[at(64)..at(64) + package.id_block.bytes.len()];
        assert_eq!(id_block, package.id_block.bytes.as_slice());
        idb::check(id_block).expect("the ID block checks against its own header");

        let header = gpt::parse_header(&disk[at(1)..at(2)]).expect("a primary GPT");
        let entries = gpt::parse_entries(&header, &disk[at(2)..at(34)]).expect("its entry array");
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["uboot", "boot", "rootfs"]);
        assert_eq!(entries[2].last_lba, FIRMWARE_DISK_SECTORS - 34);
        assert_eq!(
            entries[2].unique_guid,
            gpt::Guid::parse("614e0000-0000-4b53-8000-1d28000054a9").expect("a GUID")
        );

        let _ = std::fs::remove_file(&path);
    }

    /// An image larger than the partition its parameter names is refused at the
    /// plan, before anything is confirmed.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_package_image_larger_than_its_partition_is_refused_at_the_plan() {
        let (path, mut agent) = a_block_agent("firmware-too-big", FIRMWARE_DISK_SECTORS);
        let mut package = crate::firmware::tests::read_package(&a_small_package()).expect("intact");
        package.images[0].bytes = 0x401 * 512;
        let error = pollster::block_on(plan_firmware(&mut agent, &package, None))
            .expect_err("too big for uboot");
        assert!(error.to_string().contains("'uboot'"), "{error}");
        let _ = std::fs::remove_file(&path);
    }

    /// An image entry that names no partition has nowhere to go, and is refused.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_package_entry_for_no_partition_is_refused_at_the_plan() {
        let (path, mut agent) = a_block_agent("firmware-no-partition", FIRMWARE_DISK_SECTORS);
        let mut package = crate::firmware::tests::read_package(&a_small_package()).expect("intact");
        package.images[1].name = "recovery".to_string();
        let error = pollster::block_on(plan_firmware(&mut agent, &package, None))
            .expect_err("no recovery partition");
        assert!(error.to_string().contains("names no partition"), "{error}");
        let _ = std::fs::remove_file(&path);
    }

    /// A package past 4 GiB plans every run at its true offset. An image that
    /// begins past 4 GiB into the file streams from there, and an image larger than
    /// 4 GiB is planned whole. The device is a sparse file of 16 GiB, of which the
    /// plan reads only the first sectors and the table lookup's.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_package_past_four_gib_plans_at_its_true_offsets() {
        let path = std::env::temp_dir().join(format!(
            "pyrographer-firmware-past-4gib-{}.img",
            std::process::id()
        ));
        std::fs::File::create(&path)
            .and_then(|file| file.set_len(16 << 30))
            .expect("a sparse scratch file");
        let agent =
            crate::block::agent_over_file(&path, 16 << 30, 512, crate::block::Access::Write)
                .expect("an agent");
        let mut agent = FlashAgent::<crate::transport::testing::ScriptedTransport>::Block(agent);
        let mut package = crate::firmware::tests::read_package(&a_small_package()).expect("intact");
        let (offset, bytes) = (0x1_4010_e000, 0x1_4000_da00);
        package.images.push(crate::firmware::PartitionImage {
            name: "rootfs".to_string(),
            path: "Image/rootfs.img".to_string(),
            offset,
            bytes,
            fingerprint: crate::firmware::Fingerprint::default(),
        });

        let plan = pollster::block_on(plan_firmware(&mut agent, &package, None))
            .expect("a package past 4 GiB plans");
        let rootfs = plan
            .runs
            .iter()
            .find(|run| run.what.contains("'rootfs'"))
            .expect("a run for rootfs");
        assert!(
            matches!(rootfs.source, RunSource::Package { offset: at, .. } if at == offset),
            "{:?}",
            rootfs.source
        );
        assert_eq!(
            (rootfs.lba, rootfs.bytes, rootfs.sectors),
            (0x1000, bytes, bytes.div_ceil(512))
        );
        drop(agent);
        let _ = std::fs::remove_file(&path);
    }

    /// A package planned over a card another board booted from names what it
    /// destroys. Each run says which of the card's own partitions it lands on, and
    /// the boot0 under the primary GPT is named rather than refused, because a
    /// package replaces the boot chain.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_firmware_plan_names_the_partitions_and_the_bootloader_it_replaces() {
        let (path, mut agent) = a_block_agent_holding("firmware-over-boot0", &an_allwinner_card());
        let package = crate::firmware::tests::read_package(&a_small_package()).expect("intact");

        let plan = pollster::block_on(plan_firmware(&mut agent, &package, None))
            .expect("a package plans over another board's card");
        assert_eq!(plan.boot_stage.map(|stage| stage.sector), Some(16));
        let said = plan.describe_boot_stage().expect("the plan names it");
        assert!(
            said.contains("Sector 16") && said.contains("Allwinner boot0"),
            "{said}"
        );
        assert_eq!(plan.boot_fixup, None);

        let uboot = plan
            .runs
            .iter()
            .find(|run| run.lba == 0x800)
            .expect("the uboot image");
        let Touches::Partitions(overlaps) = &uboot.touches else {
            panic!("the card's MBR is read: {:?}", uboot.touches);
        };
        assert_eq!(overlaps.len(), 1, "{overlaps:?}");
        assert_eq!(overlaps[0].first_lba, 2048, "the card's own partition");
        assert!(overlaps[0].holds.is_some(), "what it holds was read");
        drop(agent);
        let _ = std::fs::remove_file(&path);
    }

    /// A package written over a disk that carries the JH7110 fix-up keeps it, as
    /// every GPT write does, and the plan says so.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_firmware_write_keeps_the_jh7110_fixup() {
        let (path, mut agent) = a_block_agent_holding("firmware-fixup", &a_jh7110_disk());
        let bytes = a_small_package();
        let package = crate::firmware::tests::read_package(&bytes).expect("intact");
        let kept = splhdr::DiskFixup {
            backup_offset: splhdr::DEFAULT_BOFS,
        };

        let plan = pollster::block_on(plan_firmware(&mut agent, &package, None)).expect("plan");
        assert_eq!(plan.boot_fixup, Some(kept));
        let said = plan.describe_boot_fixup().expect("the plan states it");
        assert!(said.contains("inside partition 'rootfs'"), "{said}");

        let mut source = SyncReader::new(bytes.as_slice());
        pollster::block_on(write_firmware(
            &mut agent,
            plan.confirm(),
            Some(&mut source),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("written and read back");
        drop(agent);

        let disk = std::fs::read(&path).expect("the disk");
        assert_eq!(splhdr::DiskFixup::find(&disk), Some(kept));
        let header = gpt::parse_header(&disk[512..1024]).expect("the primary checks");
        gpt::parse_entries(&header, &disk[1024..34 * 512]).expect("its array");
        let _ = std::fs::remove_file(&path);
    }

    /// A package that changed between the plan and the write is refused at the
    /// first mebibyte that differs, before that mebibyte is written. The image
    /// before it landed and read back; the partition table and the ID block, which
    /// go last, were never written.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_package_changed_since_its_plan_is_refused_before_the_change_is_written() {
        let (path, mut agent) = a_block_agent("firmware-changed", FIRMWARE_DISK_SECTORS);
        let bytes = a_small_package();
        let package = crate::firmware::tests::read_package(&bytes).expect("intact");
        let plan = pollster::block_on(plan_firmware(&mut agent, &package, None)).expect("plan");

        let second = &package.images[1];
        let mut changed = bytes.clone();
        changed[second.offset as usize + 7] ^= 0xff;
        let mut source = SyncReader::new(changed.as_slice());
        let error = pollster::block_on(write_firmware(
            &mut agent,
            plan.confirm(),
            Some(&mut source),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the second image is not the one planned");
        assert!(
            matches!(error, Error::ImageChanged { offset } if offset == second.offset),
            "{error}"
        );
        drop(agent);

        let disk = std::fs::read(&path).expect("the disk");
        let at = |lba: u64| (lba * 512) as usize;
        assert!(
            disk[at(0x800)..at(0x800) + 5000].iter().all(|&b| b == 0x55),
            "the first image was written"
        );
        assert!(
            disk[at(0xc00)..].iter().all(|&b| b == 0),
            "nothing of the second image, and no backup GPT"
        );
        assert!(
            disk[..at(0x800)].iter().all(|&b| b == 0),
            "no primary GPT and no ID block"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// A plan that streams images needs the package again at the write, and one
    /// given none is refused before anything is written.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_package_write_with_no_package_is_refused() {
        let (path, mut agent) = a_block_agent("firmware-no-source", FIRMWARE_DISK_SECTORS);
        let package = crate::firmware::tests::read_package(&a_small_package()).expect("intact");
        let plan = pollster::block_on(plan_firmware(&mut agent, &package, None)).expect("plan");
        let error = pollster::block_on(write_firmware(
            &mut agent,
            plan.confirm(),
            None,
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("no package");
        assert!(error.to_string().contains("no package"), "{error}");
        let disk = std::fs::read(&path).expect("the disk");
        assert!(disk.iter().all(|&b| b == 0), "nothing was written");
        let _ = std::fs::remove_file(&path);
    }

    /// The ID block alone lands at sector 64 and leaves the rest of the disk as it
    /// was.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_id_block_alone_lands_at_sector_64() {
        let (path, mut agent) = a_block_agent("id-block", 256);
        let loader =
            crate::codec::rkboot::parse(&crate::firmware::tests::a_loader()).expect("a container");
        let plan = pollster::block_on(plan_write_id_block(&mut agent, &loader, None))
            .expect("an ID block plans");
        assert_eq!(plan.what, FirmwareWrite::IdBlock);
        assert_eq!(plan.runs.len(), 1);
        assert_eq!(plan.runs[0].lba, 64);
        assert!(!plan.needs_package());

        pollster::block_on(write_firmware(
            &mut agent,
            plan.confirm(),
            None,
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("written and read back");
        drop(agent);

        let disk = std::fs::read(&path).expect("the disk");
        let built = idb::build(&loader).expect("builds");
        assert_eq!(
            &disk[64 * 512..64 * 512 + built.bytes.len()],
            built.bytes.as_slice()
        );
        assert!(
            disk[..64 * 512].iter().all(|&b| b == 0),
            "nothing before it"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// The ID block plan asks a rockusb loader for its capability reply. A reply
    /// without `NEW_IDB`, and a failed query, are both refused, with the reason;
    /// a reply that sets it passes. The refusal is asked of the plan and is the
    /// one the write makes.
    #[test]
    fn a_rockusb_id_block_needs_a_loader_that_claims_new_idb() {
        use crate::codec::bot::Direction;
        use crate::codec::rockusb::Opcode;
        use crate::testing::{cbw, csw_failed, csw_passed};

        let soc = Soc::parse("rk3576").expect("pinned");
        let loader =
            crate::codec::rkboot::parse(&crate::firmware::tests::a_loader()).expect("a container");
        let plan_with = |reply: [u8; 8], failed: bool| {
            // The plan's commands take tags 1 to 15, so the capability query is 16.
            let mut steps = scripted_plan(1);
            steps.push(cbw(16, 8, Direction::In, Opcode::ReadCapability, 0, 0));
            steps.push(Step::Reply(reply.to_vec()));
            steps.push(if failed {
                csw_failed(16)
            } else {
                csw_passed(16)
            });
            let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));
            let plan = pollster::block_on(plan_write_id_block(&mut agent, &loader, Some(soc)))
                .expect("a plan");
            (agent, plan)
        };

        let (agent, plan) = plan_with([0, 0x01, 0, 0, 0, 0, 0, 0], false);
        assert!(firmware_refusal(&agent, &plan).is_none(), "NEW_IDB is set");

        let (agent, plan) = plan_with([0xff, 0x02, 0, 0, 0, 0, 0, 0], false);
        let refused = firmware_refusal(&agent, &plan).expect("NEW_IDB is clear");
        assert!(refused.to_string().contains("NEW_IDB"), "{refused}");

        let (agent, plan) = plan_with([0; 8], true);
        assert!(matches!(plan.capability, LoaderCapability::NotAnswered(_)));
        let refused = firmware_refusal(&agent, &plan).expect("no answer");
        assert!(refused.to_string().contains("did not answer"), "{refused}");
    }

    /// The loader container's own claim is judged as an upload judges it: a
    /// container built for another SoC is refused before its ID block is written.
    #[test]
    fn an_id_block_from_another_socs_container_is_refused() {
        use crate::codec::bot::Direction;
        use crate::codec::rockusb::Opcode;
        use crate::testing::{cbw, csw_passed};

        let soc = Soc::parse("rk3576").expect("pinned");
        let mut loader =
            crate::codec::rkboot::parse(&crate::firmware::tests::a_loader()).expect("a container");
        loader.chip = Some(*b"8853");
        let mut steps = scripted_plan(1);
        steps.push(cbw(16, 8, Direction::In, Opcode::ReadCapability, 0, 0));
        steps.push(Step::Reply(vec![0, 0x01, 0, 0, 0, 0, 0, 0]));
        steps.push(csw_passed(16));
        let mut agent = FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(steps)));
        let plan = pollster::block_on(plan_write_id_block(&mut agent, &loader, Some(soc)))
            .expect("a plan");
        let refused = firmware_refusal(&agent, &plan).expect("the wrong container");
        assert!(
            matches!(refused, Error::LoaderBlobMismatch { .. }),
            "{refused:?}"
        );
    }

    /// A container a tool unpacks is refused by its first bytes, and an ID block
    /// is not.
    #[test]
    fn image_refusal_names_the_containers_a_raw_write_refuses() {
        assert!(image_refusal(b"RKFW").is_some());
        assert!(image_refusal(b"RKAF").is_some());
        assert!(image_refusal(b"LDR ").is_some());
        assert!(image_refusal(b"BOOT").is_some());
        assert!(
            image_refusal(b"RKNS").is_none(),
            "an ID block is written raw"
        );
        assert!(image_refusal(&[0u8; 4]).is_none());
        assert!(
            image_refusal(b"RK").is_none(),
            "too short to begin anything"
        );
    }

    /// A compressed stream, a sparse image and an archive are each refused by
    /// their first bytes, and each refusal says what to run first.
    #[test]
    fn image_refusal_names_the_files_a_tool_unpacks_first() {
        let refused = |head: &[u8]| {
            image_refusal(head)
                .map(|error| error.to_string())
                .unwrap_or_else(|| panic!("{head:02x?} is refused"))
        };

        let xz = refused(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00, 0x00, 0x04]);
        assert!(
            xz.contains("an xz stream") && xz.contains("`xz -dk`"),
            "{xz}"
        );
        let gzip = refused(&[0x1f, 0x8b, 0x08, 0x00]);
        assert!(
            gzip.contains("a gzip stream") && gzip.contains("`gzip -dk`"),
            "{gzip}"
        );
        assert!(refused(&[0x28, 0xb5, 0x2f, 0xfd]).contains("a zstd stream"));
        assert!(refused(&[0x04, 0x22, 0x4d, 0x18]).contains("an LZ4 frame"));
        assert!(refused(b"BZh9").contains("a bzip2 stream"));

        let sparse = refused(&crate::codec::sparse::MAGIC);
        assert!(sparse.contains("`simg2img`"), "{sparse}");

        assert!(refused(b"PK\x03\x04").contains("a zip archive"));
        let mut tar = vec![0u8; IMAGE_HEAD_LEN];
        tar[257..263].copy_from_slice(b"ustar\0");
        assert!(refused(&tar).contains("a tar archive"));
    }

    /// A UF2 file, an SB2 file and an Amlogic package are each refused by their
    /// first bytes, and each refusal says what the file is for.
    #[test]
    fn image_refusal_names_the_files_a_device_or_its_tool_unpacks() {
        let refused = |head: &[u8]| {
            image_refusal(head)
                .map(|error| error.to_string())
                .unwrap_or_else(|| panic!("{head:02x?} is refused"))
        };

        let uf2 = crate::testing::uf2_block(
            crate::codec::uf2::FLAG_FAMILY_ID,
            0x1000_0000,
            &[0x11; 256],
            0,
            1024,
            0xe48b_ff56,
        );
        let uf2 = refused(&uf2);
        assert!(
            uf2.contains("a UF2 file of 1024 blocks for the Raspberry Pi RP2040")
                && uf2.contains("Copy the file to the drive"),
            "{uf2}"
        );

        let mut sb2 = crate::testing::sb21_header(0x2_0000, [2, 964, 0]);
        sb2.resize(IMAGE_HEAD_LEN, 0);
        let sb2 = refused(&sb2);
        assert!(
            sb2.contains("an NXP Secure Binary 2.1 file (product version 2.964.0, ")
                && sb2.contains("`blhost receive-sb-file`"),
            "{sb2}"
        );

        let mut package = vec![0u8; IMAGE_HEAD_LEN];
        package[4..8].copy_from_slice(&2u32.to_le_bytes());
        package[8..12].copy_from_slice(&0x27b5_1956u32.to_le_bytes());
        package[24..28].copy_from_slice(&14u32.to_le_bytes());
        let package = refused(&package);
        assert!(
            package.contains("an Amlogic upgrade package (format version 2) of 14 files"),
            "{package}"
        );
    }

    /// An image that is what it says it is goes through, whatever it holds.
    #[test]
    fn image_refusal_passes_a_raw_image() {
        // A whole-disk image: an MBR's signature and nothing else in its first
        // sector.
        let mut disk = vec![0u8; IMAGE_HEAD_LEN];
        disk[510..512].copy_from_slice(&[0x55, 0xaa]);
        assert!(image_refusal(&disk).is_none());

        // A FIT U-Boot, an Android boot image, and a SquashFS root.
        assert!(image_refusal(&[0xd0, 0x0d, 0xfe, 0xed]).is_none());
        assert!(image_refusal(b"ANDROID!").is_none());
        assert!(image_refusal(b"hsqs\0\0\0\0").is_none());

        // A bootloader, which is written raw at the sector its BootROM reads.
        let boot0 = crate::testing::allwinner_boot0(24 * 1024);
        assert!(image_refusal(&boot0[..IMAGE_HEAD_LEN]).is_none());

        // An ESP-IDF application, which a flash holds as it is, and a U-Boot
        // legacy image.
        let esp = crate::testing::esp_app_image(0x0009, "hello_world", "v1.0");
        assert!(image_refusal(&esp).is_none());
        assert!(image_refusal(&[0x27, 0x05, 0x19, 0x56]).is_none());
    }

    /// `flash` refuses a firmware package written raw, from its first bytes,
    /// before a command reaches the device. The empty script after the plan proves
    /// it: a write, or even the loader re-check, would find nothing scripted.
    #[test]
    fn flash_refuses_a_package_written_raw_before_touching_the_device() {
        let soc = Soc::parse("rk3576").expect("pinned");
        let bytes = a_small_package();
        let mut agent =
            FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(scripted_plan(1))));
        let plan = pollster::block_on(plan_write(&mut agent, 0x800, bytes.len() as u64, Some(soc)))
            .expect("a plan");
        let error = pollster::block_on(flash(
            &mut agent,
            plan.confirm(),
            &mut SyncReader::new(bytes.as_slice()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("a package is not written raw");
        assert!(error.to_string().contains("firmware package"), "{error}");
        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }

    /// `flash` refuses a compressed image the same way, before a command reaches
    /// the device.
    #[test]
    fn flash_refuses_a_compressed_image_before_touching_the_device() {
        let soc = Soc::parse("rk3576").expect("pinned");
        let mut bytes = vec![0u8; 4096];
        bytes[..6].copy_from_slice(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00]);
        let mut agent =
            FlashAgent::Rockusb(RockusbAgent::new(ScriptedTransport::new(scripted_plan(1))));
        let plan = pollster::block_on(plan_write(&mut agent, 0x800, bytes.len() as u64, Some(soc)))
            .expect("a plan");
        let error = pollster::block_on(flash(
            &mut agent,
            plan.confirm(),
            &mut SyncReader::new(bytes.as_slice()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("an xz stream is not written raw");
        assert!(error.to_string().contains("an xz stream"), "{error}");
        let FlashAgent::Rockusb(agent) = &agent else {
            unreachable!("the test built a Rockusb agent")
        };
        agent.transport().assert_drained();
    }
}
