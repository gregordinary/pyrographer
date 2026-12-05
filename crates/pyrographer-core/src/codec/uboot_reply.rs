//! What U-Boot prints for the commands pyrographer types at its prompt, read as
//! values.
//!
//! Every function here takes what one command printed, as
//! [`UBoot::run`](crate::uboot::UBoot::run) returns it, and reads one value out of
//! it. A line that does not say what the function looks for reads as [`None`], and
//! the caller decides what that means. Each line quoted here is one U-Boot prints.
//! The caller has to recognize it, which makes it a protocol fact like a status
//! byte. The quotes are from mainline U-Boot 2026.10,
//! run in QEMU by `bench/run-uboot-bench.sh`.
//!
//! A value is matched only where its line starts. A command's output can quote
//! another line partway through its own, and `printenv` lists `loadaddr=` as well
//! as `addr=`.

use std::net::IpAddr;

use super::console::text;

/// The value `printenv <name>` printed for `name`.
///
/// U-Boot answers a variable that is not set with `## Error: "<name>" not
/// defined`, which carries no `<name>=` line. That answer reads as [`None`], which
/// is a finding about the board's environment and not a failure.
pub fn variable(printed: &[u8], name: &str) -> Option<String> {
    let needle = format!("{name}=");
    text(printed).lines().find_map(|line| {
        line.strip_prefix(&needle)
            .map(|value| value.trim().to_string())
    })
}

/// The line `crc32 <address> <length>` prints, read as values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crc32 {
    /// The first address the checksum covers.
    pub first: u64,
    /// The last address the checksum covers, inclusive.
    pub last: u64,
    /// The CRC-32.
    pub value: u32,
}

impl Crc32 {
    /// Whether this is the checksum of the `len` bytes at `address`.
    pub fn covers(&self, address: u64, len: u64) -> bool {
        len > 0 && self.first == address && self.last == address + (len - 1)
    }
}

/// The checksum `crc32` printed: `crc32 for 40400000 ... 407010e0 ==> 2b75afac`.
///
/// U-Boot prints both addresses and the value in hexadecimal, with no `0x`. Its
/// `crc32` is the standard CRC-32, the one [`crc32`](super::crc::crc32) computes:
/// over the first 4 KiB of the bench's SD card, both give `176031ac`.
///
/// The line opens with `CRC32 for` in capitals where U-Boot is built with one hash
/// algorithm, as U-Boot 2014.04 prints it from its fallback path. Both read.
/// **\[DOC\]** (`common/hash.c` at v2014.04.)
pub fn crc32(printed: &[u8]) -> Option<Crc32> {
    text(printed).lines().find_map(|line| {
        let line = line.trim();
        let rest = line
            .strip_prefix("crc32 for ")
            .or_else(|| line.strip_prefix("CRC32 for "))?;
        let (range, value) = rest.split_once(" ==> ")?;
        let (first, last) = range.split_once(" ... ")?;
        Some(Crc32 {
            first: u64::from_str_radix(first.trim(), 16).ok()?,
            last: u64::from_str_radix(last.trim(), 16).ok()?,
            value: u32::from_str_radix(value.trim(), 16).ok()?,
        })
    })
}

/// The size a network load reports when it ends: `Bytes transferred = 3150049
/// (3010e1 hex)`.
///
/// It is printed by `tftpboot`, `tftpput` and `tftpsrv` alike, once a transfer
/// completes. The decimal and the hexadecimal must agree, or the line is not read.
pub fn bytes_transferred(printed: &[u8]) -> Option<u64> {
    text(printed).lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Bytes transferred = ")?;
        let (decimal, hex) = rest.split_once(" (")?;
        let decimal: u64 = decimal.trim().parse().ok()?;
        let hex = u64::from_str_radix(hex.strip_suffix(" hex)")?.trim(), 16).ok()?;
        (decimal == hex).then_some(decimal)
    })
}

