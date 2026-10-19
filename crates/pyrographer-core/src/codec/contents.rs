//! What a run of bytes holds, read from the magic numbers at its start.
//!
//! A write plan reads the start of every partition the write lands in, and this
//! module names what it finds there. "The whole of `rootfs`" says where a write
//! lands. "The whole of `rootfs`, which now holds an ext4 filesystem" also says
//! what the write destroys. A write that begins outside every partition is read at
//! its first sector the same way, which is where a bootloader sits. The same
//! reading judges an image before it is written, so a compressed or archived file
//! is refused rather than written raw.
//!
//! [`boot_stage`] is the part of the reading that names a bootloader. A GPT repair
//! asks it of every sector the repair would overwrite. A bootloader written over a
//! GPT's entry array looks like a damaged primary table.
//!
//! It names a format and nothing more. A filesystem is recognized by its
//! superblock and is not mounted, walked or checked. A compressed stream is
//! recognized by its header and is not decompressed.
//!
//! | Format | Where | Bytes | Evidence |
//! |---|---|---|---|
//! | ext2, ext3, ext4 | 1080 | `53 EF`, then the feature flags | **\[DOC\]** Linux's ext4 on-disk layout |
//! | FAT12, FAT16, FAT32 | 0 | A BIOS parameter block, `55 AA` at 510 | **\[DOC\]** Microsoft's FAT specification |
//! | exFAT | 3 | `EXFAT   ` | **\[DOC\]** Microsoft's exFAT specification |
//! | NTFS | 3 | `NTFS    ` | **\[COMMUNITY\]** |
//! | btrfs | 65600 | `_BHRfS_M` | **\[DOC\]** the btrfs on-disk format |
//! | XFS | 0 | `XFSB` | **\[DOC\]** the XFS on-disk format |
//! | F2FS | 1024 | `0xF2F52010`, little-endian | **\[DOC\]** Linux's `f2fs_fs.h` |
//! | EROFS | 1024 | `0xE0F5E1E2`, little-endian | **\[DOC\]** Linux's `erofs_fs.h` |
//! | SquashFS | 0 | `hsqs`, its version at 28 | **\[DOC\]** Linux's `squashfs_fs.h` |
//! | ISO 9660 | 32769 | `CD001` | **\[DOC\]** ECMA-119 |
//! | UBI | 0 | `UBI#` | **\[DOC\]** Linux's `ubi-media.h` |
//! | JFFS2 | 0 | `0x1985` and a node type, either byte order | **\[DOC\]** Linux's `jffs2.h` |
//! | Linux swap | 4086 | `SWAPSPACE2` | **\[DOC\]** Linux's `swap.h`, for 4 KiB pages |
//! | LUKS | 0 | `LUKS BA BE`, its version at 6 | **\[DOC\]** the LUKS1 and LUKS2 on-disk formats |
//! | Android boot, vendor boot, vbmeta, sparse | 0 | As [`android_image`] reads them | **\[DOC\]** AOSP |
//! | Android dynamic partitions | 4096 | `0x616C4467`, little-endian | **\[DOC\]** AOSP `liblp` |
//! | Devicetree overlay table | 0 | `D7 B7 AB 1E` | **\[DOC\]** AOSP `dt_table.h` |
//! | Devicetree blob, FIT image | 0 | `D0 0D FE ED` | **\[DOC\]** the Devicetree Specification |
//! | U-Boot legacy image | 0 | `27 05 19 56` | **\[DOC\]** U-Boot's `image.h` |
//! | Rockchip ID block | 0 | `RKNS` | As [`idb`] reads it |
//! | Rockchip ID block, legacy | 0 | `55 AA F0 0F` under the RC4 key in [`rc4`], so `3B 8C DC FC` on the flash | **\[COMMUNITY\]** |
//! | Allwinner boot0 | 4 | `eGON.BT0`, then its checksum | **\[COMMUNITY\]** the linux-sunxi wiki |
//! | Amlogic boot image | 16 | `@AML` | **\[COMMUNITY\]** |
//! | Rockchip package, archive, loader | 0 | As [`rkfw`] reads them | As [`rkfw`] reads them |
//! | Rockchip resource image | 0 | `RSCE` | **\[COMMUNITY\]** |
//! | Rockchip kernel image | 0 | `KRNL` | **\[COMMUNITY\]** |
//! | Zip archive | 0 | `PK 03 04` | **\[DOC\]** the zip format |
//! | Tar archive | 257 | `ustar` | **\[DOC\]** POSIX `ustar` |
//! | gzip | 0 | `1F 8B 08` | **\[DOC\]** RFC 1952 |
//! | xz | 0 | `FD 37 7A 58 5A 00` | **\[DOC\]** the xz file format |
//! | zstd | 0 | `28 B5 2F FD` | **\[DOC\]** RFC 8878 |
//! | LZ4 | 0 | `04 22 4D 18` | **\[DOC\]** the LZ4 frame format |
//! | bzip2 | 0 | `BZh`, then a digit from 1 to 9 | **\[COMMUNITY\]** |
//!
//! A magic of four bytes or fewer is checked with a second field where the format
//! has one, so ordinary data matches it less often. The ext check also reads the
//! block size, the FAT check reads the whole parameter block, and the JFFS2 check
//! reads the node type. The Amlogic and legacy ID block magics are checked alone.
//! A match is still a reading of a few bytes, and a person decides what it means.
//!
//! [`rc4`]: super::rc4

