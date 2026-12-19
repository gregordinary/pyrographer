//! The zip archive: enough of it to find one stored file in an update package.
//!
//! An Android update package is a zip. Before a sideload sends one, the plan reads
//! one small file inside it, `META-INF/com/android/metadata`, which names the
//! devices the package is built for. This module finds that file. It reads the end
//! record, the zip64 end record where there is one, the central directory, and a
//! local header. **\[DOC\]** PKWARE's `APPNOTE.TXT`.
//!
//! A stored entry is read as it is. A compressed one is reported as such, and not
//! inflated. The plan then says it could not read the file, and the device's own
//! checks still run. The module moves no bytes, and the caller reads each range it names.

use crate::{Error, Result};

/// The end of central directory record's signature, `PK 05 06`.
const EOCD_SIGNATURE: [u8; 4] = *b"PK\x05\x06";
/// The zip64 end record locator's signature, `PK 06 07`.
const LOCATOR_SIGNATURE: [u8; 4] = *b"PK\x06\x07";
/// The zip64 end record's signature, `PK 06 06`.
const ZIP64_END_SIGNATURE: [u8; 4] = *b"PK\x06\x06";
/// A central directory entry's signature, `PK 01 02`.
const ENTRY_SIGNATURE: [u8; 4] = *b"PK\x01\x02";
/// A local file header's signature, `PK 03 04`.
const LOCAL_SIGNATURE: [u8; 4] = *b"PK\x03\x04";

/// The length of the end record, without its comment.
const EOCD_LEN: usize = 22;
/// The length of the zip64 locator.
const LOCATOR_LEN: usize = 20;
/// The length of the zip64 end record a reader needs, without its extensible data.
pub const ZIP64_END_LEN: usize = 56;
/// The length of a local file header, without its name and extra field.
pub const LOCAL_HEADER_LEN: usize = 30;

/// How many bytes from the end of a file the end record can begin: the record, the
/// longest comment, and the zip64 locator before it.
pub const TAIL_LEN: usize = EOCD_LEN + 0xffff + LOCATOR_LEN;

/// The most central directory this module reads. An update package holds a few
/// dozen entries, so a directory larger than this is not one. **\[WEAK\]**
pub const MAX_DIRECTORY_LEN: u64 = 16 << 20;

/// The compression method that means stored.
pub const STORED: u16 = 0;

/// The file in an update package that names the devices it is for.
pub const OTA_METADATA: &str = "META-INF/com/android/metadata";

/// Where the central directory lies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Directory {
    /// Where it begins in the file.
    pub offset: u64,
    /// How long it is.
    pub size: u64,
    /// How many entries it holds.
    pub entries: u64,
}

/// What the end record says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Located {
    /// The central directory, located.
    Directory(Directory),
    /// A zip64 archive: the zip64 end record lies at this offset, and says where
    /// the directory is.
    Zip64At(u64),
}

/// Find the end record in the file's last bytes, and read where the directory is.
///
/// `tail` is the last [`TAIL_LEN`] bytes of the file, or the whole file if it is
/// shorter. `tail_offset` is where `tail` begins in the file. The end record is
/// the last one whose comment runs exactly to the end of the file.
pub fn locate(tail: &[u8], tail_offset: u64) -> Result<Located> {
    if tail.len() < EOCD_LEN {
        return Err(not_a_zip("it is shorter than a zip's end record"));
    }
    let at = (0..=tail.len() - EOCD_LEN)
        .rev()
        .find(|&at| {
            tail[at..at + 4] == EOCD_SIGNATURE
                && at + EOCD_LEN + usize::from(u16_at(tail, at + 20)) == tail.len()
        })
        .ok_or_else(|| not_a_zip("it has no end record"))?;

    let entries = u16_at(tail, at + 10);
    let size = u32_at(tail, at + 12);
    let offset = u32_at(tail, at + 16);
    if entries == 0xffff || size == 0xffff_ffff || offset == 0xffff_ffff {
        let locator = at
            .checked_sub(LOCATOR_LEN)
            .filter(|&locator| tail[locator..locator + 4] == LOCATOR_SIGNATURE)
            .ok_or_else(|| not_a_zip("it says it is zip64 and has no zip64 locator"))?;
        return Ok(Located::Zip64At(u64_at(tail, locator + 8)));
    }
    let directory = Directory {
        offset: u64::from(offset),
        size: u64::from(size),
        entries: u64::from(entries),
    };
    let directory_end = directory.offset.checked_add(directory.size);
    let record = tail_offset.checked_add(at as u64);
    if directory_end
        .zip(record)
        .is_none_or(|(end, record)| end > record)
    {
        return Err(not_a_zip("its central directory runs past its end record"));
    }
    Ok(Located::Directory(directory))
}

