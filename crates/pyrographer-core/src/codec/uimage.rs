//! The U-Boot legacy image header (`uImage`): 64 bytes ahead of the data they
//! describe, with a CRC-32 over each.
//!
//! U-Boot's `bootm` checks both CRCs before it runs an image. A board that takes a
//! file over TFTP and writes it to its flash checks nothing. A damaged image is
//! then found only when the board next boots. [`contents`](super::contents) reads
//! the header to name an image and say whether the header's CRC holds.
//! [`tftp::check_uimage`](crate::tftp::check_uimage) reads the data too, before a
//! file is sent.
//!
//! Every field is big-endian **\[DOC\]** U-Boot's `include/image.h`:
//!
//! | Offset | Field |
//! |---|---|
//! | 0 | The magic number, `27 05 19 56` |
//! | 4 | The header's CRC-32 |
//! | 8 | When the image was made |
//! | 12 | How many bytes of data follow the header |
//! | 16 | The address the data is loaded at |
//! | 20 | The entry point |
//! | 24 | The data's CRC-32 |
//! | 28 | The operating system, architecture, image type and compression, a byte each |
//! | 32 | The image's name, 32 bytes |
//!
//! Both CRCs are the standard CRC-32, [`crc32`]. The header's is taken with its
//! own field zeroed.

use super::contents::Label;
use super::crc::crc32;

/// The magic number a header begins with.
pub const MAGIC: [u8; 4] = [0x27, 0x05, 0x19, 0x56];

/// How long the header is.
pub const HEADER_LEN: usize = 64;

/// A uImage header, read from its 64 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// The image's name.
    pub name: Label,
    /// Whether the header's CRC-32 holds.
    pub intact: bool,
    /// How many bytes of data follow the header.
    pub data_bytes: u32,
    /// The CRC-32 the header records for the data.
    pub data_crc: u32,
}

impl Header {
    /// Read the header that begins `bytes`, or `None` when `bytes` does not begin
    /// with [`MAGIC`] or is shorter than [`HEADER_LEN`].
    pub fn parse(bytes: &[u8]) -> Option<Header> {
        let header = bytes.get(..HEADER_LEN)?;
        if header[..4] != MAGIC {
            return None;
        }
        let word = |at: usize| {
            u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
        };
        let mut zeroed = [0u8; HEADER_LEN];
        zeroed.copy_from_slice(header);
        zeroed[4..8].fill(0);
        Some(Header {
            name: Label::read(header, 32),
            intact: crc32(&zeroed) == word(4),
            data_bytes: word(12),
            data_crc: word(24),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::uimage;

    #[test]
    fn a_header_reads_its_fields_and_checks_its_crc() {
        let image = uimage("OpenWrt kernel", &[0x5a; 1000]);
        let header = Header::parse(&image).expect("a header");
        assert_eq!(header.name.text(), "OpenWrt kernel");
        assert!(header.intact);
        assert_eq!(header.data_bytes, 1000);
        assert_eq!(header.data_crc, crc32(&[0x5a; 1000]));

        let mut damaged = image.clone();
        damaged[20] ^= 0x01;
        assert!(!Header::parse(&damaged).expect("a header").intact);
    }

    #[test]
    fn a_short_or_unmarked_run_is_no_header() {
        let image = uimage("x", &[]);
        assert_eq!(Header::parse(&image[..HEADER_LEN - 1]), None);
        let mut unmarked = image.clone();
        unmarked[0] = 0;
        assert_eq!(Header::parse(&unmarked), None);
    }
}
