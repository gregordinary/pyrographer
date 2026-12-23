//! The MBR partition table, as it is laid out in a device's first sector.
//!
//! An MBR is the partition table of the IBM PC, kept in sector 0. The SD card images
//! for Allwinner and Amlogic boards carry one, and so does OpenWrt's image for a
//! Rockchip board. **\[COMMUNITY\]**
//!
//! With the table read, a write plan on such a disk names the partition a write
//! lands in. It also knows where the bootloader region before partition 1 ends.
//!
//! This module is a sans-I/O codec. It parses one sector at a time, and the caller
//! reads each sector it asks for. Its tests feed it constructed sectors.
//!
//! # Layout
//!
//! Sector 0 ends in the boot signature `55 AA`, at byte 510. Four 16-byte entries
//! sit before it, from byte 446. Each entry carries these fields:
//!
//! | Offset | Field |
//! |---|---|
//! | 0 | Status: `0x80` for the bootable partition, `0x00` otherwise |
//! | 1 | The first sector as cylinder, head and sector, which is not read |
//! | 4 | The partition type |
//! | 5 | The last sector as cylinder, head and sector, which is not read |
//! | 8 | The first sector, a little-endian `u32` |
//! | 12 | The sector count, a little-endian `u32` |
//!
//! The layout, the boot signature and the two rules a table keeps are
//! **\[DOC\]**, from the legacy MBR in chapter 5 of the UEFI specification. The
//! two rules are these: every partition lies on the disk, and no two overlap.
//!
//! # Logical partitions
//!
//! An entry of type `0x05`, `0x0F` or `0x85` is an extended partition. It holds a
//! chain of extended boot records (EBRs) and no data of its own. Each EBR is one
//! sector, laid out as sector 0 is.
//!
//! The first entry of an EBR is one logical partition, counted from the EBR's own
//! sector. The second links to the next EBR, counted from the start of the extended
//! partition. [`Chain`] follows the links. The EBR layout is **\[COMMUNITY\]**, the
//! DOS convention every partitioning tool follows.
//!
//! # What is not an MBR
//!
//! A sector that ends in `55 AA` is not always a partition table. [`parse`] answers
//! [`Probe::Absent`] for each of these, and the reason says which:
//!
//! - **A protective MBR.** An entry of type `0xEE` marks a GPT disk. The GPT is
//!   read first, so a protective MBR is seen only on a disk whose GPT signature is
//!   gone. Reading it as a one-partition MBR disk would hide that a GPT was there.
//! - **A volume boot record.** A FAT, exFAT or NTFS volume that fills a card with no
//!   table begins with a boot sector that also ends in `55 AA`. Its boot code sits
//!   where the entries would be. [`contents::identify`] recognizes the volume by its
//!   parameter block, and a sector it names as one of those three is a volume.
//! - **Bytes that no entry carries.** A boot sector's code is arbitrary bytes at the
//!   entries' offsets. An entry in use has a status of `0x00` or `0x80`, a type,
//!   a first sector and a length. An entry that is not all zeros and lacks one of
//!   those is code, so the sector holds no table.
//! - **No entries at all.** Four empty entries describe no partition.
//!
//! The check for a volume names only those three formats. An Amlogic SD card
//! carries the first 444 bytes of its boot image in sector 0, beside a real table.
//! **\[DOC\]** U-Boot's Amlogic board documentation.
//!
//! A table that passes those checks and then breaks one of the specification's two
//! rules is damaged. A partition that runs past the end of the device, and two that
//! overlap, are each an [`Error::CorruptTable`].
//!
//! [`contents::identify`]: super::contents::identify

use super::contents::{self, Contents, Format};
use crate::{Error, Result};

/// The bytes an MBR's entries and signature fill, at the start of its sector.
pub const SECTOR_LEN: usize = 512;

/// The boot signature at bytes 510 and 511.
pub const SIGNATURE: [u8; 2] = [0x55, 0xaa];

/// Where the four entries begin. The bytes before them hold boot code and the
/// disk signature, which are no part of the table.
pub const ENTRIES_AT: usize = 446;

