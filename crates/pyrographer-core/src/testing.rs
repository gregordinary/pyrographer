//! Scripting a Rockchip device or an Ingenic board, for the tests in this crate's
//! modules and for the crates that depend on this one.
//!
//! [`ScriptedTransport`](crate::transport::testing::ScriptedTransport) asserts the
//! exact bytes of every transfer. A test written against it therefore pins the wire
//! format as well as the control flow. Writing such a script by hand is tedious, so
//! these functions build the conversations: one command, one read, a whole
//! partition table.
//!
//! They are defined here rather than in one module's tests, because three modules
//! use them, and one shared definition keeps the three from drifting apart. The
//! `testing` feature makes them public for the same reason it makes the transport
//! public. The GUI's jobs drive these verbs, and a test of a job without a board
//! must script the board.
//!
//! `agent`'s own tests spell some conversations out byte by byte, deliberately,
//! because those tests pin the wire format. A test that compared a CBW with one
//! built by the same code would assert nothing.
//!
//! The firmware fixtures at the end build files rather than conversations. One is a
//! loader container with an ID block in it, and another a firmware package around
//! it. They write every offset as a number of their own, not the codecs' constants.
//! A codec that read a field from the wrong place therefore fails against them.

use crate::bootstrap::ingenic::IngenicLoader;
use crate::codec::bot::{self, Direction};
use crate::codec::contents::PROBE_LEN;
use crate::codec::crc::crc32_rockchip;
use crate::codec::dfu::{self, Functional};
use crate::codec::ingenic_boot::{self, BootRomIdentity};
use crate::codec::rc4::{MASKROM_RC4_KEY, rc4};
use crate::codec::rockusb::{self, Opcode};
use crate::codec::sha256::sha256;
use crate::codec::{gpt, rkparam};
use crate::transport::testing::Step;

/// The CBW the host must send for one command.
pub fn cbw(
    tag: u32,
    data_len: u32,
    direction: Direction,
    opcode: Opcode,
    address: u32,
    sectors: u16,
) -> Step {
    cbw_with_subcode(tag, data_len, direction, opcode, 0, address, sectors)
}

/// The CBW the host must send for one command carrying a subcode.
///
/// [`Opcode::Reset`] is the only command that carries one. The subcode alone
/// distinguishes rebooting a board from powering it off. A test that scripts a
/// reset therefore names the subcode byte, not the intent.
#[allow(clippy::too_many_arguments)]
pub fn cbw_with_subcode(
    tag: u32,
    data_len: u32,
    direction: Direction,
    opcode: Opcode,
    subcode: u8,
    address: u32,
    sectors: u16,
) -> Step {
    let cdb = rockusb::build_cdb_with_subcode(opcode, subcode, address, sectors);
    Step::ExpectWrite(bot::build_cbw(tag, data_len, direction, &cdb[..opcode.cdb_len()]).to_vec())
}

/// The `ExpectControlOut` for a DFU host-to-device request built by `setup`.
pub fn dfu_out(setup: dfu::Setup, data: Vec<u8>) -> Step {
    Step::ExpectControlOut {
        request_type: setup.request_type,
        request: setup.request,
        value: setup.value,
        index: setup.index,
        data,
    }
}

/// The `ExpectControlIn` for a DFU device-to-host request, answered with `reply`.
pub fn dfu_in(setup: dfu::Setup, reply: Vec<u8>) -> Step {
    Step::ExpectControlIn {
        request_type: setup.request_type,
        request: setup.request,
        value: setup.value,
        index: setup.index,
        length: setup.length,
        reply,
    }
}

/// A 6-byte `GETSTATUS` reply carrying `status` and `state`, with a zero poll
/// timeout so a scripted poll waits no real time.
pub fn dfu_status_bytes(status: dfu::Status, state: dfu::State) -> Vec<u8> {
    dfu::GetStatus {
        status,
        poll_timeout_ms: 0,
        state,
        string_index: 0,
    }
    .to_bytes()
    .to_vec()
}

/// The `GETSTATUS` exchange a scripted device answers with `state` and an `Ok`
/// status.
pub fn dfu_ok(interface: u16, state: dfu::State) -> Step {
    dfu_in(
        dfu::get_status(interface),
        dfu_status_bytes(dfu::Status::Ok, state),
    )
}

/// The standard `SET_INTERFACE` a DFU read or write issues to select an
/// alt-setting.
///
/// It is a standard request, type `0x01` and request `0x0b`, carrying the alt in
/// `wValue` and the interface in `wIndex`.
pub fn dfu_set_interface(interface: u16, alt: u16) -> Step {
    Step::ExpectControlOut {
        request_type: 0x01,
        request: 0x0b,
        value: alt,
        index: interface,
        data: Vec::new(),
    }
}

