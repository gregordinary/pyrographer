//! The Android sparse image: a disk image with its runs of filler left out.
//!
//! A sparse image is a 28-byte file header, then chunks. Each chunk is a 12-byte
//! header and its data, and covers a run of blocks of the expanded image.
//! **\[DOC\]** AOSP `system/core/libsparse/sparse_format.h`.
//!
//! | Chunk | Type | Data after the header |
//! |---|---|---|
//! | Raw | `0xCAC1` | The blocks themselves |
//! | Fill | `0xCAC2` | Four bytes, repeated to fill every block |
//! | Don't care | `0xCAC3` | Nothing: the blocks are left as they are |
//! | CRC-32 | `0xCAC4` | Four bytes: a checksum of the data so far, covering no blocks |
//!
//! A fastboot device takes a sparse image whole and expands it as it writes. An
//! image larger than one download goes as several smaller sparse images, each
//! covering part of the blocks and skipping the rest. [`split_raw`] and
//! [`split_sparse`] plan those parts. [`SparseIndex::runs`] describes the expanded
//! image, for a writer that has to lay the blocks down itself.
//!
//! The module moves no bytes. A plan here names ranges of the source file, and the
//! caller reads them. The chunk headers are read by the caller too, one at a time,
//! and handed to [`SparseIndex::push`].

use crate::{Error, Result};

/// The four bytes a sparse image begins with: its magic, `0xED26FF3A`, stored
/// little-endian.
pub const MAGIC: [u8; 4] = [0x3a, 0xff, 0x26, 0xed];

/// The length of the file header this module writes, and the least it reads.
pub const FILE_HEADER_LEN: usize = 28;

/// The length of a chunk header this module writes, and the least it reads.
pub const CHUNK_HEADER_LEN: usize = 12;

/// The block size a raw image is split in. AOSP's host uses 4096
/// **\[COMMUNITY\]**, and every eMMC and UFS block size divides it.
pub const RAW_SPLIT_BLOCK_SIZE: u32 = 4096;

/// The most chunks an image is indexed with: 1,048,576.
///
/// Every chunk is held in memory while a plan is made, and a crafted header can
/// declare billions of empty ones. At this limit the index is about 24 MiB. It is
/// a judgment rather than a bound measured on real images **\[WEAK\]**.
pub const MAX_CHUNKS: u32 = 1 << 20;

/// A raw chunk's type.
const CHUNK_RAW: u16 = 0xcac1;
/// A fill chunk's type.
const CHUNK_FILL: u16 = 0xcac2;
/// A don't-care chunk's type.
const CHUNK_DONT_CARE: u16 = 0xcac3;
/// A CRC-32 chunk's type.
const CHUNK_CRC32: u16 = 0xcac4;

/// Whether `bytes` begin like a sparse image.
pub fn is_sparse(bytes: &[u8]) -> bool {
    bytes.starts_with(&MAGIC)
}

/// A sparse image's file header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// The size of one block, in bytes. A multiple of four.
    pub block_size: u32,
    /// How many blocks the expanded image holds.
    pub total_blocks: u32,
    /// How many chunks follow.
    pub total_chunks: u32,
    /// The length of this header in the file, which a later minor version can
    /// grow.
    pub header_len: u16,
    /// The length of each chunk header in the file.
    pub chunk_header_len: u16,
}

impl Header {
    /// Parse a file header, or `None` for bytes that are not a sparse image.
    ///
    /// Bytes that begin with the magic and then break the format are an error, not
    /// `None`. A sparse image that is damaged is not a raw image, and writing it
    /// raw would put its chunk headers on the flash.
    ///
    /// A major version above 1 is refused. A higher minor version is read, as the
    /// format allows **\[DOC\]**.
    pub fn parse(bytes: &[u8]) -> Result<Option<Header>> {
        if !is_sparse(bytes) {
            return Ok(None);
        }
        if bytes.len() < FILE_HEADER_LEN {
            return Err(damaged(format!(
                "its header is {} bytes, and a sparse header is {FILE_HEADER_LEN}",
                bytes.len()
            )));
        }
        let major = u16_at(bytes, 4);
        if major != 1 {
            return Err(damaged(format!(
                "it is format version {major}, and only version 1 is read"
            )));
        }
        let header_len = u16_at(bytes, 8);
        let chunk_header_len = u16_at(bytes, 10);
        let block_size = u32_at(bytes, 12);
        if usize::from(header_len) < FILE_HEADER_LEN
            || usize::from(chunk_header_len) < CHUNK_HEADER_LEN
        {
            return Err(damaged(format!(
                "it declares a {header_len}-byte header and {chunk_header_len}-byte chunk \
                 headers, shorter than the format's"
            )));
        }
        if block_size == 0 || !block_size.is_multiple_of(4) {
            return Err(damaged(format!(
                "its block size is {block_size}, which is not a positive multiple of four"
            )));
        }
        Ok(Some(Header {
            block_size,
            total_blocks: u32_at(bytes, 16),
            total_chunks: u32_at(bytes, 20),
            header_len,
            chunk_header_len,
        }))
    }