/// The length of one entry.
pub const ENTRY_LEN: usize = 16;

/// The type a protective MBR gives the entry that covers a GPT disk.
pub const PROTECTIVE: u8 = 0xee;

/// The types that mark an extended partition: CHS, LBA, and Linux's.
pub const EXTENDED: [u8; 3] = [0x05, 0x0f, 0x85];

/// The most extended boot records [`Chain`] follows.
///
/// A real chain holds a handful. A longer one is damaged, and the bound stops a
/// walk through sectors that only look like EBRs.
pub const MAX_LINKS: usize = 128;

/// One entry of an MBR or an EBR.
///
/// Its sectors are absolute. [`parse`] reads absolute sectors from sector 0, and
/// [`Chain`] converts an EBR's relative sectors before it returns an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// The status byte: `0x80` for the bootable partition, `0x00` otherwise.
    pub status: u8,
    /// The partition type, such as `0x0C` for FAT32 or `0x83` for Linux.
    pub kind: u8,
    /// The first sector the partition occupies.
    pub first_lba: u64,
    /// How many sectors it occupies.
    pub sectors: u64,
}

impl Entry {
    /// One sector past the last one the entry occupies.
    pub fn end_lba(&self) -> u64 {
        self.first_lba.saturating_add(self.sectors)
    }

    /// Whether the entry is marked bootable, its status `0x80`.
    pub fn bootable(&self) -> bool {
        self.status == 0x80
    }

    /// Whether the entry is an extended partition, which holds a chain of EBRs
    /// rather than data.
    pub fn is_extended(&self) -> bool {
        EXTENDED.contains(&self.kind)
    }

    /// Whether the entry has every field an entry in use carries.
    fn has_shape(&self) -> bool {
        matches!(self.status, 0x00 | 0x80)
            && self.kind != 0
            && self.first_lba != 0
            && self.sectors != 0
    }
}

/// One entry of sector 0 in use, with its number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Primary {
    /// The entry's slot, from 1 to 4. Linux names the partition by it, as `sda1`
    /// to `sda4`, and an empty slot leaves a gap in the numbers.
    pub number: u8,
    /// The entry.
    pub entry: Entry,
}

/// An MBR partition table: the entries of sector 0 that are in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mbr {
    /// The entries in use, in slot order. An extended partition is among them, and
    /// [`Chain`] reads the logical partitions it holds.
    pub primaries: Vec<Primary>,
}

/// What [`parse`] found in sector 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// An MBR partition table.
    Table(Mbr),
    /// No MBR partition table, for the reason given.
    Absent(Absence),
}

/// Why a sector holds no MBR partition table.
///
/// The module documentation gives the reason for each rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Absence {
    /// The sector does not end in `55 AA`, or is shorter than [`SECTOR_LEN`].
    NoSignature,
    /// The sector is a volume's boot sector, in the format given.
    BootSector(Format),
    /// An entry has type `0xEE`, so the sector is a GPT disk's protective MBR.
    Protective,
    /// An entry is neither empty nor shaped as an entry in use, so the sector
    /// holds boot code where the entries would be.
    NotEntries,
    /// All four entries are empty.
    Empty,
}

