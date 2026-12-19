//! The bootstrap that brings an Ingenic XBurst board from its USB boot ROM to a
//! DFU-capable U-Boot.
//!
//! An Ingenic SoC in USB boot runs its boot ROM and nothing else. DRAM is
//! uninitialized, and the boot ROM has no flash primitive. This module uploads a
//! loader in two stages over the boot ROM's `VR_*` vendor protocol. A DRAM-init
//! stage goes into SRAM, and then a DFU-capable U-Boot goes into the DRAM that
//! stage brought up. The board then jumps into U-Boot, tears down its boot ROM USB
//! device, and re-enumerates as a DFU gadget, which speaks the protocol in
//! [`dfu`](crate::codec::dfu). This module is the Ingenic counterpart of the
//! Rockchip [`download_boot`](super::download_boot).
//!
//! The byte layouts are sans-I/O codecs in [`ingenic_boot`]. That module builds the
//! `VR_*` requests as transport-neutral SETUP packets, and parses the 8-byte
//! identifying magic. This module is the I/O half. It runs the control-and-bulk
//! sequence that carries a loader to the device. Progress and cancellation work as
//! they do in the flash verbs.
//!
//! # The sequence
//!
//! First the board is identified, before anything is uploaded. `VR_GET_CPU_INFO`
//! returns an 8-byte magic. Then two reads of the boot ROM's memory return the SoC
//! ID register and a window of eFuse words. They name the family and the grade.
//! [`BootRomIdentity`] holds all three.
//!
//! This is the **only** point in the flow where any of them is available. A
//! running U-Boot answers DFU, which has no such request. The identity has the role
//! the Rockchip `chipver` reply has: pinnable bytes that arm the write gate. A
//! memory read that fails leaves its part of the identity empty, and the bootstrap
//! goes on.
//!
//! Then each stage runs these steps:
//!
//! 1. `VR_SET_DATA_ADDRESS`, where the stage loads
//! 2. `VR_SET_DATA_LENGTH`, how long it is, padded to whole 32-byte lines
//! 3. The payload over the bulk OUT pipe, with the padding
//! 4. For stage1, `VR_PROGRAM_START1` (run from SRAM). For stage2,
//!    `VR_FLUSH_CACHES` and then `VR_PROGRAM_START2` (run from DRAM)
//!
//! The stage2 jump tears the boot ROM's USB device down.
//!
//! # Hardware verification
//!
//! No Ingenic hardware has run this driver. Every hardware-facing choice here is
//! **\[UNVERIFIED\]** until a bench session pins it, and the sequence is the one
//! thingino-dfu runs **\[COMMUNITY\]**. A driver built only against a scripted
//! transport can still be wrong on hardware: the Rockchip download-boot needed
//! corrections on a real RK3576. The open choices are these:
//!
//! - Whether the boot ROM's memory read reaches the SoC ID register and the eFuse
//!   window **\[CONTESTED\]**, as [`SOC_ID_ADDRESS`](ingenic_boot::SOC_ID_ADDRESS)
//!   explains
//! - The load and entry addresses, which the caller supplies. [`STAGE1_LOAD_ADDRESS`]
//!   and [`STAGE1_ENTRY_ADDRESS`] are the family-wide defaults
//! - The DRAM settle time after stage1, [`DEFAULT_SETTLE_MS`]
//! - How the stage2 jump appears to the host
//!
//! The boot ROM may answer the stage2 jump, drop off the bus, or let the request
//! time out as it starts U-Boot. This driver takes every one of those as the jump,
//! because only the DFU gadget appearing afterward proves it worked. A caller
//! watches for that gadget.
//!
//! The tests pin the wire format against a scripted transport: the exact SETUP of
//! every `VR_*` transfer, and the exact bytes of every bulk chunk.

use crate::codec::ingenic_boot::{self, BootRomIdentity, CpuInfo, Setup};
use crate::discovery::{DeviceInfo, Mode, Vendor};
use crate::progress::{Cancel, Progress, ProgressSink};
use crate::transport::{Control, Transport};
use crate::{Error, Result};
use std::time::Duration;

/// The largest bulk window one write puts on the wire.
///
/// The boot ROM knows the total from `VR_SET_DATA_LENGTH`, so the payload can be
/// split across any number of bulk writes. They concatenate into one stream on the
/// wire. Chunking only advances progress and gives cancellation a boundary to stop
/// at, as the Rockchip download-boot's chunked control transfers do. The size
/// carries no protocol meaning.
pub(crate) const BULK_CHUNK: usize = 64 * 1024;

/// Where stage1, the DRAM-init SPL, loads in the USB bootstrap.
///
/// It is the same on every XBurst part thingino-dfu supports, T10 through A1. A
/// stage1 file built for booting from flash starts with a 2 KiB boot header, and
/// loaded here its code lands at [`STAGE1_ENTRY_ADDRESS`]. A caller can offer this
/// as a default without knowing the exact part. **\[COMMUNITY\]** thingino-dfu's
/// DFU bootstrap. A build that links its SPL elsewhere overrides it.
pub const STAGE1_LOAD_ADDRESS: u32 = 0x8000_1000;

/// Where stage1 starts: [`STAGE1_LOAD_ADDRESS`] plus the
/// [`BOOT_HEADER_LEN`](ingenic_boot::BOOT_HEADER_LEN) a flash-built stage1 starts
/// with. **\[COMMUNITY\]** thingino-dfu.
pub const STAGE1_ENTRY_ADDRESS: u32 = 0x8000_1800;

/// The load-and-entry address of stage2, the DFU-capable U-Boot, in the DRAM stage1
/// brought up.
///
/// It is uniform across the family, as [`STAGE1_LOAD_ADDRESS`] is. It is also the
/// classic Ingenic U-Boot link address, DRAM base `0x8000_0000` plus 1 MiB. The value
/// is **\[COMMUNITY\]**, from thingino-dfu.
pub const UBOOT_LOAD_ADDRESS: u32 = 0x8010_0000;

