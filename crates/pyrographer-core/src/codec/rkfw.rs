//! The Rockchip firmware package (`update.img`): an `RKFW` header around an `RKAF`
//! archive.
//!
//! A Rockchip SDK build ends in one file. It carries a loader container, a
//! `parameter` file, and an image for each partition. The file has two layers. The
//! outer `RKFW` header says where the loader and the archive sit. The `RKAF` archive
//! is a 2048-byte header listing up to sixteen entries, the entries' bytes, and a
//! trailing checksum over all of it.
//!
//! ```text
//! RKFW header    102 bytes: version, release time, chip, loader range, archive range
//! loader         an RKBOOT container, as `db` takes
//! RKAF archive   2048-byte header, then each entry's bytes
//!                then Rockchip's CRC-32 over everything before it, 4 bytes
//! trailer        32 bytes the reference tool reads as an MD5
//! ```
//!
//! This module parses the two headers, which are all a reader needs to know where
//! everything is. Reading the file is [`firmware`](crate::firmware)'s, in one
//! forward pass through the image seam, because a package is gigabytes and is never
//! held whole.
//!
//! The `RKFW` header is **\[DOC\]** (rkdeveloptool's `STRUCT_RKIMAGE_HEAD`). The
//! `RKAF` layout and its checksum are **\[COMMUNITY\]**: rkflashtool's `rkunpack`
//! and the packing tool's own header agree on every offset. No real package has been
//! read here, so the whole format is **\[UNVERIFIED\]** against one.
//!
//! # Past 4 GiB
//!
//! Every length and offset in an `RKAF` header is 32 bits. A package past 4 GiB
//! keeps the high halves elsewhere **\[COMMUNITY\]**, measured from the published
//! header of an 8.36 GB FydeOS package:
//!
//! - The `RKFW` header marks itself `HI` and carries the archive size's high half,
//!   as [`parse_header`] reads.
//! - The `RKAF` length field keeps the low half only. The high half is the `RKFW`
//!   archive size's, and the two low halves agree.
//! - An entry whose position or size passes 4 GiB marks that value's high half in
//!   its path field, after the path's NUL. The mark is a byte `H` and a
//!   little-endian `u32`. The position's mark is at byte 50 of the path field, and
//!   the size's at byte 55.

use crate::{Error, Result};

/// The four bytes a firmware package begins with.
pub const PACKAGE_MAGIC: &[u8; 4] = b"RKFW";

/// The four bytes an `RKAF` archive begins with.
pub const ARCHIVE_MAGIC: &[u8; 4] = b"RKAF";

/// The length of the `RKFW` header.
pub const HEADER_LEN: usize = 102;

/// The length of the `RKAF` archive's header.
pub const ARCHIVE_HEADER_LEN: usize = 2048;

/// The length of the checksum that follows an archive.
pub const ARCHIVE_CRC_LEN: usize = 4;

/// The length of the trailer after the archive that the reference tool reads as an
/// MD5.
pub const TRAILER_LEN: usize = 32;

// `RKFW` header fields.
const OFF_VERSION: usize = 6;
const OFF_RELEASE: usize = 14;
const OFF_CHIP: usize = 21;
const OFF_LOADER_OFFSET: usize = 25;
const OFF_LOADER_SIZE: usize = 29;
const OFF_ARCHIVE_OFFSET: usize = 33;
const OFF_ARCHIVE_SIZE: usize = 37;
/// Where a package past 4 GiB writes `HI`, in the header's reserved bytes.
const OFF_HIGH_MARK: usize = 55;
/// Where such a package keeps the high 32 bits of its archive size.
const OFF_HIGH_SIZE: usize = 57;

// `RKAF` header fields.
const OFF_LENGTH: usize = 4;
const OFF_MODEL: usize = 8;
const MODEL_LEN: usize = 34;
const OFF_MACHINE_ID: usize = 42;
const MACHINE_ID_LEN: usize = 30;
const OFF_MANUFACTURER: usize = 72;
const MANUFACTURER_LEN: usize = 56;
const OFF_ARCHIVE_VERSION: usize = 132;
const OFF_COUNT: usize = 136;
const OFF_ENTRIES: usize = 140;
const ENTRY_LEN: usize = 112;
const MAX_ENTRIES: usize = 16;
const E_NAME_LEN: usize = 32;
const E_PATH: usize = 32;
const E_PATH_LEN: usize = 60;
const E_NAND_SIZE: usize = 92;
const E_POSITION: usize = 96;
const E_NAND_ADDRESS: usize = 100;
const E_PADDED_SIZE: usize = 104;
const E_SIZE: usize = 108;
/// Where an entry marks its position's high half, inside its path field.
const E_POSITION_HIGH: usize = E_PATH + 50;
/// Where an entry marks its size's high half, inside its path field.
const E_SIZE_HIGH: usize = E_PATH + 55;
/// The byte that marks a high half.
const HIGH_MARK: u8 = b'H';