use super::rc4::{MASKROM_RC4_KEY, rc4};
use super::{android_image, idb, rkfw};

/// How many bytes from the start of a run [`identify`] reads, at most.
///
/// It reaches past the btrfs superblock at 64 KiB. Every other magic in the
/// module's table lies inside the first 36 KiB.
pub const PROBE_LEN: usize = 0x11000;

/// What a run of bytes holds, as far as its first bytes say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Contents {
    /// A format whose magic number is at its expected offset.
    Format(Format),
    /// Every byte read is the same value.
    ///
    /// Erased NAND and NOR flash reads as `0xff`, and unwritten eMMC usually reads
    /// as `0x00`. A loader that cannot serve a read can also answer with a constant
    /// fill and a success status. This therefore names the byte and the length read,
    /// and does not call the run empty.
    Uniform {
        /// The byte every position holds.
        byte: u8,
        /// How many bytes were read.
        len: usize,
    },
    /// Data in no format this module recognizes.
    ///
    /// Most raw images carry no magic number at all, so this is a common answer
    /// and not a sign of damage.
    Unrecognized,
}

impl Contents {
    /// What the run holds, as a predicate for a sentence whose subject is the run.
    ///
    /// For example, `holds an ext4 filesystem` or `reads as 0xff throughout its
    /// first 68 KiB`.
    pub fn describe(&self) -> String {
        match self {
            Contents::Format(format) => format!("holds {}", format.describe()),
            Contents::Uniform { byte, len } => {
                format!("reads as 0x{byte:02x} throughout its first {}", size(*len))
            }
            Contents::Unrecognized => "holds data in no format pyrographer recognizes".to_string(),
        }
    }
}

/// A format [`identify`] recognizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// An ext filesystem, by generation: 2, 3 or 4.
    Ext(u8),
    /// A FAT filesystem, by the width of its table entries: 12, 16 or 32.
    Fat(u8),
    /// An exFAT filesystem.
    ExFat,
    /// An NTFS filesystem.
    Ntfs,
    /// A btrfs filesystem.
    Btrfs,
    /// An XFS filesystem.
    Xfs,
    /// An F2FS filesystem.
    F2fs,
    /// An EROFS filesystem.
    Erofs,
    /// A SquashFS filesystem, with the version its superblock records.
    SquashFs {
        /// The major version.
        major: u16,
        /// The minor version.
        minor: u16,
    },
    /// An ISO 9660 filesystem.
    Iso9660,
    /// A UBI image, which holds UBI volumes.
    Ubi,
    /// A JFFS2 filesystem.
    Jffs2,
    /// Linux swap space.
    Swap,
    /// A LUKS container, with its on-disk format version.
    Luks(u16),
    /// An Android boot or recovery image, with its header version.
    ///
    /// The version is `None` for a value past 4. Images that predate the field
    /// carry whatever their tool left in its place.
    AndroidBoot(Option<u32>),
    /// An Android vendor boot image.
    AndroidVendorBoot,
    /// An Android vbmeta image.
    Vbmeta,
    /// An Android sparse image.
    AndroidSparse,
    /// Android dynamic partitions, as a `super` partition holds them.
    AndroidSuper,
    /// A devicetree overlay table, as a `dtbo` partition holds it.
    Dtbo,
    /// A devicetree blob, such as a DTB, an overlay or a FIT image.
    DeviceTree,
    /// A U-Boot legacy image (`uImage`).
    UImage,
    /// A Rockchip ID block, `RKNS`.
    RockchipIdBlock,
    /// A legacy Rockchip ID block, whose first sector is scrambled with the RC4 key
    /// in [`rc4`](super::rc4).
    RockchipLegacyIdBlock,
    /// An Allwinner boot0 or SPL, `eGON.BT0`, with what its checksum says.
    AllwinnerBoot0(Checksum),
    /// An Amlogic boot image, `@AML`.
    AmlogicBoot,
    /// A Rockchip firmware package, its archive, or a loader container.
    Rockchip(rkfw::Container),
    /// A Rockchip resource image, `RSCE`.
    RockchipResource,
    /// A Rockchip kernel image, `KRNL`.
    RockchipKernel,
    /// A zip archive.
    Zip,
    /// A tar archive.
    Tar,
    /// A compressed stream.
    Compressed(Compression),
}