/// Read the zip64 end record, which says where a zip64 archive's directory is.
pub fn zip64_directory(bytes: &[u8]) -> Result<Directory> {
    if bytes.len() < ZIP64_END_LEN || bytes[..4] != ZIP64_END_SIGNATURE {
        return Err(not_a_zip("its zip64 end record is missing"));
    }
    Ok(Directory {
        entries: u64_at(bytes, 32),
        size: u64_at(bytes, 40),
        offset: u64_at(bytes, 48),
    })
}

/// One file the central directory names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Its path in the archive.
    pub name: String,
    /// How it is compressed. [`STORED`] is not compressed.
    pub method: u16,
    /// Its length in the archive.
    pub compressed: u64,
    /// Its length unpacked.
    pub uncompressed: u64,
    /// Where its local header begins.
    pub local_offset: u64,
}

/// Read every entry the central directory holds.
pub fn entries(directory: &[u8]) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut at = 0usize;
    while at + 46 <= directory.len() {
        if directory[at..at + 4] != ENTRY_SIGNATURE {
            return Err(not_a_zip(
                "its central directory holds something that is not an entry",
            ));
        }
        let method = u16_at(directory, at + 10);
        let mut compressed = u64::from(u32_at(directory, at + 20));
        let mut uncompressed = u64::from(u32_at(directory, at + 24));
        let name_len = usize::from(u16_at(directory, at + 28));
        let extra_len = usize::from(u16_at(directory, at + 30));
        let comment_len = usize::from(u16_at(directory, at + 32));
        let mut local_offset = u64::from(u32_at(directory, at + 42));
        let name_at = at + 46;
        let extra_at = name_at + name_len;
        let end = extra_at + extra_len + comment_len;
        if end > directory.len() {
            return Err(not_a_zip(
                "an entry runs past the end of its central directory",
            ));
        }
        // The name is quoted in an error, so it carries no control character.
        let name = super::printable(&String::from_utf8_lossy(&directory[name_at..extra_at]));

        // A zip64 extra field holds, in order, each of the three values that is
        // all ones in the entry itself.
        let mut extra = &directory[extra_at..extra_at + extra_len];
        while extra.len() >= 4 {
            let id = u16_at(extra, 0);
            let len = usize::from(u16_at(extra, 2));
            let field = extra.get(4..4 + len).unwrap_or_default();
            if id == 0x0001 {
                let mut values = field
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|value| u64::from_le_bytes(*value));
                for slot in [&mut uncompressed, &mut compressed, &mut local_offset] {
                    if *slot == 0xffff_ffff
                        && let Some(value) = values.next()
                    {
                        *slot = value;
                    }
                }
            }
            extra = extra.get(4 + len..).unwrap_or_default();
        }

        entries.push(Entry {
            name,
            method,
            compressed,
            uncompressed,
            local_offset,
        });
        at = end;
    }
    Ok(entries)
}

/// Where an entry's data begins, from its local header.
///
/// The local header repeats the name and carries an extra field of its own length.
/// The data's offset is therefore read here, not from the central directory. An
/// offset past the largest a `u64` holds, which a zip64 field can name, is refused
/// as a file that is not a zip.
pub fn data_offset(local: &[u8], entry: &Entry) -> Result<u64> {
    if local.len() < LOCAL_HEADER_LEN || local[..4] != LOCAL_SIGNATURE {
        return Err(not_a_zip(&format!(
            "the local header of {} is missing",
            entry.name
        )));
    }
    let name_len = u64::from(u16_at(local, 26));
    let extra_len = u64::from(u16_at(local, 28));
    entry
        .local_offset
        .checked_add(LOCAL_HEADER_LEN as u64 + name_len + extra_len)
        .ok_or_else(|| {
            not_a_zip(&format!(
                "the data of {} would begin past the end of any file",
                entry.name
            ))
        })
}