/// A range of a file: where it begins, and how many bytes it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    /// The offset of its first byte.
    pub offset: u64,
    /// How many bytes it holds.
    pub len: u64,
}

impl Range {
    /// The offset one past its last byte, or `None` where that overflows.
    pub fn end(self) -> Option<u64> {
        self.offset.checked_add(self.len)
    }
}

/// When the package was built, as its header records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseTime {
    /// The year.
    pub year: u16,
    /// The month, from 1.
    pub month: u8,
    /// The day of the month, from 1.
    pub day: u8,
    /// The hour.
    pub hour: u8,
    /// The minute.
    pub minute: u8,
    /// The second.
    pub second: u8,
}

/// A firmware package's `RKFW` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageHeader {
    /// The package's version, as stored. [`version_text`] renders it.
    pub version: u32,
    /// When the package was built.
    pub release: ReleaseTime,
    /// The chip field, as four raw bytes.
    ///
    /// It sits where an RKBOOT container names its SoC. The rkflashtool unpacker
    /// reads its first byte as a family code, such as `0x38` for RK35xx.
    /// **\[COMMUNITY\]**
    ///
    /// What an RK3576 package carries there is unmeasured, so it is reported and
    /// never compared. The loader container inside carries its own
    /// claim, and that is the one [`verbs::loader_blob_refusal`] judges.
    ///
    /// [`verbs::loader_blob_refusal`]: crate::verbs::loader_blob_refusal
    pub chip: [u8; 4],
    /// Where the loader container sits.
    pub loader: Range,
    /// Where the `RKAF` archive sits, its checksum included.
    pub archive: Range,
}

/// Render a stored version as `major.minor.build`, the way rkflashtool prints one:
/// the top byte, the next byte, and the low sixteen bits.
pub fn version_text(version: u32) -> String {
    format!(
        "{}.{}.{}",
        version >> 24,
        (version >> 16) & 0xff,
        version & 0xffff
    )
}

/// Parse a firmware package's `RKFW` header from its first [`HEADER_LEN`] bytes.
///
/// A file that is not a firmware package, or is too short to hold the header, is
/// an [`Error::InvalidRequest`]. The ranges are read and not yet checked against
/// the file. The reader that has the file's length does that.
pub fn parse_header(bytes: &[u8]) -> Result<PackageHeader> {
    let header = bytes.get(..HEADER_LEN).ok_or_else(|| {
        malformed(format!(
            "the file is {} bytes, too short for the {HEADER_LEN}-byte RKFW header",
            bytes.len()
        ))
    })?;
    if !header.starts_with(PACKAGE_MAGIC) {
        return Err(malformed(
            "not a firmware package: it does not begin with RKFW".to_string(),
        ));
    }

    // A package past 4 GiB marks its header and carries the archive size's high
    // half in the reserved bytes. **[DOC]** (rkdeveloptool `CRKImage`)
    let high = if header[OFF_HIGH_MARK..OFF_HIGH_MARK + 2] == *b"HI" {
        u64::from(le_u32(header, OFF_HIGH_SIZE))
    } else {
        0
    };

    Ok(PackageHeader {
        version: le_u32(header, OFF_VERSION),
        release: ReleaseTime {
            year: u16::from_le_bytes([header[OFF_RELEASE], header[OFF_RELEASE + 1]]),
            month: header[OFF_RELEASE + 2],
            day: header[OFF_RELEASE + 3],
            hour: header[OFF_RELEASE + 4],
            minute: header[OFF_RELEASE + 5],
            second: header[OFF_RELEASE + 6],
        },
        chip: [
            header[OFF_CHIP],
            header[OFF_CHIP + 1],
            header[OFF_CHIP + 2],
            header[OFF_CHIP + 3],
        ],
        loader: Range {
            offset: u64::from(le_u32(header, OFF_LOADER_OFFSET)),
            len: u64::from(le_u32(header, OFF_LOADER_SIZE)),
        },
        archive: Range {
            offset: u64::from(le_u32(header, OFF_ARCHIVE_OFFSET)),
            len: (high << 32) | u64::from(le_u32(header, OFF_ARCHIVE_SIZE)),
        },
    })
}

