//! A Rockchip firmware package (`update.img`), read once from front to back.
//!
//! A package is gigabytes, and the image seam is a stream. So [`read`] takes the
//! file in one forward pass, in the order the bytes lie. The `RKFW` header comes
//! first, then the loader, then the `RKAF` archive's header. Every byte of the
//! archive then goes into its checksum. As the pass goes by, it keeps what a write
//! needs: the loader, the parameter, and the first bytes of each partition image.
//! Memory holds one window, as it does for every long verb.
//!
//! Before a package is planned, the pass makes these checks:
//!
//! - The archive's trailing checksum holds. A truncated or damaged download is the
//!   case it catches, and it covers every byte a write takes from the archive.
//! - The ID block builds from the package's loader, every hash its header records
//!   checked, as [`idb`] describes.
//! - The archive's `bootloader` entry is the same bytes as the loader the `RKFW`
//!   header points at. Two loaders that disagree leave no way to say which one the
//!   package means.
//! - The `parameter` entry is a block whose checksum holds.
//! - No partition image is an Android sparse image, which has to be expanded as it
//!   is written, and which pyrographer does not expand.
//!
//! The write reads the file again, forward, through [`ForwardReader`]: each
//! partition image streamed from where it sits, in the order the file holds them.
//!
//! **What the write streams is what the pass checked.** The pass records a
//! checksum of every mebibyte of each partition image, its [`Fingerprint`].
//! [`Checked`] compares each mebibyte the write reads with it before handing any of
//! it on. A file replaced or still downloading after the plan is refused at the
//! first mebibyte that differs. Nothing at or after that mebibyte is written.
//! [`verbs::plan_firmware`](crate::verbs::plan_firmware) makes the plan, and
//! [`codec::rkfw`](crate::codec::rkfw) documents the format and its evidence.

use crate::codec::crc::crc32_rockchip_update;
use crate::codec::gpt;
use crate::codec::idb::{self, IdBlock};
use crate::codec::rkboot::{self, LoaderImage};
use crate::codec::rkfw::{self, Archive, PackageHeader};
use crate::codec::rkparam;
use crate::image::{BoxFuture, ImageReader};
use crate::layout::{Layout, ListTarget};
use crate::progress::{Cancel, Progress, ProgressSink};
use crate::{Error, Result};

/// How much the pass reads between progress events and cancellation checks.
const WINDOW_BYTES: usize = 1 << 20;

/// How many bytes of a partition image each checksum in a [`Fingerprint`] covers.
///
/// A mebibyte keeps a fingerprint small (16 KiB of checksums for a 4 GiB image)
/// while bounding what [`Checked`] holds before it hands bytes on.
pub const CHECK_BYTES: u64 = 1 << 20;

/// The largest loader container the pass holds in memory.
///
/// A loader is held whole, because the ID block is built from it. The RK3576
/// container is under a megabyte, so a header claiming more than this is damage
/// rather than a loader. **\[WEAK\]**
const MAX_LOADER_BYTES: u64 = 16 << 20;

/// The sector a package's offsets count, in bytes.
///
/// An `mtdparts` list counts 512-byte sectors, and so does an ID block. A package
/// is planned only onto a device whose sectors are that size.
pub const SECTOR_LEN: u32 = 512;

/// A firmware package, read and checked.
#[derive(Debug, Clone)]
pub struct Package {
    /// The file's length, in bytes.
    pub file_bytes: u64,
    /// The `RKFW` header.
    pub header: PackageHeader,
    /// The `RKAF` archive's header: its model, its manufacturer, and its entries.
    pub archive: Archive,
    /// The loader container the `RKFW` header points at.
    pub loader: LoaderImage,
    /// The ID block built from the loader, every hash checked.
    pub id_block: IdBlock,
    /// The text of the `parameter` entry, its checksum checked.
    pub parameter: String,
    /// The entries written to a partition, in the order the file holds them.
    pub images: Vec<PartitionImage>,
    /// The entries not written, each with the reason.
    pub skipped: Vec<Skipped>,
    /// The 32 bytes after the archive, which the reference tool reads as an MD5, or
    /// `None` where the file ends sooner.
    ///
    /// What the MD5 covers is unmeasured, so it is reported and not checked. The
    /// archive's checksum and the ID block's hashes cover what a write takes.
    pub trailer: Option<Vec<u8>>,
}

/// One partition image a package carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionImage {
    /// The partition it is written to, which is the entry's name.
    pub name: String,
    /// The path the packing tool took it from, such as `Image/boot.img`.
    pub path: String,
    /// Where its bytes begin, counted from the start of the file.
    pub offset: u64,
    /// How many bytes it holds.
    pub bytes: u64,
    /// The checksum of every [`CHECK_BYTES`] of it, as the pass read them.
    pub fingerprint: Fingerprint,
}

/// The checksum of every [`CHECK_BYTES`] of a partition image, in order, as
/// [`read`] saw them.
///
/// A plan is made from one read of the package and the write streams it again.
/// The fingerprint is what binds the second read to the first: [`Checked`] refuses
/// a mebibyte whose checksum differs from the one recorded here. The checksum is
/// Rockchip's CRC-32, the table-driven one the archive's own checksum uses, so
/// recording it costs the pass little.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fingerprint {
    /// One checksum per [`CHECK_BYTES`], the last covering what is left.
    pub sums: Vec<u32>,
}

