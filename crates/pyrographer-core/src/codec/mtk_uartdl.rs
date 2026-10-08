//! The UART download in MediaTek's TF-A BL2, which takes a FIP over the line a
//! RAM boot started on.
//!
//! A BL2 built with `BOOT_DEVICE=ram` and `RAM_BOOT_UART_DL=1` has no medium to
//! load the FIP from. Before it loads one, it prints [`READY`] and waits for the
//! host. The FIP it receives holds BL31 and U-Boot, which BL2 then runs from DRAM.
//! This module is the sans-I/O half of that exchange. It holds the handshake, the
//! command bytes, the packet header and BL2's reply, and the packet checksum. It
//! also reads the line BL2 prints when it has the whole FIP.
//!
//! The exchange, as the receiver runs it:
//!
//! 1. The host sends [`REQUEST`], `mudl`, and BL2 answers [`RESPONSE`], `TF-A`, a
//!    byte for each. A byte out of order resets BL2's count and gets no answer.
//! 2. Commands follow, and BL2 echoes each command byte. The next list gives each
//!    command's exchange.
//! 3. A packet is a [`PacketHeader`], whose three fields BL2 echoes as it reads
//!    them, then the packet's bytes, which it does not echo. BL2 then replies with
//!    the index it expects and the [`checksum`] it computed. [`verdict`] reads that
//!    reply.
//!
//! The commands:
//!
//! - [`GET_VERSION`]: BL2 answers [`VERSION`].
//! - [`SET_BAUD`]: BL2 echoes the `u32` rate at the old rate, and waits for the
//!   echo to leave. It then switches, and waits for the handshake again at the new
//!   rate.
//! - [`LOAD_DATA`]: BL2 echoes the total length as a `u32`, then takes packets
//!   until it has that many bytes.
//! - [`GO`]: BL2 leaves the receiver, and prints [`RECEIVED`] with the FIP's
//!   length and address. It then loads BL31 and U-Boot from the FIP.
//! - Any other byte: BL2 answers [`UNKNOWN`] and stops for good.
//!
//! Fields are big-endian. The FIP's buffer is [`BUFFER`], [`BUFFER_SIZE`] bytes.
//!
//! # What the receiver trusts the sender with
//!
//! BL2 checks a packet's index and checksum, and nothing else:
//!
//! - It does not check the total against [`BUFFER_SIZE`]. A sender refuses a larger
//!   FIP before it starts.
//! - A packet of length zero never advances it. A sender never sends one, and
//!   [`PacketHeader::for_packet`] refuses to frame one.
//! - It accepts a last packet longer than what remains. A sender's last packet is
//!   exactly the remainder.
//!
//! # Confidence
//!
//! Everything here is read from the receiver in MediaTek's TF-A fork
//! **\[DOC\]**. Its two files, `plat/mediatek/apsoc_common/bl2/uart_dl.c` and
//! `bl2_boot_ram.c`, are BSD-3-Clause. The buffer's address and size are that
//! tree's `SCRATCH_BUF_OFFSET` and `SCRATCH_BUF_SIZE` **\[DOC\]**. A public log of
//! an MT7986 UART boot shows the [`RECEIVED`] line, with the FIP's exact length in
//! it. No board has run pyrographer's sender yet. **\[UNVERIFIED\]**

use crate::{Error, Result};

/// What BL2 prints when its receiver starts, before it waits for [`REQUEST`].
/// It ends `...`, which is left out so that a log with other spacing still matches.
pub const READY: &[u8] = b"Starting UART download handshake";

/// The four bytes the host sends, one at a time, to reach BL2's receiver.
pub const REQUEST: [u8; 4] = *b"mudl";

/// What BL2 answers, a byte for each byte of [`REQUEST`].
pub const RESPONSE: [u8; 4] = *b"TF-A";

/// Ask for the receiver's version. BL2 echoes it and answers with one byte.
pub const GET_VERSION: u8 = 0x01;
/// Change the line's rate. BL2 echoes it, then echoes a `u32` rate.
pub const SET_BAUD: u8 = 0x02;
/// Send the FIP. BL2 echoes it, then echoes a `u32` total length.
pub const LOAD_DATA: u8 = 0x03;
/// Run what was sent. BL2 echoes it and leaves the receiver.
pub const GO: u8 = 0x04;
/// What BL2 answers a command it does not know, before it stops for good.
pub const UNKNOWN: u8 = 0xff;

/// The one receiver version the receiver's source defines.
pub const VERSION: u8 = 0x10;

/// Where BL2 puts the FIP: `SCRATCH_BUF_OFFSET`. **\[DOC\]**
pub const BUFFER: u64 = 0x4040_0000;

/// How large a FIP BL2's buffer holds: `SCRATCH_BUF_SIZE`, 4 MiB. **\[DOC\]**
pub const BUFFER_SIZE: usize = 0x40_0000;

/// What BL2 prints when it has the whole FIP, before its length and address.
pub const RECEIVED: &[u8] = b"Received FIP ";