/// Read sector 0 as an MBR, on a device of `device_sectors` sectors.
///
/// `sector` is the device's first sector. Only its first [`SECTOR_LEN`] bytes are
/// read, whatever the device's sector size. A sector that holds no table is
/// [`Probe::Absent`], with the reason. A table that breaks one of the
/// specification's rules is an [`Error::CorruptTable`]:
///
/// - A partition that runs past the device's last sector
/// - Two partitions that overlap, an extended partition included
///
/// It parses one sector and follows no links. The caller reads each extended
/// partition's chain through [`Chain`].
pub fn parse(sector: &[u8], device_sectors: u64) -> Result<Probe> {
    let Some(sector) = sector.get(..SECTOR_LEN) else {
        return Ok(Probe::Absent(Absence::NoSignature));
    };
    if sector[SECTOR_LEN - 2..] != SIGNATURE {
        return Ok(Probe::Absent(Absence::NoSignature));
    }
    if let Contents::Format(format @ (Format::Fat(_) | Format::ExFat | Format::Ntfs)) =
        contents::identify(sector)
    {
        return Ok(Probe::Absent(Absence::BootSector(format)));
    }

    let slots: Vec<Option<Entry>> = (0..4).map(|slot| entry(sector, slot)).collect();
    if slots.iter().flatten().any(|entry| entry.kind == PROTECTIVE) {
        return Ok(Probe::Absent(Absence::Protective));
    }
    if slots.iter().all(Option::is_none) {
        return Ok(Probe::Absent(Absence::Empty));
    }
    if slots.iter().flatten().any(|entry| !entry.has_shape()) {
        return Ok(Probe::Absent(Absence::NotEntries));
    }

    let primaries: Vec<Primary> = slots
        .iter()
        .enumerate()
        .filter_map(|(slot, entry)| {
            entry.map(|entry| Primary {
                number: slot as u8 + 1,
                entry,
            })
        })
        .collect();

    for primary in &primaries {
        let end = primary.entry.end_lba();
        if end > device_sectors {
            return Err(corrupt(format!(
                "partition {} runs to sector {end}, past the {device_sectors} sectors the device \
                 has",
                primary.number
            )));
        }
    }
    for (index, a) in primaries.iter().enumerate() {
        for b in &primaries[index + 1..] {
            if overlap(&a.entry, &b.entry) {
                return Err(corrupt(format!(
                    "partitions {} and {} overlap: {} runs from sector {} to {}, and {} from \
                     sector {} to {}",
                    a.number,
                    b.number,
                    a.number,
                    a.entry.first_lba,
                    a.entry.end_lba(),
                    b.number,
                    b.entry.first_lba,
                    b.entry.end_lba()
                )));
            }
        }
    }

    Ok(Probe::Table(Mbr { primaries }))
}

/// The walk along one extended partition's chain of EBRs.
///
/// It is a state machine with no I/O. [`next_ebr`](Self::next_ebr) names the sector
/// to read, and [`read`](Self::read) takes that sector's bytes. The walk ends at
/// an EBR that links to nothing. Every failure is an [`Error::CorruptTable`], which
/// also ends it:
///
/// - An EBR without the boot signature
/// - An entry with fields no entry in use carries
/// - A logical partition that runs past the end of the extended partition, or that
///   overlaps an earlier one
/// - A link of a type that is not an extended partition's, or to a sector outside
///   the extended partition
/// - A link back to an EBR the walk has already read, which would loop forever
/// - More than [`MAX_LINKS`] EBRs
///
/// A loop and an overlong chain are damage, and are reported as damage. Stopping
/// quietly would list the partitions read so far as though they were the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chain {
    /// The extended partition's first sector, which every link counts from.
    start: u64,
    /// One sector past its last.
    end: u64,
    /// The EBR to read next, or `None` once the chain has ended.
    next: Option<u64>,
    /// The EBRs read so far, in chain order.
    visited: Vec<u64>,
    /// The logical partitions found so far.
    logicals: Vec<Entry>,
}

impl Chain {
    /// The walk along `extended`'s chain, which begins at its first sector.
    pub fn new(extended: &Entry) -> Chain {
        Chain {
            start: extended.first_lba,
            end: extended.end_lba(),
            next: Some(extended.first_lba),
            visited: Vec::new(),
            logicals: Vec::new(),
        }
    }

    /// The sector to read next, or `None` once the chain has ended.
    pub fn next_ebr(&self) -> Option<u64> {
        self.next
    }