impl Fingerprint {
    /// The fingerprint of `bytes`, taken in one piece. The pass builds its own a
    /// window at a time, and this is the same answer for bytes already in memory.
    pub fn of(bytes: &[u8]) -> Self {
        Self {
            sums: bytes
                .chunks(CHECK_BYTES as usize)
                .map(|chunk| crc32_rockchip_update(0, chunk))
                .collect(),
        }
    }
}

/// An entry a package carries that is not written, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    /// The entry's name.
    pub name: String,
    /// The entry's path.
    pub path: String,
    /// Why it is not written, in words for a person.
    pub why: &'static str,
}

impl Package {
    /// The trailer as text, where it is 32 hexadecimal digits, as an MD5 written
    /// out is.
    pub fn trailer_text(&self) -> Option<&str> {
        let trailer = self.trailer.as_deref()?;
        trailer
            .iter()
            .all(u8::is_ascii_hexdigit)
            .then(|| std::str::from_utf8(trailer).ok())
            .flatten()
    }

    /// The GPT layout the package's parameter describes, on a part of
    /// `flash_sectors` 512-byte sectors.
    ///
    /// The parameter has to say `TYPE: GPT`. That line tells a tool to compile the
    /// partitions into a GPT, and makes their offsets true LBAs. A parameter without
    /// it is written as a `PARM` block whose offsets depend on the medium, and a
    /// package carrying one is refused.
    ///
    /// The parameter is read by [`Layout::parse_mtdparts`], the one reader of a
    /// partition list `author-gpt` uses too. Its `uuid:` lines pin GUIDs. The
    /// partition whose size is `-` grows to the GPT's last usable sector, because
    /// the backup GPT holds the sectors after it.
    pub fn layout(&self, flash_sectors: u64) -> Result<Layout> {
        let gpt = self
            .parameter
            .lines()
            .filter_map(|line| line.trim().split_once(':'))
            .any(|(key, value)| key.trim() == "TYPE" && value.trim().eq_ignore_ascii_case("GPT"));
        if !gpt {
            return Err(Error::InvalidRequest(
                "firmware package: its parameter has no 'TYPE: GPT' line, so its partitions are \
                 the legacy kind, written as a PARM block at offsets that depend on the medium. \
                 pyrographer writes a package whose parameter describes a GPT"
                    .to_string(),
            ));
        }

        let grow_end = gpt::grow_end(flash_sectors, SECTOR_LEN as usize)?;
        Layout::parse_mtdparts(&self.parameter, ListTarget::Gpt { grow_end }, flash_sectors)
            .map_err(|error| match error {
                Error::InvalidRequest(why) => {
                    Error::InvalidRequest(format!("firmware package: its parameter: {why}"))
                }
                other => other,
            })
    }
}