/// The default DRAM-init settle after stage1, in milliseconds: the time the memory
/// controller needs to bring DRAM up before stage2 can be loaded into it.
///
/// thingino-dfu's DFU bootstrap waits 1000 ms on every part **\[COMMUNITY\]**. This
/// default waits twice that. A wait that is too long costs a second, and one that is
/// too short leaves stage2 in DRAM that is not ready. A caller offers it as an
/// editable starting point.
pub const DEFAULT_SETTLE_MS: u32 = 2000;

/// How long a read of the boot ROM's memory waits for its bulk reply.
///
/// thingino-dfu waits two seconds. A reply that does not come by then is not
/// coming, and the identity goes on without it. **\[COMMUNITY\]**
const MEMORY_READ_DEADLINE: Duration = Duration::from_secs(2);

/// Where a stage1 starts, given where it loads.
///
/// A stage1 built for booting from flash starts with a boot header, and its code
/// starts [`BOOT_HEADER_LEN`](ingenic_boot::BOOT_HEADER_LEN) bytes in. Any other
/// stage1 starts at its first byte. A front-end offers this as the entry it fills
/// in, and shows it.
pub fn stage1_entry(stage1: &[u8], load_address: u32) -> u32 {
    if ingenic_boot::has_boot_header(stage1) {
        load_address.wrapping_add(ingenic_boot::BOOT_HEADER_LEN)
    } else {
        load_address
    }
}

/// One stage of an Ingenic bootstrap: a named blob, where it loads, and where it
/// runs.
///
/// The load and entry addresses are per-SoC facts the caller supplies. The Ingenic
/// boot ROM takes an explicit address, where the Rockchip download-boot selects a
/// region with a fixed `wIndex`. The addresses are **\[UNVERIFIED\]** until a
/// board's own loader build pins them.
#[derive(Debug, Clone)]
pub struct Stage {
    /// The stage's name, for progress and for an error that names the stage the
    /// boot ROM refused. The name separates a bad DRAM init from a U-Boot too large
    /// for the memory it was told to load into.
    pub name: String,
    /// The blob bytes, uploaded over the bulk pipe exactly as given.
    pub data: Vec<u8>,
    /// The address `VR_SET_DATA_ADDRESS` points the upload at.
    pub load_address: u32,
    /// The address `VR_PROGRAM_START1`/`VR_PROGRAM_START2` jumps to.
    ///
    /// It is a separate field because the boot ROM takes the two as separate
    /// values. A stage1 with a boot header starts past it, and [`stage1_entry`]
    /// computes that. A U-Boot starts where it loads.
    pub entry_address: u32,
    /// Milliseconds to settle after this stage is started. For stage1, it is the
    /// time the memory controller needs to bring DRAM up before stage2 is loaded
    /// into it, [`DEFAULT_SETTLE_MS`] by default. If the delay is not honored,
    /// stage2 can land in memory that is not yet ready.
    pub settle_ms: u32,
}

impl Stage {
    /// Wrap a transport failure with which stage it hit and what the driver was
    /// doing, keeping the cause.
    fn failed(&self, doing: &str, cause: Error) -> Error {
        Error::StoppedPartway {
            what: format!(
                "bootstrapping the Ingenic board failed while {doing} for stage '{}'",
                self.name
            ),
            cause: Box::new(cause),
            then: None,
        }
    }

    /// Wrap a bulk-upload failure with the offset in the stage where it stopped. A
    /// stage too large for its target memory then reports how many bytes the boot
    /// ROM accepted, not a bare "the write failed".
    fn failed_at(&self, done_in_stage: usize, cause: Error) -> Error {
        Error::StoppedPartway {
            what: format!(
                "uploading the Ingenic stage '{}' failed at byte {} of {}",
                self.name,
                done_in_stage,
                self.data.len()
            ),
            cause: Box::new(cause),
            then: None,
        }
    }
}

/// A two-stage Ingenic loader: a DRAM-init blob, then an optional DFU-capable
/// U-Boot.
///
/// Stage1 runs from SRAM with `VR_PROGRAM_START1`. An optional stage2 runs from the
/// DRAM stage1 brought up, with `VR_PROGRAM_START2`. A loader with no stage2
/// initializes DRAM and stops. That partial bootstrap is useful only for probing,
/// because nothing then re-enumerates.
#[derive(Debug, Clone)]
pub struct IngenicLoader {
    /// The DRAM-init stage (the SPL), run from SRAM.
    pub stage1: Stage,
    /// The DFU-capable U-Boot, run from DRAM. With `None`, the bootstrap stops
    /// after DRAM init.
    pub stage2: Option<Stage>,
}

/// One entry in a bootstrap's upload plan: a stage, and whether starting it is the
/// jump into U-Boot.
///
/// The jump into U-Boot is the only start that is preceded by a cache flush, and
/// the only one that tears the boot ROM's USB device down.
struct PlanStep<'a> {
    stage: &'a Stage,
    into_uboot: bool,
}