/// The conversation a faithful Ingenic bootstrap of `loader` makes with a boot ROM
/// that answers as `identity` says.
///
/// The boot ROM answers `VR_GET_CPU_INFO` with the identity's magic. Where the
/// identity holds a SoC ID and an eFuse window, it answers both memory reads with
/// them. Where it holds no SoC ID, the first memory read times out and no second is
/// asked. Then each stage goes out padded to whole 32-byte lines, stage1 starts,
/// and stage2 is preceded by the cache flush. The exact bytes are the ones core's
/// own driver test pins.
pub fn ingenic_bootstrap_steps(loader: &IngenicLoader, identity: &BootRomIdentity) -> Vec<Step> {
    let control = |setup: ingenic_boot::Setup| Step::ExpectControlOut {
        request_type: setup.request_type,
        request: setup.request,
        value: setup.value,
        index: setup.index,
        data: Vec::new(),
    };
    let info = ingenic_boot::get_cpu_info();
    let mut steps = vec![Step::ExpectControlIn {
        request_type: info.request_type,
        request: info.request,
        value: info.value,
        index: info.index,
        length: info.length,
        reply: identity.cpu.magic.to_vec(),
    }];
    steps.push(control(ingenic_boot::set_data_address(
        ingenic_boot::SOC_ID_ADDRESS,
    )));
    steps.push(control(ingenic_boot::set_data_length(4)));
    match identity.soc_id {
        Some(id) => {
            steps.push(Step::Reply(id.to_le_bytes().to_vec()));
            steps.push(control(ingenic_boot::set_data_address(
                ingenic_boot::EFUSE_WINDOW_ADDRESS,
            )));
            steps.push(control(ingenic_boot::set_data_length(
                ingenic_boot::EFUSE_WINDOW_LEN as u32,
            )));
            steps.push(match &identity.efuse {
                Some(window) => Step::Reply(window.clone()),
                None => Step::Timeout,
            });
        }
        None => steps.push(Step::Timeout),
    }

    let stages = std::iter::once((&loader.stage1, false))
        .chain(loader.stage2.as_ref().map(|stage| (stage, true)));
    for (stage, into_uboot) in stages {
        let mut payload = stage.data.clone();
        payload.resize(ingenic_boot::padded_len(stage.data.len()), 0);
        steps.push(control(ingenic_boot::set_data_address(stage.load_address)));
        steps.push(control(ingenic_boot::set_data_length(payload.len() as u32)));
        steps.extend(
            payload
                .chunks(crate::bootstrap::ingenic::BULK_CHUNK)
                .map(|chunk| Step::ExpectWrite(chunk.to_vec())),
        );
        if into_uboot {
            steps.push(control(ingenic_boot::flush_caches()));
            steps.push(control(ingenic_boot::program_start2(stage.entry_address)));
        } else {
            steps.push(control(ingenic_boot::program_start1(stage.entry_address)));
        }
    }
    steps
}

/// A DFU functional descriptor for a scripted device, with the capability bits
/// spelled out.
///
/// `attributes` decides whether a scripted board can be written, and whether the
/// write can be read back. A test that depends on either names the bits it
/// scripts, instead of inheriting a default. [`dfu_capable`] gives the ordinary
/// full-capability descriptor.
pub fn dfu_functional(transfer_size: u16, attributes: u8) -> Functional {
    Functional {
        attributes,
        detach_timeout_ms: 0,
        transfer_size,
        dfu_version: 0x0110,
    }
}

/// The attribute bits of a device that downloads, uploads, and stays attached
/// through manifestation: a board the write path can both write and read back.
///
/// `bitCanDnload | bitCanUpload | bitManifestTolerant`.
pub const DFU_FULLY_CAPABLE: u8 = 0b0000_0111;

/// The attribute bits of a device that downloads and uploads but **detaches as it
/// manifests**.
///
/// A write through it cannot be read back in the same session.
///
/// `bitCanDnload | bitCanUpload`, without `bitManifestTolerant`.
pub const DFU_DETACHES_ON_COMMIT: u8 = 0b0000_0011;

/// A DFU functional descriptor for a fully capable scripted device.
pub fn dfu_capable(transfer_size: u16) -> Functional {
    dfu_functional(transfer_size, DFU_FULLY_CAPABLE)
}

/// The CSW a device sends to report that a command passed.
pub fn csw_passed(tag: u32) -> Step {
    csw(tag, 0x00)
}

/// The CSW a device sends to report that a command failed.
pub fn csw_failed(tag: u32) -> Step {
    csw(tag, 0x01)
}

/// The CSW a device sends to report that a command passed, carrying `residue`.
///
/// `residue` is the number of announced bytes the device reports it did not
/// transfer. [`csw_passed`] reports zero, as a device that completed the transfer
/// does. This function scripts a device that did not.
pub fn csw_passed_with_residue(tag: u32, residue: u32) -> Step {
    let Step::Reply(mut bytes) = csw(tag, 0x00) else {
        unreachable!("csw builds a Reply")
    };
    bytes[8..12].copy_from_slice(&residue.to_le_bytes());
    Step::Reply(bytes)
}

/// A CSW answering `tag` with `status` and a residue of zero.
fn csw(tag: u32, status: u8) -> Step {
    let mut csw = vec![0u8; bot::CSW_LEN];
    csw[0..4].copy_from_slice(b"USBS");
    csw[4..8].copy_from_slice(&tag.to_le_bytes());
    csw[12] = status;
    Step::Reply(csw)
}

/// One LBA read: the CBW the host must send, the bytes the device answers with,
/// and a passing CSW.
///
/// `body` is a whole number of sectors, and its length is what the command asks
/// for.
pub fn scripted_read(tag: u32, lba: u64, body: Vec<u8>) -> Vec<Step> {
    let sectors = (body.len() / 512) as u16;
    vec![
        cbw(
            tag,
            body.len() as u32,
            Direction::In,
            Opcode::LbaRead,
            lba as u32,
            sectors,
        ),
        Step::Reply(body),
        csw_passed(tag),
    ]
}

/// One LBA write: the CBW, the bytes themselves, and a passing CSW.
///
/// The body is asserted, so a test written against this pins the bytes that reach
/// the flash, not only that a write happened.
pub fn scripted_write(tag: u32, lba: u64, body: Vec<u8>) -> Vec<Step> {
    let sectors = (body.len() / 512) as u16;
    vec![
        cbw(
            tag,
            body.len() as u32,
            Direction::Out,
            Opcode::LbaWrite,
            lba as u32,
            sectors,
        ),
        Step::ExpectWrite(body),
        csw_passed(tag),
    ]
}

/// The commands the agent issues for an LBA transfer of `body`, split into the
/// 32-sector chunks a single read or write is capped at.
///
/// [`scripted_read`] and [`scripted_write`] frame one command. A transfer longer
/// than 32 sectors (16 KiB) becomes several commands, each addressed at the sector
/// where the previous one ended. A scripted transport must expect exactly that
/// sequence. `write` chooses the direction. The tags run consecutively from
/// `first_tag`, and the function returns the next free tag, so a caller can chain a
/// read-back after a write. A table write larger than a chunk, such as an authored
/// GPT's 34-sector primary, is scripted with this function.
pub fn scripted_transfer(first_tag: u32, lba: u64, body: &[u8], write: bool) -> (Vec<Step>, u32) {
    // The agent caps a command at 32 sectors (its `MAX_CHUNK_SECTORS`).
    const CHUNK: usize = 32 * 512;
    let mut steps = Vec::new();
    let mut tag = first_tag;
    let mut at = lba;
    for chunk in body.chunks(CHUNK) {
        let these = if write {
            scripted_write(tag, at, chunk.to_vec())
        } else {
            scripted_read(tag, at, chunk.to_vec())
        };
        steps.extend(these);
        at += (chunk.len() / 512) as u64;
        tag += 1;
    }
    (steps, tag)
}