/// Read and check the firmware package in `image`, `file_bytes` long.
///
/// It reads the file once, front to back, and reports progress over the bytes it
/// reads. It stops between windows once `cancel` is set. Every check the module
/// documentation lists is made here, and each failure is an
/// [`Error::InvalidRequest`] naming what failed. A package is user input, and only
/// the person who supplied it can supply another.
pub async fn read(
    image: &mut dyn ImageReader,
    file_bytes: u64,
    progress: ProgressSink<'_>,
    cancel: &Cancel,
) -> Result<Package> {
    let mut reader = ForwardReader::new(image);

    if file_bytes < rkfw::HEADER_LEN as u64 {
        return Err(refused(format!(
            "the file is {file_bytes} bytes, too short for the {}-byte RKFW header",
            rkfw::HEADER_LEN
        )));
    }
    let header = rkfw::parse_header(&reader.read_vec(rkfw::HEADER_LEN as u64).await?)?;
    let loader_range = header.loader;
    let archive_range = header.archive;
    let (Some(loader_end), Some(archive_end)) = (loader_range.end(), archive_range.end()) else {
        return Err(refused(
            "the RKFW header's ranges run past any byte that can be counted".to_string(),
        ));
    };

    // The pass reads forward, so the loader has to come before the archive, and
    // both have to be in the file.
    if loader_range.offset < rkfw::HEADER_LEN as u64 || loader_range.len == 0 {
        return Err(refused(format!(
            "the RKFW header places the loader at byte {} for {} bytes, which is not after the \
             header",
            loader_range.offset, loader_range.len
        )));
    }
    if loader_range.len > MAX_LOADER_BYTES {
        return Err(refused(format!(
            "the RKFW header gives the loader {} bytes, more than the {MAX_LOADER_BYTES} a loader \
             container is",
            loader_range.len
        )));
    }
    if archive_range.offset < loader_end {
        return Err(refused(
            "the RKFW header places the archive before the end of the loader. pyrographer reads a \
             package front to back, loader first"
                .to_string(),
        ));
    }
    if archive_end > file_bytes {
        return Err(refused(format!(
            "the RKFW header places the archive's end at byte {archive_end}, and the file is \
             {file_bytes} bytes. The file is incomplete"
        )));
    }

    progress(Progress::Started {
        total_bytes: archive_end,
    });

    reader.skip_to(loader_range.offset, cancel).await?;
    let loader_bytes = reader.read_vec(loader_range.len).await?;
    let loader = rkboot::parse(&loader_bytes)?;
    let id_block = idb::build(&loader)?;

    reader.skip_to(archive_range.offset, cancel).await?;
    let archive_header = reader.read_vec(rkfw::ARCHIVE_HEADER_LEN as u64).await?;
    let archive = rkfw::parse_archive_header(&archive_header, archive_range.len)?;
    if archive.length + rkfw::ARCHIVE_CRC_LEN as u64 > archive_range.len {
        return Err(refused(format!(
            "the RKAF header gives the archive {} bytes and its checksum four more, past the {} \
             bytes the RKFW header gives it",
            archive.length, archive_range.len
        )));
    }

    entries_apart(&archive.entries)?;

    // What the pass keeps as it goes by: the parameter and the `bootloader` entry
    // whole, and the first bytes of every other entry with bytes of its own.
    let mut captures: Vec<Capture> = Vec::new();
    for (index, entry) in archive.entries.iter().enumerate() {
        if entry.is_self() || entry.size == 0 {
            continue;
        }
        let len = match entry.name.as_str() {
            "parameter" => {
                let most = (rkparam::HEADER_LEN + rkparam::MAX_TEXT_LEN + rkparam::CRC_LEN) as u64;
                if entry.size > most {
                    return Err(refused(format!(
                        "the parameter entry is {} bytes, past the {most} a parameter block is",
                        entry.size
                    )));
                }
                entry.size
            }
            "bootloader" => {
                if entry.size != loader_range.len {
                    return Err(refused(format!(
                        "the archive's bootloader entry is {} bytes and the loader the RKFW header \
                         points at is {}. Two loaders that disagree leave no way to say which one \
                         the package means",
                        entry.size, loader_range.len
                    )));
                }
                entry.size
            }
            _ => entry.size.min(crate::codec::sparse::MAGIC.len() as u64),
        };
        captures.push(Capture {
            entry: index,
            start: entry.position,
            bytes: Vec::with_capacity(len as usize),
            len,
        });
    }

    // And a fingerprint of every entry that could be a partition image, so the
    // write can be held to the bytes this pass checked.
    let mut fingerprints: Vec<Fingerprinting> = archive
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| !entry.is_self() && entry.size > 0)
        .map(|(index, entry)| Fingerprinting {
            entry: index,
            start: entry.position,
            len: entry.size,
            crc: 0,
            filled: 0,
            sums: Vec::new(),
        })
        .collect();
    for fingerprint in &mut fingerprints {
        fingerprint.observe(0, &archive_header);
    }

    // The archive, into its checksum: the header already read, then the rest.
    let mut crc = crc32_rockchip_update(0, &archive_header);
    let mut at = rkfw::ARCHIVE_HEADER_LEN as u64;
    let mut window = vec![0u8; WINDOW_BYTES];
    while at < archive.length {
        if cancel.is_canceled() {
            return Err(Error::Canceled);
        }
        let n = (archive.length - at).min(WINDOW_BYTES as u64) as usize;
        let chunk = &mut window[..n];
        reader.read(chunk).await?;
        crc = crc32_rockchip_update(crc, chunk);
        for capture in &mut captures {
            capture.observe(at, chunk);
        }
        for fingerprint in &mut fingerprints {
            fingerprint.observe(at, chunk);
        }
        at += n as u64;
        progress(Progress::Advanced {
            done_bytes: archive_range.offset + at,
            total_bytes: archive_end,
        });
    }

    let stored = u32::from_le_bytes(
        reader
            .read_vec(rkfw::ARCHIVE_CRC_LEN as u64)
            .await?
            .try_into()
            .unwrap_or_default(),
    );
    if crc != stored {
        return Err(refused(format!(
            "the archive's checksum does not hold: its {} bytes give {crc:#010x}, and the \
             archive records {stored:#010x}. The file is damaged or incomplete",
            archive.length
        )));
    }

    // The trailer, where the file has one.
    let trailer = if archive_end + rkfw::TRAILER_LEN as u64 <= file_bytes {
        reader.skip_to(archive_end, cancel).await?;
        Some(reader.read_vec(rkfw::TRAILER_LEN as u64).await?)
    } else {
        None
    };
    progress(Progress::Finished {
        done_bytes: archive_end,
    });

    // Each entry, now that the bytes it needed have gone by.
    let mut parameter = None;
    let mut images: Vec<PartitionImage> = Vec::new();
    let mut skipped = Vec::new();
    for (index, entry) in archive.entries.iter().enumerate() {
        let captured = captures
            .iter()
            .find(|capture| capture.entry == index)
            .map(|capture| capture.bytes.as_slice());
        let skip = |why| Skipped {
            name: entry.name.clone(),
            path: entry.path.clone(),
            why,
        };

        if entry.is_self() {
            skipped.push(skip("the entry marks the package itself"));
        } else if entry.name == "parameter" {
            if parameter.is_some() {
                return Err(refused(
                    "the archive carries two parameter entries. Two tables leave no way to say \
                     which one the package means"
                        .to_string(),
                ));
            }
            let block = captured.unwrap_or_default();
            parameter = Some(rkparam::text(block).map_err(|error| {
                refused(format!(
                    "its parameter entry is not an intact block: {error}"
                ))
            })?);
        } else if entry.name == "bootloader" {
            if captured.unwrap_or_default() != loader_bytes.as_slice() {
                return Err(refused(
                    "the archive's bootloader entry differs from the loader the RKFW header points \
                     at. Two loaders that disagree leave no way to say which one the package means"
                        .to_string(),
                ));
            }
        } else if entry.size == 0 {
            skipped.push(skip("the entry carries no bytes"));
        } else if entry.name == "package-file" {
            skipped.push(skip("the entry is the packing tool's own list of files"));
        } else {
            if captured.is_some_and(|first| first.starts_with(&crate::codec::sparse::MAGIC)) {
                return Err(refused(format!(
                    "partition image '{}' ({}) is an Android sparse image, which has to be \
                     expanded as it is written. pyrographer writes images raw, and does not expand \
                     one",
                    entry.name, entry.path
                )));
            }
            if images.iter().any(|image| image.name == entry.name) {
                return Err(refused(format!(
                    "two entries are named '{}', so the package carries two images for one \
                     partition",
                    entry.name
                )));
            }
            let fingerprint = fingerprints
                .iter_mut()
                .find(|fingerprint| fingerprint.entry == index)
                .map(|fingerprint| Fingerprint {
                    sums: std::mem::take(&mut fingerprint.sums),
                })
                .unwrap_or_default();
            images.push(PartitionImage {
                name: entry.name.clone(),
                path: entry.path.clone(),
                offset: archive_range.offset + entry.position,
                bytes: entry.size,
                fingerprint,
            });
        }
    }

    let parameter = parameter.ok_or_else(|| {
        refused("the archive carries no parameter entry, so it names no partitions".to_string())
    })?;
    images.sort_by_key(|image| image.offset);

    Ok(Package {
        file_bytes,
        header,
        archive,
        loader,
        id_block,
        parameter,
        images,
        skipped,
        trailer,
    })
}