impl Format {
    /// The format's name, as a noun phrase for a person.
    pub fn describe(&self) -> String {
        match self {
            Format::Ext(generation) => format!("an ext{generation} filesystem"),
            Format::Fat(bits) => format!("a FAT{bits} filesystem"),
            Format::ExFat => "an exFAT filesystem".to_string(),
            Format::Ntfs => "an NTFS filesystem".to_string(),
            Format::Btrfs => "a btrfs filesystem".to_string(),
            Format::Xfs => "an XFS filesystem".to_string(),
            Format::F2fs => "an F2FS filesystem".to_string(),
            Format::Erofs => "an EROFS filesystem".to_string(),
            Format::SquashFs { major, minor } => format!("a SquashFS {major}.{minor} filesystem"),
            Format::Iso9660 => "an ISO 9660 filesystem".to_string(),
            Format::Ubi => "a UBI image".to_string(),
            Format::Jffs2 => "a JFFS2 filesystem".to_string(),
            Format::Swap => "Linux swap space".to_string(),
            Format::Luks(version) => format!("a LUKS{version} container"),
            Format::AndroidBoot(Some(version)) => {
                format!("an Android boot image, header version {version}")
            }
            Format::AndroidBoot(None) => "an Android boot image".to_string(),
            Format::AndroidVendorBoot => "an Android vendor boot image".to_string(),
            Format::Vbmeta => "an Android vbmeta image".to_string(),
            Format::AndroidSparse => "an Android sparse image".to_string(),
            Format::AndroidSuper => "Android dynamic partitions".to_string(),
            Format::Dtbo => "a devicetree overlay table".to_string(),
            Format::DeviceTree => "a devicetree blob, such as a DTB or a FIT image".to_string(),
            Format::UImage => "a U-Boot legacy image".to_string(),
            Format::RockchipIdBlock => "a Rockchip ID block (RKNS)".to_string(),
            Format::RockchipLegacyIdBlock => {
                "a legacy Rockchip ID block (RC4-scrambled)".to_string()
            }
            Format::AllwinnerBoot0(Checksum::Intact) => {
                "an Allwinner boot0 (eGON.BT0, checksum intact)".to_string()
            }
            Format::AllwinnerBoot0(Checksum::Fails) => {
                "an Allwinner boot0 (eGON.BT0) that fails its checksum".to_string()
            }
            Format::AllwinnerBoot0(Checksum::Unchecked) => "an Allwinner boot0 (eGON.BT0), longer \
                 than the bytes read, so its checksum is unchecked"
                .to_string(),
            Format::AmlogicBoot => "an Amlogic boot image (@AML)".to_string(),
            Format::Rockchip(container) => container.describe().to_string(),
            Format::RockchipResource => "a Rockchip resource image (RSCE)".to_string(),
            Format::RockchipKernel => "a Rockchip kernel image (KRNL)".to_string(),
            Format::Zip => "a zip archive".to_string(),
            Format::Tar => "a tar archive".to_string(),
            Format::Compressed(compression) => compression.describe().to_string(),
        }
    }
}

/// What a boot image's own checksum says about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checksum {
    /// The checksum holds over the length the header records.
    Intact,
    /// The checksum does not hold, or the header records a length no image has.
    Fails,
    /// The image is longer than the bytes read, so the checksum was not computed.
    Unchecked,
}

/// A compressed stream [`identify`] recognizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    /// gzip.
    Gzip,
    /// xz.
    Xz,
    /// zstd.
    Zstd,
    /// An LZ4 frame.
    Lz4,
    /// bzip2.
    Bzip2,
}

impl Compression {
    /// The stream's name, as a noun phrase for a person.
    pub fn describe(self) -> &'static str {
        match self {
            Compression::Gzip => "a gzip stream",
            Compression::Xz => "an xz stream",
            Compression::Zstd => "a zstd stream",
            Compression::Lz4 => "an LZ4 frame",
            Compression::Bzip2 => "a bzip2 stream",
        }
    }

    /// A command that decompresses the stream into a file beside it.
    pub fn decompress_command(self) -> &'static str {
        match self {
            Compression::Gzip => "gzip -dk",
            Compression::Xz => "xz -dk",
            Compression::Zstd => "zstd -d",
            Compression::Lz4 => "lz4 -d",
            Compression::Bzip2 => "bzip2 -dk",
        }
    }
}

/// Say what `bytes` holds, from the start of a run.
///
/// `bytes` is the run's first bytes, up to [`PROBE_LEN`] of them. A format whose
/// magic lies past the end of `bytes` is not recognized, so a shorter read sees
/// less. A read of the image's first 512 bytes is enough for every format a raw
/// write refuses.
pub fn identify(bytes: &[u8]) -> Contents {
    if let Some(format) = format(bytes) {
        return Contents::Format(format);
    }
    match bytes.first() {
        Some(&byte) if bytes.iter().all(|&b| b == byte) => Contents::Uniform {
            byte,
            len: bytes.len(),
        },
        _ => Contents::Unrecognized,
    }
}

/// The first format whose magic matches, checked from the start of the run
/// outward.
fn format(bytes: &[u8]) -> Option<Format> {
    at_start(bytes)
        .or_else(|| boot_sector(bytes))
        .or_else(|| superblock_at_1k(bytes))
        .or_else(|| deeper(bytes))
}