/// The devices an update package's metadata names, from its `pre-device` line.
///
/// The line lists one codename, or several separated by commas **\[UNVERIFIED\]**:
/// a `|` is taken as a separator too. An empty list is a package that names none.
/// Each name is shown on a plan, so each control character in it is replaced,
/// through [`printable`](super::printable).
pub fn ota_devices(metadata: &str) -> Vec<String> {
    metadata
        .lines()
        .filter_map(|line| line.trim().strip_prefix("pre-device="))
        .flat_map(|value| value.split([',', '|']))
        .map(str::trim)
        .filter(|device| !device.is_empty())
        .map(super::printable)
        .collect()
}

/// A file that is not the zip it was taken for.
fn not_a_zip(why: &str) -> Error {
    Error::InvalidRequest(format!("this file is not a readable zip archive: {why}"))
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    let mut word = [0u8; 8];
    word.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(word)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Lay out a small archive of stored files, as a zip writer does, so the tests
    /// read real structures.
    pub(crate) fn build(files: &[(&str, &[u8])], comment: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut directory = Vec::new();
        for (name, data) in files {
            let offset = out.len() as u32;
            out.extend_from_slice(&LOCAL_SIGNATURE);
            out.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            out.extend_from_slice(&0u32.to_le_bytes()); // crc, unchecked here
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&3u16.to_le_bytes()); // a short extra field
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&[0, 0, 0]);
            out.extend_from_slice(data);

            directory.extend_from_slice(&ENTRY_SIGNATURE);
            directory.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            directory.extend_from_slice(&0u32.to_le_bytes());
            directory.extend_from_slice(&(data.len() as u32).to_le_bytes());
            directory.extend_from_slice(&(data.len() as u32).to_le_bytes());
            directory.extend_from_slice(&(name.len() as u16).to_le_bytes());
            // The extra and comment lengths, the disk, and the two attributes.
            directory.extend_from_slice(&[0; 12]);
            directory.extend_from_slice(&offset.to_le_bytes());
            directory.extend_from_slice(name.as_bytes());
        }
        let directory_offset = out.len() as u32;
        out.extend_from_slice(&directory);
        out.extend_from_slice(&EOCD_SIGNATURE);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(directory.len() as u32).to_le_bytes());
        out.extend_from_slice(&directory_offset.to_le_bytes());
        out.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        out.extend_from_slice(comment);
        out
    }

    /// Find a stored file the way a caller does, reading only what each step
    /// names.
    fn read(archive: &[u8], wanted: &str) -> Result<Option<Vec<u8>>> {
        let tail_offset = archive.len().saturating_sub(TAIL_LEN);
        let directory = match locate(&archive[tail_offset..], tail_offset as u64)? {
            Located::Directory(directory) => directory,
            Located::Zip64At(at) => zip64_directory(&archive[at as usize..])?,
        };
        let start = directory.offset as usize;
        let listed = entries(&archive[start..start + directory.size as usize])?;
        let Some(entry) = listed.iter().find(|entry| entry.name == wanted) else {
            return Ok(None);
        };
        let at = entry.local_offset as usize;
        let data = data_offset(&archive[at..at + LOCAL_HEADER_LEN], entry)? as usize;
        Ok(Some(
            archive[data..data + entry.compressed as usize].to_vec(),
        ))
    }

    #[test]
    fn a_stored_file_is_found_and_read_whole() {
        let archive = build(
            &[
                ("payload.bin", b"0123456789"),
                (OTA_METADATA, b"ota-type=AB\npre-device=dumpling\n"),
            ],
            b"",
        );
        let found = read(&archive, OTA_METADATA).unwrap().unwrap();
        assert_eq!(found, b"ota-type=AB\npre-device=dumpling\n");
        assert_eq!(read(&archive, "missing").unwrap(), None);
    }

    /// A signed package ends in a comment holding its signature, so the end record
    /// is found before a comment, not at the last 22 bytes.
    #[test]
    fn the_end_record_is_found_before_a_comment() {
        let archive = build(&[(OTA_METADATA, b"pre-device=lynx\n")], &[0xaa; 300]);
        let found = read(&archive, OTA_METADATA).unwrap().unwrap();
        assert_eq!(found, b"pre-device=lynx\n");
    }

    /// A zip64 field can name an offset near the top of a `u64`. The data's offset
    /// past it is refused rather than wrapped, and the entry's name reaches the
    /// error with no control character in it.
    #[test]
    fn a_data_offset_past_the_largest_is_refused() {
        let archive = build(&[("a\x1b[2Jb", b"0123")], b"");
        let local = &archive[..LOCAL_HEADER_LEN];
        let entry = Entry {
            name: crate::codec::printable("a\x1b[2Jb"),
            method: STORED,
            compressed: 4,
            uncompressed: 4,
            local_offset: u64::MAX - 10,
        };
        let error = data_offset(local, &entry).expect_err("it would wrap");
        assert!(!error.to_string().contains('\u{1b}'), "{error}");

        let tail_offset = archive.len().saturating_sub(TAIL_LEN);
        let Located::Directory(directory) =
            locate(&archive[tail_offset..], tail_offset as u64).unwrap()
        else {
            panic!("a plain archive");
        };
        let start = directory.offset as usize;
        let listed = entries(&archive[start..start + directory.size as usize]).unwrap();
        assert_eq!(listed[0].name, "a\u{fffd}[2Jb");
        assert!(locate(&archive[tail_offset..], u64::MAX).is_err());
    }

    #[test]
    fn a_file_that_is_not_a_zip_is_refused() {
        assert!(locate(b"ANDROID!........................", 0).is_err());
        assert!(locate(b"PK", 0).is_err());
    }

    #[test]
    fn the_metadata_names_one_device_or_several() {
        assert_eq!(
            ota_devices("ota-type=BLOCK\npre-device=hammerhead\n"),
            ["hammerhead"]
        );
        assert_eq!(
            ota_devices("pre-device=dumpling,cheeseburger"),
            ["dumpling", "cheeseburger"]
        );
        assert_eq!(ota_devices("pre-device=a|b"), ["a", "b"]);
        assert_eq!(
            ota_devices("pre-device=x\x1b[2A\x1b[2Ky"),
            ["x\u{fffd}[2A\u{fffd}[2Ky"]
        );
        assert!(ota_devices("ota-type=AB\n").is_empty());
    }

    /// The zip64 fields in an entry's extra field replace the ones that are all
    /// ones.
    #[test]
    fn a_zip64_extra_field_replaces_the_values_it_stands_for() {
        let mut directory = Vec::new();
        directory.extend_from_slice(&ENTRY_SIGNATURE);
        directory.extend_from_slice(&[45, 0, 45, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        directory.extend_from_slice(&0u32.to_le_bytes());
        directory.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
        directory.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
        directory.extend_from_slice(&1u16.to_le_bytes());
        directory.extend_from_slice(&20u16.to_le_bytes());
        // The comment length, the disk, and the two attributes.
        directory.extend_from_slice(&[0; 10]);
        directory.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
        directory.push(b'x');
        directory.extend_from_slice(&1u16.to_le_bytes());
        directory.extend_from_slice(&16u16.to_le_bytes());
        directory.extend_from_slice(&(5u64 << 32).to_le_bytes());
        directory.extend_from_slice(&(6u64 << 32).to_le_bytes());
        let listed = entries(&directory).unwrap();
        assert_eq!(listed[0].uncompressed, 5 << 32);
        assert_eq!(listed[0].compressed, 6 << 32);
        assert_eq!(
            listed[0].local_offset, 0xffff_ffff,
            "a value not all ones in the extra field stays"
        );
    }
}