/// A firmware package's `RKAF` archive, as its header lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Archive {
    /// The archive's bytes before its trailing checksum: its header and every
    /// entry. The checksum covers exactly these.
    ///
    /// Past 4 GiB, the high half comes from the `RKFW` header, as the
    /// [module documentation](self#past-4-gib) describes.
    pub length: u64,
    /// The board model the package names.
    pub model: String,
    /// The machine ID the package names.
    pub machine_id: String,
    /// The manufacturer the package names.
    pub manufacturer: String,
    /// The archive's version, as stored. [`version_text`] renders it.
    pub version: u32,
    /// The entries, in header order.
    pub entries: Vec<ArchiveEntry>,
}

/// One entry of an `RKAF` archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// The entry's name. For a partition image, it is the partition's name. A few
    /// names are roles instead: `parameter`, `bootloader` and `package-file`.
    pub name: String,
    /// The path the packing tool took the entry from, such as `Image/boot.img`. A
    /// path of `SELF` marks the package itself.
    pub path: String,
    /// The NAND size field, as stored.
    pub nand_size: u32,
    /// Where the entry's bytes begin, counted from the start of the archive, its
    /// high half included where the entry marks one.
    pub position: u64,
    /// The NAND address field, as stored. It is the partition's offset in the
    /// parameter, as the packing tool recorded it. **\[UNVERIFIED\]**
    pub nand_address: u32,
    /// The padded size field, as stored.
    pub padded_size: u32,
    /// How many bytes the entry holds, its high half included where the entry marks
    /// one.
    pub size: u64,
}

impl ArchiveEntry {
    /// Whether the entry marks the package itself rather than carrying bytes of its
    /// own.
    pub fn is_self(&self) -> bool {
        self.path == "SELF"
    }
}