    /// The size of the expanded image, in bytes.
    pub fn expanded_len(&self) -> u64 {
        u64::from(self.block_size) * u64::from(self.total_blocks)
    }

    /// Lay out a file header of the length this module writes, with no checksum.
    fn bytes(block_size: u32, total_blocks: u32, total_chunks: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(FILE_HEADER_LEN);
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(FILE_HEADER_LEN as u16).to_le_bytes());
        out.extend_from_slice(&(CHUNK_HEADER_LEN as u16).to_le_bytes());
        out.extend_from_slice(&block_size.to_le_bytes());
        out.extend_from_slice(&total_blocks.to_le_bytes());
        out.extend_from_slice(&total_chunks.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out
    }
}

/// What one chunk holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkKind {
    /// The blocks themselves follow the header.
    Raw,
    /// Four bytes follow, repeated to fill every block.
    Fill([u8; 4]),
    /// Nothing follows, and the blocks are left as they are.
    DontCare,
    /// Four bytes of checksum follow, covering no blocks.
    Crc32,
}

/// One chunk, as its header describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk {
    /// What the chunk holds.
    pub kind: ChunkKind,
    /// How many blocks of the expanded image it covers.
    pub blocks: u32,
    /// Where its data begins in the file.
    pub data_offset: u64,
}

impl Chunk {
    /// The length of the chunk's data in the file.
    pub fn data_len(&self, block_size: u32) -> u64 {
        match self.kind {
            ChunkKind::Raw => u64::from(self.blocks) * u64::from(block_size),
            ChunkKind::Fill(_) | ChunkKind::Crc32 => 4,
            ChunkKind::DontCare => 0,
        }
    }
}

/// A sparse image's header and every chunk in it, with where each lies in the
/// file.
///
/// It is built by reading the file header, then each chunk header in turn. A
/// caller reads the first chunk header at [`next_offset`](Self::next_offset) and
/// hands it to [`push`](Self::push), which checks it and says where the next one
/// lies. Raw data is never read here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SparseIndex {
    header: Header,
    chunks: Vec<Chunk>,
    next_offset: u64,
    blocks_seen: u64,
    file_len: u64,
}

impl SparseIndex {
    /// Start an index for a file of `file_len` bytes with this header.
    ///
    /// The chunk count is checked before any chunk is read. A header declaring more
    /// chunks than [`MAX_CHUNKS`] is refused. So is one declaring more chunk headers
    /// than the file has bytes to hold.
    pub fn new(header: Header, file_len: u64) -> Result<Self> {
        if header.total_chunks > MAX_CHUNKS {
            return Err(damaged(format!(
                "it declares {} chunks, more than the {MAX_CHUNKS} pyrographer indexes",
                header.total_chunks
            )));
        }
        let room = file_len.saturating_sub(u64::from(header.header_len));
        let headers = u64::from(header.total_chunks) * u64::from(header.chunk_header_len);
        if headers > room {
            return Err(damaged(format!(
                "it declares {} chunks, and its {file_len} bytes cannot hold their headers",
                header.total_chunks
            )));
        }
        Ok(Self {
            header,
            chunks: Vec::new(),
            next_offset: u64::from(header.header_len),
            blocks_seen: 0,
            file_len,
        })
    }

    /// The image's file header.
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// The chunks read so far, in file order.
    pub fn chunks(&self) -> &[Chunk] {
        &self.chunks
    }

    /// Where the next chunk header lies, or `None` once every chunk is read.
    pub fn next_offset(&self) -> Option<u64> {
        (self.chunks.len() < self.header.total_chunks as usize).then_some(self.next_offset)
    }

