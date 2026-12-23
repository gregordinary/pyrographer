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
//! | LVM physical volume | 0, 512, 1024 or 1536 | `LABELONE`, then `LVM2 001` 24 bytes on | **\[COMMUNITY\]** as util-linux's `wipefs` recognizes it |
//! | Linux RAID member | 0 or 4096 | `0xA92B4EFC` little-endian, then version 1 | **\[DOC\]** Linux's `md_p.h`, metadata 1.1 and 1.2 |
//! | Android boot, vendor boot, vbmeta, sparse | 0 | As [`android_image`] reads them | **\[DOC\]** AOSP |
//! | Android dynamic partitions | 4096 | `0x616C4467`, little-endian | **\[DOC\]** AOSP `liblp` |
//! | Devicetree overlay table | 0 | `D7 B7 AB 1E` | **\[DOC\]** AOSP `dt_table.h` |
//! | FIT image | 0 | `D0 0D FE ED`, and an `/images` node | As [`fit`] reads it |
//! | Devicetree blob | 0 | `D0 0D FE ED` | **\[DOC\]** the Devicetree Specification |
//! | U-Boot legacy image | 0 | `27 05 19 56`, its header's CRC-32 at 4 | As [`uimage`] reads it |
//! | U-Boot environment | 0 | A CRC-32 that holds at a size, then `name=value` strings | As [`uboot_env`] reads it |
//! | UF2 | 0 | `UF2` and a line feed, with magics at 4 and 508 | As [`uf2`] reads it |
//! | ESP-IDF application image | 0 | `E9`, then `0xABCD5432` little-endian at 32 | **\[DOC\]** ESP-IDF's `esp_app_format.h` and `esp_app_desc.h` |
//! | NXP Secure Binary 2 | 20 | `STMP`, version 2 at 24, `sgtl` at 52 | **\[COMMUNITY\]** lpc55-host |
//! | Amlogic upgrade package | 8 | `0x27B51956` little-endian, version 1 or 2 at 4 | **\[COMMUNITY\]** pyamlboot |
//! | Amlogic eMMC info sector | 0 | Version 1, zeros from 24, a checksum at 508 | **\[COMMUNITY\]** flashthing, one board |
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
//! reads the node type. An ESP-IDF image needs its application description's magic
//! as well as its own, and an Amlogic package needs a version its reader accepts.
//! The Amlogic boot image and legacy ID block magics are checked alone. A match is
//! still a reading of a few bytes, and a person decides what it means.
//!
//! Some formats carry a checksum the first bytes cover. An Allwinner boot0's is
//! reported, and so is a U-Boot legacy image's header CRC. An Amlogic eMMC info
//! sector has no magic number, so its checksum is part of recognizing it.
//!
//! A U-Boot environment has no magic number either. It is recognized by its CRC,
//! at the size the CRC holds at. An environment longer than the bytes read, such
//! as the BPI-R3's 512 KiB, cannot have its CRC checked. Its text is read instead,
//! and it is named as text that reads as an environment. That reading comes after
//! every other format, so it never hides one.
//!
//! A name read from a header, such as a U-Boot image's or an ESP-IDF project's, is
//! a [`Label`]. It is shown as text with its control characters replaced, because
//! the bytes come from a file or a device.
//!
//! [`rc4`]: super::rc4

use std::fmt;