/// The formats whose magic is the run's first bytes.
fn at_start(bytes: &[u8]) -> Option<Format> {
    match android_image::identify(bytes) {
        android_image::ImageKind::Boot => {
            // AOSP puts `header_version` at offset 40 in every header version.
            let version = u32_le(bytes, 40).filter(|&version| version <= 4);
            return Some(Format::AndroidBoot(version));
        }
        android_image::ImageKind::VendorBoot => return Some(Format::AndroidVendorBoot),
        android_image::ImageKind::Vbmeta => return Some(Format::Vbmeta),
        android_image::ImageKind::Sparse => return Some(Format::AndroidSparse),
        android_image::ImageKind::Zip => return Some(Format::Zip),
        android_image::ImageKind::Unrecognized => {}
    }
    if let Some(container) = rkfw::identify(bytes) {
        return Some(Format::Rockchip(container));
    }

    let magic: &[(&[u8], Format)] = &[
        (b"RSCE", Format::RockchipResource),
        (b"KRNL", Format::RockchipKernel),
        (b"XFSB", Format::Xfs),
        (b"UBI#", Format::Ubi),
        (&[0xd7, 0xb7, 0xab, 0x1e], Format::Dtbo),
        (&[0xd0, 0x0d, 0xfe, 0xed], Format::DeviceTree),
        (&[0x27, 0x05, 0x19, 0x56], Format::UImage),
        (&[0x1f, 0x8b, 0x08], Format::Compressed(Compression::Gzip)),
        (
            &[0xfd, b'7', b'z', b'X', b'Z', 0x00],
            Format::Compressed(Compression::Xz),
        ),
        (
            &[0x28, 0xb5, 0x2f, 0xfd],
            Format::Compressed(Compression::Zstd),
        ),
        (
            &[0x04, 0x22, 0x4d, 0x18],
            Format::Compressed(Compression::Lz4),
        ),
    ];
    if let Some((_, format)) = magic.iter().find(|(magic, _)| bytes.starts_with(magic)) {
        return Some(*format);
    }
    if let Some(format) = boot_stage(bytes) {
        return Some(format);
    }

    if bytes.starts_with(b"hsqs") {
        return Some(Format::SquashFs {
            major: u16_le(bytes, 28)?,
            minor: u16_le(bytes, 30)?,
        });
    }
    if bytes.starts_with(b"LUKS\xba\xbe") {
        return Some(Format::Luks(u16::from_be_bytes([
            *bytes.get(6)?,
            *bytes.get(7)?,
        ])));
    }
    if bytes.starts_with(b"BZh") && bytes.get(3).is_some_and(|d| (b'1'..=b'9').contains(d)) {
        return Some(Format::Compressed(Compression::Bzip2));
    }
    if is_jffs2(bytes) {
        return Some(Format::Jffs2);
    }
    if bytes.get(257..262) == Some(b"ustar") {
        return Some(Format::Tar);
    }
    None
}

/// The bootloader whose header begins `bytes`, or `None`.
///
/// A bootloader is the code a BootROM reads from a fixed sector, ahead of every
/// partition. This names the four kinds [`identify`] recognizes: the Rockchip ID
/// block in both of its forms, an Allwinner boot0 and an Amlogic boot image. An
/// Allwinner boot0 carries a checksum, and the answer says whether it holds.
///
/// [`identify`] asks this of a run's start. A GPT repair asks it of the start of
/// every sector it would overwrite. An Allwinner boot0 sits at sector 16, inside a
/// GPT's entry array.
pub fn boot_stage(bytes: &[u8]) -> Option<Format> {
    if bytes.starts_with(idb::MAGIC) {
        return Some(Format::RockchipIdBlock);
    }
    if is_legacy_id_block(bytes) {
        return Some(Format::RockchipLegacyIdBlock);
    }
    if bytes.get(4..12) == Some(b"eGON.BT0") {
        return Some(Format::AllwinnerBoot0(egon_checksum(bytes)));
    }
    if bytes.get(16..20) == Some(b"@AML") {
        return Some(Format::AmlogicBoot);
    }
    None
}

/// Whether `bytes` begins with a legacy Rockchip ID block.
///
/// The block's first sector is stored scrambled with the RC4 key, and the check
/// unscrambles it and reads the magic. The key and the magic are both fixed, so the
/// scrambled sector always begins `3B 8C DC FC`.
fn is_legacy_id_block(bytes: &[u8]) -> bool {
    bytes
        .get(..idb::SECTOR_LEN)
        .is_some_and(|sector| rc4(&MASKROM_RC4_KEY, sector).starts_with(&idb::LEGACY_MAGIC))
}

/// What an Allwinner boot0's checksum says, from its header at the start of
/// `bytes`.
///
/// The header keeps a checksum at byte 12 and the image's length at byte 16. The
/// checksum is the wrapping sum of the image's little-endian words, taken with the
/// checksum's own word replaced by the stamp `0x5F0A6C39`. A length that is not a
/// whole number of words, or that is shorter than the header, fails. An image
/// longer than `bytes` is unchecked. **\[COMMUNITY\]** the linux-sunxi wiki.
fn egon_checksum(bytes: &[u8]) -> Checksum {
    const STAMP: u32 = 0x5f0a_6c39;
    const CHECKSUM_WORD: usize = 3;
    let (Some(stored), Some(length)) = (u32_le(bytes, 12), u32_le(bytes, 16)) else {
        return Checksum::Unchecked;
    };
    let length = length as usize;
    if !length.is_multiple_of(4) || length < 20 {
        return Checksum::Fails;
    }
    let Some(image) = bytes.get(..length) else {
        return Checksum::Unchecked;
    };
    let sum = image
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .fold(0u32, |sum, (index, word)| {
            let word = match index {
                CHECKSUM_WORD => STAMP,
                _ => u32::from_le_bytes(*word),
            };
            sum.wrapping_add(word)
        });
    if sum == stored {
        Checksum::Intact
    } else {
        Checksum::Fails
    }
}