/// Refuse an archive whose entries share bytes, or one that puts an entry inside the
/// archive's own header.
///
/// The write streams each partition image from the file, front to back, and cannot go
/// back for a second one over the same bytes. Found there, that would stop the write
/// with some partitions already written. Two entries packed from one file are the way
/// a tool would produce it. An entry inside the header would also be past the pass
/// before its first bytes were looked at.
fn entries_apart(entries: &[rkfw::ArchiveEntry]) -> Result<()> {
    let mut order: Vec<&rkfw::ArchiveEntry> = entries
        .iter()
        .filter(|entry| !entry.is_self() && entry.size > 0)
        .collect();
    order.sort_by_key(|entry| entry.position);
    if let Some(first) = order.first()
        && first.position < rkfw::ARCHIVE_HEADER_LEN as u64
    {
        return Err(refused(format!(
            "entry '{}' begins at byte {} of the archive, inside the archive's own {}-byte header",
            first.name,
            first.position,
            rkfw::ARCHIVE_HEADER_LEN
        )));
    }
    for pair in order.windows(2) {
        // The parse checked that each entry ends inside the archive, so neither sum
        // overflows.
        if pair[1].position < pair[0].position + pair[0].size {
            return Err(refused(format!(
                "entries '{}' and '{}' share bytes of the archive, from byte {}. pyrographer reads \
                 a package front to back, once, so it cannot write both",
                pair[0].name, pair[1].name, pair[1].position
            )));
        }
    }
    Ok(())
}

/// A loader read from a file, and where in the file it was found.
#[derive(Debug, Clone)]
pub struct FoundLoader {
    /// The loader container, parsed.
    pub loader: LoaderImage,
    /// Whether the file was a firmware package, and the loader the one inside it.
    pub in_package: bool,
}

/// Read a loader from `image`, `file_bytes` long: a loader container, or the
/// loader inside a firmware package.
///
/// A firmware package carries the loader it was built with. A caller that wants a
/// loader, to upload one or to build an ID block, can take the package itself.
/// Nobody then extracts the loader by hand. Only the package's header and its loader are
/// read, because a package is gigabytes. A file that is neither, or a container
/// larger than a loader is, is an [`Error::InvalidRequest`].
pub async fn read_loader(image: &mut dyn ImageReader, file_bytes: u64) -> Result<FoundLoader> {
    let mut reader = ForwardReader::new(image);
    let head = reader
        .read_vec(file_bytes.min(rkfw::HEADER_LEN as u64))
        .await?;

    if rkfw::identify(&head) == Some(rkfw::Container::Package) {
        let range = rkfw::parse_header(&head)?.loader;
        let end = range
            .end()
            .filter(|&end| end <= file_bytes)
            .ok_or_else(|| {
                refused(format!(
                    "the RKFW header places a {}-byte loader at byte {}, and the file ends at byte \
                 {file_bytes}",
                    range.len, range.offset
                ))
            })?;
        if range.len > MAX_LOADER_BYTES || range.offset < head.len() as u64 || end < range.offset {
            return Err(refused(format!(
                "the RKFW header places a {}-byte loader at byte {}, which is not a loader \
                 container's place or size",
                range.len, range.offset
            )));
        }
        // At most a loader's offset into the file, so nothing cancels it.
        reader.skip_to(range.offset, &Cancel::new()).await?;
        let bytes = reader.read_vec(range.len).await?;
        return Ok(FoundLoader {
            loader: rkboot::parse(&bytes)?,
            in_package: true,
        });
    }

    if file_bytes > MAX_LOADER_BYTES {
        return Err(Error::InvalidRequest(format!(
            "loader file: the file is {file_bytes} bytes, more than a loader container is, and \
             it is not a firmware package"
        )));
    }
    let mut bytes = head;
    bytes.extend(reader.read_vec(file_bytes - bytes.len() as u64).await?);
    Ok(FoundLoader {
        loader: rkboot::parse(&bytes)?,
        in_package: false,
    })
}