/// The read a write plan makes of a partition's first sectors, answered with
/// `head`, to say what the partition holds.
///
/// A plan reads [`PROBE_LEN`] bytes from the start of each partition its range
/// lands in, or the whole partition when it is smaller. `head` is what the device
/// answers, so its length is what the plan asks for. The read is split as
/// [`scripted_transfer`] splits any other, and this returns the next free tag.
pub fn scripted_holdings(first_tag: u32, first_lba: u64, head: &[u8]) -> (Vec<Step>, u32) {
    scripted_transfer(first_tag, first_lba, head, false)
}

/// The first [`PROBE_LEN`] bytes of a partition holding `magic` at its start, and
/// zeros after it.
pub fn partition_head(magic: &[u8]) -> Vec<u8> {
    let mut head = vec![0u8; PROBE_LEN];
    head[..magic.len()].copy_from_slice(magic);
    head
}

/// A whole sector, holding `body` and zeros after it.
///
/// A device returns this for a one-sector read of data smaller than a sector.
pub fn sector(body: &[u8]) -> Vec<u8> {
    let mut sector = body.to_vec();
    sector.resize(512, 0);
    sector
}

/// The reads a partition-table lookup makes on a device that has no table.
///
/// The reads are the GPT probe, every sector a Rockchip parameter block is written
/// to, and the last sector, where a backup GPT would be. All of them return zeros,
/// as on a blank device. It has no `EFI PART` at sector 1, no `PARM` at any location
/// a `PARM` is kept, no MBR in sector 0, and no backup.
///
/// The lookup takes eleven commands here. On a device with a GPT, the first command
/// answers it. The device has [`FLASH_SECTORS`] sectors, and
/// [`scripted_no_table_of`] scripts one of another size.
pub fn scripted_no_table(first_tag: u32) -> Vec<Step> {
    scripted_no_table_of(first_tag, FLASH_SECTORS)
}

/// [`scripted_no_table`], on a device of `flash_sectors` sectors.
pub fn scripted_no_table_of(first_tag: u32, flash_sectors: u64) -> Vec<Step> {
    let mut steps = scripted_read(first_tag, gpt::HEADER_LBA, vec![0u8; 512]);
    for (index, location) in rkparam::LOCATIONS.iter().enumerate() {
        steps.extend(scripted_read(
            first_tag + 1 + index as u32,
            location.lba,
            vec![0u8; 512],
        ));
    }
    steps.extend(scripted_read(
        first_tag + 1 + rkparam::LOCATIONS.len() as u32,
        flash_sectors - 1,
        vec![0u8; 512],
    ));
    steps
}

/// The read a GPT repair makes of sector 0, answered with a protective MBR, so the
/// repair has nothing to do there.
pub fn scripted_protective_mbr(tag: u32) -> Vec<Step> {
    let span = (FLASH_SECTORS - 1) as u32;
    let sector_zero = mbr_sector(&[mbr_entry(0x00, 0xee, 1, span)]);
    scripted_read(tag, 0, sector_zero)
}

/// What a fastboot plan asks a phone for, and the phone's answers.
///
/// The phone answers `getvar:all` with `lines`. The plan then asks by name which phone
/// it is, and for each other variable it needs that the lines leave out. The phone
/// answers with what the lines say, and knows nothing else.
pub fn fastboot_plan_variables(lines: &[&str]) -> Vec<Step> {
    let said = |text: &str| Step::Reply(text.as_bytes().to_vec());
    let mut steps = vec![Step::ExpectWrite(b"getvar:all".to_vec())];
    steps.extend(lines.iter().map(|line| said(&format!("INFO{line}"))));
    steps.push(said("OKAY"));
    let listed = crate::codec::fastboot::Variables::from_lines(lines.iter().copied());
    let mut ask = |name: &str| {
        steps.push(Step::ExpectWrite(format!("getvar:{name}").into_bytes()));
        steps.push(match listed.get(name) {
            Some(value) => said(&format!("OKAY{value}")),
            None => said("FAILunknown variable"),
        });
    };
    for name in crate::fastboot::IDENTITY_VARIABLES {
        ask(name);
    }
    for name in crate::fastboot::PLAN_VARIABLES {
        if listed.get(name).is_none() {
            ask(name);
        }
    }
    steps
}

/// What a fastboot act asks a phone before it runs, and the phone's answers.
///
/// An act asks by name which phone it is, as the plan did, and refuses another.
/// The phone answers with what `lines` say, as [`fastboot_plan_variables`] has it
/// answer the plan.
pub fn fastboot_act_identity(lines: &[&str]) -> Vec<Step> {
    let said = |text: &str| Step::Reply(text.as_bytes().to_vec());
    let listed = crate::codec::fastboot::Variables::from_lines(lines.iter().copied());
    crate::fastboot::IDENTITY_VARIABLES
        .iter()
        .flat_map(|name| {
            [
                Step::ExpectWrite(format!("getvar:{name}").into_bytes()),
                match listed.get(name) {
                    Some(value) => said(&format!("OKAY{value}")),
                    None => said("FAILunknown variable"),
                },
            ]
        })
        .collect()
}

/// One GPT partition entry, as a device's table stores it.
///
/// Its `type_guid` is not all zero, which marks the entry as used rather than an
/// empty slot.
pub fn gpt_entry(first_lba: u64, last_lba: u64, name: &str) -> Vec<u8> {
    let mut raw = vec![0u8; gpt::ENTRY_LEN];
    raw[0x00..0x10].copy_from_slice(&[0x0f; 16]); // a type GUID
    raw[0x10..0x20].copy_from_slice(&[0xab; 16]); // a unique GUID
    raw[0x20..0x28].copy_from_slice(&first_lba.to_le_bytes());
    raw[0x28..0x30].copy_from_slice(&last_lba.to_le_bytes());

    for (slot, unit) in raw[0x38..0x80]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(name.encode_utf16())
    {
        *slot = unit.to_le_bytes();
    }
    raw
}