/// Upload a loader to an Ingenic boot-ROM board, and return the identity it
/// reported.
///
/// The board is identified first, by [`identify`], and then each stage is uploaded
/// and started in turn. Every upload is padded to whole 32-byte lines
/// ([`UPLOAD_ALIGN`](ingenic_boot::UPLOAD_ALIGN)). Progress is reported in bytes of
/// padded payload.
///
/// A stage1 with a boot header started at its first byte runs the header as code.
/// That loader is refused before the board is touched.
///
/// [`cancel`](Cancel) is checked before identification, before each bulk chunk,
/// again before each stage's start request, and while stage1's delay runs. A canceled
/// bootstrap therefore stops between transfers, never mid-transfer, and never starts
/// a stage it has not fully uploaded. A cancel after the jump into U-Boot has no
/// effect.
///
/// The boot ROM runs a stage1 once per power-up **\[COMMUNITY\]**. A bootstrap that
/// fails or is canceled after stage1 started says to power-cycle the board before
/// trying again.
///
/// The caller records the returned [`BootRomIdentity`] as the board's identity,
/// and arms the write gate with it through a [`CarriedIdentity`]. This is the only
/// place it can be read, as the module documentation explains. On success, the
/// board re-enumerates as a DFU gadget, a different device on the bus. The caller
/// must discover and open it again, as after the Rockchip loader re-enumerates.
pub async fn download_boot<T: Transport>(
    transport: &mut T,
    loader: &IngenicLoader,
    progress: ProgressSink<'_>,
    cancel: &Cancel,
) -> Result<BootRomIdentity> {
    if loader.stage1.data.is_empty() {
        return Err(Error::InvalidRequest(
            "the Ingenic loader has an empty stage1, so there is no DRAM-init code to upload"
                .to_string(),
        ));
    }
    if let Some(stage2) = &loader.stage2
        && stage2.data.is_empty()
    {
        return Err(Error::InvalidRequest(format!(
            "the stage2 '{}' is empty. Nothing would be loaded, and the board would jump into \
             DRAM that holds no code",
            stage2.name
        )));
    }
    check_stage1(&loader.stage1)?;
    if cancel.is_canceled() {
        return Err(Error::Canceled);
    }

    // Identify before uploading anything: the identity is only available now, and
    // a ROM that does not answer here is one there is no point uploading to.
    let identity = identify(transport).await?;

    let stages = std::iter::once(&loader.stage1).chain(loader.stage2.as_ref());
    let total: u64 = stages
        .map(|stage| ingenic_boot::padded_len(stage.data.len()) as u64)
        .sum();
    progress(Progress::Started { total_bytes: total });

    let mut plan = vec![PlanStep {
        stage: &loader.stage1,
        into_uboot: false,
    }];
    if let Some(stage2) = &loader.stage2 {
        plan.push(PlanStep {
            stage: stage2,
            into_uboot: true,
        });
    }

    // Once stage1 has started, a failure costs a power cycle. Every error after
    // that point says so.
    let mut stage1_started = false;
    let hint = |started: bool, error: Error| {
        if started {
            power_cycle_first(&identity, error)
        } else {
            error
        }
    };

    let mut done = 0u64;
    for step in plan {
        let stage = step.stage;
        let len = ingenic_boot::padded_len(stage.data.len());
        let wire_len = u32::try_from(len).map_err(|_| {
            Error::InvalidRequest(format!(
                "the Ingenic stage '{}' is {} bytes, larger than the 32-bit length the ROM takes",
                stage.name,
                stage.data.len()
            ))
        })?;

        // Tell the ROM where the payload loads and how long it is.
        control_out(
            transport,
            ingenic_boot::set_data_address(stage.load_address),
        )
        .await
        .map_err(|cause| {
            hint(
                stage1_started,
                stage.failed("setting the load address", cause),
            )
        })?;
        control_out(transport, ingenic_boot::set_data_length(wire_len))
            .await
            .map_err(|cause| {
                hint(
                    stage1_started,
                    stage.failed("setting the payload length", cause),
                )
            })?;

        // The payload over the bulk pipe, a window at a time, with the zero
        // padding the length announced.
        let mut payload = stage.data.clone();
        payload.resize(len, 0);
        let mut done_in_stage = 0usize;
        for chunk in payload.chunks(BULK_CHUNK) {
            if cancel.is_canceled() {
                return Err(hint(stage1_started, Error::Canceled));
            }
            transport
                .write_bulk(chunk)
                .await
                .map_err(|cause| hint(stage1_started, stage.failed_at(done_in_stage, cause)))?;
            done_in_stage += chunk.len();
            done += chunk.len() as u64;
            progress(Progress::Advanced {
                done_bytes: done,
                total_bytes: total,
            });
        }

        if cancel.is_canceled() {
            return Err(hint(stage1_started, Error::Canceled));
        }
        if step.into_uboot {
            // The CPU has to see U-Boot rather than stale cache lines, so the
            // caches are flushed before the jump. thingino-dfu sends the flush and
            // reads nothing into its answer, and neither does this: what proves
            // the bootstrap worked is the DFU gadget appearing.
            //
            // Then the jump. The boot ROM can acknowledge it, drop off the bus
            // before it does, or let the request time out as it starts U-Boot.
            // Every one of those is the jump, and only the gadget appearing proves
            // it worked, so the caller watches for that gadget. A device already
            // off the bus is sent nothing more.
            let flushed = control_out(transport, ingenic_boot::flush_caches()).await;
            if !matches!(flushed, Err(Error::Disconnected)) {
                let _ =
                    control_out(transport, ingenic_boot::program_start2(stage.entry_address)).await;
            }
        } else {
            control_out(transport, ingenic_boot::program_start1(stage.entry_address))
                .await
                .map_err(|cause| hint(true, stage.failed("starting the uploaded stage", cause)))?;
            stage1_started = true;
        }

        if step.into_uboot {
            // The bootstrap is over, so a cancel here has nothing left to stop.
            crate::progress::settle(stage.settle_ms).await;
        } else {
            crate::progress::settle_unless(stage.settle_ms, cancel)
                .await
                .map_err(|cause| hint(true, cause))?;
        }
    }

    progress(Progress::Finished { done_bytes: done });
    Ok(identity)
}