    /// Read the EBR [`next_ebr`](Self::next_ebr) named, and return the logical
    /// partition it holds, in absolute sectors.
    ///
    /// An EBR whose first entry is empty holds no partition, and returns `None`.
    /// The first EBR of an empty extended partition is one. Once the chain has
    /// ended, this returns `None` and reads nothing.
    pub fn read(&mut self, sector: &[u8]) -> Result<Option<Entry>> {
        let Some(at) = self.next.take() else {
            return Ok(None);
        };
        self.visited.push(at);

        let Some(sector) = sector
            .get(..SECTOR_LEN)
            .filter(|sector| sector[SECTOR_LEN - 2..] == SIGNATURE)
        else {
            return Err(corrupt(format!(
                "the extended boot record at sector {at} does not end in the 55 AA signature"
            )));
        };

        let logical = match entry(sector, 0) {
            None => None,
            Some(relative) => Some(self.logical(at, relative)?),
        };

        if let Some(link) = entry(sector, 1) {
            self.next = Some(self.link(at, link)?);
        }

        if let Some(logical) = logical {
            self.logicals.push(logical);
        }
        Ok(logical)
    }

    /// The logical partition an EBR at `at` describes, checked and made absolute.
    fn logical(&self, at: u64, relative: Entry) -> Result<Entry> {
        if !relative.has_shape() {
            return Err(corrupt(format!(
                "the extended boot record at sector {at} describes its logical partition with \
                 fields no partition entry carries"
            )));
        }
        let logical = Entry {
            first_lba: at.saturating_add(relative.first_lba),
            ..relative
        };
        if logical.end_lba() > self.end {
            return Err(corrupt(format!(
                "the logical partition the extended boot record at sector {at} describes runs to \
                 sector {}, past the end of its extended partition at sector {}",
                logical.end_lba(),
                self.end
            )));
        }
        if let Some(earlier) = self
            .logicals
            .iter()
            .find(|earlier| overlap(earlier, &logical))
        {
            return Err(corrupt(format!(
                "the logical partition at sector {} overlaps the one at sector {}",
                logical.first_lba, earlier.first_lba
            )));
        }
        Ok(logical)
    }

    /// The sector the link in an EBR at `at` names, checked.
    fn link(&self, at: u64, link: Entry) -> Result<u64> {
        if !link.is_extended() {
            return Err(corrupt(format!(
                "the extended boot record at sector {at} links to the next with an entry of type \
                 {:#04x}, which is not an extended partition's type",
                link.kind
            )));
        }
        let next = self.start.saturating_add(link.first_lba);
        if next >= self.end {
            return Err(corrupt(format!(
                "the extended boot record at sector {at} links to sector {next}, outside its \
                 extended partition, which ends at sector {}",
                self.end
            )));
        }
        if self.visited.contains(&next) {
            return Err(corrupt(format!(
                "the extended boot record at sector {at} links back to sector {next}, so the \
                 chain loops"
            )));
        }
        if self.visited.len() >= MAX_LINKS {
            return Err(corrupt(format!(
                "the chain of extended boot records runs past {MAX_LINKS} links, more than any \
                 table pyrographer reads"
            )));
        }
        Ok(next)
    }
}

/// The entry in `slot` of a sector at least [`SECTOR_LEN`] long, or `None` for an
/// empty one.
///
/// An empty entry is sixteen zeros. Partitioning tools clear an entry they remove.
fn entry(sector: &[u8], slot: usize) -> Option<Entry> {
    let at = ENTRIES_AT + slot * ENTRY_LEN;
    let raw = &sector[at..at + ENTRY_LEN];
    if raw.iter().all(|&byte| byte == 0) {
        return None;
    }
    let u32_at = |offset: usize| {
        u64::from(u32::from_le_bytes([
            raw[offset],
            raw[offset + 1],
            raw[offset + 2],
            raw[offset + 3],
        ]))
    };
    Some(Entry {
        status: raw[0],
        kind: raw[4],
        first_lba: u32_at(8),
        sectors: u32_at(12),
    })
}

/// Whether two entries share a sector.
fn overlap(a: &Entry, b: &Entry) -> bool {
    a.first_lba < b.end_lba() && b.first_lba < a.end_lba()
}