/// A GPT's primary header sector and entry array, with every CRC correct.
///
/// They are returned in the order a table lookup reads them. The primary header is
/// in sector 1 and its array in sector 2, so this is [`gpt_copy`] at those two
/// locations.
pub fn gpt_table(entries: &[Vec<u8>]) -> (Vec<u8>, Vec<u8>) {
    gpt_copy(entries, 1, 2)
}

/// One GPT copy's header, for a copy whose header is at `current_lba` and whose
/// entry array is at `array_lba`, with every CRC correct.
///
/// The primary and the backup are the same layout in different sectors. The
/// primary is `gpt_copy(entries, 1, 2)`, and the backup names the device's last
/// sector and its own array before it. The entry array is byte-identical between
/// the two, so its CRC is the same in both headers. Only the sector fields, and
/// therefore the header CRC, differ. It returns the header sector and the array.
pub fn gpt_copy(entries: &[Vec<u8>], current_lba: u64, array_lba: u64) -> (Vec<u8>, Vec<u8>) {
    let array = entries.concat();

    let mut header = vec![0u8; 512];
    header[0x00..0x08].copy_from_slice(gpt::SIGNATURE);
    header[0x08..0x0c].copy_from_slice(&0x0001_0000u32.to_le_bytes()); // revision 1.0
    header[0x0c..0x10].copy_from_slice(&(gpt::HEADER_LEN as u32).to_le_bytes());
    header[0x18..0x20].copy_from_slice(&current_lba.to_le_bytes()); // this header's sector
    // The other copy's sector: the last one of the eMMC `scripted_info` describes
    // for a primary, and sector 1 for a backup.
    let other = if current_lba == gpt::HEADER_LBA {
        FLASH_SECTORS - 1
    } else {
        gpt::HEADER_LBA
    };
    header[0x20..0x28].copy_from_slice(&other.to_le_bytes());
    header[0x28..0x30].copy_from_slice(&34u64.to_le_bytes()); // first usable
    header[0x48..0x50].copy_from_slice(&array_lba.to_le_bytes()); // the entry array's sector
    header[0x50..0x54].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    header[0x54..0x58].copy_from_slice(&(gpt::ENTRY_LEN as u32).to_le_bytes());
    header[0x58..0x5c].copy_from_slice(&crate::codec::crc::crc32(&array).to_le_bytes());

    // The header's own CRC is computed last, over the header with the field it
    // goes in still zeroed -- which is what it held when the CRC was taken.
    let crc = crate::codec::crc::crc32(&header[..gpt::HEADER_LEN]);
    header[0x10..0x14].copy_from_slice(&crc.to_le_bytes());

    (header, array)
}

/// The two reads a table lookup makes of a device carrying a GPT.
///
/// The first reads the header at sector 1. The second reads the entry array from
/// the sector the header names.
pub fn scripted_gpt(first_tag: u32, entries: &[Vec<u8>]) -> Vec<Step> {
    let (header, array) = gpt_table(entries);
    let array_sectors = array.len().div_ceil(512).max(1);

    let mut steps = scripted_read(first_tag, gpt::HEADER_LBA, header);
    steps.extend(scripted_read(
        first_tag + 1,
        2, // where `gpt_table` put the array
        {
            let mut padded = array;
            padded.resize(array_sectors * 512, 0);
            padded
        },
    ));
    steps
}

/// The sectors of the eMMC [`scripted_info`] describes: 122,142,720 sectors of 512
/// bytes, about 58.2 GiB. That is the capacity of a 64 GB-class eMMC.
pub const FLASH_SECTORS: u64 = 122_142_720;