/// Refuse a stage1 that would run its own boot header as code.
///
/// A stage1 built for booting from flash starts with a 2 KiB header, and its code
/// starts past it. Started at the address it loads at, the CPU runs the header. The
/// board does not come up, and the boot ROM will not take another stage1 until it
/// is power-cycled.
fn check_stage1(stage1: &Stage) -> Result<()> {
    if ingenic_boot::has_boot_header(&stage1.data) && stage1.entry_address == stage1.load_address {
        return Err(Error::InvalidRequest(format!(
            "the stage1 '{}' starts with a flash boot header, so its code starts {:#x} bytes in. \
             Started at its load address {:#010x}, the board would run the header as code. Start \
             it at {:#010x}",
            stage1.name,
            ingenic_boot::BOOT_HEADER_LEN,
            stage1.load_address,
            stage1_entry(&stage1.data, stage1.load_address)
        )));
    }
    Ok(())
}

/// Add to a failure after stage1 started that the board needs a power cycle
/// before it will take another bootstrap.
///
/// Where the boot ROM did not answer the read of its SoC ID register, the failure
/// can be that read's doing, and the sentence says that too.
fn power_cycle_first(identity: &BootRomIdentity, error: Error) -> Error {
    let unread = if identity.soc_id.is_none() {
        " The boot ROM did not answer the read of its SoC ID register, and can have stopped \
         answering after it"
    } else {
        ""
    };
    let then = format!(
        "The boot ROM runs a stage1 once per power-up, so power the board off and on again \
         before trying again.{unread}"
    );
    match error {
        Error::StoppedPartway { what, cause, .. } => Error::StoppedPartway {
            what,
            cause,
            then: Some(then),
        },
        cause => Error::StoppedPartway {
            what: "the bootstrap stopped after stage1 had started".to_string(),
            cause: Box::new(cause),
            then: Some(then),
        },
    }
}

/// Ask the boot ROM who it is: its `VR_GET_CPU_INFO` magic, its SoC ID register,
/// and its eFuse window.
///
/// It uploads nothing and starts nothing, so the boot ROM can still take a
/// bootstrap afterward. A board that does not answer `VR_GET_CPU_INFO` is refused.
/// A memory read that fails leaves its part of the identity empty. The reads after
/// it are not tried, because a boot ROM that did not answer one is unlikely to
/// answer the next **\[CONTESTED\]**.
pub async fn identify<T: Transport>(transport: &mut T) -> Result<BootRomIdentity> {
    let setup = ingenic_boot::get_cpu_info();
    let reply = transport
        .control(Control::In {
            request_type: setup.request_type,
            request: setup.request,
            value: setup.value,
            index: setup.index,
            length: setup.length,
        })
        .await?;
    let mut identity = BootRomIdentity::from_cpu(CpuInfo::parse(&reply)?);

    let Ok(word) = read_memory(transport, ingenic_boot::SOC_ID_ADDRESS, 4).await else {
        return Ok(identity);
    };
    identity.soc_id = word.try_into().ok().map(u32::from_le_bytes);
    identity.efuse = read_memory(
        transport,
        ingenic_boot::EFUSE_WINDOW_ADDRESS,
        ingenic_boot::EFUSE_WINDOW_LEN,
    )
    .await
    .ok();
    Ok(identity)
}