/// The error a damaged MBR raises.
fn corrupt(detail: String) -> Error {
    Error::CorruptTable {
        format: "MBR",
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{mbr_entry as raw, mbr_sector as table};

    /// A device of 1 GiB in 512-byte sectors.
    const DEVICE: u64 = 2 * 1024 * 1024;

    fn mbr(probe: Probe) -> Mbr {
        match probe {
            Probe::Table(mbr) => mbr,
            Probe::Absent(why) => panic!("expected a table, found none: {why:?}"),
        }
    }

    /// Four primaries, each with its number, its type and its absolute range.
    #[test]
    fn four_primaries_are_read_in_slot_order() {
        let sector = table(&[
            raw(0x80, 0x0c, 2048, 65536),
            raw(0x00, 0x83, 67584, 1_000_000),
            raw(0x00, 0x82, 1_067_584, 65536),
            raw(0x00, 0x83, 1_133_120, 100_000),
        ]);

        let mbr = mbr(parse(&sector, DEVICE).expect("a valid table"));

        let numbers: Vec<u8> = mbr.primaries.iter().map(|p| p.number).collect();
        assert_eq!(numbers, [1, 2, 3, 4]);
        assert_eq!(mbr.primaries[0].entry.status, 0x80);
        assert_eq!(mbr.primaries[0].entry.kind, 0x0c);
        assert_eq!(mbr.primaries[0].entry.first_lba, 2048);
        assert_eq!(mbr.primaries[0].entry.sectors, 65536);
        assert_eq!(mbr.primaries[3].entry.end_lba(), 1_233_120);
    }

    /// An empty slot keeps its number, as Linux numbers it.
    #[test]
    fn an_empty_slot_leaves_a_gap_in_the_numbers() {
        let mut sector = table(&[raw(0x00, 0x83, 2048, 4096)]);
        let third = ENTRIES_AT + 2 * ENTRY_LEN;
        sector[third..third + ENTRY_LEN].copy_from_slice(&raw(0x00, 0x83, 8192, 4096));

        let mbr = mbr(parse(&sector, DEVICE).expect("a valid table"));
        let numbers: Vec<u8> = mbr.primaries.iter().map(|p| p.number).collect();
        assert_eq!(numbers, [1, 3]);
    }

    /// A GPT disk's protective MBR is not an MBR table, even where its entry runs
    /// past the end of the device, as `0xFFFFFFFF` sectors does on a small disk.
    #[test]
    fn a_protective_mbr_is_not_an_mbr_table() {
        let sector = table(&[raw(0x00, PROTECTIVE, 1, u32::MAX)]);
        assert_eq!(
            parse(&sector, DEVICE).expect("not damage"),
            Probe::Absent(Absence::Protective)
        );

        // A hybrid MBR, with real entries beside the protective one, is a GPT disk
        // too.
        let hybrid = table(&[raw(0x00, PROTECTIVE, 1, 2047), raw(0x80, 0x0c, 2048, 4096)]);
        assert_eq!(
            parse(&hybrid, DEVICE).expect("not damage"),
            Probe::Absent(Absence::Protective)
        );
    }

    /// A FAT boot sector at sector 0 of a card with no table.
    ///
    /// Its entry area here holds what reads as a well-formed entry, so only the
    /// volume rule stands between it and a one-partition table.
    fn superfloppy() -> Vec<u8> {
        let mut sector = table(&[raw(0x00, 0x0c, 2048, 4096)]);
        sector[0..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
        sector[3..11].copy_from_slice(b"mkfs.fat");
        sector[11..13].copy_from_slice(&512u16.to_le_bytes());
        sector[13] = 8; // sectors a cluster
        sector[14..16].copy_from_slice(&32u16.to_le_bytes()); // reserved
        sector[16] = 2; // FATs
        sector[32..36].copy_from_slice(&2_000_000u32.to_le_bytes()); // total sectors
        sector[36..40].copy_from_slice(&2000u32.to_le_bytes()); // sectors a FAT
        sector
    }

    #[test]
    fn a_fat_superfloppy_is_not_an_mbr_table() {
        assert_eq!(
            parse(&superfloppy(), DEVICE).expect("not damage"),
            Probe::Absent(Absence::BootSector(Format::Fat(32)))
        );
    }

    /// Boot code at the entries' offsets is not read as entries.
    #[test]
    fn boot_code_where_the_entries_would_be_is_not_a_table() {
        // The messages a boot sector's code prints, which is what sits at these
        // offsets in one.
        let text = b"Remove disks or other media.\xff\r\nDisk error\xff\r\n";
        let mut sector = vec![0u8; SECTOR_LEN];
        for (index, byte) in sector[ENTRIES_AT..510].iter_mut().enumerate() {
            *byte = text[index % text.len()];
        }
        sector[510..512].copy_from_slice(&SIGNATURE);
        assert_eq!(
            parse(&sector, DEVICE).expect("not damage"),
            Probe::Absent(Absence::NotEntries)
        );

        // And an entry in use with no length is no entry.
        let sector = table(&[raw(0x00, 0x83, 2048, 0)]);
        assert_eq!(
            parse(&sector, DEVICE).expect("not damage"),
            Probe::Absent(Absence::NotEntries)
        );
    }

    #[test]
    fn a_sector_with_no_signature_or_no_entries_has_no_table() {
        let mut unsigned = table(&[raw(0x00, 0x83, 2048, 4096)]);
        unsigned[510..512].fill(0);
        assert_eq!(
            parse(&unsigned, DEVICE).expect("not damage"),
            Probe::Absent(Absence::NoSignature)
        );
        assert_eq!(
            parse(&table(&[]), DEVICE).expect("not damage"),
            Probe::Absent(Absence::Empty)
        );
        assert_eq!(
            parse(&[0u8; 100], DEVICE).expect("not damage"),
            Probe::Absent(Absence::NoSignature)
        );
    }

    #[test]
    fn overlapping_entries_are_a_damaged_table() {
        let sector = table(&[raw(0x00, 0x0c, 2048, 8192), raw(0x00, 0x83, 8192, 8192)]);
        let error = parse(&sector, DEVICE).expect_err("the two share sectors 8192-10239");
        let Error::CorruptTable { format, detail } = error else {
            panic!("an overlap is damage: {error:?}");
        };
        assert_eq!(format, "MBR");
        assert!(detail.contains("partitions 1 and 2 overlap"), "{detail}");
    }

    #[test]
    fn an_entry_past_the_end_of_the_device_is_a_damaged_table() {
        let sector = table(&[raw(0x00, 0x83, 2048, DEVICE as u32)]);
        let error = parse(&sector, DEVICE).expect_err("it runs 2048 sectors past the end");
        let Error::CorruptTable { detail, .. } = error else {
            panic!("an overrun is damage: {error:?}");
        };
        assert!(detail.contains("partition 1 runs to sector"), "{detail}");
    }

    /// An EBR holding `logical` and a link to `next`, each relative as the EBR
    /// layout counts them.
    fn ebr(logical: Option<(u32, u32)>, next: Option<(u32, u32)>) -> Vec<u8> {
        let mut entries = Vec::new();
        entries.push(match logical {
            Some((first, sectors)) => raw(0x00, 0x83, first, sectors),
            None => [0u8; ENTRY_LEN],
        });
        if let Some((first, sectors)) = next {
            entries.push(raw(0x00, 0x05, first, sectors));
        }
        table(&entries)
    }

    /// The extended partition the chain tests walk: sectors 100,000 to 300,000.
    fn extended() -> Entry {
        Entry {
            status: 0,
            kind: 0x0f,
            first_lba: 100_000,
            sectors: 200_000,
        }
    }

    /// Two logical partitions, each counted from its own EBR, and the link counted
    /// from the extended partition's start.
    #[test]
    fn an_extended_chain_yields_its_logical_partitions() {
        let mut chain = Chain::new(&extended());

        assert_eq!(chain.next_ebr(), Some(100_000));
        let first = chain
            .read(&ebr(Some((2048, 10_000)), Some((50_000, 12_048))))
            .expect("a valid EBR")
            .expect("it holds a partition");
        assert_eq!(first.first_lba, 102_048, "the EBR's sector, plus 2048");
        assert_eq!(first.sectors, 10_000);

        assert_eq!(
            chain.next_ebr(),
            Some(150_000),
            "the extended start, plus 50,000"
        );
        let second = chain
            .read(&ebr(Some((2048, 20_000)), None))
            .expect("a valid EBR")
            .expect("it holds a partition");
        assert_eq!(second.first_lba, 152_048);

        assert_eq!(chain.next_ebr(), None, "the second EBR links to nothing");
        assert_eq!(chain.read(&[]).expect("nothing to read"), None);
    }

    /// An empty extended partition's one EBR holds nothing and links to nothing.
    #[test]
    fn an_empty_extended_partition_has_no_logical_partitions() {
        let mut chain = Chain::new(&extended());
        assert_eq!(chain.read(&ebr(None, None)).expect("a valid EBR"), None);
        assert_eq!(chain.next_ebr(), None);
    }

    /// A chain whose link points back to an EBR already read is damage, and the
    /// walk stops there.
    #[test]
    fn a_looping_chain_is_stopped_as_damage() {
        let mut chain = Chain::new(&extended());
        chain
            .read(&ebr(Some((2048, 1000)), Some((50_000, 4096))))
            .expect("the first EBR is valid");
        // The second EBR links back to the first, at the extended start.
        let error = chain
            .read(&ebr(Some((2048, 1000)), Some((0, 4096))))
            .expect_err("it links back to sector 100,000");
        let Error::CorruptTable { detail, .. } = error else {
            panic!("a loop is damage: {error:?}");
        };
        assert!(detail.contains("loops"), "{detail}");
        assert_eq!(chain.next_ebr(), None, "and the walk is over");
    }

    /// A chain longer than any real one stops at the bound.
    #[test]
    fn a_chain_past_the_bound_is_stopped_as_damage() {
        let extended = Entry {
            status: 0,
            kind: 0x05,
            first_lba: 1000,
            sectors: 1_000_000,
        };
        let mut chain = Chain::new(&extended);
        let mut error = None;
        for link in 1..=MAX_LINKS as u32 + 1 {
            // Each EBR holds no partition and links to the one 10 sectors on.
            match chain.read(&ebr(None, Some((link * 10, 10)))) {
                Ok(_) => {}
                Err(e) => {
                    error = Some(e);
                    break;
                }
            }
        }
        let Some(Error::CorruptTable { detail, .. }) = error else {
            panic!("an overlong chain is damage: {error:?}");
        };
        assert!(detail.contains("128 links"), "{detail}");
        assert_eq!(chain.visited.len(), MAX_LINKS);
    }

    #[test]
    fn a_chain_that_leaves_its_extended_partition_is_damage() {
        // A logical partition that runs past the extended partition's end.
        let mut chain = Chain::new(&extended());
        let error = chain
            .read(&ebr(Some((2048, 300_000)), None))
            .expect_err("it runs past sector 300,000");
        assert!(matches!(error, Error::CorruptTable { .. }), "{error:?}");

        // A link to a sector past the extended partition's end.
        let mut chain = Chain::new(&extended());
        let error = chain
            .read(&ebr(Some((2048, 1000)), Some((250_000, 10))))
            .expect_err("it links past sector 300,000");
        assert!(matches!(error, Error::CorruptTable { .. }), "{error:?}");

        // An EBR without its signature.
        let mut chain = Chain::new(&extended());
        let mut unsigned = ebr(Some((2048, 1000)), None);
        unsigned[510..512].fill(0);
        assert!(chain.read(&unsigned).is_err());
    }

    #[test]
    fn overlapping_logical_partitions_are_damage() {
        let mut chain = Chain::new(&extended());
        chain
            .read(&ebr(Some((2048, 60_000)), Some((50_000, 4096))))
            .expect("the first EBR is valid");
        // The second logical begins at 152,048, inside the first's 102,048-162,048.
        let error = chain
            .read(&ebr(Some((2048, 1000)), None))
            .expect_err("the two share sectors");
        let Error::CorruptTable { detail, .. } = error else {
            panic!("an overlap is damage: {error:?}");
        };
        assert!(detail.contains("overlaps"), "{detail}");
    }
}