/// JFFS2's magic, `0x1985`, followed by a node type it defines, in either byte
/// order.
///
/// Two bytes alone match ordinary data too often, so the node type is required.
fn is_jffs2(bytes: &[u8]) -> bool {
    // Directory entry, inode, clean marker, padding, summary, extended attribute,
    // and extended attribute reference.
    const NODE_TYPES: [u16; 7] = [0xe001, 0xe002, 0x2003, 0x2004, 0x2006, 0xe008, 0xe009];
    let Some(&[a, b, c, d]) = bytes.get(..4) else {
        return false;
    };
    let little =
        u16::from_le_bytes([a, b]) == 0x1985 && NODE_TYPES.contains(&u16::from_le_bytes([c, d]));
    let big =
        u16::from_be_bytes([a, b]) == 0x1985 && NODE_TYPES.contains(&u16::from_be_bytes([c, d]));
    little || big
}

/// The formats that begin with a boot sector: exFAT, NTFS and FAT.
fn boot_sector(bytes: &[u8]) -> Option<Format> {
    match bytes.get(3..11)? {
        b"EXFAT   " => return Some(Format::ExFat),
        b"NTFS    " => return Some(Format::Ntfs),
        _ => {}
    }
    fat(bytes)
}

/// A FAT boot sector, and the width of its table entries.
///
/// The width comes from the cluster count, as Microsoft's specification defines
/// it, and not from the `FAT32` text in the boot sector. The specification calls
/// that text informational only. Every field the count uses is checked first, so
/// that a sector that merely ends in `55 AA` is not taken for FAT.
fn fat(bytes: &[u8]) -> Option<Format> {
    if bytes.get(510..512)? != [0x55, 0xaa] {
        return None;
    }
    let jumps = bytes[0] == 0xe9 || (bytes[0] == 0xeb && bytes[2] == 0x90);
    let bytes_per_sector = u32::from(u16_le(bytes, 11)?);
    let sectors_per_cluster = u32::from(bytes[13]);
    let reserved = u32::from(u16_le(bytes, 14)?);
    let fats = u32::from(bytes[16]);
    let root_entries = u32::from(u16_le(bytes, 17)?);
    let fat_sectors = match u16_le(bytes, 22)? {
        0 => u32_le(bytes, 36)?,
        n => u32::from(n),
    };
    let total_sectors = match u16_le(bytes, 19)? {
        0 => u32_le(bytes, 32)?,
        n => u32::from(n),
    };
    let plausible = jumps
        && matches!(bytes_per_sector, 512 | 1024 | 2048 | 4096)
        && sectors_per_cluster.is_power_of_two()
        && sectors_per_cluster <= 128
        && reserved > 0
        && fats > 0
        && fat_sectors > 0;
    if !plausible {
        return None;
    }

    let root_sectors = (root_entries * 32).div_ceil(bytes_per_sector);
    let overhead = reserved
        .checked_add(fats.checked_mul(fat_sectors)?)?
        .checked_add(root_sectors)?;
    let clusters = total_sectors.checked_sub(overhead)? / sectors_per_cluster;
    Some(Format::Fat(match clusters {
        0..4085 => 12,
        4085..65525 => 16,
        _ => 32,
    }))
}

/// The formats whose superblock begins 1 KiB in: F2FS, EROFS and ext.
fn superblock_at_1k(bytes: &[u8]) -> Option<Format> {
    match u32_le(bytes, 0x400) {
        Some(0xf2f5_2010) => return Some(Format::F2fs),
        Some(0xe0f5_e1e2) => return Some(Format::Erofs),
        _ => {}
    }
    ext(bytes)
}

/// An ext superblock, and the generation its feature flags describe.
///
/// A filesystem that sets a feature ext3 does not have is ext4. One with a journal
/// and no such feature is ext3, and one with neither is ext2. The block size is
/// checked beside the two-byte magic, because two bytes alone match too much.
fn ext(bytes: &[u8]) -> Option<Format> {
    const SUPERBLOCK: usize = 0x400;
    // The incompatible and read-only features ext3 has. Anything else is ext4's.
    const EXT3_INCOMPAT: u32 = 0x0002 | 0x0004 | 0x0010;
    const EXT3_RO_COMPAT: u32 = 0x0001 | 0x0002 | 0x0004;
    const HAS_JOURNAL: u32 = 0x0004;

    if u16_le(bytes, SUPERBLOCK + 0x38)? != 0xef53 {
        return None;
    }
    // Block sizes run from 1 KiB (0) to 64 KiB (6).
    if u32_le(bytes, SUPERBLOCK + 0x18)? > 6 {
        return None;
    }
    let compat = u32_le(bytes, SUPERBLOCK + 0x5c)?;
    let incompat = u32_le(bytes, SUPERBLOCK + 0x60)?;
    let ro_compat = u32_le(bytes, SUPERBLOCK + 0x64)?;
    let generation = if incompat & !EXT3_INCOMPAT != 0 || ro_compat & !EXT3_RO_COMPAT != 0 {
        4
    } else if compat & HAS_JOURNAL != 0 {
        3
    } else {
        2
    };
    Some(Format::Ext(generation))
}