    /// How many bytes of chunk header to read at [`next_offset`](Self::next_offset).
    /// A fill or CRC-32 chunk's four data bytes are read with it.
    pub fn chunk_read_len(&self) -> usize {
        usize::from(self.header.chunk_header_len) + 4
    }

    /// Check one chunk header, read at [`next_offset`](Self::next_offset), and
    /// add it.
    ///
    /// `bytes` holds the chunk header and at least the four bytes after it, or as
    /// many as the file has. Three things are each an error:
    ///
    /// - A header whose length disagrees with its type
    /// - A chunk running past the end of the file
    /// - Chunks covering more blocks than the image holds
    pub fn push(&mut self, bytes: &[u8]) -> Result<()> {
        let header_len = usize::from(self.header.chunk_header_len);
        if bytes.len() < header_len {
            return Err(damaged(format!(
                "chunk {} is cut short by the end of the file",
                self.chunks.len()
            )));
        }
        let kind = u16_at(bytes, 0);
        let blocks = u32_at(bytes, 4);
        let total_len = u64::from(u32_at(bytes, 8));
        let past_the_end = || {
            damaged(format!(
                "chunk {} runs past the end of the {}-byte file",
                self.chunks.len(),
                self.file_len
            ))
        };
        let data_offset = self
            .next_offset
            .checked_add(header_len as u64)
            .ok_or_else(past_the_end)?;

        let kind = match kind {
            CHUNK_RAW => ChunkKind::Raw,
            CHUNK_FILL => {
                let pattern = bytes.get(header_len..header_len + 4).ok_or_else(|| {
                    damaged(format!(
                        "fill chunk {} is cut short by the end of the file",
                        self.chunks.len()
                    ))
                })?;
                ChunkKind::Fill([pattern[0], pattern[1], pattern[2], pattern[3]])
            }
            CHUNK_DONT_CARE => ChunkKind::DontCare,
            CHUNK_CRC32 => ChunkKind::Crc32,
            other => {
                return Err(damaged(format!(
                    "chunk {} has type {other:#06x}, which the format does not define",
                    self.chunks.len()
                )));
            }
        };
        let chunk = Chunk {
            kind,
            blocks,
            data_offset,
        };
        let expected = header_len as u64 + chunk.data_len(self.header.block_size);
        if total_len != expected {
            return Err(damaged(format!(
                "chunk {} says it is {total_len} bytes long, and its type and size make it \
                 {expected}",
                self.chunks.len()
            )));
        }
        let end = self
            .next_offset
            .checked_add(total_len)
            .ok_or_else(past_the_end)?;
        if end > self.file_len {
            return Err(damaged(format!(
                "chunk {} runs to byte {end}, past the end of the {}-byte file",
                self.chunks.len(),
                self.file_len
            )));
        }
        if kind != ChunkKind::Crc32 {
            self.blocks_seen = self.blocks_seen.saturating_add(u64::from(blocks));
        }
        if self.blocks_seen > u64::from(self.header.total_blocks) {
            return Err(damaged(format!(
                "its chunks cover more than the {} blocks its header declares",
                self.header.total_blocks
            )));
        }
        self.chunks.push(chunk);
        self.next_offset = end;
        Ok(())
    }

    /// Check that every chunk is read and that together they cover the image.
    pub fn finish(&self) -> Result<()> {
        if self.next_offset().is_some() {
            return Err(damaged(format!(
                "{} of its {} chunks were read",
                self.chunks.len(),
                self.header.total_chunks
            )));
        }
        if self.blocks_seen != u64::from(self.header.total_blocks) {
            return Err(damaged(format!(
                "its chunks cover {} blocks, and its header declares {}",
                self.blocks_seen, self.header.total_blocks
            )));
        }
        Ok(())
    }

