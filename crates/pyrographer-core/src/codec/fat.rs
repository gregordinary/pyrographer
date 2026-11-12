//! A FAT volume's boot sector, and a search of a FAT12 or FAT16 root directory by
//! name.
//!
//! [`contents`](super::contents) names a FAT volume and the width of its table
//! entries from the boot sector. The Block backend reads one root directory: a UF2
//! bootloader's drive lists `INFO_UF2.TXT` there, and a write to that drive is
//! refused, as [`BlockAgent::write_refusal`](crate::block::BlockAgent::write_refusal)
//! says.
//!
//! The layout is Microsoft's FAT specification **\[DOC\]**. A FAT12 or FAT16 root
//! directory is a fixed run of sectors after the reserved sectors and the tables.
//! A FAT32 root directory is a cluster chain, and [`BootSector::root_directory`]
//! does not follow one.

use std::ops::Range;

/// How long a directory entry is.
pub const ENTRY_LEN: usize = 32;

/// The name a UF2 bootloader's drive lists in its root directory, as an 8.3 entry
/// stores it. That is eight characters of name and three of extension, each padded
/// with spaces.
/// **\[DOC\]** Microsoft's UF2 specification.
pub const INFO_UF2: &[u8; 11] = b"INFO_UF2TXT";

/// The fields of a FAT boot sector that place the volume's regions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootSector {
    /// Bytes in a sector, as the volume counts them.
    pub bytes_per_sector: u32,
    /// Sectors in a cluster.
    pub sectors_per_cluster: u32,
    /// Sectors before the first table, the boot sector among them.
    pub reserved: u32,
    /// How many copies of the table the volume keeps.
    pub fats: u32,
    /// How many entries the root directory holds. Zero on FAT32.
    pub root_entries: u32,
    /// Sectors in one table.
    pub fat_sectors: u32,
    /// Sectors in the volume.
    pub total_sectors: u32,
}

impl BootSector {
    /// Read the boot sector that begins `bytes`, or `None`.
    ///
    /// Every field the cluster count uses is checked first: a jump instruction, a
    /// sector size FAT allows, a power-of-two cluster, and a table. So a sector
    /// that merely ends in `55 AA` is not taken for a boot sector.
    pub fn parse(bytes: &[u8]) -> Option<BootSector> {
        if bytes.get(510..512)? != [0x55, 0xaa] {
            return None;
        }
        let jumps = bytes[0] == 0xe9 || (bytes[0] == 0xeb && bytes[2] == 0x90);
        let sector = BootSector {
            bytes_per_sector: u32::from(u16_le(bytes, 11)?),
            sectors_per_cluster: u32::from(bytes[13]),
            reserved: u32::from(u16_le(bytes, 14)?),
            fats: u32::from(bytes[16]),
            root_entries: u32::from(u16_le(bytes, 17)?),
            fat_sectors: match u16_le(bytes, 22)? {
                0 => u32_le(bytes, 36)?,
                n => u32::from(n),
            },
            total_sectors: match u16_le(bytes, 19)? {
                0 => u32_le(bytes, 32)?,
                n => u32::from(n),
            },
        };
        let plausible = jumps
            && matches!(sector.bytes_per_sector, 512 | 1024 | 2048 | 4096)
            && sector.sectors_per_cluster.is_power_of_two()
            && sector.sectors_per_cluster <= 128
            && sector.reserved > 0
            && sector.fats > 0
            && sector.fat_sectors > 0;
        (plausible && sector.clusters().is_some()).then_some(sector)
    }

    /// How many sectors the root directory takes. Zero on FAT32.
    fn root_sectors(&self) -> u32 {
        (self.root_entries * ENTRY_LEN as u32).div_ceil(self.bytes_per_sector)
    }

    /// How many clusters the data region holds, or `None` for a boot sector whose
    /// regions overrun the volume.
    fn clusters(&self) -> Option<u32> {
        let overhead = self
            .reserved
            .checked_add(self.fats.checked_mul(self.fat_sectors)?)?
            .checked_add(self.root_sectors())?;
        Some(self.total_sectors.checked_sub(overhead)? / self.sectors_per_cluster)
    }

    /// The width of the volume's table entries: 12, 16 or 32.
    ///
    /// It comes from the cluster count, as the specification defines it, and not
    /// from the `FAT32` text in the boot sector. The specification calls that text
    /// informational only.
    pub fn bits(&self) -> u8 {
        match self.clusters().unwrap_or(0) {
            0..4085 => 12,
            4085..65525 => 16,
            _ => 32,
        }
    }