/// Where a network load puts what it receives: `Load address: 0x40400000`.
pub fn load_address(printed: &[u8]) -> Option<u64> {
    text(printed).lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Load address: ")?;
        let hex = rest.trim().strip_prefix("0x")?;
        u64::from_str_radix(hex, 16).ok()
    })
}

/// The address `tftpsrv` listens on: `Listening for TFTP transfer on 192.168.1.1`.
///
/// It is the board's `ipaddr`, as U-Boot itself reads it, so a push aimed there
/// reaches the server U-Boot started.
pub fn listening_on(printed: &[u8]) -> Option<IpAddr> {
    text(printed).lines().find_map(|line| {
        let rest = line
            .trim()
            .strip_prefix("Listening for TFTP transfer on ")?;
        rest.trim().parse().ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `tftpsrv` printed in the bench, up to the point it listens.
    const TFTPSRV_START: &[u8] = b"Using virtio-net#32 device\r\n\
        Listening for TFTP transfer on 192.168.1.1\r\n\
        Load address: 0x40400000\r\n\
        Loading: *\x08";

    /// What it printed once the push ended.
    const TFTPSRV_END: &[u8] = b"#################################  0 Bytes\r\n\
        \t 2.2 MiB/s\r\n\
        done\r\n\
        Bytes transferred = 3150049 (3010e1 hex)";

    #[test]
    fn a_variable_is_read_from_its_own_line() {
        let printed = b"loadaddr=0x40200000\r\naddr=0x1000\r\n";
        assert_eq!(variable(printed, "addr").as_deref(), Some("0x1000"));
        assert_eq!(variable(printed, "loadaddr").as_deref(), Some("0x40200000"));
        assert_eq!(
            variable(b"ipaddr=192.168.1.1", "ipaddr").as_deref(),
            Some("192.168.1.1")
        );
    }

    #[test]
    fn a_variable_that_is_not_set_reads_as_none() {
        let printed = b"## Error: \"ipaddr\" not defined";
        assert_eq!(variable(printed, "ipaddr"), None);
    }

    #[test]
    fn crc32s_line_is_read_and_checked_against_its_range() {
        let printed = b"crc32 for 40400000 ... 407010e0 ==> 2b75afac";
        let sum = crc32(printed).expect("the line reads");
        assert_eq!(sum.value, 0x2b75_afac);
        assert!(sum.covers(0x4040_0000, 3_150_049));
        assert!(!sum.covers(0x4040_0000, 3_150_048));
        assert!(!sum.covers(0x4040_0001, 3_150_049));
        assert_eq!(crc32(b"crc32 for 40000000 ... 400000ff =="), None);
    }

    /// U-Boot 2014.04 built with one hash algorithm prints the same line with the
    /// name in capitals.
    #[test]
    fn the_2014_capitalized_crc32_line_reads_too() {
        let sum = crc32(b"CRC32 for 81800000 ... 81800fff ==> 1c2d3e4f\r\n").expect("it reads");
        assert_eq!(sum.value, 0x1c2d_3e4f);
        assert!(sum.covers(0x8180_0000, 0x1000));
        assert_eq!(crc32(b"Crc32 for 81800000 ... 81800fff ==> 1c2d3e4f"), None);
    }

    #[test]
    fn a_network_load_reports_its_size_and_where_it_went() {
        assert_eq!(bytes_transferred(TFTPSRV_END), Some(3_150_049));
        assert_eq!(load_address(TFTPSRV_START), Some(0x4040_0000));
        assert_eq!(
            listening_on(TFTPSRV_START),
            Some("192.168.1.1".parse().unwrap())
        );
    }

    /// A size whose decimal and hexadecimal disagree is not a size.
    #[test]
    fn a_size_that_disagrees_with_itself_is_not_read() {
        assert_eq!(bytes_transferred(b"Bytes transferred = 10 (b hex)"), None);
        assert_eq!(
            bytes_transferred(b"Bytes transferred = 11 (b hex)"),
            Some(11)
        );
    }
}