    /// The expanded image, as runs of bytes in order.
    ///
    /// A don't-care run is zeros here. A fastboot device leaves those blocks as
    /// they are. A writer that lays the image down itself has no "as they are" to
    /// keep, so it writes zeros. `simg2img` leaves a hole that reads as zeros the
    /// same way **\[COMMUNITY\]**.
    pub fn runs(&self) -> Vec<Run> {
        let block_size = u64::from(self.header.block_size);
        self.chunks
            .iter()
            .filter_map(|chunk| {
                let len = u64::from(chunk.blocks) * block_size;
                match chunk.kind {
                    ChunkKind::Raw => Some(Run::Source {
                        offset: chunk.data_offset,
                        len,
                    }),
                    ChunkKind::Fill(pattern) => Some(Run::Fill { pattern, len }),
                    ChunkKind::DontCare => Some(Run::Zeros(len)),
                    ChunkKind::Crc32 => None,
                }
            })
            .collect()
    }
}

/// A run of the expanded image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Run {
    /// Bytes of the source file, read as they are.
    Source {
        /// Where the run begins in the file.
        offset: u64,
        /// How many bytes it is.
        len: u64,
    },
    /// Four bytes repeated.
    Fill {
        /// The four bytes.
        pattern: [u8; 4],
        /// How many bytes it is.
        len: u64,
    },
    /// Zeros.
    Zeros(u64),
}

/// One part of a download: bytes this module laid out, or a range of the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    /// Bytes this module laid out: a header, or a chunk header.
    Bytes(Vec<u8>),
    /// A range of the source file, sent as it is.
    Source {
        /// Where the range begins in the file.
        offset: u64,
        /// How many bytes it is.
        len: u64,
    },
    /// Zeros, padding a raw image's last block.
    Zeros(u64),
}

impl Piece {
    /// How many bytes the piece sends.
    pub fn len(&self) -> u64 {
        match self {
            Piece::Bytes(bytes) => bytes.len() as u64,
            Piece::Source { len, .. } | Piece::Zeros(len) => *len,
        }
    }

    /// Whether the piece sends nothing.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One download: a sparse image covering part of the blocks, and the bytes of the
/// image it carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Split {
    /// What to send, in order.
    pub pieces: Vec<Piece>,
    /// How many bytes of the source this split carries, for progress.
    pub source_bytes: u64,
}

impl Split {
    /// How many bytes the download sends, saturating at the largest a `u64`
    /// holds.
    pub fn len(&self) -> u64 {
        self.pieces
            .iter()
            .fold(0u64, |sum, piece| sum.saturating_add(piece.len()))
    }