use super::rc4::{MASKROM_RC4_KEY, rc4};
use super::{android_image, fat, fit, idb, rkfw, uboot_env, uf2, uimage};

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
    /// An LVM physical volume. Its label is in one of its first four 512-byte
    /// sectors, and mostly in sector 1.
    LvmPhysicalVolume,
    /// A member of a Linux software RAID array, whose metadata is at the start of
    /// the member (version 1.1) or 4 KiB in (version 1.2). Versions 0.90 and 1.0
    /// keep it at the end, past what a read of the start sees.
    LinuxRaid,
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
    /// A devicetree blob, such as a DTB or an overlay.
    DeviceTree,
    /// A FIT, U-Boot's Flattened Image Tree, with the number of images its tree
    /// lists in the bytes read. [`fit::read`] lists them by name.
    Fit {
        /// How many images the tree lists.
        images: u16,
    },
    /// A U-Boot legacy image (`uImage`), with its name and what its header's
    /// checksum says.
    UImage {
        /// The name the header records.
        name: Label,
        /// What the header's CRC-32 says about the header.
        header: Checksum,
    },
    /// A U-Boot environment, as [`uboot_env`] reads it.
    UBootEnv {
        /// The environment, when its CRC holds at a size within the bytes read.
        /// `None` is text that reads as an environment, its CRC unchecked.
        env: Option<uboot_env::Environment>,
    },
    /// A UF2 file, read from its first block.
    Uf2 {
        /// The family the first block names, if it names one.
        family: Option<u32>,
        /// How many blocks the first block says the file holds.
        blocks: u32,
    },
    /// An ESP-IDF application image.
    EspApp {
        /// The chip the image header names, as ESP-IDF numbers chips.
        chip: u16,
        /// The project name the application description records.
        project: Label,
        /// The version the application description records.
        version: Label,
    },
    /// An NXP Secure Binary 2 file, which an NXP microcontroller's boot ROM
    /// receives and unpacks.
    NxpSb2 {
        /// The format's minor version, 0 or 1.
        minor: u8,
        /// The product version the header records, or `None` when a part of it is
        /// not a BCD number.
        product: Option<[u16; 3]>,
        /// The file's length, as the header records it.
        bytes: u64,
    },
    /// An Amlogic upgrade package, an `aml_upgrade_package.img`.
    AmlogicPackage {
        /// The package format's version.
        version: u32,
        /// How many files the package holds.
        items: u32,
    },
    /// An Amlogic eMMC info sector, which sits in sector 0 ahead of a bootloader in
    /// sector 1.
    AmlogicInfoSector {
        /// Where the eMMC's reserved area begins, in sectors.
        reserved: u32,
    },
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
            Format::LvmPhysicalVolume => "an LVM physical volume".to_string(),
            Format::LinuxRaid => "a Linux software RAID member".to_string(),
            Format::AndroidBoot(Some(version)) => {
                format!("an Android boot image, header version {version}")
            }
            Format::AndroidBoot(None) => "an Android boot image".to_string(),
            Format::AndroidVendorBoot => "an Android vendor boot image".to_string(),
            Format::Vbmeta => "an Android vbmeta image".to_string(),
            Format::AndroidSparse => "an Android sparse image".to_string(),
            Format::AndroidSuper => "Android dynamic partitions".to_string(),
            Format::Dtbo => "a devicetree overlay table".to_string(),
            Format::DeviceTree => "a devicetree blob, such as a DTB".to_string(),
            Format::Fit { images: 1 } => "a FIT image holding 1 image".to_string(),
            Format::Fit { images } => format!("a FIT image holding {images} images"),
            Format::UImage { name, header } => {
                let named = match name.text() {
                    text if text.is_empty() => String::new(),
                    text => format!(" named \"{text}\""),
                };
                let checksum = match header {
                    Checksum::Intact => " (header checksum intact)",
                    Checksum::Fails => ", whose header fails its checksum",
                    Checksum::Unchecked => {
                        ", longer than the bytes read, so its header checksum is unchecked"
                    }
                };
                format!("a U-Boot legacy image{named}{checksum}")
            }
            Format::UBootEnv { env: Some(env) } => {
                let variables = match env.variables {
                    0 => "no variables".to_string(),
                    1 => "1 variable".to_string(),
                    count => format!("{count} variables"),
                };
                let copy = match env.layout {
                    uboot_env::Layout::Single => String::new(),
                    uboot_env::Layout::Redundant { flag } => {
                        format!(", one copy of a redundant pair with flag {flag}")
                    }
                };
                let order = if env.big_endian { "big-endian " } else { "" };
                format!(
                    "a U-Boot environment of {} holding {variables}{copy} ({order}CRC intact)",
                    size(env.size as usize)
                )
            }
            Format::UBootEnv { env: None } => "text that reads as a U-Boot environment, whose \
                 CRC holds at no size within the bytes read"
                .to_string(),
            Format::Uf2 { family, blocks } => {
                let count = match blocks {
                    1 => "1 block".to_string(),
                    n => format!("{n} blocks"),
                };
                match family {
                    Some(id) => match uf2::family_name(*id) {
                        Some(name) => format!("a UF2 file of {count} for {name}"),
                        None => format!("a UF2 file of {count} for family 0x{id:08x}"),
                    },
                    None => format!("a UF2 file of {count}"),
                }
            }
            Format::EspApp {
                chip,
                project,
                version,
            } => {
                let mut text = match esp_chip_name(*chip) {
                    Some(name) => format!("an ESP-IDF application image for the {name}"),
                    None => format!("an ESP-IDF application image for chip ID 0x{chip:04x}"),
                };
                for (what, label) in [("project", project), ("version", version)] {
                    let value = label.text();
                    if !value.is_empty() {
                        text.push_str(&format!(", {what} \"{value}\""));
                    }
                }
                text
            }
            Format::NxpSb2 {
                minor,
                product,
                bytes,
            } => {
                let version = match product {
                    Some([major, minor, revision]) => {
                        format!("product version {major}.{minor}.{revision}, ")
                    }
                    None => String::new(),
                };
                format!(
                    "an NXP Secure Binary 2.{minor} file ({version}{bytes} bytes long by its \
                     header)"
                )
            }
            Format::AmlogicPackage { version, items } => {
                format!("an Amlogic upgrade package (format version {version}) of {items} files")
            }
            Format::AmlogicInfoSector { reserved } => {
                format!("an Amlogic eMMC info sector, its reserved area from sector {reserved}")
            }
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