/// The magic a FIP's table of contents begins with, little-endian:
/// `TOC_HEADER_NAME` in TF-A's `firmware_image_package.h`. **\[DOC\]**
pub const FIP_MAGIC: u32 = 0xaa64_0001;

/// Whether `image` begins with a FIP's table of contents.
pub fn is_fip(image: &[u8]) -> bool {
    image.starts_with(&FIP_MAGIC.to_le_bytes())
}

/// The checksum BL2 computes over a packet, and expects in its header.
///
/// It is a 16-bit ones'-complement sum of the packet's big-endian words. An odd
/// last byte counts as the high byte of a last word. Carries out of the top fold
/// back into the bottom, and the sum is not complemented at the end.
pub fn checksum(packet: &[u8]) -> u16 {
    let mut sum: u32 = packet
        .chunks(2)
        .map(|pair| {
            u32::from(u16::from_be_bytes([
                pair[0],
                pair.get(1).copied().unwrap_or(0),
            ]))
        })
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}

/// A packet's header: the three fields BL2 reads, and echoes, before its bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketHeader {
    /// Which packet this is, counting from 0.
    pub index: u32,
    /// How many bytes follow.
    pub len: u16,
    /// The [`checksum`] of those bytes.
    pub checksum: u16,
}

impl PacketHeader {
    /// The header for packet `index`, carrying `data`.
    ///
    /// It refuses an empty packet, which would never advance the receiver, and one
    /// longer than a 16-bit length can say.
    pub fn for_packet(index: u32, data: &[u8]) -> Result<PacketHeader> {
        if data.is_empty() {
            return Err(Error::InvalidRequest(
                "a FIP packet must carry at least one byte".to_string(),
            ));
        }
        let len = u16::try_from(data.len()).map_err(|_| {
            Error::InvalidRequest(format!(
                "a FIP packet carries at most {} bytes, not {}",
                u16::MAX,
                data.len()
            ))
        })?;
        Ok(PacketHeader {
            index,
            len,
            checksum: checksum(data),
        })
    }

    /// The header as it goes on the line, and as BL2 echoes it: index, length,
    /// checksum, big-endian.
    pub fn to_bytes(&self) -> [u8; 8] {
        let mut bytes = [0u8; 8];
        bytes[..4].copy_from_slice(&self.index.to_be_bytes());
        bytes[4..6].copy_from_slice(&self.len.to_be_bytes());
        bytes[6..].copy_from_slice(&self.checksum.to_be_bytes());
        bytes
    }
}

/// How many bytes BL2's reply to a packet takes: the index it expects, and the
/// checksum it computed.
pub const REPLY: usize = 6;

/// What BL2 made of a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// BL2 kept the packet, and expects the next.
    Accepted,
    /// BL2 computed another checksum, and dropped the packet. The same packet is
    /// sent again.
    Corrupt {
        /// The checksum BL2 computed.
        computed: u16,
    },
    /// BL2 expected another packet, and dropped this one. The two sides no longer
    /// agree on where the transfer is.
    OutOfStep {
        /// The index BL2 expects.
        expected: u32,
    },
}

/// Read BL2's reply to the packet `header` described.
///
/// A packet with the index BL2 expects is accepted when BL2's checksum equals the
/// header's, and is corrupt otherwise. A packet with another index is answered
/// with the index BL2 expects and a checksum of zero, and is out of step.
pub fn verdict(header: &PacketHeader, reply: &[u8; REPLY]) -> Verdict {
    let expected = u32::from_be_bytes([reply[0], reply[1], reply[2], reply[3]]);
    let computed = u16::from_be_bytes([reply[4], reply[5]]);
    if expected != header.index {
        Verdict::OutOfStep { expected }
    } else if computed == header.checksum {
        Verdict::Accepted
    } else {
        Verdict::Corrupt { computed }
    }
}

/// What BL2 says it received, from the line it prints after [`GO`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Received {
    /// How many bytes of FIP BL2 has.
    pub len: u64,
    /// Where it has them.
    pub address: u64,
}

/// Read BL2's `Received FIP 0x<length> @ 0x<address> ...` out of `line`.
///
/// It returns `None` when the line does not say it, or says it in a shape this
/// does not recognize. The words are matched exactly, and the two numbers are
/// hexadecimal.
pub fn parse_received(line: &[u8]) -> Option<Received> {
    let at = line
        .windows(RECEIVED.len())
        .position(|window| window == RECEIVED)?;
    let rest = &line[at + RECEIVED.len()..];
    let (len, rest) = hex(rest)?;
    let rest = rest.strip_prefix(b" @ ")?;
    let (address, _) = hex(rest)?;
    Some(Received { len, address })
}