/// The loader's answer to which SoC it is on.
///
/// It is the reply a real RK3576 gave: "6753", the SoC's ASCII digits
/// byte-reversed, then zeros. The scripted board is therefore an RK3576, and a plan
/// made against it arms the wrong-loader gate for `Soc::parse("rk3576")`. A plan
/// carries the bytes uninterpreted. Only the gate compares them, and it compares
/// them whole.
pub const CHIP_VERSION: [u8; 16] = [
    0x36, 0x37, 0x35, 0x33, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// An RK3588's answer to which SoC it is on, as a NanoPi R6S's usbplug loader
/// gave it on 2026-10-05: "8853" and twelve bytes of `0xff`.
///
/// An RK3588 loader serves reads across the whole medium, so a test whose
/// subject is a write past sector 65536 scripts this board. Through an RK3576
/// loader the same write is refused, as `Soc::read_limit` describes.
pub const RK3588_CHIP_VERSION: [u8; 16] = [
    0x38, 0x38, 0x35, 0x33, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
];

/// The two commands `info` issues, answering with a 64 GB-class eMMC.
pub fn scripted_info(tag: u32) -> Vec<Step> {
    scripted_info_of(tag, FLASH_SECTORS as u32)
}

/// The same commands, for a part of the size a test needs.
///
/// A clone reads its source in full, so a scripted source is small.
pub fn scripted_info_of(tag: u32, sectors: u32) -> Vec<Step> {
    let mut flash_info = vec![0u8; rockusb::FLASH_INFO_LEN];
    flash_info[0..4].copy_from_slice(&sectors.to_le_bytes()); // sectors
    flash_info[4..6].copy_from_slice(&1024u16.to_le_bytes()); // block size

    vec![
        cbw(
            tag,
            rockusb::FLASH_ID_LEN as u32,
            Direction::In,
            Opcode::ReadFlashId,
            0,
            0,
        ),
        Step::Reply(vec![0x45, 0x4d, 0x4d, 0x43, 0x20]),
        csw_passed(tag),
        cbw(
            tag + 1,
            rockusb::FLASH_INFO_LEN as u32,
            Direction::In,
            Opcode::ReadFlashInfo,
            0,
            0,
        ),
        Step::Reply(flash_info),
        csw_passed(tag + 1),
    ]
}

/// The chip-version command a plan issues, and the loader's answer.
pub fn scripted_chip_version(tag: u32) -> Vec<Step> {
    scripted_chip_version_of(tag, &CHIP_VERSION)
}

/// The same command, answered with `reply`, for any SoC a test needs.
///
/// The wrong-loader gate's tests script a loader that answers as a different SoC
/// from the one the plan named. [`scripted_chip_version`] always answers as an
/// RK3576.
pub fn scripted_chip_version_of(tag: u32, reply: &[u8]) -> Vec<Step> {
    vec![
        cbw(
            tag,
            rockusb::CHIP_VER_LEN as u32,
            Direction::In,
            Opcode::GetChipVer,
            0,
            0,
        ),
        Step::Reply(reply.to_vec()),
        csw_passed(tag),
    ]
}

/// The storage-medium question every plan asks after the chip version, answered
/// as the NanoPi R6S's usbplug answered it: `02 00 00 00`, eMMC.
pub fn scripted_storage_medium(tag: u32) -> Vec<Step> {
    scripted_storage_medium_of(tag, &[0x02, 0, 0, 0])
}

/// The same question, answered with `reply`.
pub fn scripted_storage_medium_of(tag: u32, reply: &[u8]) -> Vec<Step> {
    vec![
        cbw(
            tag,
            rockusb::STORAGE_MEDIA_LEN as u32,
            Direction::In,
            Opcode::GetStorageMedia,
            0,
            0,
        ),
        Step::Reply(reply.to_vec()),
        csw_passed(tag),
    ]
}

/// A switch of the loader's storage medium to `index`, which the loader accepts.
///
/// The index is the command block's subcode, and the command has no data phase.
pub fn scripted_switch_storage(tag: u32, index: u8) -> Vec<Step> {
    vec![
        cbw_with_subcode(tag, 0, Direction::Out, Opcode::SwitchStorage, index, 0, 0),
        csw_passed(tag),
    ]
}

/// The same question, refused by the loader with a failed status. The agent stays
/// in step, and the plan goes ahead without the answer.
pub fn scripted_storage_medium_refused(tag: u32) -> Vec<Step> {
    vec![
        cbw(
            tag,
            rockusb::STORAGE_MEDIA_LEN as u32,
            Direction::In,
            Opcode::GetStorageMedia,
            0,
            0,
        ),
        Step::Reply(vec![0; rockusb::STORAGE_MEDIA_LEN]),
        csw_failed(tag),
    ]
}

/// Everything a write plan asks a device: the geometry, the loader naming its SoC
/// and its storage medium, and the partition table.
///
/// Every one of them is a read, because the dry run sends nothing that changes the
/// device. If a plan issued a write, the scripted transport would catch it.
///
/// This is the device with no table. Most tests use it, because their subject is
/// the write. [`scripted_plan_with_gpt`] scripts a device with a table.
pub fn scripted_plan(tag: u32) -> Vec<Step> {
    let mut steps = scripted_info(tag); // tag, tag + 1
    steps.extend(scripted_chip_version(tag + 2)); // tag + 2
    steps.extend(scripted_storage_medium(tag + 3)); // tag + 3
    steps.extend(scripted_no_table(tag + 4)); // tag + 4 .. tag + 14
    steps
}

/// The same reads, on a board that carries a GPT.
///
/// The two reads of the table replace the eleven that establish there is none.
pub fn scripted_plan_with_gpt(tag: u32, entries: &[Vec<u8>]) -> Vec<Step> {
    let mut steps = scripted_info(tag);
    steps.extend(scripted_chip_version(tag + 2));
    steps.extend(scripted_storage_medium(tag + 3));
    steps.extend(scripted_gpt(tag + 4, entries));
    steps
}

/// One MBR partition entry, as sector 0 or an extended boot record stores it.
///
/// Its CHS fields carry the values tools write for a sector past the reach of CHS,
/// which nothing reads.
pub fn mbr_entry(status: u8, kind: u8, first_lba: u32, sectors: u32) -> [u8; 16] {
    let mut entry = [0u8; 16];
    entry[0] = status;
    entry[1..4].copy_from_slice(&[0xfe, 0xff, 0xff]);
    entry[4] = kind;
    entry[5..8].copy_from_slice(&[0xfe, 0xff, 0xff]);
    entry[8..12].copy_from_slice(&first_lba.to_le_bytes());
    entry[12..16].copy_from_slice(&sectors.to_le_bytes());
    entry
}

/// A 512-byte MBR or extended boot record: `entries` in the first slots from byte
/// 446, zeros before them, and the boot signature at byte 510.
pub fn mbr_sector(entries: &[[u8; 16]]) -> Vec<u8> {
    let mut sector = vec![0u8; 512];
    for (slot, entry) in entries.iter().enumerate() {
        let at = 446 + slot * 16;
        sector[at..at + 16].copy_from_slice(entry);
    }
    sector[510] = 0x55;
    sector[511] = 0xaa;
    sector
}

/// An Allwinner boot0 of `length` bytes, its header at the start and its checksum
/// correct.
///
/// The bytes after the header are a counting pattern, so a test that flips one
/// breaks the checksum. The checksum is the wrapping sum of the image's
/// little-endian words, taken with the stamp `0x5F0A6C39` in the checksum's own
/// place. `length` is a whole number of words.
pub fn allwinner_boot0(length: usize) -> Vec<u8> {
    let mut image: Vec<u8> = (0..length).map(|i| (i % 251) as u8).collect();
    image[0..4].copy_from_slice(&0xea00_0016u32.to_le_bytes()); // an ARM branch
    image[4..12].copy_from_slice(b"eGON.BT0");
    image[16..20].copy_from_slice(&(length as u32).to_le_bytes());
    image[12..16].copy_from_slice(&0x5f0a_6c39u32.to_le_bytes());
    let sum = image
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| u32::from_le_bytes(*word))
        .fold(0u32, u32::wrapping_add);
    image[12..16].copy_from_slice(&sum.to_le_bytes());
    image
}