/// How long a [`Label`] is: the width of the name fields it is read from.
pub const LABEL_LEN: usize = 32;

/// Text from a fixed-width field of a header, such as a U-Boot image's name or an
/// ESP-IDF project's.
///
/// It keeps the field's bytes. [`Label::text`] shows them as a person reads them:
/// up to the first NUL, with every control character replaced. The bytes come
/// from a file or a device. A control character printed to a terminal can move its
/// cursor or change what it shows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Label([u8; LABEL_LEN]);

impl Label {
    /// The field of [`LABEL_LEN`] bytes at `at`. Bytes past the end of `bytes` read
    /// as NULs.
    pub fn read(bytes: &[u8], at: usize) -> Label {
        let mut field = [0u8; LABEL_LEN];
        let available = bytes.get(at..).unwrap_or_default();
        let length = available.len().min(LABEL_LEN);
        field[..length].copy_from_slice(&available[..length]);
        Label(field)
    }

    /// The text up to its first NUL, without the spaces that pad it. Each control
    /// character, and each byte that is not UTF-8, is replaced by `U+FFFD`.
    pub fn text(&self) -> String {
        let end = self.0.iter().position(|&b| b == 0).unwrap_or(LABEL_LEN);
        super::printable(&String::from_utf8_lossy(&self.0[..end]))
            .trim()
            .to_string()
    }
}

impl fmt::Debug for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Label({:?})", self.text())
    }
}