    /// Whether the download sends nothing.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The overhead of one split beyond its raw data: a file header, a leading
/// don't-care, and a trailing one.
const SPLIT_OVERHEAD: u64 = (FILE_HEADER_LEN + 2 * CHUNK_HEADER_LEN) as u64;

/// Plan a raw image of `len` bytes as sparse images of at most `limit` bytes each.
///
/// Each split covers the whole image's blocks. A don't-care run reaches its
/// window, a raw chunk carries the window, and a don't-care run follows it. The device writes
/// the window and leaves the rest. A last block the image does not fill is padded
/// with zeros, as a sparse image has whole blocks only **\[COMMUNITY\]**.
pub fn split_raw(len: u64, block_size: u32, limit: u64) -> Result<Vec<Split>> {
    if len == 0 {
        return Err(Error::InvalidRequest(
            "an empty image has nothing to send".to_string(),
        ));
    }
    if block_size == 0 {
        return Err(Error::InvalidRequest(
            "a sparse block of no bytes cannot carry an image".to_string(),
        ));
    }
    let block = u64::from(block_size);
    let total_blocks = u32::try_from(len.div_ceil(block)).map_err(|_| {
        Error::InvalidRequest(format!(
            "an image of {len} bytes is more blocks of {block_size} than a sparse image counts"
        ))
    })?;
    let per_split = limit.saturating_sub(SPLIT_OVERHEAD + CHUNK_HEADER_LEN as u64) / block;
    if per_split == 0 {
        return Err(too_small(limit, block_size));
    }

    let mut splits = Vec::new();
    let mut start = 0u64;
    while start < u64::from(total_blocks) {
        let count = per_split.min(u64::from(total_blocks) - start);
        let after = u64::from(total_blocks) - start - count;
        let source_offset = start * block;
        let source_len = (count * block).min(len - source_offset);

        let mut chunks = Vec::new();
        if start > 0 {
            chunks.push(chunk_header(CHUNK_DONT_CARE, start as u32, 0));
        }
        chunks.push(chunk_header(CHUNK_RAW, count as u32, count * block));
        let mut pieces = vec![Piece::Bytes(Vec::new())];
        pieces.extend(chunks.drain(..).map(Piece::Bytes));
        pieces.push(Piece::Source {
            offset: source_offset,
            len: source_len,
        });
        if source_len < count * block {
            pieces.push(Piece::Zeros(count * block - source_len));
        }
        let mut total_chunks = if start > 0 { 2 } else { 1 };
        if after > 0 {
            pieces.push(Piece::Bytes(chunk_header(CHUNK_DONT_CARE, after as u32, 0)));
            total_chunks += 1;
        }
        pieces[0] = Piece::Bytes(Header::bytes(block_size, total_blocks, total_chunks));
        splits.push(Split {
            pieces,
            source_bytes: source_len,
        });
        start += count;
    }
    Ok(splits)
}

/// Plan a sparse image as sparse images of at most `limit` bytes each.
///
/// The chunks are kept in order. A split ends where the next chunk will not fit.
/// A raw chunk too large for the space left is cut at a block boundary, and its
/// rest begins the next split. Each split skips the blocks before its first
/// chunk and after its last with don't-care runs, so every split covers the whole
/// image. CRC-32 chunks are left out, because each checks the data before it, and
/// a split has only part of that data.
pub fn split_sparse(index: &SparseIndex, limit: u64) -> Result<Vec<Split>> {
    index.finish()?;
    let header = *index.header();
    let block = u64::from(header.block_size);
    let total_blocks = u64::from(header.total_blocks);
    if limit < SPLIT_OVERHEAD + CHUNK_HEADER_LEN as u64 + block {
        return Err(too_small(limit, header.block_size));
    }

    // Every chunk that covers blocks, with the block it starts at.
    let mut queue: Vec<(u64, Chunk)> = Vec::new();
    let mut at = 0u64;
    for chunk in index.chunks() {
        if chunk.kind == ChunkKind::Crc32 {
            continue;
        }
        queue.push((at, *chunk));
        at += u64::from(chunk.blocks);
    }

    let mut splits = Vec::new();
    let mut next = 0usize;
    // A raw chunk cut by the last split: its first block, and blocks left.
    let mut carried: Option<(u64, Chunk)> = None;
    while next < queue.len() || carried.is_some() {
        let first_block = carried.map_or_else(|| queue[next].0, |(start, _)| start);
        let mut body: Vec<Piece> = Vec::new();
        let mut chunks = 0u32;
        let mut size = SPLIT_OVERHEAD;
        let mut source_bytes = 0u64;
        let mut end_block = first_block;
        if first_block > 0 {
            body.push(Piece::Bytes(chunk_header(
                CHUNK_DONT_CARE,
                first_block as u32,
                0,
            )));
            chunks += 1;
        }

        loop {
            let (start, chunk) = match carried.take() {
                Some(cut) => cut,
                None if next < queue.len() => {
                    next += 1;
                    queue[next - 1]
                }
                None => break,
            };
            let room = limit - size;
            let whole = CHUNK_HEADER_LEN as u64 + chunk.data_len(header.block_size);
            if whole <= room {
                body.extend(chunk_pieces(&chunk, chunk.blocks, chunk.data_offset, block));
                size += whole;
                chunks += 1;
                if chunk.kind == ChunkKind::Raw {
                    source_bytes += u64::from(chunk.blocks) * block;
                }
                end_block = start + u64::from(chunk.blocks);
                continue;
            }
            // Only a raw chunk is large enough not to fit, and it can be cut.
            let fits = room.saturating_sub(CHUNK_HEADER_LEN as u64) / block;
            if chunk.kind == ChunkKind::Raw && fits > 0 {
                let taken = fits as u32;
                body.extend(chunk_pieces(&chunk, taken, chunk.data_offset, block));
                chunks += 1;
                source_bytes += u64::from(taken) * block;
                end_block = start + u64::from(taken);
                carried = Some((
                    end_block,
                    Chunk {
                        kind: ChunkKind::Raw,
                        blocks: chunk.blocks - taken,
                        data_offset: chunk.data_offset + u64::from(taken) * block,
                    },
                ));
            } else {
                carried = Some((start, chunk));
            }
            break;
        }

        if end_block < total_blocks {
            body.push(Piece::Bytes(chunk_header(
                CHUNK_DONT_CARE,
                (total_blocks - end_block) as u32,
                0,
            )));
            chunks += 1;
        }
        let mut pieces = vec![Piece::Bytes(Header::bytes(
            header.block_size,
            header.total_blocks,
            chunks,
        ))];
        pieces.extend(body);
        splits.push(Split {
            pieces,
            source_bytes,
        });
    }
    Ok(splits)
}

/// The pieces that send `blocks` blocks of one chunk, its data beginning at
/// `data_offset`.
fn chunk_pieces(chunk: &Chunk, blocks: u32, data_offset: u64, block: u64) -> Vec<Piece> {
    match chunk.kind {
        ChunkKind::Raw => {
            let len = u64::from(blocks) * block;
            vec![
                Piece::Bytes(chunk_header(CHUNK_RAW, blocks, len)),
                Piece::Source {
                    offset: data_offset,
                    len,
                },
            ]
        }
        ChunkKind::Fill(pattern) => {
            let mut bytes = chunk_header(CHUNK_FILL, blocks, 4);
            bytes.extend_from_slice(&pattern);
            vec![Piece::Bytes(bytes)]
        }
        ChunkKind::DontCare => vec![Piece::Bytes(chunk_header(CHUNK_DONT_CARE, blocks, 0))],
        ChunkKind::Crc32 => Vec::new(),
    }
}

/// Lay out a chunk header for `blocks` blocks and `data_len` bytes of data.
fn chunk_header(kind: u16, blocks: u32, data_len: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(CHUNK_HEADER_LEN);
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&blocks.to_le_bytes());
    out.extend_from_slice(&((CHUNK_HEADER_LEN as u64 + data_len) as u32).to_le_bytes());
    out
}