/// A U-Boot legacy image named `name` around `data`, both CRCs in place.
///
/// The header describes a Linux kernel for ARM, uncompressed.
pub fn uimage(name: &str, data: &[u8]) -> Vec<u8> {
    use crate::codec::crc::crc32;
    let mut image = vec![0u8; 64];
    image[..4].copy_from_slice(&[0x27, 0x05, 0x19, 0x56]);
    image[12..16].copy_from_slice(&(data.len() as u32).to_be_bytes());
    image[16..20].copy_from_slice(&0x4008_0000u32.to_be_bytes()); // load address
    image[20..24].copy_from_slice(&0x4008_0000u32.to_be_bytes()); // entry point
    image[24..28].copy_from_slice(&crc32(data).to_be_bytes());
    image[28..32].copy_from_slice(&[5, 2, 2, 0]); // Linux, ARM, kernel, none
    image[32..32 + name.len()].copy_from_slice(name.as_bytes());
    let header_crc = crc32(&image);
    image[4..8].copy_from_slice(&header_crc.to_be_bytes());
    image.extend_from_slice(data);
    image
}

/// A U-Boot environment block of `size` bytes holding `variables`, laid out as
/// `mkenvimage` lays one out.
///
/// A `flag` makes it one copy of a redundant pair. `pad` fills the block past the
/// variables, and the CRC is stored big-endian when `big_endian` is set.
pub fn uboot_env(
    variables: &[(&str, &str)],
    size: usize,
    flag: Option<u8>,
    pad: u8,
    big_endian: bool,
) -> Vec<u8> {
    use crate::codec::crc::crc32;
    let header = if flag.is_some() { 5 } else { 4 };
    let mut block = vec![pad; size];
    let mut at = header;
    for (name, value) in variables {
        let text = format!("{name}={value}");
        block[at..at + text.len()].copy_from_slice(text.as_bytes());
        block[at + text.len()] = 0;
        at += text.len() + 1;
    }
    block[at] = 0;
    if let Some(flag) = flag {
        block[4] = flag;
    }
    let crc = crc32(&block[header..]);
    let stored = if big_endian {
        crc.to_be_bytes()
    } else {
        crc.to_le_bytes()
    };
    block[..4].copy_from_slice(&stored);
    block
}

/// A FAT directory entry for the 8.3 name `name`, with `attributes`.
pub fn fat_entry(name: &[u8; 11], attributes: u8) -> [u8; 32] {
    let mut entry = [0u8; 32];
    entry[..11].copy_from_slice(name);
    entry[11] = attributes;
    entry[26..28].copy_from_slice(&2u16.to_le_bytes()); // first cluster
    entry[28..32].copy_from_slice(&64u32.to_le_bytes()); // size
    entry
}

/// A FAT16 volume whose root directory lists `entries`, up to the end of its root
/// directory and eight data sectors after it.
///
/// It has one reserved sector, two tables of 32 sectors, and room for 512 root
/// entries, so its root directory is sectors 65 to 96. Its boot sector counts
/// 65535 sectors, four to a cluster, which makes it FAT16.
pub fn fat16_volume(entries: &[[u8; 32]]) -> Vec<u8> {
    const ROOT: usize = 65 * 512;
    let mut volume = vec![0u8; (97 + 8) * 512];
    volume[0..3].copy_from_slice(&[0xeb, 0x3c, 0x90]);
    volume[3..11].copy_from_slice(b"MSWIN4.1");
    volume[11..13].copy_from_slice(&512u16.to_le_bytes());
    volume[13] = 4; // sectors a cluster
    volume[14..16].copy_from_slice(&1u16.to_le_bytes()); // reserved
    volume[16] = 2; // tables
    volume[17..19].copy_from_slice(&512u16.to_le_bytes()); // root entries
    volume[19..21].copy_from_slice(&65535u16.to_le_bytes()); // sectors
    volume[21] = 0xf8; // a fixed disk
    volume[22..24].copy_from_slice(&32u16.to_le_bytes()); // sectors a table
    volume[510..512].copy_from_slice(&[0x55, 0xaa]);
    for (index, entry) in entries.iter().enumerate() {
        volume[ROOT + index * 32..ROOT + index * 32 + 32].copy_from_slice(entry);
    }
    volume
}