    /// The sectors the root directory occupies, counted from the volume's first
    /// sector in the volume's own sectors. `None` on FAT32.
    pub fn root_directory(&self) -> Option<Range<u64>> {
        if self.bits() == 32 {
            return None;
        }
        let first = u64::from(self.reserved) + u64::from(self.fats) * u64::from(self.fat_sectors);
        Some(first..first + u64::from(self.root_sectors()))
    }
}

/// Whether the directory entries in `directory` list `name`, an 8.3 name of eleven
/// bytes.
///
/// The comparison ignores case, as FAT does. The search stops at the entry that
/// marks the end of the directory. It passes over deleted entries, long-name
/// entries and the volume label.
pub fn lists(directory: &[u8], name: &[u8; 11]) -> bool {
    const DELETED: u8 = 0xe5;
    const LONG_NAME: u8 = 0x0f;
    const VOLUME_LABEL: u8 = 0x08;
    for entry in directory.as_chunks::<ENTRY_LEN>().0 {
        match entry[0] {
            0x00 => return false,
            DELETED => continue,
            _ => {}
        }
        let attributes = entry[11];
        if attributes == LONG_NAME || attributes & VOLUME_LABEL != 0 {
            continue;
        }
        if entry[..11].eq_ignore_ascii_case(name) {
            return true;
        }
    }
    false
}

/// A little-endian `u16` at `at`, or `None` past the end.
fn u16_le(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

/// A little-endian `u32` at `at`, or `None` past the end.
fn u32_le(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{fat_entry, fat16_volume};

    #[test]
    fn a_fat16_boot_sector_places_its_root_directory() {
        let volume = fat16_volume(&[]);
        let sector = BootSector::parse(&volume).expect("a boot sector");
        assert_eq!(sector.bits(), 16);
        // One reserved sector, two tables of 32 sectors, 512 entries in 32 sectors.
        assert_eq!(sector.root_directory(), Some(65..97));
    }

    #[test]
    fn a_fat32_root_directory_is_not_placed() {
        let mut volume = fat16_volume(&[]);
        volume[17..19].copy_from_slice(&0u16.to_le_bytes()); // no fixed root
        volume[19..21].copy_from_slice(&0u16.to_le_bytes());
        volume[22..24].copy_from_slice(&0u16.to_le_bytes());
        volume[32..36].copy_from_slice(&134_217_728u32.to_le_bytes());
        volume[36..40].copy_from_slice(&16_384u32.to_le_bytes());
        volume[13] = 64;
        let sector = BootSector::parse(&volume).expect("a boot sector");
        assert_eq!(sector.bits(), 32);
        assert_eq!(sector.root_directory(), None);
    }

    #[test]
    fn a_sector_with_regions_past_its_end_is_no_boot_sector() {
        let mut volume = fat16_volume(&[]);
        volume[19..21].copy_from_slice(&10u16.to_le_bytes()); // 10 sectors in all
        assert_eq!(BootSector::parse(&volume), None);
    }

    #[test]
    fn a_directory_lists_a_name_whatever_its_case() {
        let mut directory = Vec::new();
        directory.extend(fat_entry(b"RPI-RP2    ", 0x08)); // the volume label
        directory.extend(fat_entry(b"INDEX   HTM", 0x01));
        directory.extend(fat_entry(b"info_uf2txt", 0x01));
        directory.extend([0u8; ENTRY_LEN]);
        assert!(lists(&directory, INFO_UF2));
        assert!(!lists(&directory, b"CURRENT UF2"));
    }

    #[test]
    fn a_search_stops_at_the_end_and_passes_over_what_is_not_a_file() {
        let mut deleted = fat_entry(b"INFO_UF2TXT", 0x01);
        deleted[0] = 0xe5;
        let mut directory = deleted.to_vec();
        directory.extend(fat_entry(b"INFO_UF2TXT", 0x0f)); // a long-name entry
        directory.extend(fat_entry(b"INFO_UF2TXT", 0x08)); // a label
        assert!(!lists(&directory, INFO_UF2));

        let mut ended = vec![0u8; ENTRY_LEN];
        ended.extend(fat_entry(b"INFO_UF2TXT", 0x01));
        assert!(!lists(&ended, INFO_UF2));
    }
}