/// Parse an `RKAF` archive's header from its first [`ARCHIVE_HEADER_LEN`] bytes.
///
/// `archive_bytes` is the size the `RKFW` header gives the archive, its checksum
/// included ([`PackageHeader::archive`]). Past 4 GiB, the archive's length takes its
/// high half from there, and the low halves have to agree.
///
/// Each entry's bytes must lie inside the archive's checksummed length, so every
/// byte a write takes from the archive is one the checksum covers. An entry marking
/// the package itself carries no bytes of its own and is not held to that. A header
/// that fails any of these is an [`Error::InvalidRequest`].
pub fn parse_archive_header(bytes: &[u8], archive_bytes: u64) -> Result<Archive> {
    let header = bytes.get(..ARCHIVE_HEADER_LEN).ok_or_else(|| {
        malformed(format!(
            "the archive header is {} bytes, short of the {ARCHIVE_HEADER_LEN} an RKAF header \
             fills",
            bytes.len()
        ))
    })?;
    if !header.starts_with(ARCHIVE_MAGIC) {
        return Err(malformed(
            "the archive the RKFW header points at does not begin with RKAF".to_string(),
        ));
    }

    let length = archive_length(le_u32(header, OFF_LENGTH), archive_bytes)?;
    if length < ARCHIVE_HEADER_LEN as u64 {
        return Err(malformed(format!(
            "the RKAF header gives the archive a length of {length} bytes, shorter than the \
             header itself"
        )));
    }

    let count = le_u32(header, OFF_COUNT) as usize;
    if count > MAX_ENTRIES {
        return Err(malformed(format!(
            "the RKAF header lists {count} entries, and an RKAF header holds at most {MAX_ENTRIES}"
        )));
    }

    let entries = (0..count)
        .map(|index| {
            parse_entry(
                &header[OFF_ENTRIES + index * ENTRY_LEN..][..ENTRY_LEN],
                length,
            )
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(Archive {
        length,
        model: text(&header[OFF_MODEL..OFF_MODEL + MODEL_LEN]),
        machine_id: text(&header[OFF_MACHINE_ID..OFF_MACHINE_ID + MACHINE_ID_LEN]),
        manufacturer: text(&header[OFF_MANUFACTURER..OFF_MANUFACTURER + MANUFACTURER_LEN]),
        version: le_u32(header, OFF_ARCHIVE_VERSION),
        entries,
    })
}

/// The archive's length before its checksum, from the `RKAF` length field and the
/// size the `RKFW` header gives the archive.
///
/// Up to 4 GiB the field holds the whole length, and the reader checks it against
/// the `RKFW` size. Past 4 GiB the field holds the low half only. The length is then
/// the `RKFW` size less the checksum, and its low half has to be the field's.
fn archive_length(stored: u32, archive_bytes: u64) -> Result<u64> {
    if archive_bytes >> 32 == 0 {
        return Ok(u64::from(stored));
    }
    let length = archive_bytes - ARCHIVE_CRC_LEN as u64;
    if length as u32 != stored {
        return Err(malformed(format!(
            "the RKFW header gives the archive {archive_bytes:#x} bytes with its checksum, so \
             {length:#x} without it. The RKAF header gives a length whose low half is \
             {stored:#010x}, and the two disagree"
        )));
    }
    Ok(length)
}

/// Parse one entry, and check its bytes lie inside the archive's `length`.
fn parse_entry(entry: &[u8], length: u64) -> Result<ArchiveEntry> {
    let position_low = le_u32(entry, E_POSITION);
    let size_low = le_u32(entry, E_SIZE);
    let position_high = high_half(entry, E_POSITION_HIGH);
    let size_high = high_half(entry, E_SIZE_HIGH);
    let parsed = ArchiveEntry {
        name: text(&entry[..E_NAME_LEN]),
        path: text(&entry[E_PATH..E_PATH + E_PATH_LEN]),
        nand_size: le_u32(entry, E_NAND_SIZE),
        position: u64::from(position_high) << 32 | u64::from(position_low),
        nand_address: le_u32(entry, E_NAND_ADDRESS),
        padded_size: le_u32(entry, E_PADDED_SIZE),
        size: u64::from(size_high) << 32 | u64::from(size_low),
    };
    if parsed.is_self() {
        return Ok(parsed);
    }

    let inside = parsed
        .position
        .checked_add(parsed.size)
        .is_some_and(|end| end <= length);
    if !inside {
        let low_halves = if position_high != 0 || size_high != 0 {
            format!(
                " (its high marks read; the low halves alone give byte {position_low} for \
                 {size_low} bytes)"
            )
        } else {
            String::new()
        };
        return Err(malformed(format!(
            "entry '{}' runs from byte {} for {} bytes{low_halves}, past the {length} bytes the \
             archive's checksum covers",
            parsed.name, parsed.position, parsed.size
        )));
    }
    Ok(parsed)
}

/// The high half an entry marks at `mark`, or zero where it marks none.
///
/// A mark counts only where the path's NUL comes before it and the byte there is
/// [`HIGH_MARK`]. A longer path's own bytes are not a mark.
fn high_half(entry: &[u8], mark: usize) -> u32 {
    let path = &entry[E_PATH..E_PATH + E_PATH_LEN];
    let ends_before = path
        .iter()
        .position(|&b| b == 0)
        .is_some_and(|nul| E_PATH + nul < mark);
    if ends_before && entry[mark] == HIGH_MARK {
        le_u32(entry, mark + 1)
    } else {
        0
    }
}

/// A container a tool unpacks, identified by its first four bytes.
///
/// Written raw to flash, none of these boots: a tool has to take each apart first.
/// [`verbs::image_refusal`](crate::verbs::image_refusal) refuses an image that
/// begins with one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// A firmware package, `RKFW`.
    Package,
    /// A bare `RKAF` archive, the inner layer of a package.
    Archive,
    /// An RKBOOT loader container, `LDR ` or `BOOT`.
    Loader,
}

impl Container {
    /// What the container is, in words for a person.
    pub fn describe(self) -> &'static str {
        match self {
            Container::Package => "a Rockchip firmware package (RKFW, an update.img)",
            Container::Archive => "a Rockchip RKAF archive, the inner layer of an update.img",
            Container::Loader => "a Rockchip loader container (RKBOOT)",
        }
    }
}