/// A drive as a UF2 bootloader presents it, its root directory listing `entries`.
///
/// `partitioned` puts an MBR in sector 0, and the FAT16 volume in its one partition
/// from sector 1. The RP2040's boot ROM presents its drive that way. Without
/// it, the volume begins at sector 0, as Microsoft's UF2 bootloader for the SAMD21
/// presents its drive.
pub fn uf2_drive(partitioned: bool, entries: &[[u8; 32]]) -> Vec<u8> {
    let volume = fat16_volume(entries);
    if !partitioned {
        return volume;
    }
    let mut drive = vec![0u8; 512];
    let sectors = (volume.len() / 512) as u32;
    drive[446 + 4] = 0x0e; // FAT16, addressed by LBA
    drive[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    drive[446 + 12..446 + 16].copy_from_slice(&sectors.to_le_bytes());
    drive[510..512].copy_from_slice(&[0x55, 0xaa]);
    drive.extend_from_slice(&volume);
    drive
}

/// A UF2 block carrying `payload` for `address`, numbered `number` of `count`.
///
/// `word28` is the family ID or file size the flags say the block carries.
pub fn uf2_block(
    flags: u32,
    address: u32,
    payload: &[u8],
    number: u32,
    count: u32,
    word28: u32,
) -> Vec<u8> {
    use crate::codec::uf2;
    let mut block = vec![0u8; uf2::BLOCK_LEN];
    let fields = [
        uf2::MAGIC_START0,
        uf2::MAGIC_START1,
        flags,
        address,
        payload.len() as u32,
        number,
        count,
        word28,
    ];
    for (index, field) in fields.iter().enumerate() {
        block[index * 4..index * 4 + 4].copy_from_slice(&field.to_le_bytes());
    }
    block[32..32 + payload.len()].copy_from_slice(payload);
    block[508..512].copy_from_slice(&uf2::MAGIC_END.to_le_bytes());
    block
}

/// The start of an ESP-IDF application image for chip `chip`, as ESP-IDF lays it
/// out. It holds the 24-byte image header, the first segment's header, and the
/// application description that begins that segment at byte 32.
pub fn esp_app_image(chip: u16, project: &str, version: &str) -> Vec<u8> {
    let mut image = vec![0u8; 512];
    image[0] = 0xe9;
    image[1] = 4; // segments
    image[2] = 2; // DIO
    image[4..8].copy_from_slice(&0x4037_5a00u32.to_le_bytes()); // entry address
    image[12..14].copy_from_slice(&chip.to_le_bytes());
    image[24..28].copy_from_slice(&0x3c02_0020u32.to_le_bytes()); // load address
    image[28..32].copy_from_slice(&0x1_0000u32.to_le_bytes()); // segment length
    image[32..36].copy_from_slice(&0xabcd_5432u32.to_le_bytes());
    image[48..48 + version.len()].copy_from_slice(version.as_bytes());
    image[80..80 + project.len()].copy_from_slice(project.as_bytes());
    image
}

/// The 96-byte header of an NXP SB2.1 file whose image is `blocks` 16-byte blocks
/// long. The product version is written in BCD, as the format stores it.
pub fn sb21_header(blocks: u32, product: [u16; 3]) -> Vec<u8> {
    let mut header = vec![0u8; 96];
    header[..16].copy_from_slice(&[0x5a; 16]); // a nonce
    header[0x14..0x18].copy_from_slice(b"STMP");
    header[0x18] = 2;
    header[0x19] = 1;
    header[0x1c..0x20].copy_from_slice(&blocks.to_le_bytes());
    header[0x2c..0x2e].copy_from_slice(&6u16.to_le_bytes()); // header blocks
    header[0x34..0x38].copy_from_slice(b"sgtl");
    for (index, part) in product.iter().enumerate() {
        let digits = format!("{part:04}");
        let bcd = u16::from_str_radix(&digits, 16).expect("four decimal digits");
        header[0x40 + index * 4..0x42 + index * 4].copy_from_slice(&bcd.to_be_bytes());
    }
    header
}

/// A Rockchip board's partitions, as a GPT records them: a bootloader region
/// outside every partition, then contiguous partitions.
pub fn a_boards_partitions() -> Vec<Vec<u8>> {
    vec![
        gpt_entry(16384, 24575, "uboot"),
        gpt_entry(24576, 32767, "trust"),
        gpt_entry(32768, 262143, "boot"),
    ]
}

/// A Rockchip parameter block, checksummed with
/// [`crc32_rockchip`](crate::codec::crc::crc32_rockchip).
///
/// `text` is the parameter text: the `KEY: value` lines, one of which is the
/// `CMDLINE` that carries the partitions.
pub fn param_block(text: &str) -> Vec<u8> {
    let text = text.as_bytes();

    let mut block = Vec::new();
    block.extend_from_slice(rkparam::MAGIC);
    block.extend_from_slice(&(text.len() as u32).to_le_bytes());
    block.extend_from_slice(text);
    block.extend_from_slice(&crate::codec::crc::crc32_rockchip(text).to_le_bytes());
    block.resize(block.len().next_multiple_of(512), 0);
    block
}

/// One entry of a firmware package [`firmware_package`] builds: its name, its path,
/// and its bytes.
pub struct PackageEntry<'a> {
    /// The entry's name: a partition's, or a role such as `parameter`.
    pub name: &'a str,
    /// The path the packing tool took it from.
    pub path: &'a str,
    /// The entry's bytes.
    pub data: Vec<u8>,
}