/// Read `len` bytes of the boot ROM's memory at `address`.
///
/// It is the upload's first two requests followed by a bulk **read**: the address,
/// the length, and then exactly that many bytes on the bulk IN pipe.
/// **\[COMMUNITY\]** thingino-dfu reads memory this way. A reply of any other length
/// is refused.
async fn read_memory<T: Transport>(transport: &mut T, address: u32, len: usize) -> Result<Vec<u8>> {
    let wire_len = u32::try_from(len)
        .map_err(|_| Error::InvalidRequest(format!("a memory read of {len} bytes is too long")))?;
    control_out(transport, ingenic_boot::set_data_address(address)).await?;
    control_out(transport, ingenic_boot::set_data_length(wire_len)).await?;
    let bytes = transport
        .read_bulk_within(len, MEMORY_READ_DEADLINE)
        .await?;
    if bytes.len() != len {
        return Err(Error::Protocol(format!(
            "the boot ROM answered a {len}-byte read at {address:#010x} with {} bytes",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Issue one `VR_*` host-to-device request. Every one of them carries its
/// operands in `wValue`/`wIndex`, so the data stage is empty: a zero-length
/// control OUT.
async fn control_out<T: Transport>(transport: &mut T, setup: Setup) -> Result<()> {
    transport
        .control(Control::Out {
            request_type: setup.request_type,
            request: setup.request,
            value: setup.value,
            index: setup.index,
            data: &[],
        })
        .await?;
    Ok(())
}

/// A boot ROM's identity, bound to the USB port its board was bootstrapped on.
///
/// The DFU gadget a bootstrap starts can be asked nothing about the chip. It
/// arrives as a different device from the boot ROM that was identified. What ties
/// the two together is the physical port: the bus, and the chain of hub ports the
/// board hangs from. This value carries the identity from the bootstrap to the
/// gadget that comes up on that port, so the write gate can compare it.
///
/// It is held in memory by the one process that ran the bootstrap, and never
/// stored. A board swapped onto the same port would inherit it. A front-end
/// therefore hands it only to the gadget its own bootstrap brings up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarriedIdentity {
    bus_id: String,
    port_chain: Vec<u8>,
    identity: BootRomIdentity,
}

impl CarriedIdentity {
    /// Bind `identity` to the port `board` is on.
    ///
    /// `None` where the port is not known. A browser names no port, and neither
    /// does a platform the native USB stack reads no port chain on. Such a board's
    /// identity cannot be carried, and its gadget's write is refused at the gate.
    pub fn bind(board: &DeviceInfo, identity: BootRomIdentity) -> Option<Self> {
        if board.port_chain.is_empty() {
            return None;
        }
        Some(Self {
            bus_id: board.bus_id.clone(),
            port_chain: board.port_chain.clone(),
            identity,
        })
    }

    /// Whether `device` is an Ingenic DFU gadget on the port the identity is
    /// bound to.
    pub fn fits(&self, device: &DeviceInfo) -> bool {
        device.vendor == Vendor::Ingenic
            && device.mode == Mode::Dfu
            && device.bus_id == self.bus_id
            && device.port_chain == self.port_chain
    }

    /// Whether `device` is an Ingenic boot ROM on the port the identity is bound to.
    ///
    /// Once the boot ROM that was bootstrapped has left the bus, a boot ROM there
    /// again is a board that reset, or another board. The identity is no longer known
    /// to be that board's, so a front-end waiting for the gadget gives up on seeing
    /// one.
    pub fn on_its_port_again(&self, device: &DeviceInfo) -> bool {
        device.vendor == Vendor::Ingenic
            && device.mode == Mode::BootRom
            && device.bus_id == self.bus_id
            && device.port_chain == self.port_chain
    }

    /// The identity carried.
    pub fn identity(&self) -> &BootRomIdentity {
        &self.identity
    }

    /// The port the identity is bound to, for a message: `"bus 3, port 1.4"`.
    pub fn port(&self) -> String {
        let chain: Vec<String> = self.port_chain.iter().map(u8::to_string).collect();
        format!("bus {}, port {}", self.bus_id, chain.join("."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::testing::{ScriptedTransport, Step};

    /// The 8-byte magic a scripted boot ROM answers `VR_GET_CPU_INFO` with.
    const MAGIC: [u8; 8] = *b"T31V\0\0\0\0";

    /// The SoC ID word a scripted T31 answers with: family `0x0031`.
    const SOC_ID: u32 = 0x0003_1000;

    /// The `ExpectControlIn` for `VR_GET_CPU_INFO`, answering with [`MAGIC`].
    fn expect_cpu_info() -> Step {
        let setup = ingenic_boot::get_cpu_info();
        Step::ExpectControlIn {
            request_type: setup.request_type,
            request: setup.request,
            value: setup.value,
            index: setup.index,
            length: setup.length,
            reply: MAGIC.to_vec(),
        }
    }

    /// The `ExpectControlOut` for a no-data `VR_*` request, built from its `Setup`.
    fn expect_control(setup: Setup) -> Step {
        Step::ExpectControlOut {
            request_type: setup.request_type,
            request: setup.request,
            value: setup.value,
            index: setup.index,
            data: Vec::new(),
        }
    }

    /// The two requests that open a memory read of `len` bytes at `address`.
    fn expect_read_request(address: u32, len: u32) -> Vec<Step> {
        vec![
            expect_control(ingenic_boot::set_data_address(address)),
            expect_control(ingenic_boot::set_data_length(len)),
        ]
    }

    /// An eFuse window whose first grade word names a T31N.
    fn efuse() -> Vec<u8> {
        let mut window = vec![0u8; ingenic_boot::EFUSE_WINDOW_LEN];
        window[0x38..0x3c].copy_from_slice(&0x1111_0000u32.to_le_bytes());
        window
    }

    /// The whole identification of a board that answers every read.
    fn expect_identify() -> Vec<Step> {
        let mut steps = vec![expect_cpu_info()];
        steps.extend(expect_read_request(ingenic_boot::SOC_ID_ADDRESS, 4));
        steps.push(Step::Reply(SOC_ID.to_le_bytes().to_vec()));
        steps.extend(expect_read_request(
            ingenic_boot::EFUSE_WINDOW_ADDRESS,
            ingenic_boot::EFUSE_WINDOW_LEN as u32,
        ));
        steps.push(Step::Reply(efuse()));
        steps
    }

    /// The payload a stage goes out as: its bytes, then zero padding to whole
    /// 32-byte lines.
    fn padded(stage: &Stage) -> Vec<u8> {
        let mut payload = stage.data.clone();
        payload.resize(ingenic_boot::padded_len(stage.data.len()), 0);
        payload
    }

    /// The address, the padded length, and the padded payload a window at a time.
    fn expect_upload(stage: &Stage) -> Vec<Step> {
        let payload = padded(stage);
        let mut steps = vec![
            expect_control(ingenic_boot::set_data_address(stage.load_address)),
            expect_control(ingenic_boot::set_data_length(payload.len() as u32)),
        ];
        steps.extend(
            payload
                .chunks(BULK_CHUNK)
                .map(|chunk| Step::ExpectWrite(chunk.to_vec())),
        );
        steps
    }

    /// A stage1's upload, then its start.
    fn expect_stage1(stage: &Stage) -> Vec<Step> {
        let mut steps = expect_upload(stage);
        steps.push(expect_control(ingenic_boot::program_start1(
            stage.entry_address,
        )));
        steps
    }

    /// A stage2's upload, then the cache flush, then the jump.
    fn expect_stage2(stage: &Stage) -> Vec<Step> {
        let mut steps = expect_upload(stage);
        steps.push(expect_control(ingenic_boot::flush_caches()));
        steps.push(expect_control(ingenic_boot::program_start2(
            stage.entry_address,
        )));
        steps
    }

    fn stage(name: &str, data: Vec<u8>, load: u32, entry: u32) -> Stage {
        Stage {
            name: name.to_string(),
            data,
            load_address: load,
            entry_address: entry,
            settle_ms: 0, // no real sleep in a test
        }
    }

    fn run(
        loader: &IngenicLoader,
        script: Vec<Step>,
    ) -> (Result<BootRomIdentity>, ScriptedTransport) {
        let mut transport = ScriptedTransport::new(script);
        let result = pollster::block_on(download_boot(
            &mut transport,
            loader,
            &mut |_| {},
            &Cancel::new(),
        ));
        (result, transport)
    }

    #[test]
    fn a_two_stage_bootstrap_identifies_then_uploads_each_stage_to_its_address() {
        // A stage1 spanning several bulk windows and ending off a 32-byte line, and
        // a smaller stage2 that ends on one.
        let data1: Vec<u8> = (0..BULK_CHUNK + 500).map(|i| i as u8).collect();
        let data2: Vec<u8> = vec![0xa5; 4096];
        let stage1 = stage("spl", data1, STAGE1_LOAD_ADDRESS, STAGE1_LOAD_ADDRESS);
        let stage2 = stage("u-boot", data2, UBOOT_LOAD_ADDRESS, UBOOT_LOAD_ADDRESS);
        let loader = IngenicLoader {
            stage1: stage1.clone(),
            stage2: Some(stage2.clone()),
        };

        let mut script = expect_identify();
        script.extend(expect_stage1(&stage1));
        script.extend(expect_stage2(&stage2));

        let mut transport = ScriptedTransport::new(script);
        let mut events = Vec::new();
        let identity = pollster::block_on(download_boot(
            &mut transport,
            &loader,
            &mut |p| events.push(p),
            &Cancel::new(),
        ))
        .expect("the bootstrap follows the script");
        transport.assert_drained();

        assert_eq!(identity.cpu.magic, MAGIC);
        assert_eq!(identity.soc_id, Some(SOC_ID));
        assert_eq!(identity.grade(), Some("T31N"));

        // Progress counts what went on the wire, padding included.
        let total = (padded(&stage1).len() + padded(&stage2).len()) as u64;
        assert_eq!(
            events.first(),
            Some(&Progress::Started { total_bytes: total })
        );
        assert_eq!(
            events.last(),
            Some(&Progress::Finished { done_bytes: total })
        );
    }

    /// A stage1-only loader initializes DRAM and stops. It starts with
    /// `VR_PROGRAM_START1`, and there is no flush, no second stage, and no teardown.
    #[test]
    fn a_stage1_only_loader_starts_via_program_start1_and_stops() {
        let stage1 = stage(
            "spl",
            vec![0x11; 200],
            STAGE1_LOAD_ADDRESS,
            STAGE1_LOAD_ADDRESS,
        );
        let loader = IngenicLoader {
            stage1: stage1.clone(),
            stage2: None,
        };
        let mut script = expect_identify();
        script.extend(expect_stage1(&stage1));
        let (result, transport) = run(&loader, script);
        transport.assert_drained();
        assert_eq!(result.expect("a stage1-only bootstrap").cpu.magic, MAGIC);
    }

    /// A stage1 built for booting from flash is uploaded whole where it loads, and
    /// started past its header.
    #[test]
    fn a_stage1_with_a_boot_header_is_started_past_it() {
        let mut data = vec![0x11; 0x1000];
        data[..ingenic_boot::BOOT_HEADER_SIGNATURE.len()]
            .copy_from_slice(&ingenic_boot::BOOT_HEADER_SIGNATURE);
        let entry = stage1_entry(&data, STAGE1_LOAD_ADDRESS);
        assert_eq!(entry, STAGE1_ENTRY_ADDRESS);

        let stage1 = stage("spl", data, STAGE1_LOAD_ADDRESS, entry);
        let loader = IngenicLoader {
            stage1: stage1.clone(),
            stage2: None,
        };
        let mut script = expect_identify();
        script.extend(expect_stage1(&stage1));
        let (result, transport) = run(&loader, script);
        transport.assert_drained();
        result.expect("started past its header");
    }

    /// A stage1 with a boot header, told to start where it loads, would run the
    /// header as code. It is refused before the board is touched, and the refusal
    /// names the address it should start at. The script is empty, so any transfer
    /// would panic.
    #[test]
    fn a_stage1_that_would_run_its_header_is_refused_before_the_board_is_touched() {
        let mut data = vec![0x11; 0x1000];
        data[..ingenic_boot::BOOT_HEADER_SIGNATURE.len()]
            .copy_from_slice(&ingenic_boot::BOOT_HEADER_SIGNATURE);
        let loader = IngenicLoader {
            stage1: stage("spl", data, STAGE1_LOAD_ADDRESS, STAGE1_LOAD_ADDRESS),
            stage2: None,
        };
        let (result, transport) = run(&loader, vec![]);
        transport.assert_drained();
        let Err(Error::InvalidRequest(why)) = result else {
            panic!("refused: {result:?}");
        };
        assert!(why.contains("boot header"), "{why}");
        assert!(why.contains("0x80001800"), "{why}");
    }

    /// The jump into U-Boot can end any of three ways, and each is the jump. Only
    /// the DFU gadget appearing proves it worked, and the caller watches for that.
    #[test]
    fn every_ending_of_the_jump_into_u_boot_is_the_jump() {
        for ending in [Step::Disconnect, Step::Timeout, Step::StallControlOut] {
            let stage1 = stage(
                "spl",
                vec![0x11; 64],
                STAGE1_LOAD_ADDRESS,
                STAGE1_LOAD_ADDRESS,
            );
            let stage2 = stage(
                "u-boot",
                vec![0x22; 64],
                UBOOT_LOAD_ADDRESS,
                UBOOT_LOAD_ADDRESS,
            );
            let loader = IngenicLoader {
                stage1: stage1.clone(),
                stage2: Some(stage2.clone()),
            };
            let mut script = expect_identify();
            script.extend(expect_stage1(&stage1));
            script.extend(expect_upload(&stage2));
            script.push(expect_control(ingenic_boot::flush_caches()));
            script.push(ending.clone());
            let (result, transport) = run(&loader, script);
            transport.assert_drained();
            result.unwrap_or_else(|e| panic!("{ending:?} is the jump: {e:?}"));
        }
    }

    /// A board that leaves the bus at the cache flush is sent nothing more. The
    /// script ends at the flush, so a jump sent after it would panic.
    #[test]
    fn a_board_gone_at_the_flush_is_sent_no_jump() {
        let stage1 = stage(
            "spl",
            vec![0x11; 64],
            STAGE1_LOAD_ADDRESS,
            STAGE1_LOAD_ADDRESS,
        );
        let stage2 = stage(
            "u-boot",
            vec![0x22; 64],
            UBOOT_LOAD_ADDRESS,
            UBOOT_LOAD_ADDRESS,
        );
        let loader = IngenicLoader {
            stage1: stage1.clone(),
            stage2: Some(stage2.clone()),
        };
        let mut script = expect_identify();
        script.extend(expect_stage1(&stage1));
        script.extend(expect_upload(&stage2));
        script.push(Step::Disconnect);
        let (result, transport) = run(&loader, script);
        transport.assert_drained();
        result.expect("the board left after the upload");
    }

    /// A boot ROM that does not answer the read of its SoC ID register leaves the
    /// identity with the magic alone, and is asked nothing more about itself. The
    /// bootstrap goes on.
    #[test]
    fn a_memory_read_that_fails_leaves_the_identity_with_the_magic_alone() {
        let stage1 = stage(
            "spl",
            vec![0x11; 64],
            STAGE1_LOAD_ADDRESS,
            STAGE1_LOAD_ADDRESS,
        );
        let loader = IngenicLoader {
            stage1: stage1.clone(),
            stage2: None,
        };
        let mut script = vec![expect_cpu_info()];
        script.extend(expect_read_request(ingenic_boot::SOC_ID_ADDRESS, 4));
        script.push(Step::Timeout);
        script.extend(expect_stage1(&stage1));
        let (result, transport) = run(&loader, script);
        transport.assert_drained();
        let identity = result.expect("the bootstrap goes on");
        assert_eq!(identity.soc_id, None);
        assert_eq!(identity.efuse, None);
        assert_eq!(identity.gate_bytes(), MAGIC.to_vec());
    }

    /// A read that answers with the wrong length is no answer.
    #[test]
    fn a_memory_read_of_the_wrong_length_is_no_answer() {
        let mut script = vec![expect_cpu_info()];
        script.extend(expect_read_request(ingenic_boot::SOC_ID_ADDRESS, 4));
        script.push(Step::Reply(vec![0x31, 0x00]));
        let mut transport = ScriptedTransport::new(script);
        let identity = pollster::block_on(identify(&mut transport)).expect("the magic answered");
        transport.assert_drained();
        assert_eq!(identity.soc_id, None);
    }

    /// Once stage1 has started, the boot ROM will not take another until it is
    /// power-cycled, and a failure after that point says so.
    #[test]
    fn a_failure_after_stage1_started_says_to_power_cycle() {
        let stage1 = stage(
            "spl",
            vec![0x11; 64],
            STAGE1_LOAD_ADDRESS,
            STAGE1_LOAD_ADDRESS,
        );
        let stage2 = stage(
            "u-boot",
            vec![0x22; 64],
            UBOOT_LOAD_ADDRESS,
            UBOOT_LOAD_ADDRESS,
        );
        let loader = IngenicLoader {
            stage1: stage1.clone(),
            stage2: Some(stage2),
        };
        let mut script = expect_identify();
        script.extend(expect_stage1(&stage1));
        script.push(Step::StallControlOut);
        let (result, transport) = run(&loader, script);
        transport.assert_drained();
        let why = result.expect_err("a failed stage2").to_string();
        assert!(why.contains("stalled control OUT"), "{why}");
        assert!(why.contains("power the board off and on again"), "{why}");
    }

    /// A cancel after stage1 started costs the same power cycle a failure does, and
    /// says so. It is still a cancel underneath.
    #[test]
    fn a_cancel_after_stage1_started_says_to_power_cycle() {
        let stage1 = Stage {
            settle_ms: 200,
            ..stage(
                "spl.bin",
                vec![0x11; 32],
                STAGE1_LOAD_ADDRESS,
                STAGE1_LOAD_ADDRESS,
            )
        };
        let mut steps = expect_identify();
        steps.extend(expect_stage1(&stage1));
        let loader = IngenicLoader {
            stage1,
            stage2: Some(stage(
                "uboot.bin",
                vec![0x22; 32],
                UBOOT_LOAD_ADDRESS,
                UBOOT_LOAD_ADDRESS,
            )),
        };
        let mut transport = ScriptedTransport::new(steps);
        let cancel = Cancel::new();
        let from_progress = cancel.clone();
        // The last byte of stage1 is up, and its start request follows. The cancel
        // lands while the delay after it runs.
        let mut canceling = move |event| {
            if matches!(event, Progress::Advanced { done_bytes: 32, .. }) {
                let cancel = from_progress.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    cancel.cancel();
                });
            }
        };
        let error = pollster::block_on(download_boot(
            &mut transport,
            &loader,
            &mut canceling,
            &cancel,
        ))
        .expect_err("canceled");
        assert!(
            matches!(&error, Error::StoppedPartway { cause, .. } if matches!(**cause, Error::Canceled)),
            "{error:?}"
        );
        assert!(error.to_string().contains("power the board off"), "{error}");
        transport.assert_drained();
    }

    /// A stage2 with no bytes is refused before the board is touched. Nothing would
    /// be loaded, and the jump would run whatever DRAM held.
    #[test]
    fn an_empty_stage2_is_refused() {
        let loader = IngenicLoader {
            stage1: stage(
                "spl.bin",
                vec![0x11; 32],
                STAGE1_LOAD_ADDRESS,
                STAGE1_LOAD_ADDRESS,
            ),
            stage2: Some(stage(
                "uboot.bin",
                Vec::new(),
                UBOOT_LOAD_ADDRESS,
                UBOOT_LOAD_ADDRESS,
            )),
        };
        let mut transport = ScriptedTransport::new(Vec::new());
        let error = pollster::block_on(download_boot(
            &mut transport,
            &loader,
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("nothing to load");
        assert!(
            error.to_string().contains("'uboot.bin' is empty"),
            "{error}"
        );
    }

    /// A failure before stage1 starts costs no power cycle, and says nothing about
    /// one.
    #[test]
    fn a_failure_before_stage1_started_says_nothing_about_power() {
        let stage1 = stage(
            "spl",
            vec![0x11; 64],
            STAGE1_LOAD_ADDRESS,
            STAGE1_LOAD_ADDRESS,
        );
        let loader = IngenicLoader {
            stage1,
            stage2: None,
        };
        let mut script = expect_identify();
        script.push(Step::StallControlOut);
        let (result, transport) = run(&loader, script);
        transport.assert_drained();
        let why = result.expect_err("a refused address").to_string();
        assert!(!why.contains("power"), "{why}");
    }

    /// A boot ROM whose `VR_GET_CPU_INFO` reply fails to parse stops the bootstrap
    /// before any stage byte goes out. Nothing is uploaded to a board that cannot
    /// identify itself. No stage steps follow in the script, so an upload that
    /// reached the transport would panic.
    #[test]
    fn a_rom_whose_identify_reply_is_malformed_stops_before_uploading() {
        let loader = IngenicLoader {
            stage1: stage(
                "spl",
                vec![0x11; 64],
                STAGE1_LOAD_ADDRESS,
                STAGE1_LOAD_ADDRESS,
            ),
            stage2: None,
        };
        let setup = ingenic_boot::get_cpu_info();
        let script = vec![Step::ExpectControlIn {
            request_type: setup.request_type,
            request: setup.request,
            value: setup.value,
            index: setup.index,
            length: setup.length,
            reply: vec![b'T', b'3', b'1'], // three bytes, not the eight the magic is
        }];
        let (result, transport) = run(&loader, script);
        transport.assert_drained();
        assert!(matches!(result, Err(Error::Protocol(_))), "{result:?}");
    }

    /// An empty stage1 is refused before the transport is touched, because there
    /// is no DRAM-init code to upload. The script is empty, so any transfer would
    /// panic.
    #[test]
    fn an_empty_stage1_is_refused() {
        let loader = IngenicLoader {
            stage1: stage("spl", Vec::new(), 0, 0),
            stage2: None,
        };
        let (result, transport) = run(&loader, vec![]);
        transport.assert_drained();
        assert!(
            matches!(result, Err(Error::InvalidRequest(_))),
            "{result:?}"
        );
    }

    #[test]
    fn a_canceled_bootstrap_stops_before_it_identifies() {
        let loader = IngenicLoader {
            stage1: stage(
                "spl",
                vec![0u8; 32],
                STAGE1_LOAD_ADDRESS,
                STAGE1_LOAD_ADDRESS,
            ),
            stage2: None,
        };
        // Pre-canceled: nothing should reach the transport, so an empty script
        // that would panic on any transfer proves it.
        let mut transport = ScriptedTransport::new(vec![]);
        let cancel = Cancel::new();
        cancel.cancel();

        let result =
            pollster::block_on(download_boot(&mut transport, &loader, &mut |_| {}, &cancel));
        assert!(matches!(result, Err(Error::Canceled)), "{result:?}");
        transport.assert_drained();
    }

    /// A board at a known place on the bus, in the mode given.
    fn board(mode: Mode, address: u8, port_chain: Vec<u8>) -> DeviceInfo {
        DeviceInfo {
            vendor: Vendor::Ingenic,
            vendor_id: crate::discovery::INGENIC_VID,
            product_id: if mode == Mode::Dfu {
                crate::discovery::INGENIC_DFU_PID
            } else {
                0xc309
            },
            bcd_usb: 0x0200,
            mode,
            bus_id: "3".to_string(),
            device_address: address,
            port_chain,
            serial: None,
        }
    }

    /// The identity goes to the DFU gadget that comes up on the port the boot ROM
    /// was on, at whatever address it gets, and to nothing else.
    #[test]
    fn a_carried_identity_fits_the_gadget_on_the_same_port_only() {
        let identity = BootRomIdentity::from_cpu(CpuInfo::parse(&MAGIC).unwrap());
        let rom = board(Mode::BootRom, 7, vec![1, 4]);
        let carried = CarriedIdentity::bind(&rom, identity).expect("a port is known");
        assert_eq!(carried.port(), "bus 3, port 1.4");

        assert!(carried.fits(&board(Mode::Dfu, 9, vec![1, 4])));
        assert!(
            !carried.fits(&board(Mode::Dfu, 9, vec![1, 3])),
            "another port"
        );
        assert!(
            !carried.fits(&board(Mode::BootRom, 9, vec![1, 4])),
            "not a gadget"
        );
        let mut elsewhere = board(Mode::Dfu, 9, vec![1, 4]);
        elsewhere.bus_id = "4".to_string();
        assert!(!carried.fits(&elsewhere), "another bus");

        assert!(carried.on_its_port_again(&board(Mode::BootRom, 9, vec![1, 4])));
        assert!(!carried.on_its_port_again(&board(Mode::BootRom, 9, vec![1, 3])));
        assert!(!carried.on_its_port_again(&board(Mode::Dfu, 9, vec![1, 4])));
    }

    /// A board whose port is not known carries nothing, because nothing could tie
    /// the gadget to it.
    #[test]
    fn an_identity_with_no_port_to_bind_to_is_not_carried() {
        let identity = BootRomIdentity::from_cpu(CpuInfo::parse(&MAGIC).unwrap());
        assert!(CarriedIdentity::bind(&board(Mode::BootRom, 7, vec![]), identity).is_none());
    }
}