/// A range of the archive the pass keeps as it goes by.
struct Capture {
    /// The entry it belongs to, by index.
    entry: usize,
    /// Where it begins, counted from the start of the archive.
    start: u64,
    /// How many bytes to keep.
    len: u64,
    /// The bytes kept so far.
    bytes: Vec<u8>,
}

impl Capture {
    /// Keep whatever part of `chunk`, which begins `at` bytes into the archive, this
    /// capture covers.
    fn observe(&mut self, at: u64, chunk: &[u8]) {
        let end = self.start + self.len;
        let chunk_end = at + chunk.len() as u64;
        let from = self.start.max(at);
        let to = end.min(chunk_end);
        if from < to {
            self.bytes
                .extend_from_slice(&chunk[(from - at) as usize..(to - at) as usize]);
        }
    }
}

/// A partition image's [`Fingerprint`], built as the pass goes by.
struct Fingerprinting {
    /// The entry it belongs to, by index.
    entry: usize,
    /// Where the image begins, counted from the start of the archive.
    start: u64,
    /// How many bytes it holds.
    len: u64,
    /// The checksum of the mebibyte being read.
    crc: u32,
    /// How many bytes of that mebibyte have gone by.
    filled: u64,
    /// The checksums finished so far.
    sums: Vec<u32>,
}

impl Fingerprinting {
    /// Take whatever part of `chunk`, which begins `at` bytes into the archive, the
    /// image covers.
    fn observe(&mut self, at: u64, chunk: &[u8]) {
        let end = self.start + self.len;
        let chunk_end = at + chunk.len() as u64;
        let mut from = self.start.max(at);
        let to = end.min(chunk_end);
        while from < to {
            let take = (CHECK_BYTES - self.filled).min(to - from);
            let piece = &chunk[(from - at) as usize..(from - at + take) as usize];
            self.crc = crc32_rockchip_update(self.crc, piece);
            self.filled += take;
            from += take;
            if self.filled == CHECK_BYTES || from == end {
                self.sums.push(self.crc);
                self.crc = 0;
                self.filled = 0;
            }
        }
    }
}

/// A partition image read again for a write, each mebibyte checked against the
/// [`Fingerprint`] the plan recorded before any of it is handed on.
///
/// It reads a whole mebibyte ahead into memory, checks it, and serves the write
/// from there. A window the write asks for is therefore made only of bytes already
/// checked, whatever the backend's window size. A mebibyte that differs is
/// [`Error::ImageChanged`], naming the byte of the file where it begins.
pub struct Checked<'r, 'a> {
    reader: &'r mut ForwardReader<'a>,
    fingerprint: &'r Fingerprint,
    /// Where the image begins in the file, for the error.
    offset: u64,
    /// How many bytes the image holds.
    len: u64,
    /// How many bytes of the image have been read into `held` so far.
    read: u64,
    /// The mebibyte being served, already checked.
    held: Vec<u8>,
    /// How much of `held` has been served.
    served: usize,
}

impl<'r, 'a> Checked<'r, 'a> {
    /// Serve the `len` bytes `reader` is positioned at, which begin at byte
    /// `offset` of the file, against `fingerprint`.
    pub fn new(
        reader: &'r mut ForwardReader<'a>,
        offset: u64,
        len: u64,
        fingerprint: &'r Fingerprint,
    ) -> Self {
        Self {
            reader,
            fingerprint,
            offset,
            len,
            read: 0,
            held: Vec::new(),
            served: 0,
        }
    }

    /// Read the next mebibyte and check it.
    async fn refill(&mut self) -> Result<()> {
        let index = (self.read / CHECK_BYTES) as usize;
        let at = self.offset + self.read;
        let n = (self.len - self.read).min(CHECK_BYTES) as usize;
        if n == 0 {
            return Err(Error::Io(format!(
                "the write asked for more of the partition image at byte {} than its {} bytes",
                self.offset, self.len
            )));
        }
        self.held.resize(n, 0);
        self.reader.read(&mut self.held).await?;
        let expected = self.fingerprint.sums.get(index).copied();
        if expected != Some(crc32_rockchip_update(0, &self.held)) {
            return Err(Error::ImageChanged { offset: at });
        }
        self.read += n as u64;
        self.served = 0;
        Ok(())
    }
}

impl ImageReader for Checked<'_, '_> {
    fn read_exact<'b>(&'b mut self, buf: &'b mut [u8]) -> BoxFuture<'b, Result<()>> {
        Box::pin(async move {
            let mut filled = 0;
            while filled < buf.len() {
                if self.served == self.held.len() {
                    self.refill().await?;
                }
                let take = (buf.len() - filled).min(self.held.len() - self.served);
                buf[filled..filled + take]
                    .copy_from_slice(&self.held[self.served..self.served + take]);
                filled += take;
                self.served += take;
            }
            Ok(())
        })
    }
}

/// An [`ImageReader`] that knows how far it has read, and can move forward.
///
/// The image seam is a stream with no seek. A package is read front to back, so a
/// forward move is enough: [`skip_to`](Self::skip_to) reads and discards up to an
/// offset. It refuses to go back, because a stream cannot.
pub struct ForwardReader<'a> {
    image: &'a mut dyn ImageReader,
    at: u64,
}