/// The container `first` begins, or `None`.
///
/// `first` is an image's first bytes. Fewer than four can begin nothing.
pub fn identify(first: &[u8]) -> Option<Container> {
    match first.get(..4)? {
        b"RKFW" => Some(Container::Package),
        b"RKAF" => Some(Container::Archive),
        b"LDR " | b"BOOT" => Some(Container::Loader),
        _ => None,
    }
}

/// A NUL-padded text field, up to its first NUL. A byte that is not UTF-8 becomes
/// the replacement character, and so does a control character, because these are
/// labels for a person ([`printable`](super::printable)).
fn text(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    super::printable(&String::from_utf8_lossy(&field[..end]))
}

/// A little-endian `u32` at `offset`. Every caller reads inside a slice whose
/// length it has already checked.
fn le_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// Wrap a reason as the malformed-package error. A package is user input, so a bad
/// one is [`Error::InvalidRequest`]: only the person who supplied it can fix it.
fn malformed(detail: String) -> Error {
    Error::InvalidRequest(format!("firmware package: {detail}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{PackageEntry as Entry, firmware_package as package, rkaf_archive};

    /// The header's ranges point at the loader and the archive the fixture laid
    /// down, and the version and release time read back as stored.
    #[test]
    fn the_package_header_says_where_everything_is() {
        let file = package(
            b"LDR loader bytes",
            &[Entry {
                name: "boot",
                path: "Image/boot.img",
                data: vec![7; 10],
            }],
        );
        let header = parse_header(&file).expect("the fixture is a package");

        assert_eq!(
            header.loader,
            Range {
                offset: 102,
                len: 16
            }
        );
        assert_eq!(&file[102..118], b"LDR loader bytes");
        assert_eq!(header.archive.offset, 118);
        assert_eq!(&file[118..122], ARCHIVE_MAGIC);
        assert_eq!(version_text(header.version), "1.2.3");
        assert_eq!(header.release.year, 2026);
        assert_eq!((header.release.month, header.release.day), (10, 4));
        assert_eq!(header.chip, [0x38, 0, 0, 0]);
    }

    /// A package past 4 GiB carries the archive size's high half after an `HI`
    /// mark, and the size reads back whole.
    #[test]
    fn an_archive_past_four_gib_reads_its_high_half() {
        let mut file = package(b"LDR ", &[]);
        file[OFF_HIGH_MARK..OFF_HIGH_MARK + 2].copy_from_slice(b"HI");
        file[OFF_HIGH_SIZE..OFF_HIGH_SIZE + 4].copy_from_slice(&1u32.to_le_bytes());
        let header = parse_header(&file).expect("parses");
        let low = u64::from(le_u32(&file, OFF_ARCHIVE_SIZE));
        assert_eq!(header.archive.len, (1 << 32) | low);
    }

    /// The archive header lists each entry where the fixture put it.
    #[test]
    fn the_archive_header_lists_its_entries() {
        let file = package(
            b"LDR ",
            &[
                Entry {
                    name: "parameter",
                    path: "Image/parameter.txt",
                    data: vec![1; 30],
                },
                Entry {
                    name: "boot",
                    path: "Image/boot.img",
                    data: vec![2; 3000],
                },
            ],
        );
        let header = parse_header(&file).expect("package");
        let at = header.archive.offset as usize;
        let archive = parse_archive_header(&file[at..], header.archive.len).expect("archive");

        assert_eq!(archive.model, "RK3576");
        assert_eq!(archive.manufacturer, "rockchip");
        assert_eq!(version_text(archive.version), "1.0.0");
        let names: Vec<&str> = archive.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["parameter", "boot"]);
        let boot = &archive.entries[1];
        assert_eq!(boot.path, "Image/boot.img");
        assert_eq!(boot.size, 3000);
        let start = at + boot.position as usize;
        assert!(file[start..start + 3000].iter().all(|&b| b == 2));
        assert_eq!(archive.length + 4, header.archive.len);
    }

    /// An entry that claims bytes past the checksummed length is refused, so no
    /// byte a write takes from the archive escapes the checksum.
    #[test]
    fn an_entry_past_the_checksummed_length_is_refused() {
        let file = package(
            b"LDR ",
            &[Entry {
                name: "boot",
                path: "b",
                data: vec![1; 10],
            }],
        );
        let range = parse_header(&file).expect("package").archive;
        let mut archive = file[range.offset as usize..].to_vec();
        let size_at = OFF_ENTRIES + E_SIZE;
        archive[size_at..size_at + 4].copy_from_slice(&0x10_0000u32.to_le_bytes());
        let err = parse_archive_header(&archive, range.len).expect_err("past the length");
        assert!(err.to_string().contains("checksum covers"), "{err}");
    }

    /// A file that is not a package, and one too short to be one, are refused.
    #[test]
    fn a_file_that_is_not_a_package_is_refused() {
        assert!(parse_header(&[0u8; HEADER_LEN]).is_err());
        assert!(parse_header(b"RKFW").is_err());
        let mut not_rkaf = vec![0u8; ARCHIVE_HEADER_LEN];
        not_rkaf[..4].copy_from_slice(b"RKAX");
        assert!(parse_archive_header(&not_rkaf, ARCHIVE_HEADER_LEN as u64 + 4).is_err());
    }

    /// The RKAF length field of the measured 8.36 GB FydeOS package, which holds
    /// the low half only.
    const FYDEOS_LENGTH_LOW: u32 = 0xf24d_4800;

    /// The low half of the measured package's `STATE` entry size. Its high half
    /// is 1.
    const FYDEOS_STATE_SIZE_LOW: u32 = 0x4000_da00;

    /// The RKFW archive size of the measured package: its RKAF length with the high
    /// half 1, and the four checksum bytes.
    const FYDEOS_ARCHIVE_BYTES: u64 = (1 << 32 | FYDEOS_LENGTH_LOW as u64) + 4;

    /// Write one entry into an RKAF header: its name, its path, the low halves of
    /// its position and size, and a high mark for each that has a high half.
    fn put_entry(
        header: &mut [u8],
        index: usize,
        name: &str,
        path: &[u8],
        position: u64,
        size: u64,
    ) {
        let at = OFF_ENTRIES + index * ENTRY_LEN;
        let entry = &mut header[at..at + ENTRY_LEN];
        entry[..name.len()].copy_from_slice(name.as_bytes());
        entry[E_PATH..E_PATH + path.len()].copy_from_slice(path);
        entry[E_POSITION..E_POSITION + 4].copy_from_slice(&(position as u32).to_le_bytes());
        entry[E_SIZE..E_SIZE + 4].copy_from_slice(&(size as u32).to_le_bytes());
        for (mark, value) in [(E_POSITION_HIGH, position), (E_SIZE_HIGH, size)] {
            let high = (value >> 32) as u32;
            if high != 0 {
                entry[mark] = HIGH_MARK;
                entry[mark + 1..mark + 5].copy_from_slice(&high.to_le_bytes());
            }
        }
    }

    /// An RKAF header laid out as the measured FydeOS package's is: a length
    /// field holding the low half, a `STATE` entry whose size passes 4 GiB, and an
    /// entry after it whose position does.
    fn a_header_past_four_gib() -> Vec<u8> {
        let mut header = vec![0u8; ARCHIVE_HEADER_LEN];
        header[..4].copy_from_slice(ARCHIVE_MAGIC);
        header[OFF_LENGTH..OFF_LENGTH + 4].copy_from_slice(&FYDEOS_LENGTH_LOW.to_le_bytes());
        header[OFF_COUNT..OFF_COUNT + 4].copy_from_slice(&3u32.to_le_bytes());
        put_entry(
            &mut header,
            0,
            "parameter",
            b"Image/parameter.txt",
            0x800,
            0x200,
        );
        put_entry(
            &mut header,
            1,
            "STATE",
            b"Image/STATE.img",
            0x10_0000,
            1 << 32 | u64::from(FYDEOS_STATE_SIZE_LOW),
        );
        put_entry(
            &mut header,
            2,
            "ROOT-A",
            b"Image/ROOT-A.img",
            0x1_4010_e000,
            0x8000_0000,
        );
        header
    }

    /// A package past 4 GiB reads at its true lengths: the archive's from the RKFW
    /// size, and each entry's from the high halves its path field marks. The paths
    /// read up to their NUL, and the marks after it are not part of them.
    #[test]
    fn a_package_past_four_gib_reads_its_high_halves() {
        let archive = parse_archive_header(&a_header_past_four_gib(), FYDEOS_ARCHIVE_BYTES)
            .expect("the high halves are read");

        assert_eq!(archive.length, 0x1_f24d_4800);
        let state = &archive.entries[1];
        assert_eq!(state.path, "Image/STATE.img");
        assert_eq!((state.position, state.size), (0x10_0000, 0x1_4000_da00));
        let root = &archive.entries[2];
        assert_eq!(root.path, "Image/ROOT-A.img");
        assert_eq!((root.position, root.size), (0x1_4010_e000, 0x8000_0000));
        assert_eq!(
            (archive.entries[0].position, archive.entries[0].size),
            (0x800, 0x200),
            "an entry with no mark keeps its 32-bit values"
        );
    }

    /// An RKFW size and an RKAF length whose low halves disagree leave the
    /// archive's length unknown, and the refusal names both.
    #[test]
    fn two_archive_lengths_that_disagree_are_refused() {
        let error = parse_archive_header(&a_header_past_four_gib(), FYDEOS_ARCHIVE_BYTES + 0x800)
            .expect_err("the low halves disagree");
        let why = error.to_string();
        assert!(why.contains("0x1f24d5000 without it"), "{why}");
        assert!(why.contains("0xf24d4800"), "{why}");
    }

    /// Entries that mark high halves in an archive whose RKFW header carries none
    /// run past the archive's length. The refusal names both readings, so the
    /// person sees the 32-bit one that used to pass.
    #[test]
    fn an_entry_past_the_length_names_both_readings() {
        let error =
            parse_archive_header(&a_header_past_four_gib(), u64::from(FYDEOS_LENGTH_LOW) + 4)
                .expect_err("STATE runs past a 32-bit length");
        let why = error.to_string();
        assert!(
            why.contains("entry 'STATE' runs from byte 1048576 for 5368764928 bytes"),
            "{why}"
        );
        assert!(
            why.contains("the low halves alone give byte 1048576 for 1073797632 bytes"),
            "{why}"
        );
    }

    /// A path long enough to reach a mark's byte holds that byte as text, and it
    /// marks nothing.
    #[test]
    fn a_long_path_is_not_a_high_mark() {
        let mut header = vec![0u8; ARCHIVE_HEADER_LEN];
        header[..4].copy_from_slice(ARCHIVE_MAGIC);
        header[OFF_LENGTH..OFF_LENGTH + 4].copy_from_slice(&0x10_0000u32.to_le_bytes());
        header[OFF_COUNT..OFF_COUNT + 4].copy_from_slice(&1u32.to_le_bytes());
        let mut path = vec![b'a'; 50];
        path.extend_from_slice(b"H\x01bbbH\x01ccc");
        assert_eq!(path.len(), E_PATH_LEN, "no NUL in the field at all");
        put_entry(&mut header, 0, "boot", &path, 0x800, 0x1000);

        let archive = parse_archive_header(&header, 0x10_0004).expect("an ordinary entry");
        let boot = &archive.entries[0];
        assert_eq!((boot.position, boot.size), (0x800, 0x1000));

        // The same with the path's NUL just past the position's mark.
        let at = OFF_ENTRIES + E_PATH;
        header[at + 53..at + E_PATH_LEN].fill(0);
        let boot = &parse_archive_header(&header, 0x10_0004)
            .expect("parses")
            .entries[0];
        assert_eq!(
            boot.position, 0x800,
            "the NUL comes after the position's mark"
        );
    }

    /// A header listing more entries than it has room for is refused.
    #[test]
    fn too_many_entries_are_refused() {
        let mut archive = rkaf_archive(&[]);
        archive[OFF_COUNT..OFF_COUNT + 4].copy_from_slice(&17u32.to_le_bytes());
        assert!(parse_archive_header(&archive, archive.len() as u64).is_err());
    }

    /// The containers a raw write refuses are told apart by their first four
    /// bytes, and an ID block is not one of them.
    #[test]
    fn containers_are_identified_by_their_first_bytes() {
        assert_eq!(identify(b"RKFW...."), Some(Container::Package));
        assert_eq!(identify(b"RKAF"), Some(Container::Archive));
        assert_eq!(identify(b"LDR \x66"), Some(Container::Loader));
        assert_eq!(identify(b"BOOT"), Some(Container::Loader));
        assert_eq!(
            identify(b"RKNS"),
            None,
            "an ID block is written raw at sector 64"
        );
        assert_eq!(identify(b"PARM"), None);
        assert_eq!(identify(b"RKF"), None, "three bytes begin nothing");
    }
}