/// A firmware package: the 102-byte `RKFW` header, `loader`, an `RKAF` archive of
/// `entries` with its checksum, and a 32-byte trailer.
///
/// The header names version 1.2.3, a release on 2026-10-04, and the family byte
/// `0x38` in its chip field.
pub fn firmware_package(loader: &[u8], entries: &[PackageEntry<'_>]) -> Vec<u8> {
    let archive = rkaf_archive(entries);
    let header_len = 102;
    let loader_offset = header_len;
    let archive_offset = loader_offset + loader.len();

    let mut file = vec![0u8; header_len];
    file[..4].copy_from_slice(b"RKFW");
    file[4..6].copy_from_slice(&(header_len as u16).to_le_bytes());
    file[6..10].copy_from_slice(&0x0102_0003u32.to_le_bytes()); // version
    file[14..16].copy_from_slice(&2026u16.to_le_bytes()); // release year
    file[16..21].copy_from_slice(&[10, 4, 12, 30, 0]); // month, day, h, m, s
    file[21..25].copy_from_slice(&[0x38, 0, 0, 0]); // chip
    for (at, value) in [
        (25, loader_offset),
        (29, loader.len()),
        (33, archive_offset),
        (37, archive.len()),
    ] {
        file[at..at + 4].copy_from_slice(&(value as u32).to_le_bytes());
    }

    file.extend_from_slice(loader);
    file.extend_from_slice(&archive);
    file.extend_from_slice(b"0123456789abcdef0123456789abcdef");
    file
}

/// An `RKAF` archive of `entries`, each placed after the 2048-byte header in order
/// and padded to 2048 bytes, followed by Rockchip's CRC-32 over all of it.
pub fn rkaf_archive(entries: &[PackageEntry<'_>]) -> Vec<u8> {
    let mut archive = vec![0u8; 2048];
    archive[..4].copy_from_slice(b"RKAF");
    archive[8..14].copy_from_slice(b"RK3576"); // model
    archive[72..80].copy_from_slice(b"rockchip"); // manufacturer
    archive[132..136].copy_from_slice(&0x0100_0000u32.to_le_bytes()); // version
    archive[136..140].copy_from_slice(&(entries.len() as u32).to_le_bytes());

    for (index, entry) in entries.iter().enumerate() {
        let position = archive.len();
        let at = 140 + index * 112;
        archive[at..at + entry.name.len()].copy_from_slice(entry.name.as_bytes());
        archive[at + 32..at + 32 + entry.path.len()].copy_from_slice(entry.path.as_bytes());
        let fields = [
            (96, position as u32),                                 // position
            (100, 0xffff_ffff),                                    // NAND address
            (104, entry.data.len().next_multiple_of(2048) as u32), // padded size
            (108, entry.data.len() as u32),                        // size
        ];
        for (offset, value) in fields {
            archive[at + offset..at + offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        archive.extend_from_slice(&entry.data);
        archive.resize(archive.len().next_multiple_of(2048), 0);
    }

    let length = archive.len() as u32;
    archive[4..8].copy_from_slice(&length.to_le_bytes());
    let crc = crc32_rockchip(&archive);
    archive.extend_from_slice(&crc.to_le_bytes());
    archive
}

/// An RKBOOT loader container whose flash stages build a small ID block.
///
/// Its `RKNS` header places one image of eight sectors at sector 8, so the ID block
/// is 16 sectors. Both stages are stored scrambled per 512-byte block, with the RC4
/// flag set, as an RK3576 container stores its own. The chip field reads `"6753"`,
/// the RK3576's. It has no 471 or 472 stage, so it uploads nothing.
pub fn loader_container() -> Vec<u8> {
    let image: Vec<u8> = (0..8 * 512).map(|i| (i % 253) as u8).collect();
    let mut head = vec![0u8; 8 * 512];
    head[..4].copy_from_slice(b"RKNS");
    head[8..12].copy_from_slice(&(384u32 | 1 << 16).to_le_bytes()); // 1536 hashed, 1 image
    head[12..16].copy_from_slice(&1u32.to_le_bytes()); // SHA-256
    head[120..124].copy_from_slice(&(8u32 | 8 << 16).to_le_bytes()); // sector 8, 8 sectors
    head[124..128].copy_from_slice(&0xffff_ffffu32.to_le_bytes()); // no load address
    head[144..176].copy_from_slice(&sha256(&image));
    let digest = sha256(&head[..1536]);
    head[1536..1568].copy_from_slice(&digest);

    let scramble = |plain: &[u8]| -> Vec<u8> {
        plain
            .chunks(512)
            .flat_map(|block| rc4(&MASKROM_RC4_KEY, block))
            .collect()
    };
    let stages = [
        ("FlashHead", scramble(&head)),
        ("FlashData", scramble(&image)),
    ];

    // A 45-byte header, an empty 471 and 472 table, a stage table of two 57-byte
    // entries, then the stages.
    let table = 45;
    let mut file = vec![0u8; table + 2 * 57];
    file[..4].copy_from_slice(b"LDR ");
    file[21..25].copy_from_slice(b"6753");
    file[37] = 2; // stage count
    file[38..42].copy_from_slice(&(table as u32).to_le_bytes());
    file[42] = 57; // stage entry size
    file[44] = 1; // RC4 disabled: the flash holds plaintext
    for (index, (name, data)) in stages.iter().enumerate() {
        let entry = table + index * 57;
        file[entry] = 57;
        for (u, unit) in name.encode_utf16().enumerate() {
            file[entry + 5 + 2 * u..entry + 7 + 2 * u].copy_from_slice(&unit.to_le_bytes());
        }
        let offset = file.len() as u32;
        file[entry + 45..entry + 49].copy_from_slice(&offset.to_le_bytes());
        file[entry + 49..entry + 53].copy_from_slice(&(data.len() as u32).to_le_bytes());
        file.extend_from_slice(data);
    }
    let crc = crate::codec::crc::crc32_rockchip(&file);
    file.extend_from_slice(&crc.to_le_bytes());
    file
}

/// A GPT parameter block like an RK3576 SDK's, reduced: three partitions from
/// sector `0x4000`, the last growing, and `rootfs` pinned to a GUID.
pub fn sdk_parameter() -> Vec<u8> {
    param_block(
        "FIRMWARE_VER: 1.0\nMACHINE_MODEL: RK3576\nTYPE: GPT\nCMDLINE: \
         mtdparts=rk29xxnand:0x00002000@0x00004000(uboot),0x00010000@0x00006000(boot),\
         -@0x00016000(rootfs:grow)\nuuid:rootfs=614e0000-0000-4b53-8000-1d28000054a9\n",
    )
}

/// A firmware package for a board: [`loader_container`], [`sdk_parameter`], the
/// loader again as `bootloader`, a `uboot` and a `boot` image, and the packing
/// tool's list.
pub fn firmware_package_for_a_board() -> Vec<u8> {
    package_around(sdk_parameter())
}

/// A firmware package small enough for a 4 MiB disk. It is
/// [`firmware_package_for_a_board`] with a parameter whose partitions begin at
/// sector `0x800`, and whose `rootfs` grows from sector `0x1000`.
pub fn firmware_package_for_a_small_disk() -> Vec<u8> {
    package_around(param_block(
        "TYPE: GPT\nCMDLINE: mtdparts=rk29xxnand:0x00000400@0x00000800(uboot),\
         0x00000400@0x00000c00(boot),-@0x00001000(rootfs:grow)\n\
         uuid:rootfs=614e0000-0000-4b53-8000-1d28000054a9\n",
    ))
}

/// The package both fixtures above build, around `parameter`.
fn package_around(parameter: Vec<u8>) -> Vec<u8> {
    let loader = loader_container();
    firmware_package(
        &loader,
        &[
            PackageEntry {
                name: "package-file",
                path: "package-file",
                data: b"# list\n".to_vec(),
            },
            PackageEntry {
                name: "parameter",
                path: "Image/parameter.txt",
                data: parameter,
            },
            PackageEntry {
                name: "bootloader",
                path: "Image/MiniLoaderAll.bin",
                data: loader.clone(),
            },
            PackageEntry {
                name: "uboot",
                path: "Image/uboot.img",
                data: vec![0x55; 5000],
            },
            PackageEntry {
                name: "boot",
                path: "Image/boot.img",
                data: vec![0x66; 3000],
            },
        ],
    )
}