impl<'a> ForwardReader<'a> {
    /// A reader at the start of `image`.
    pub fn new(image: &'a mut dyn ImageReader) -> Self {
        Self { image, at: 0 }
    }

    /// How many bytes have been read so far.
    pub fn position(&self) -> u64 {
        self.at
    }

    /// Read and discard up to `offset`.
    ///
    /// An offset behind the reader is an [`Error::InvalidRequest`]: the stream has
    /// already gone past it.
    ///
    /// It stops between windows once `cancel` is set. The bytes skipped can be a
    /// partition image of several gibibytes that the write does not lay down.
    pub async fn skip_to(&mut self, offset: u64, cancel: &Cancel) -> Result<()> {
        if offset < self.at {
            return Err(Error::InvalidRequest(format!(
                "the image is read front to back, and byte {offset} is behind byte {}, where the \
                 read has reached",
                self.at
            )));
        }
        // The gap is measured in `u64` and cut to a window before it becomes a
        // `usize`. A gap of a multiple of 4 GiB is no bytes at all in a 32-bit one.
        let window = |at: u64| (offset - at).min(WINDOW_BYTES as u64) as usize;
        let mut discard = vec![0u8; window(self.at)];
        while self.at < offset {
            if cancel.is_canceled() {
                return Err(Error::Canceled);
            }
            let n = window(self.at);
            self.read(&mut discard[..n]).await?;
        }
        Ok(())
    }

    /// Fill `buf` from the stream.
    async fn read(&mut self, buf: &mut [u8]) -> Result<()> {
        let at = self.at;
        self.image.read_exact(buf).await.map_err(|error| {
            let cause = match error {
                Error::Io(message) => message,
                other => other.to_string(),
            };
            Error::Io(format!(
                "cannot read the firmware package at byte {at}: {cause}"
            ))
        })?;
        self.at += buf.len() as u64;
        Ok(())
    }

    /// Read `len` bytes into a new buffer.
    async fn read_vec(&mut self, len: u64) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; len as usize];
        self.read(&mut buf).await?;
        Ok(buf)
    }
}

impl ImageReader for ForwardReader<'_> {
    fn read_exact<'b>(&'b mut self, buf: &'b mut [u8]) -> BoxFuture<'b, Result<()>> {
        Box::pin(async move {
            self.image.read_exact(buf).await?;
            self.at += buf.len() as u64;
            Ok(())
        })
    }
}