/// A download limit too small to carry even one block.
fn too_small(limit: u64, block_size: u32) -> Error {
    Error::InvalidRequest(format!(
        "a download of at most {limit} bytes cannot carry one {block_size}-byte block with its \
         sparse headers"
    ))
}

/// A sparse image that breaks its own format.
fn damaged(detail: String) -> Error {
    Error::InvalidRequest(format!("this sparse image is damaged: {detail}"))
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small sparse image built chunk by chunk, so the tests read real bytes.
    struct Built {
        bytes: Vec<u8>,
    }

    fn build(block_size: u32, chunks: &[(u16, u32, Vec<u8>)]) -> Built {
        let total_blocks: u32 = chunks
            .iter()
            .filter(|(kind, _, _)| *kind != CHUNK_CRC32)
            .map(|(_, blocks, _)| blocks)
            .sum();
        let mut bytes = Header::bytes(block_size, total_blocks, chunks.len() as u32);
        for (kind, blocks, data) in chunks {
            bytes.extend(chunk_header(*kind, *blocks, data.len() as u64));
            bytes.extend(data);
        }
        Built { bytes }
    }

    /// Index an image the way a caller does: the header, then each chunk header
    /// at the offset the index names.
    fn index(bytes: &[u8]) -> Result<SparseIndex> {
        let header = Header::parse(bytes)?.expect("a sparse image");
        let mut index = SparseIndex::new(header, bytes.len() as u64)?;
        while let Some(at) = index.next_offset() {
            let at = at as usize;
            let end = (at + index.chunk_read_len()).min(bytes.len());
            index.push(&bytes[at..end])?;
        }
        index.finish()?;
        Ok(index)
    }

    /// Expand an image by following its runs.
    fn expand(bytes: &[u8], index: &SparseIndex) -> Vec<u8> {
        let mut out = Vec::new();
        for run in index.runs() {
            match run {
                Run::Source { offset, len } => {
                    out.extend_from_slice(&bytes[offset as usize..(offset + len) as usize])
                }
                Run::Fill { pattern, len } => out.extend(pattern.iter().cycle().take(len as usize)),
                Run::Zeros(len) => out.extend(std::iter::repeat_n(0u8, len as usize)),
            }
        }
        out
    }

    /// Send a split's pieces against the source, as a driver would.
    fn sent(source: &[u8], split: &Split) -> Vec<u8> {
        let mut out = Vec::new();
        for piece in &split.pieces {
            match piece {
                Piece::Bytes(bytes) => out.extend_from_slice(bytes),
                Piece::Source { offset, len } => {
                    out.extend_from_slice(&source[*offset as usize..(*offset + *len) as usize])
                }
                Piece::Zeros(len) => out.extend(std::iter::repeat_n(0u8, *len as usize)),
            }
        }
        out
    }

    /// Lay a split down the way a device does: raw and fill blocks written, and
    /// don't-care blocks left as the target already held them.
    fn apply(target: &mut [u8], download: &[u8]) {
        let index = index(download).expect("a split is a valid sparse image");
        let block = index.header().block_size as usize;
        let mut at = 0usize;
        for chunk in index.chunks() {
            let len = chunk.blocks as usize * block;
            match chunk.kind {
                ChunkKind::Raw => {
                    let from = chunk.data_offset as usize;
                    target[at..at + len].copy_from_slice(&download[from..from + len]);
                }
                ChunkKind::Fill(pattern) => {
                    for (i, byte) in target[at..at + len].iter_mut().enumerate() {
                        *byte = pattern[i % 4];
                    }
                }
                ChunkKind::DontCare | ChunkKind::Crc32 => {}
            }
            if chunk.kind != ChunkKind::Crc32 {
                at += len;
            }
        }
    }

    fn sample() -> Built {
        build(
            8,
            &[
                (CHUNK_RAW, 2, (1..=16).collect()),
                (CHUNK_FILL, 3, vec![0xde, 0xad, 0xbe, 0xef]),
                (CHUNK_CRC32, 0, vec![0, 0, 0, 0]),
                (CHUNK_DONT_CARE, 1, vec![]),
                (CHUNK_RAW, 4, (100..132).collect()),
            ],
        )
    }

    #[test]
    fn a_raw_image_is_not_sparse() {
        assert_eq!(Header::parse(b"ANDROID!....").unwrap(), None);
        assert_eq!(Header::parse(&[]).unwrap(), None);
    }

    #[test]
    fn the_header_reads_its_geometry() {
        let image = sample();
        let header = Header::parse(&image.bytes).unwrap().unwrap();
        assert_eq!(header.block_size, 8);
        assert_eq!(header.total_blocks, 10);
        assert_eq!(header.total_chunks, 5);
        assert_eq!(header.expanded_len(), 80);
    }

    /// A chunk count is checked before a chunk is read. A header that declares more
    /// chunks than its file could hold, or more than the index takes, is refused,
    /// and nothing is indexed.
    #[test]
    fn a_chunk_count_the_file_cannot_hold_is_refused_before_indexing() {
        let image = sample();
        let mut header = Header::parse(&image.bytes).unwrap().unwrap();
        let len = image.bytes.len() as u64;
        assert!(SparseIndex::new(header, len).is_ok());

        header.total_chunks = 1_000;
        let error = SparseIndex::new(header, len).expect_err("1000 headers do not fit");
        assert!(error.to_string().contains("1000 chunks"), "{error}");

        header.total_chunks = MAX_CHUNKS + 1;
        let error = SparseIndex::new(header, u64::MAX).expect_err("past the limit");
        assert!(
            error.to_string().contains(&MAX_CHUNKS.to_string()),
            "{error}"
        );
    }

    /// A damaged header is an error rather than a raw image, because writing it
    /// raw would put its chunk headers on the flash.
    #[test]
    fn a_damaged_header_is_an_error_and_not_a_raw_image() {
        let mut bad = sample().bytes;
        bad[4] = 2;
        assert!(Header::parse(&bad).is_err(), "a major version of 2");
        let mut bad = sample().bytes;
        bad[12..16].copy_from_slice(&6u32.to_le_bytes());
        assert!(Header::parse(&bad).is_err(), "a block size of 6");
        assert!(Header::parse(&MAGIC).is_err(), "a header cut short");
    }

    #[test]
    fn the_index_reads_every_chunk_and_where_its_data_lies() {
        let image = sample();
        let index = index(&image.bytes).unwrap();
        let kinds: Vec<ChunkKind> = index.chunks().iter().map(|chunk| chunk.kind).collect();
        assert_eq!(
            kinds,
            vec![
                ChunkKind::Raw,
                ChunkKind::Fill([0xde, 0xad, 0xbe, 0xef]),
                ChunkKind::Crc32,
                ChunkKind::DontCare,
                ChunkKind::Raw,
            ]
        );
        assert_eq!(index.chunks()[0].data_offset, 28 + 12);
    }

    #[test]
    fn the_runs_expand_the_image() {
        let image = sample();
        let index = index(&image.bytes).unwrap();
        let expanded = expand(&image.bytes, &index);
        assert_eq!(expanded.len(), 80);
        assert_eq!(&expanded[..16], (1..=16).collect::<Vec<u8>>().as_slice());
        assert_eq!(&expanded[16..20], &[0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(&expanded[36..40], &[0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(
            &expanded[40..48],
            &[0; 8],
            "the don't-care block reads as zeros"
        );
        assert_eq!(&expanded[48..], (100..132).collect::<Vec<u8>>().as_slice());
    }

    #[test]
    fn a_chunk_that_lies_about_its_length_is_damage() {
        let mut bad = sample().bytes;
        // The first chunk's total length, one byte too long.
        bad[28 + 8..28 + 12].copy_from_slice(&(12u32 + 17).to_le_bytes());
        assert!(index(&bad).is_err());
    }

    #[test]
    fn an_image_cut_short_is_damage() {
        let image = sample();
        let cut = &image.bytes[..image.bytes.len() - 1];
        assert!(index(cut).is_err());
    }

    #[test]
    fn an_unknown_chunk_type_is_damage() {
        let mut bad = sample().bytes;
        bad[28..30].copy_from_slice(&0xcac9u16.to_le_bytes());
        assert!(index(&bad).is_err());
    }

    /// Every split fits the limit, is itself a valid sparse image of the whole
    /// image's size, and together they lay down exactly the raw image.
    #[test]
    fn a_raw_image_splits_into_parts_that_rebuild_it() {
        let source: Vec<u8> = (0..10_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let block = 512;
        let limit = 64 + 12 + 3 * 512;
        let splits = split_raw(source.len() as u64, block, limit).unwrap();
        assert!(splits.len() > 1);

        let total = source.len().div_ceil(block as usize) * block as usize;
        let mut target = vec![0xffu8; total];
        let mut carried = 0;
        for split in &splits {
            let download = sent(&source, split);
            assert!(
                download.len() as u64 <= limit,
                "{} > {limit}",
                download.len()
            );
            assert_eq!(download.len() as u64, split.len());
            let header = Header::parse(&download).unwrap().unwrap();
            assert_eq!(header.expanded_len(), total as u64);
            apply(&mut target, &download);
            carried += split.source_bytes;
        }
        assert_eq!(carried, source.len() as u64);
        assert_eq!(&target[..source.len()], source.as_slice());
        assert!(
            target[source.len()..].iter().all(|&byte| byte == 0),
            "the last block is padded with zeros"
        );
    }

    #[test]
    fn a_raw_image_that_fits_whole_is_one_split() {
        let splits = split_raw(4096, 4096, 1 << 20).unwrap();
        assert_eq!(splits.len(), 1);
        assert_eq!(
            splits[0].pieces.len(),
            3,
            "a header, a raw chunk, and its data"
        );
    }

    #[test]
    fn a_limit_too_small_for_one_block_is_refused() {
        assert!(split_raw(8192, 4096, 4096).is_err());
        let image = sample();
        let index = index(&image.bytes).unwrap();
        assert!(split_sparse(&index, 40).is_err());
    }

    /// A sparse image splits at its chunks, cutting a raw chunk too large for the
    /// space left, and the parts lay down the same image the whole would.
    #[test]
    fn a_sparse_image_splits_into_parts_that_lay_down_the_same_image() {
        let image = sample();
        let index = index(&image.bytes).unwrap();

        let mut whole = vec![0x55u8; 80];
        apply(&mut whole, &image.bytes);

        for limit in [64 + 12 + 8, 64 + 30, 120, 200, 1 << 20] {
            let splits = split_sparse(&index, limit).unwrap();
            let mut parts = vec![0x55u8; 80];
            for split in &splits {
                let download = sent(&image.bytes, split);
                assert!(
                    download.len() as u64 <= limit,
                    "{} > {limit}",
                    download.len()
                );
                assert_eq!(Header::parse(&download).unwrap().unwrap().total_blocks, 10);
                apply(&mut parts, &download);
            }
            assert_eq!(parts, whole, "limit {limit}");
            let carried: u64 = splits.iter().map(|split| split.source_bytes).sum();
            assert_eq!(carried, 48, "every raw byte is carried once");
        }
    }
}