/// The name ESP-IDF gives the chip `id` stands for, or `None` for an ID it does
/// not list. **\[DOC\]** ESP-IDF's `esp_chip_id_t`.
pub fn esp_chip_name(id: u16) -> Option<&'static str> {
    Some(match id {
        0x0000 => "ESP32",
        0x0002 => "ESP32-S2",
        0x0005 => "ESP32-C3",
        0x0009 => "ESP32-S3",
        0x000c => "ESP32-C2",
        0x000d => "ESP32-C6",
        0x0010 => "ESP32-H2",
        0x0012 => "ESP32-P4",
        0x0014 => "ESP32-C61",
        0x0017 => "ESP32-C5",
        0x0019 => "ESP32-H21",
        0x001c => "ESP32-H4",
        0x0020 => "ESP32-S31",
        _ => return None,
    })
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
///
/// Text that only reads as a U-Boot environment comes last. Without its CRC it is
/// the weakest evidence here.
fn format(bytes: &[u8]) -> Option<Format> {
    at_start(bytes)
        .or_else(|| boot_sector(bytes))
        .or_else(|| superblock_at_1k(bytes))
        .or_else(|| deeper(bytes))
        .or_else(|| uboot_env::resembles(bytes).then_some(Format::UBootEnv { env: None }))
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
    if let Some(fit) = fit::read(bytes) {
        return Some(Format::Fit {
            images: u16::try_from(fit.images.len()).unwrap_or(u16::MAX),
        });
    }

    let magic: &[(&[u8], Format)] = &[
        (b"RSCE", Format::RockchipResource),
        (b"KRNL", Format::RockchipKernel),
        (b"XFSB", Format::Xfs),
        (b"UBI#", Format::Ubi),
        (&[0xd7, 0xb7, 0xab, 0x1e], Format::Dtbo),
        (&[0xd0, 0x0d, 0xfe, 0xed], Format::DeviceTree),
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
    if let Some(format) = uimage(bytes)
        .or_else(|| uf2_file(bytes))
        .or_else(|| esp_app(bytes))
        .or_else(|| nxp_sb2(bytes))
        .or_else(|| amlogic_package(bytes))
        .or_else(|| boot_stage(bytes))
        .or_else(|| amlogic_info_sector(bytes))
        .or_else(|| uboot_env::find(bytes).map(|env| Format::UBootEnv { env: Some(env) }))
    {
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

/// A U-Boot legacy image, its name, and what its header's CRC says, as
/// [`uimage`] reads them.
///
/// A run that begins with the magic and is shorter than the header is still named,
/// with its checksum unchecked.
fn uimage(bytes: &[u8]) -> Option<Format> {
    if !bytes.starts_with(&uimage::MAGIC) {
        return None;
    }
    Some(match uimage::Header::parse(bytes) {
        Some(header) => Format::UImage {
            name: header.name,
            header: if header.intact {
                Checksum::Intact
            } else {
                Checksum::Fails
            },
        },
        None => Format::UImage {
            name: Label::read(bytes, 32),
            header: Checksum::Unchecked,
        },
    })
}

/// A UF2 file, from the block that begins it.
fn uf2_file(bytes: &[u8]) -> Option<Format> {
    if !uf2::is_block(bytes) {
        return None;
    }
    let flags = u32_le(bytes, 8)?;
    Some(Format::Uf2 {
        family: (flags & uf2::FLAG_FAMILY_ID != 0)
            .then(|| u32_le(bytes, 28))
            .flatten(),
        blocks: u32_le(bytes, 24)?,
    })
}

/// An ESP-IDF application image: the image header's `E9`, and the application
/// description that begins its first segment, at byte 32.
///
/// The header names the chip at byte 12. The description records the version at
/// byte 16 of itself and the project name at byte 48. **\[DOC\]** ESP-IDF's
/// `esp_app_format.h` and `esp_app_desc.h`.
fn esp_app(bytes: &[u8]) -> Option<Format> {
    const DESCRIPTION: usize = 32;
    if bytes.first() != Some(&0xe9) || u32_le(bytes, DESCRIPTION) != Some(0xabcd_5432) {
        return None;
    }
    Some(Format::EspApp {
        chip: u16_le(bytes, 12)?,
        version: Label::read(bytes, DESCRIPTION + 16),
        project: Label::read(bytes, DESCRIPTION + 48),
    })
}

/// An NXP Secure Binary 2 file: `STMP` at byte 20, major version 2 at 24 with a
/// minor of 0 or 1, and `sgtl` at 52.
///
/// The header records the file's length at byte 28 in 16-byte blocks, and the
/// product version at byte 64 as three big-endian BCD numbers, each followed by
/// two bytes of padding. **\[COMMUNITY\]** lpc55-host.
fn nxp_sb2(bytes: &[u8]) -> Option<Format> {
    if bytes.get(20..24)? != b"STMP" || *bytes.get(24)? != 2 || bytes.get(52..56)? != b"sgtl" {
        return None;
    }
    let minor = *bytes.get(25)?;
    if minor > 1 {
        return None;
    }
    let bcd = |at: usize| -> Option<u16> {
        let packed = u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?);
        (0..4).rev().try_fold(0u16, |value, digit| {
            let nibble = (packed >> (digit * 4)) & 0xf;
            (nibble <= 9).then_some(value * 10 + nibble)
        })
    };
    let product = match (bcd(64), bcd(68), bcd(72)) {
        (Some(major), Some(minor), Some(revision)) => Some([major, minor, revision]),
        _ => None,
    };
    Some(Format::NxpSb2 {
        minor,
        product,
        bytes: u64::from(u32_le(bytes, 28)?) * 16,
    })
}

/// An Amlogic upgrade package: `0x27B51956` little-endian at byte 8, and a format
/// version of 1 or 2 at byte 4.
///
/// The item count is at byte 24. pyamlboot's reader takes versions 1 and 2, and
/// refuses any other. **\[COMMUNITY\]** pyamlboot.
fn amlogic_package(bytes: &[u8]) -> Option<Format> {
    if u32_le(bytes, 8)? != 0x27b5_1956 {
        return None;
    }
    let version = u32_le(bytes, 4)?;
    if !matches!(version, 1 | 2) {
        return None;
    }
    Some(Format::AmlogicPackage {
        version,
        items: u32_le(bytes, 24)?,
    })
}

/// An Amlogic eMMC info sector, which carries no magic number.
///
/// It is recognized whole: version 1 at byte 0, a reserved area that begins past
/// sector 0 at byte 4, zeros from byte 24 to byte 508, and at 508 the wrapping sum
/// of the sector's first 127 little-endian words. A sector of zeros sums to zero,
/// so the reserved area's start is what keeps a blank sector from matching.
/// **\[COMMUNITY\]** flashthing, measured on one board.
fn amlogic_info_sector(bytes: &[u8]) -> Option<Format> {
    let sector = bytes.get(..512)?;
    let reserved = u32_le(sector, 4)?;
    if u32_le(sector, 0)? != 1 || reserved == 0 || sector[24..508].iter().any(|&b| b != 0) {
        return None;
    }
    let sum = sector[..508]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| u32::from_le_bytes(*word))
        .fold(0u32, u32::wrapping_add);
    (sum == u32_le(sector, 508)?).then_some(Format::AmlogicInfoSector { reserved })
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
///
/// A FAT volume's width comes from its cluster count, as [`fat::BootSector`]
/// reads it.
fn boot_sector(bytes: &[u8]) -> Option<Format> {
    match bytes.get(3..11)? {
        b"EXFAT   " => return Some(Format::ExFat),
        b"NTFS    " => return Some(Format::Ntfs),
        _ => {}
    }
    fat::BootSector::parse(bytes).map(|sector| Format::Fat(sector.bits()))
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

/// Whether an LVM label lies in one of the first four 512-byte sectors, where LVM
/// looks for one.
fn is_lvm(bytes: &[u8]) -> bool {
    (0..4).map(|sector| sector * 512).any(|at| {
        bytes.get(at..at + 8) == Some(b"LABELONE")
            && bytes.get(at + 24..at + 32) == Some(b"LVM2 001")
    })
}

/// Whether version 1 Linux RAID metadata lies at the start or 4 KiB in.
fn is_linux_raid(bytes: &[u8]) -> bool {
    [0, 4096]
        .into_iter()
        .any(|at| u32_le(bytes, at) == Some(0xa92b_4efc) && u32_le(bytes, at + 4) == Some(1))
}

/// The formats whose magic lies past the first sectors: LVM, Linux RAID, swap,
/// Android dynamic partitions, ISO 9660 and btrfs.
fn deeper(bytes: &[u8]) -> Option<Format> {
    if is_lvm(bytes) {
        return Some(Format::LvmPhysicalVolume);
    }
    if is_linux_raid(bytes) {
        return Some(Format::LinuxRaid);
    }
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
    use crate::testing::{
        allwinner_boot0, esp_app_image, sb21_header, uboot_env, uf2_block, uimage,
    };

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

    /// A devicetree with an `/images` node is a FIT, named with how many images it
    /// lists. One without is a plain devicetree.
    #[test]
    fn a_fit_is_told_from_a_plain_devicetree() {
        use crate::codec::fit::testing::{External, fit};
        let blob = fit(&[
            External {
                name: "uboot",
                offset: 0,
                size: 16,
            },
            External {
                name: "fdt",
                offset: 16,
                size: 16,
            },
        ]);
        let format = named(&blob).expect("named");
        assert_eq!(format, Format::Fit { images: 2 });
        assert_eq!(format.describe(), "a FIT image holding 2 images");
        assert_eq!(
            named(&[0xd0, 0x0d, 0xfe, 0xed, 0, 0, 0, 0]),
            Some(Format::DeviceTree)
        );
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

    /// Neither format begins with its magic, and each is a whole-disk container
    /// that leaves sector 0 blank. The offsets are the ones `wipefs` reports.
    #[test]
    fn lvm_and_linux_raid_are_named_behind_a_blank_sector_zero() {
        let mut lvm = with(4096, 512, b"LABELONE");
        assert_eq!(named(&lvm), None, "a label of some other type");
        lvm[536..544].copy_from_slice(b"LVM2 001");
        assert_eq!(named(&lvm), Some(Format::LvmPhysicalVolume));

        for at in [0, 4096] {
            let mut raid = with(8192, at, &0xa92b_4efcu32.to_le_bytes());
            assert_eq!(named(&raid), None, "metadata of no version 1 array");
            raid[at + 4] = 1;
            assert_eq!(named(&raid), Some(Format::LinuxRaid));
        }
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

    /// A U-Boot environment is named by the size its CRC holds at, as the start of
    /// a partition reads. A W1700K's `uenv` is 16 KiB, and a Rockchip board on eMMC
    /// keeps 32 KiB by default.
    #[test]
    fn a_uboot_environment_is_named_by_the_size_its_crc_holds_at() {
        let variables = &[
            ("baudrate", "115200"),
            ("bootdelay", "4"),
            ("ipaddr", "10.10.10.1"),
        ];
        let mut head = uboot_env(variables, 0x4000, None, 0x00, false);
        head.resize(PROBE_LEN, 0x5a);
        assert_eq!(
            identify(&head).describe(),
            "holds a U-Boot environment of 16 KiB holding 3 variables (CRC intact)"
        );

        let copy = uboot_env(variables, 0x8000, Some(12), 0xff, true);
        assert_eq!(
            identify(&copy).describe(),
            "holds a U-Boot environment of 32 KiB holding 3 variables, one copy of a \
             redundant pair with flag 12 (big-endian CRC intact)"
        );

        let empty = uboot_env(&[], 0x1000, None, 0xff, false);
        assert_eq!(
            identify(&empty).describe(),
            "holds a U-Boot environment of 4 KiB holding no variables (CRC intact)"
        );
    }

    /// The BPI-R3 keeps a 512 KiB environment, longer than a plan reads. Its CRC is
    /// unchecked, and it is named as text. So is a damaged one.
    #[test]
    fn an_environment_past_the_bytes_read_is_named_as_text() {
        let variables = &[("bootcmd", "run boot_default"), ("bootdelay", "0")];
        let block = uboot_env(variables, 0x8_0000, None, 0x00, false);
        assert_eq!(
            named(&block[..PROBE_LEN]),
            Some(Format::UBootEnv { env: None })
        );
        assert_eq!(
            identify(&block[..PROBE_LEN]).describe(),
            "holds text that reads as a U-Boot environment, whose CRC holds at no size \
             within the bytes read"
        );

        let mut damaged = uboot_env(variables, 0x2000, None, 0xff, false);
        damaged[0x100] = 0x00;
        assert_eq!(named(&damaged), Some(Format::UBootEnv { env: None }));
    }

    /// Erased and zeroed flash stay runs of one byte, and are not environments.
    #[test]
    fn a_run_of_one_byte_is_not_an_environment() {
        for byte in [0x00, 0xff] {
            assert_eq!(
                identify(&vec![byte; PROBE_LEN]),
                Contents::Uniform {
                    byte,
                    len: PROBE_LEN
                }
            );
        }
    }

    #[test]
    fn a_uimage_names_itself_and_says_whether_its_header_checksum_holds() {
        let image = uimage("Linux-6.12.1", &[0x5a; 448]);
        let Some(Format::UImage { name, header }) = named(&image) else {
            panic!("{:?}", identify(&image));
        };
        assert_eq!(name.text(), "Linux-6.12.1");
        assert_eq!(header, Checksum::Intact);
        assert_eq!(
            identify(&image).describe(),
            "holds a U-Boot legacy image named \"Linux-6.12.1\" (header checksum intact)"
        );

        // A changed byte inside the header breaks its checksum. One past it does not.
        let mut damaged = image.clone();
        damaged[16] ^= 0x01;
        assert!(
            matches!(
                named(&damaged),
                Some(Format::UImage {
                    header: Checksum::Fails,
                    ..
                })
            ),
            "{:?}",
            identify(&damaged)
        );
        assert_eq!(
            identify(&damaged).describe(),
            "holds a U-Boot legacy image named \"Linux-6.12.1\", whose header fails its checksum"
        );
        let mut data = image.clone();
        data[64] ^= 0x01;
        assert!(matches!(
            named(&data),
            Some(Format::UImage {
                header: Checksum::Intact,
                ..
            })
        ));

        // The magic alone is still a uImage, read short of its header.
        assert_eq!(
            named(&[0x27, 0x05, 0x19, 0x56]),
            Some(Format::UImage {
                name: Label::read(&[], 0),
                header: Checksum::Unchecked
            })
        );
    }

    #[test]
    fn a_uf2_file_is_named_by_its_first_block() {
        let rp2040 = uf2_block(
            uf2::FLAG_FAMILY_ID,
            0x1000_0000,
            &[1; 256],
            0,
            1024,
            0xe48b_ff56,
        );
        assert_eq!(
            named(&rp2040),
            Some(Format::Uf2 {
                family: Some(0xe48b_ff56),
                blocks: 1024
            })
        );
        assert_eq!(
            identify(&rp2040).describe(),
            "holds a UF2 file of 1024 blocks for the Raspberry Pi RP2040"
        );

        let unlisted = uf2_block(uf2::FLAG_FAMILY_ID, 0, &[1; 256], 0, 1, 0x1234_5678);
        assert_eq!(
            identify(&unlisted).describe(),
            "holds a UF2 file of 1 block for family 0x12345678"
        );
        let bare = uf2_block(0, 0x2000, &[1; 256], 0, 8, 0);
        assert_eq!(identify(&bare).describe(), "holds a UF2 file of 8 blocks");

        // The final magic is at byte 508, so a run cut short of it is not a UF2.
        assert_eq!(named(&rp2040[..508]), None);
    }

    #[test]
    fn an_esp_idf_application_names_its_chip_project_and_version() {
        let image = esp_app_image(0x0009, "hello_world", "v5.3.1");
        assert_eq!(
            identify(&image).describe(),
            "holds an ESP-IDF application image for the ESP32-S3, project \"hello_world\", \
             version \"v5.3.1\""
        );
        let unlisted = esp_app_image(0x0042, "", "");
        assert_eq!(
            identify(&unlisted).describe(),
            "holds an ESP-IDF application image for chip ID 0x0042"
        );

        // `E9` alone is not an application image: a bootloader begins the same way,
        // and so does a FAT boot sector's x86 jump.
        let mut bootloader = image.clone();
        bootloader[32..36].copy_from_slice(&[0x50, 0, 0, 0]);
        assert_eq!(named(&bootloader), None);
    }

    #[test]
    fn an_nxp_sb2_file_names_its_version_and_length() {
        let mut file = sb21_header(0x2_0000, [2, 964, 0]);
        file.resize(512, 0);
        assert_eq!(
            named(&file),
            Some(Format::NxpSb2 {
                minor: 1,
                product: Some([2, 964, 0]),
                bytes: 0x20_0000
            })
        );
        assert_eq!(
            identify(&file).describe(),
            "holds an NXP Secure Binary 2.1 file (product version 2.964.0, 2097152 bytes \
             long by its header)"
        );

        // A product version that is not BCD is left out, and the file is still named.
        let mut odd = file.clone();
        odd[0x40] = 0x0a;
        assert!(matches!(
            named(&odd),
            Some(Format::NxpSb2 { product: None, .. })
        ));

        // Version 1 is another format, and so is a minor version past 1.
        for (at, value) in [(0x18, 1), (0x19, 2)] {
            let mut other = file.clone();
            other[at] = value;
            assert_eq!(named(&other), None, "byte {at:#x} = {value}");
        }
        let mut unsigned = file.clone();
        unsigned[0x34..0x38].copy_from_slice(b"\0\0\0\0");
        assert_eq!(named(&unsigned), None);
    }

    #[test]
    fn an_amlogic_package_needs_a_version_its_reader_accepts() {
        let package = |version: u32| {
            let mut header = vec![0u8; 512];
            header[4..8].copy_from_slice(&version.to_le_bytes());
            header[8..12].copy_from_slice(&0x27b5_1956u32.to_le_bytes());
            header[24..28].copy_from_slice(&9u32.to_le_bytes());
            header
        };
        assert_eq!(
            named(&package(1)),
            Some(Format::AmlogicPackage {
                version: 1,
                items: 9
            })
        );
        assert_eq!(
            identify(&package(2)).describe(),
            "holds an Amlogic upgrade package (format version 2) of 9 files"
        );
        assert_eq!(named(&package(0)), None);
        assert_eq!(named(&package(3)), None);
    }

    /// The sector flashthing writes ahead of a Car Thing's bootloader.
    fn amlogic_info_sector_bytes() -> Vec<u8> {
        let mut sector = vec![0u8; 512];
        for (at, value) in [(0, 1u32), (4, 0x12000), (16, 0x4000), (20, 4)] {
            sector[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        sector[508..512].copy_from_slice(&0x16005u32.to_le_bytes());
        sector
    }

    #[test]
    fn an_amlogic_info_sector_is_recognized_whole() {
        let mut device = amlogic_info_sector_bytes();
        device.resize(4096, 0x33); // the bootloader in the sectors after it
        assert_eq!(
            named(&device),
            Some(Format::AmlogicInfoSector { reserved: 0x12000 })
        );
        assert_eq!(
            identify(&device).describe(),
            "holds an Amlogic eMMC info sector, its reserved area from sector 73728"
        );

        let sector = amlogic_info_sector_bytes();
        let mut checksum = sector.clone();
        checksum[508] ^= 0x01;
        assert_eq!(named(&checksum), None);
        let mut stray = sector.clone();
        stray[100] = 1;
        stray[508..512].copy_from_slice(&0x16006u32.to_le_bytes());
        assert_eq!(named(&stray), None, "a byte past 24 that is not zero");

        // A blank sector sums to zero too, and is not an info sector.
        let mut blank = vec![0u8; 512];
        blank[0] = 1;
        blank[508] = 1;
        assert_eq!(named(&blank), None);
    }

    #[test]
    fn a_label_reads_as_text_a_terminal_cannot_act_on() {
        let mut field = vec![0u8; 40];
        field[..11].copy_from_slice(b"name\x1b[2Jx  ");
        assert_eq!(Label::read(&field, 0).text(), "name\u{fffd}[2Jx");
        assert_eq!(Label::read(b"abc", 0).text(), "abc");
        assert_eq!(Label::read(b"abc", 10).text(), "");
        assert_eq!(
            format!("{:?}", Label::read(b"OpenWrt\0junk", 0)),
            "Label(\"OpenWrt\")"
        );
    }
}