/// Wrap a reason as the package's refusal.
fn refused(detail: String) -> Error {
    Error::InvalidRequest(format!("firmware package: {detail}"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::image::SyncReader;
    use crate::testing::{PackageEntry as Entry, firmware_package as package};

    pub(crate) fn a_loader() -> Vec<u8> {
        crate::testing::loader_container()
    }

    pub(crate) fn a_parameter() -> Vec<u8> {
        crate::testing::sdk_parameter()
    }

    pub(crate) fn a_package() -> Vec<u8> {
        crate::testing::firmware_package_for_a_board()
    }

    /// Read `file` through the seam, as a front-end does.
    pub(crate) fn read_package(file: &[u8]) -> Result<Package> {
        let mut reader = SyncReader::new(file);
        pollster::block_on(read(
            &mut reader,
            file.len() as u64,
            &mut |_| {},
            &Cancel::new(),
        ))
    }

    /// A whole package reads back: the loader, the ID block built from it, the
    /// parameter's text, each partition image where it sits, and what is not
    /// written with the reason.
    #[test]
    fn a_package_reads_and_checks_in_one_pass() {
        let file = a_package();
        let package = read_package(&file).expect("the package is intact");

        assert_eq!(package.archive.model, "RK3576");
        assert_eq!(package.id_block.sectors(), 16);
        assert!(package.parameter.contains("TYPE: GPT"));
        let names: Vec<&str> = package.images.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["uboot", "boot"]);
        let uboot = &package.images[0];
        let at = uboot.offset as usize;
        assert!(file[at..at + 5000].iter().all(|&b| b == 0x55));
        assert_eq!(package.skipped.len(), 1);
        assert_eq!(package.skipped[0].name, "package-file");
        assert_eq!(
            package.trailer_text(),
            Some("0123456789abcdef0123456789abcdef")
        );
    }

    /// The pass's fingerprint of each image is the checksum of every mebibyte of the
    /// image's own bytes, for an image smaller than a mebibyte and for one that
    /// spans several windows and ends inside one.
    #[test]
    fn the_pass_fingerprints_each_image_by_the_mebibyte() {
        let big: Vec<u8> = (0..(CHECK_BYTES as usize * 2 + 12_345))
            .map(|i| (i * 7 % 251) as u8)
            .collect();
        let file = package(
            &a_loader(),
            &[
                Entry {
                    name: "parameter",
                    path: "parameter.txt",
                    data: a_parameter(),
                },
                Entry {
                    name: "uboot",
                    path: "Image/uboot.img",
                    data: vec![0x55; 5000],
                },
                Entry {
                    name: "boot",
                    path: "Image/boot.img",
                    data: big.clone(),
                },
            ],
        );
        let read = read_package(&file).expect("the package is intact");
        let uboot = &read.images[0];
        assert_eq!(uboot.fingerprint, Fingerprint::of(&[0x55; 5000]));
        let boot = &read.images[1];
        assert_eq!(boot.fingerprint.sums.len(), 3);
        assert_eq!(boot.fingerprint, Fingerprint::of(&big));
    }

    /// The checked reader serves an image whose bytes match its fingerprint, in
    /// whatever sizes the write asks for, and refuses one whose bytes do not before
    /// handing on any byte of the mebibyte that differs.
    #[test]
    fn the_checked_reader_refuses_a_mebibyte_that_differs() {
        let image: Vec<u8> = (0..(CHECK_BYTES as usize + 100))
            .map(|i| (i % 253) as u8)
            .collect();
        let fingerprint = Fingerprint::of(&image);

        let mut file = vec![0u8; 10];
        file.extend_from_slice(&image);
        let mut source = SyncReader::new(file.as_slice());
        let mut reader = ForwardReader::new(&mut source);
        pollster::block_on(reader.skip_to(10, &Cancel::new())).expect("skips");
        let mut checked = Checked::new(&mut reader, 10, image.len() as u64, &fingerprint);
        let mut served = vec![0u8; image.len()];
        for piece in served.chunks_mut(300_000) {
            pollster::block_on(checked.read_exact(piece)).expect("the bytes match");
        }
        assert_eq!(served, image);

        let mut changed = file.clone();
        changed[10 + CHECK_BYTES as usize + 3] ^= 1;
        let mut source = SyncReader::new(changed.as_slice());
        let mut reader = ForwardReader::new(&mut source);
        pollster::block_on(reader.skip_to(10, &Cancel::new())).expect("skips");
        let mut checked = Checked::new(&mut reader, 10, image.len() as u64, &fingerprint);
        let mut first = vec![0u8; CHECK_BYTES as usize];
        pollster::block_on(checked.read_exact(&mut first)).expect("the first mebibyte matches");
        let mut rest = vec![0u8; 1];
        let error = pollster::block_on(checked.read_exact(&mut rest)).expect_err("changed");
        assert!(
            matches!(error, Error::ImageChanged { offset } if offset == 10 + CHECK_BYTES),
            "{error}"
        );
        assert_eq!(rest, [0], "no byte of the changed mebibyte was handed on");
    }

    /// One flipped byte anywhere in the archive fails its checksum, and the
    /// package is refused before anything is planned.
    #[test]
    fn a_damaged_archive_fails_its_checksum() {
        let mut file = a_package();
        let header = rkfw::parse_header(&file).expect("package");
        let inside = (header.archive.offset + 2048 + 100) as usize;
        file[inside] ^= 1;
        let err = read_package(&file).expect_err("damaged");
        assert!(err.to_string().contains("checksum does not hold"), "{err}");
    }

    /// A file cut short is refused as incomplete, not read past its end.
    #[test]
    fn a_truncated_package_is_refused() {
        let file = a_package();
        let err = read_package(&file[..file.len() - 100]).expect_err("truncated");
        assert!(err.to_string().contains("incomplete"), "{err}");
    }

    /// A `bootloader` entry that differs from the RKFW loader is refused.
    #[test]
    fn two_loaders_that_disagree_are_refused() {
        let loader = a_loader();
        let mut other = loader.clone();
        let last = other.len() - 1;
        other[last] ^= 1;
        let file = package(
            &loader,
            &[
                Entry {
                    name: "parameter",
                    path: "p",
                    data: a_parameter(),
                },
                Entry {
                    name: "bootloader",
                    path: "b",
                    data: other,
                },
            ],
        );
        let err = read_package(&file).expect_err("two loaders");
        assert!(
            err.to_string().contains("bootloader entry differs"),
            "{err}"
        );
    }

    /// An Android sparse image is refused by name rather than written raw.
    #[test]
    fn a_sparse_image_is_refused() {
        let mut sparse = vec![0u8; 100];
        sparse[..4].copy_from_slice(&crate::codec::sparse::MAGIC);
        let file = package(
            &a_loader(),
            &[
                Entry {
                    name: "parameter",
                    path: "p",
                    data: a_parameter(),
                },
                Entry {
                    name: "super",
                    path: "Image/super.img",
                    data: sparse,
                },
            ],
        );
        let err = read_package(&file).expect_err("sparse");
        assert!(err.to_string().contains("sparse"), "{err}");
    }

    /// A package with no parameter names no partitions.
    #[test]
    fn a_package_without_a_parameter_is_refused() {
        let file = package(
            &a_loader(),
            &[Entry {
                name: "boot",
                path: "b",
                data: vec![1; 10],
            }],
        );
        let err = read_package(&file).expect_err("no parameter");
        assert!(err.to_string().contains("no parameter"), "{err}");
    }

    /// Entries that share bytes, or that begin inside the archive's header, are
    /// refused. The write reads the file once, forward, so it could not lay down both.
    #[test]
    fn entries_that_share_bytes_are_refused() {
        let entry = |name: &str, path: &str, position, size| rkfw::ArchiveEntry {
            name: name.to_string(),
            path: path.to_string(),
            nand_size: 0,
            position,
            nand_address: 0,
            padded_size: 0,
            size,
        };
        let header = rkfw::ARCHIVE_HEADER_LEN as u64;
        let apart = [
            entry("boot", "Image/boot.img", header + 100, 50),
            entry("uboot", "Image/uboot.img", header, 100),
            entry("self", "SELF", 0, 9999),
            entry("empty", "Image/empty", 0, 0),
        ];
        assert!(entries_apart(&apart).is_ok(), "they abut, in either order");

        let shared = [
            entry("boot_a", "Image/boot.img", header, 100),
            entry("boot_b", "Image/boot.img", header, 100),
        ];
        let why = entries_apart(&shared)
            .expect_err("one file, twice")
            .to_string();
        assert!(why.contains("'boot_a' and 'boot_b' share bytes"), "{why}");

        let inside = [entry("boot", "Image/boot.img", header - 1, 10)];
        let why = entries_apart(&inside)
            .expect_err("in the header")
            .to_string();
        assert!(why.contains("inside the archive's own"), "{why}");
    }

    /// A package with two parameters leaves no way to say which table it means.
    #[test]
    fn a_package_with_two_parameters_is_refused() {
        let entry = |data| Entry {
            name: "parameter",
            path: "Image/parameter.txt",
            data,
        };
        let loader = a_loader();
        let file = package(&loader, &[entry(a_parameter()), entry(a_parameter())]);
        let why = read_package(&file).expect_err("two tables").to_string();
        assert!(why.contains("two parameter entries"), "{why}");
    }

    /// A long skip stops between windows once canceled.
    #[test]
    fn a_canceled_skip_stops() {
        let file = vec![0u8; 64];
        let cancel = Cancel::new();
        cancel.cancel();
        let mut source = SyncReader::new(file.as_slice());
        let mut reader = ForwardReader::new(&mut source);
        let outcome = pollster::block_on(reader.skip_to(10, &cancel));
        assert!(matches!(outcome, Err(Error::Canceled)), "{outcome:?}");
        assert_eq!(reader.position(), 0);
    }

    /// The pass stops between windows once canceled.
    #[test]
    fn a_canceled_read_stops() {
        let file = a_package();
        let cancel = Cancel::new();
        cancel.cancel();
        let mut reader = SyncReader::new(file.as_slice());
        let outcome =
            pollster::block_on(read(&mut reader, file.len() as u64, &mut |_| {}, &cancel));
        assert!(matches!(outcome, Err(Error::Canceled)), "{outcome:?}");
    }

    /// The layout is the parameter's, with true LBAs, the growing partition ending
    /// at the GPT's last usable sector, and rootfs's GUID pinned.
    #[test]
    fn the_layout_is_the_parameters_gpt() {
        let package = read_package(&a_package()).expect("intact");
        let flash_sectors = 0x10_0000;
        let layout = package.layout(flash_sectors).expect("a GPT parameter");

        let parts: Vec<(&str, u64, u64)> = layout
            .partitions
            .iter()
            .map(|p| (p.name.as_str(), p.first_lba, p.sectors))
            .collect();
        let rootfs_end = flash_sectors - 34 + 1;
        assert_eq!(
            parts,
            [
                ("uboot", 0x4000, 0x2000),
                ("boot", 0x6000, 0x10000),
                ("rootfs", 0x16000, rootfs_end - 0x16000),
            ]
        );
        assert_eq!(
            layout.partitions[2].unique_guid.as_deref(),
            Some("614e0000-0000-4b53-8000-1d28000054a9")
        );
        assert_eq!(layout.partitions[0].unique_guid, None);
    }

    /// A parameter without `TYPE: GPT` is the legacy kind, refused by name.
    #[test]
    fn a_legacy_parameter_is_refused() {
        let mut package = read_package(&a_package()).expect("intact");
        package.parameter = package.parameter.replace("TYPE: GPT\n", "");
        let err = package.layout(0x10_0000).expect_err("legacy");
        assert!(err.to_string().contains("TYPE: GPT"), "{err}");
    }

    /// A `uuid:` line naming no partition is refused rather than dropped.
    #[test]
    fn a_guid_pinned_for_no_partition_is_refused() {
        let mut package = read_package(&a_package()).expect("intact");
        package.parameter = package.parameter.replace("uuid:rootfs", "uuid:system");
        let err = package.layout(0x10_0000).expect_err("no such partition");
        assert!(err.to_string().contains("'system'"), "{err}");
    }

    /// The forward reader moves forward and refuses to go back.
    #[test]
    fn the_forward_reader_skips_forward_only() {
        let bytes: Vec<u8> = (0..=255).collect();
        let mut source = SyncReader::new(bytes.as_slice());
        let mut reader = ForwardReader::new(&mut source);
        pollster::block_on(reader.skip_to(100, &Cancel::new())).expect("forward");
        let mut one = [0u8; 1];
        pollster::block_on(reader.read_exact(&mut one)).expect("reads");
        assert_eq!(one[0], 100);
        assert_eq!(reader.position(), 101);
        assert!(pollster::block_on(reader.skip_to(50, &Cancel::new())).is_err());
    }

    /// A loader comes out of a bare container, and out of a package, the same; a
    /// file that is neither is refused.
    #[test]
    fn a_loader_is_read_from_a_container_or_from_inside_a_package() {
        let read = |file: &[u8]| {
            let mut reader = SyncReader::new(file);
            pollster::block_on(read_loader(&mut reader, file.len() as u64))
        };
        let container = a_loader();
        let bare = read(&container).expect("a container");
        assert!(!bare.in_package);
        let packaged = read(&a_package()).expect("a package");
        assert!(packaged.in_package);
        assert_eq!(
            bare.loader.flash_stages.len(),
            packaged.loader.flash_stages.len()
        );
        assert_eq!(
            bare.loader.flash_stages[0].data,
            packaged.loader.flash_stages[0].data
        );
        assert!(read(b"neither a loader nor a package").is_err());
    }
}