/// The formats whose magic lies past the first sectors: swap, Android dynamic
/// partitions, ISO 9660 and btrfs.
fn deeper(bytes: &[u8]) -> Option<Format> {
    if matches!(bytes.get(4086..4096), Some(b"SWAPSPACE2" | b"SWAP-SPACE")) {
        return Some(Format::Swap);
    }
    if u32_le(bytes, 4096) == Some(0x616c_4467) {
        return Some(Format::AndroidSuper);
    }
    if bytes.get(0x8001..0x8006) == Some(b"CD001") {
        return Some(Format::Iso9660);
    }
    if bytes.get(0x10040..0x10048) == Some(b"_BHRfS_M") {
        return Some(Format::Btrfs);
    }
    None
}

/// A little-endian `u16` at `at`, or `None` past the end.
fn u16_le(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

/// A little-endian `u32` at `at`, or `None` past the end.
fn u32_le(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// A length for a person: whole KiB where it divides, bytes otherwise.
fn size(len: usize) -> String {
    if len >= 1024 && len.is_multiple_of(1024) {
        format!("{} KiB", len / 1024)
    } else {
        format!("{len} bytes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::sparse;
    use crate::testing::allwinner_boot0;

    /// A run of `len` zeros with `magic` written at `at`.
    fn with(len: usize, at: usize, magic: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0u8; len];
        bytes[at..at + magic.len()].copy_from_slice(magic);
        bytes
    }

    fn named(bytes: &[u8]) -> Option<Format> {
        match identify(bytes) {
            Contents::Format(format) => Some(format),
            _ => None,
        }
    }

    #[test]
    fn each_magic_at_the_start_names_its_format() {
        let cases: &[(&[u8], Format)] = &[
            (b"RKNS", Format::RockchipIdBlock),
            (b"RSCE", Format::RockchipResource),
            (b"KRNL", Format::RockchipKernel),
            (b"RKFW", Format::Rockchip(rkfw::Container::Package)),
            (b"RKAF", Format::Rockchip(rkfw::Container::Archive)),
            (b"BOOT", Format::Rockchip(rkfw::Container::Loader)),
            (b"XFSB", Format::Xfs),
            (b"UBI#", Format::Ubi),
            (&[0xd7, 0xb7, 0xab, 0x1e], Format::Dtbo),
            (&[0xd0, 0x0d, 0xfe, 0xed], Format::DeviceTree),
            (&[0x27, 0x05, 0x19, 0x56], Format::UImage),
            (b"VNDRBOOT", Format::AndroidVendorBoot),
            (b"AVB0", Format::Vbmeta),
            (&sparse::MAGIC, Format::AndroidSparse),
            (b"PK\x03\x04", Format::Zip),
            (
                &[0x1f, 0x8b, 0x08, 0x00],
                Format::Compressed(Compression::Gzip),
            ),
            (
                &[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00],
                Format::Compressed(Compression::Xz),
            ),
            (
                &[0x28, 0xb5, 0x2f, 0xfd],
                Format::Compressed(Compression::Zstd),
            ),
            (
                &[0x04, 0x22, 0x4d, 0x18],
                Format::Compressed(Compression::Lz4),
            ),
            (b"BZh9", Format::Compressed(Compression::Bzip2)),
        ];
        for (magic, format) in cases {
            assert_eq!(named(&with(512, 0, magic)), Some(*format), "{magic:02x?}");
        }
    }

    #[test]
    fn a_magic_cut_short_names_nothing() {
        assert_eq!(identify(&[0xfd, 0x37, 0x7a]), Contents::Unrecognized);
        assert_eq!(identify(b"BZh"), Contents::Unrecognized);
        assert_eq!(identify(b"BZhx"), Contents::Unrecognized);
    }

    #[test]
    fn an_android_boot_image_names_its_header_version() {
        let mut image = with(4096, 0, b"ANDROID!");
        image[40..44].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(named(&image), Some(Format::AndroidBoot(Some(4))));

        // A value no header version has had is not reported as one.
        image[40..44].copy_from_slice(&0x0010_0000u32.to_le_bytes());
        assert_eq!(named(&image), Some(Format::AndroidBoot(None)));
    }

    #[test]
    fn squashfs_and_luks_carry_their_versions() {
        let mut squashfs = with(512, 0, b"hsqs");
        squashfs[28..30].copy_from_slice(&4u16.to_le_bytes());
        squashfs[30..32].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            named(&squashfs),
            Some(Format::SquashFs { major: 4, minor: 0 })
        );

        let luks = with(512, 0, b"LUKS\xba\xbe\x00\x02");
        assert_eq!(named(&luks), Some(Format::Luks(2)));
    }

    #[test]
    fn jffs2_needs_a_node_type_after_its_magic() {
        // A clean marker, little-endian and big-endian.
        assert_eq!(
            named(&with(512, 0, &[0x85, 0x19, 0x03, 0x20])),
            Some(Format::Jffs2)
        );
        assert_eq!(
            named(&with(512, 0, &[0x19, 0x85, 0x20, 0x03])),
            Some(Format::Jffs2)
        );
        // The magic alone, followed by no node type JFFS2 defines.
        assert_eq!(named(&with(512, 0, &[0x85, 0x19, 0x00, 0x00])), None);
    }

    #[test]
    fn a_tar_archive_is_named_by_its_ustar_field() {
        assert_eq!(named(&with(512, 257, b"ustar\x0000")), Some(Format::Tar));
        assert_eq!(named(&with(512, 257, b"ustar  \x00")), Some(Format::Tar));
    }

    #[test]
    fn exfat_and_ntfs_are_named_by_their_oem_field() {
        let mut exfat = with(512, 3, b"EXFAT   ");
        exfat[510..512].copy_from_slice(&[0x55, 0xaa]);
        assert_eq!(named(&exfat), Some(Format::ExFat));
        assert_eq!(named(&with(512, 3, b"NTFS    ")), Some(Format::Ntfs));
    }

    /// A FAT boot sector with the fields the cluster count reads.
    fn fat_boot_sector(total_sectors: u32, sectors_per_cluster: u8, fat_sectors: u32) -> Vec<u8> {
        let mut sector = vec![0u8; 512];
        sector[0..3].copy_from_slice(&[0xeb, 0x3c, 0x90]);
        sector[11..13].copy_from_slice(&512u16.to_le_bytes());
        sector[13] = sectors_per_cluster;
        sector[14..16].copy_from_slice(&32u16.to_le_bytes()); // reserved
        sector[16] = 2; // FATs
        sector[32..36].copy_from_slice(&total_sectors.to_le_bytes());
        sector[36..40].copy_from_slice(&fat_sectors.to_le_bytes());
        sector[510..512].copy_from_slice(&[0x55, 0xaa]);
        sector
    }

    #[test]
    fn fat_takes_its_width_from_the_cluster_count() {
        // 2000 data sectors at one sector a cluster: under 4085 clusters.
        assert_eq!(named(&fat_boot_sector(2100, 1, 8)), Some(Format::Fat(12)));
        // About 40,000 clusters.
        assert_eq!(
            named(&fat_boot_sector(40_000, 1, 200)),
            Some(Format::Fat(16))
        );
        // A 64 GiB card at 64 sectors a cluster: about two million clusters.
        assert_eq!(
            named(&fat_boot_sector(134_217_728, 64, 16_384)),
            Some(Format::Fat(32))
        );
    }

    #[test]
    fn a_sector_that_only_ends_in_55_aa_is_not_fat() {
        // An MBR with no parameter block: the signature and zeros.
        assert_eq!(named(&with(512, 510, &[0x55, 0xaa])), None);
        // A parameter block that claims zero bytes a sector.
        let mut sector = fat_boot_sector(40_000, 1, 200);
        sector[11..13].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(named(&sector), None);
    }

    /// An ext superblock with the given feature flags.
    fn ext_superblock(compat: u32, incompat: u32, ro_compat: u32) -> Vec<u8> {
        let mut bytes = with(4096, 0x438, &0xef53u16.to_le_bytes());
        bytes[0x418..0x41c].copy_from_slice(&2u32.to_le_bytes()); // 4 KiB blocks
        bytes[0x45c..0x460].copy_from_slice(&compat.to_le_bytes());
        bytes[0x460..0x464].copy_from_slice(&incompat.to_le_bytes());
        bytes[0x464..0x468].copy_from_slice(&ro_compat.to_le_bytes());
        bytes
    }

    #[test]
    fn ext_takes_its_generation_from_its_features() {
        // mke2fs's defaults for each: ext4 adds extents, 64-bit and flex_bg.
        assert_eq!(named(&ext_superblock(0x38, 0x2, 0x3)), Some(Format::Ext(2)));
        assert_eq!(named(&ext_superblock(0x3c, 0x2, 0x3)), Some(Format::Ext(3)));
        assert_eq!(
            named(&ext_superblock(0x3c, 0x2c2, 0x46b)),
            Some(Format::Ext(4))
        );
        // A block size no ext filesystem has.
        let mut odd = ext_superblock(0x3c, 0x2, 0x3);
        odd[0x418..0x41c].copy_from_slice(&40u32.to_le_bytes());
        assert_eq!(named(&odd), None);
    }

    #[test]
    fn f2fs_and_erofs_are_named_1_kib_in() {
        assert_eq!(
            named(&with(4096, 0x400, &0xf2f5_2010u32.to_le_bytes())),
            Some(Format::F2fs)
        );
        assert_eq!(
            named(&with(4096, 0x400, &0xe0f5_e1e2u32.to_le_bytes())),
            Some(Format::Erofs)
        );
    }

    #[test]
    fn the_deeper_magics_are_named_where_they_lie() {
        assert_eq!(named(&with(4096, 4086, b"SWAPSPACE2")), Some(Format::Swap));
        assert_eq!(
            named(&with(8192, 4096, &0x616c_4467u32.to_le_bytes())),
            Some(Format::AndroidSuper)
        );
        assert_eq!(
            named(&with(PROBE_LEN, 0x8001, b"CD001")),
            Some(Format::Iso9660)
        );
        assert_eq!(
            named(&with(PROBE_LEN, 0x10040, b"_BHRfS_M")),
            Some(Format::Btrfs)
        );
    }

    #[test]
    fn btrfs_is_found_behind_its_blank_first_64_kib() {
        // Read short of the superblock, a btrfs volume reads as zeros.
        let volume = with(PROBE_LEN, 0x10040, b"_BHRfS_M");
        assert_eq!(
            identify(&volume[..0x10000]),
            Contents::Uniform {
                byte: 0,
                len: 0x10000
            }
        );
        assert_eq!(named(&volume), Some(Format::Btrfs));
    }

    #[test]
    fn a_constant_run_names_its_byte_and_length() {
        let erased = vec![0xffu8; PROBE_LEN];
        assert_eq!(
            identify(&erased),
            Contents::Uniform {
                byte: 0xff,
                len: PROBE_LEN
            }
        );
        assert_eq!(
            identify(&erased).describe(),
            "reads as 0xff throughout its first 68 KiB"
        );
        assert_eq!(
            Contents::Uniform { byte: 0, len: 600 }.describe(),
            "reads as 0x00 throughout its first 600 bytes"
        );
    }

    #[test]
    fn data_with_no_magic_is_unrecognized() {
        let mut data = vec![0u8; 4096];
        data[100] = 1;
        assert_eq!(identify(&data), Contents::Unrecognized);
        assert_eq!(identify(&[]), Contents::Unrecognized);
    }

    #[test]
    fn a_format_reads_as_a_predicate() {
        assert_eq!(
            Contents::Format(Format::Ext(4)).describe(),
            "holds an ext4 filesystem"
        );
        assert_eq!(
            Contents::Format(Format::SquashFs { major: 4, minor: 0 }).describe(),
            "holds a SquashFS 4.0 filesystem"
        );
        assert_eq!(
            Contents::Format(Format::AndroidBoot(Some(4))).describe(),
            "holds an Android boot image, header version 4"
        );
        assert_eq!(
            Contents::Unrecognized.describe(),
            "holds data in no format pyrographer recognizes"
        );
    }

    #[test]
    fn an_allwinner_boot0_says_whether_its_checksum_holds() {
        let image = allwinner_boot0(24 * 1024);
        assert_eq!(
            named(&image),
            Some(Format::AllwinnerBoot0(Checksum::Intact))
        );

        let mut damaged = image.clone();
        damaged[10_000] ^= 0x01;
        assert_eq!(
            named(&damaged),
            Some(Format::AllwinnerBoot0(Checksum::Fails))
        );

        // Read short of its length, the image is recognized and not judged.
        assert_eq!(
            named(&image[..4096]),
            Some(Format::AllwinnerBoot0(Checksum::Unchecked))
        );

        // A length that is not a whole number of words is no image's.
        let mut odd = image.clone();
        odd[16..20].copy_from_slice(&(24 * 1024 - 2u32).to_le_bytes());
        assert_eq!(named(&odd), Some(Format::AllwinnerBoot0(Checksum::Fails)));
    }

    /// A legacy ID block is recognized in the scrambled form the flash holds, and
    /// not in its plaintext.
    #[test]
    fn a_legacy_rockchip_id_block_is_recognized_by_its_scrambled_magic() {
        let mut plain = vec![0u8; 512];
        plain[..4].copy_from_slice(&idb::LEGACY_MAGIC);
        plain[12..14].copy_from_slice(&4u16.to_le_bytes());
        let scrambled = rc4(&MASKROM_RC4_KEY, &plain);

        assert_eq!(&scrambled[..4], &[0x3b, 0x8c, 0xdc, 0xfc]);
        assert_eq!(named(&scrambled), Some(Format::RockchipLegacyIdBlock));
        assert_eq!(named(&plain), None);
        // The check unscrambles a whole sector, so a shorter run is not judged.
        assert_eq!(named(&scrambled[..64]), None);
    }

    #[test]
    fn an_amlogic_boot_image_is_named_by_its_magic_16_bytes_in() {
        assert_eq!(named(&with(4096, 16, b"@AML")), Some(Format::AmlogicBoot));
        assert_eq!(named(&with(4096, 0, b"@AML")), None);
    }

    /// `boot_stage` names bootloaders and nothing else.
    #[test]
    fn boot_stage_names_only_bootloaders() {
        assert_eq!(boot_stage(b"RKNS"), Some(Format::RockchipIdBlock));
        assert_eq!(
            boot_stage(&allwinner_boot0(8192)),
            Some(Format::AllwinnerBoot0(Checksum::Intact))
        );
        assert_eq!(
            boot_stage(&with(512, 16, b"@AML")),
            Some(Format::AmlogicBoot)
        );
        assert_eq!(boot_stage(&ext_superblock(0x3c, 0x2c2, 0x46b)), None);
        assert_eq!(boot_stage(&[0x1f, 0x8b, 0x08, 0x00]), None);
    }

    #[test]
    fn a_bootloader_reads_as_a_predicate() {
        assert_eq!(
            Contents::Format(Format::AllwinnerBoot0(Checksum::Intact)).describe(),
            "holds an Allwinner boot0 (eGON.BT0, checksum intact)"
        );
        assert_eq!(
            Contents::Format(Format::AllwinnerBoot0(Checksum::Fails)).describe(),
            "holds an Allwinner boot0 (eGON.BT0) that fails its checksum"
        );
        assert_eq!(
            Contents::Format(Format::AmlogicBoot).describe(),
            "holds an Amlogic boot image (@AML)"
        );
    }
}