/// Read a `0x`-prefixed hexadecimal number off the front of `bytes`, and what
/// follows it.
fn hex(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let digits = bytes.strip_prefix(b"0x")?;
    let end = digits
        .iter()
        .position(|b| !b.is_ascii_hexdigit())
        .unwrap_or(digits.len());
    let value = u64::from_str_radix(std::str::from_utf8(&digits[..end]).ok()?, 16).ok()?;
    Some((value, &digits[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The checksum sums big-endian words, folds the carries back in, and counts an
    /// odd last byte as a high byte.
    #[test]
    fn the_checksum_is_a_folded_sum_of_big_endian_words() {
        assert_eq!(checksum(&[]), 0);
        assert_eq!(checksum(&[0x12, 0x34]), 0x1234);
        assert_eq!(checksum(&[0x12, 0x34, 0x00, 0x01]), 0x1235);
        // 0xffff + 0x0002 = 0x10001, which folds to 0x0002.
        assert_eq!(checksum(&[0xff, 0xff, 0x00, 0x02]), 0x0002);
        // An odd last byte is the high byte of a last word.
        assert_eq!(checksum(&[0x00, 0x00, 0xab]), 0xab00);
        // Many carries fold back until none is left.
        assert_eq!(checksum(&[0xff; 64]), 0xffff);
    }

    /// The two MediaTek checksums are easy to confuse, and differ on the same
    /// bytes.
    #[test]
    fn this_checksum_is_not_the_bootroms() {
        let bytes = [0x12, 0x34, 0x56, 0x78];
        assert_eq!(checksum(&bytes), 0x1234 + 0x5678);
        assert_eq!(super::super::mtk_brom::checksum(&bytes), 0x3412 ^ 0x7856);
    }

    /// A header goes on the line big-endian, and carries its packet's checksum.
    #[test]
    fn a_header_is_index_length_and_checksum_big_endian() {
        let header = PacketHeader::for_packet(0x0102_0304, &[0x12, 0x34, 0x00, 0x01]).unwrap();
        assert_eq!(
            header.to_bytes(),
            [0x01, 0x02, 0x03, 0x04, 0x00, 0x04, 0x12, 0x35]
        );
    }

    /// An empty packet, and one too long to describe, are refused before they are
    /// framed.
    #[test]
    fn a_packet_must_carry_between_one_and_65535_bytes() {
        assert!(PacketHeader::for_packet(0, &[]).is_err());
        assert!(PacketHeader::for_packet(0, &vec![0; 65_536]).is_err());
        assert_eq!(
            PacketHeader::for_packet(0, &vec![0; 65_535]).unwrap().len,
            65_535
        );
    }

    /// BL2's reply is read the way its receiver writes it.
    #[test]
    fn the_reply_says_accepted_corrupt_or_out_of_step() {
        let header = PacketHeader {
            index: 3,
            len: 16,
            checksum: 0xbeef,
        };
        assert_eq!(
            verdict(&header, &[0, 0, 0, 3, 0xbe, 0xef]),
            Verdict::Accepted
        );
        assert_eq!(
            verdict(&header, &[0, 0, 0, 3, 0xbe, 0xee]),
            Verdict::Corrupt { computed: 0xbeee }
        );
        // An unexpected index is answered with the expected one and zero.
        assert_eq!(
            verdict(&header, &[0, 0, 0, 4, 0, 0]),
            Verdict::OutOfStep { expected: 4 }
        );
    }

    /// A FIP is recognized by its table of contents' magic, little-endian.
    #[test]
    fn a_fip_starts_with_its_magic() {
        assert!(is_fip(&[0x01, 0x00, 0x64, 0xaa, 0x78, 0x56, 0x34, 0x12]));
        assert!(!is_fip(&[0xaa, 0x64, 0x00, 0x01]));
        assert!(!is_fip(&[0x01, 0x00, 0x64]));
    }

    /// The line BL2 prints after `GO` gives the length and the address, with the
    /// spacing TF-A's `NOTICE` prefix and a forum's copy of it can each have.
    #[test]
    fn the_received_line_gives_the_length_and_address() {
        let expected = Some(Received {
            len: 0x433b1,
            address: 0x4040_0000,
        });
        assert_eq!(
            parse_received(b"NOTICE:  Received FIP 0x433b1 @ 0x40400000 ...\r\n"),
            expected
        );
        assert_eq!(
            parse_received(b"NOTICE: Received FIP 0x433b1 @ 0x40400000..."),
            expected
        );
        assert_eq!(
            parse_received(b"NOTICE:  Received FIP 433b1 @ 0x40400000"),
            None
        );
        assert_eq!(parse_received(b"NOTICE:  BL2: Booting BL31"), None);
    }

    /// The FIP a public MT7986 log ran is a FIP, and is the length BL2 said it
    /// received, where the file is at hand. It is a community build, kept beside the
    /// repository and never in it.
    #[test]
    fn the_fip_a_public_mt7986_log_ran_is_the_length_bl2_reported() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../reference/bpi-r3-uartboot-log/bpi-r3_ram_fip.bin"
        );
        let Ok(fip) = std::fs::read(path) else {
            eprintln!("skipped: {path} is not present");
            return;
        };
        assert!(is_fip(&fip));
        let logged = parse_received(b"NOTICE: Received FIP 0x433b1 @ 0x40400000...").unwrap();
        assert_eq!(fip.len() as u64, logged.len);
        assert!(fip.len() <= BUFFER_SIZE);
    }
}
