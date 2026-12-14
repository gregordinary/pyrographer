//! What U-Boot prints for the commands pyrographer types at its prompt, read as
//! values.
//!
//! Every function here takes what one command printed, as
//! [`UBoot::run`](crate::uboot::UBoot::run) returns it, and reads one value out of
//! it. A line that does not say what the function looks for reads as [`None`], and
//! the caller decides what that means. Each line quoted here is one U-Boot prints.
//! The caller has to recognize it, which makes it a protocol fact like a status
//! byte. The quotes are from mainline U-Boot 2026.10, run in QEMU by
//! `bench/run-uboot-bench.sh`. Where a function says so, they are from U-Boot
//! 2014.04 on a Gemtek W1700K's stock loader.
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
            first: super::hex_u64(first.trim())?,
            last: super::hex_u64(last.trim())?,
            value: u32::try_from(super::hex_u64(value.trim())?).ok()?,
        })
    })
}

/// Read what `md.b <address> <length>` printed back into the bytes it shows.
///
/// U-Boot shows memory a line at a time. A line is the address and a colon, then
/// each byte as a space and two hex digits, then the same bytes as text. U-Boot
/// 2014.04 on a Gemtek W1700K prints four spaces before the text, and mainline
/// prints two:
///
/// ```text
/// 81800000: 52 41 57 42 06 00 00 00 01 01 ff ff 00 04 00 00    RAWB............
/// ```
///
/// Every line's address must follow the bytes of the line before it. A line lost
/// or garbled on the way then reads as a disagreement rather than a shifted image. The
/// bytes must come to `len` exactly. No address width and no line length is
/// assumed. The text column is not read, because the hex is the whole answer.
///
/// Output that does not read returns the reason in words. The reason names an
/// address and never the bytes, because a capture can hold a board's secrets.
pub fn memory_display(printed: &[u8], address: u64, len: u64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::with_capacity(len.min(printed.len() as u64 / 3) as usize);
    let mut next = address;
    for (index, raw) in printed.split(|&b| b == b'\n').enumerate() {
        let line = raw.trim_ascii();
        if line.is_empty() {
            continue;
        }
        let number = index + 1;
        let at = line
            .iter()
            .position(|&b| b == b':')
            .and_then(|colon| hex_value(&line[..colon]).map(|at| (at, &line[colon + 1..])));
        let Some((at, mut rest)) = at else {
            let shown = text(&line[..line.len().min(80)]);
            return Err(format!("line {number} is not memory: {shown:?}"));
        };
        if at != next {
            return Err(format!(
                "line {number} shows {at:#x} where {next:#x} was next"
            ));
        }
        let mut count = 0u64;
        while let [b' ', high, low, after @ ..] = rest
            && after.first().is_none_or(|&b| b == b' ')
            && let (Some(high), Some(low)) = (hex_digit(*high), hex_digit(*low))
        {
            bytes.push(high << 4 | low);
            count += 1;
            rest = after;
        }
        if count == 0 {
            return Err(format!("line {number} shows no bytes at {at:#x}"));
        }
        next = at
            .checked_add(count)
            .filter(|&end| end - address <= len)
            .ok_or_else(|| format!("line {number} runs past the {len:#x} bytes asked for"))?;
    }
    if bytes.len() as u64 != len {
        return Err(format!(
            "{:#x} bytes arrived where {len:#x} were asked for",
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// A number written in hexadecimal, with or without `0x`.
fn hex_value(digits: &[u8]) -> Option<u64> {
    let digits = std::str::from_utf8(digits).ok()?.trim();
    let digits = digits.strip_prefix("0x").unwrap_or(digits);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(digits, 16).ok()
}

/// One hexadecimal digit's value.
fn hex_digit(digit: u8) -> Option<u8> {
    (digit as char).to_digit(16).map(|value| value as u8)
}

/// Whether U-Boot answered that it has no such command: `Unknown command 'crc32' -
/// try 'help'`.
pub fn unknown_command(printed: &[u8]) -> bool {
    text(printed)
        .lines()
        .any(|line| line.trim().starts_with("Unknown command"))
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
        let decimal = decimal.trim();
        if !super::is_decimal(decimal) {
            return None;
        }
        let decimal: u64 = decimal.parse().ok()?;
        let hex = super::hex_u64(hex.strip_suffix(" hex)")?.trim())?;
        (decimal == hex).then_some(decimal)
    })
}

/// Where a network load puts what it receives: `Load address: 0x40400000`.
pub fn load_address(printed: &[u8]) -> Option<u64> {
    text(printed).lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Load address: ")?;
        let hex = rest.trim().strip_prefix("0x")?;
        super::hex_u64(hex)
    })
}

/// The commands `help` lists, by name.
///
/// `help` prints one command a line, its name, a dash and what it does. U-Boot
/// pads the name to a column, and a name as long as the column runs into the dash.
/// Both are from the stock loader of a Gemtek W1700K:
///
/// ```text
/// crc32   - checksum calculation
/// fip_test- fip_test - test command
/// ```
///
/// A line whose text before the first dash is not one word is not a command's line,
/// and is passed over.
pub fn commands(printed: &[u8]) -> Vec<String> {
    text(printed)
        .lines()
        .filter_map(|line| {
            let (name, _) = line.split_once('-')?;
            let name = name.trim();
            (!name.is_empty() && !name.contains(char::is_whitespace)).then(|| name.to_string())
        })
        .collect()
}

/// The size `loady` reports once a transfer ends: `## Total Size      = 0x0004ae7c =
/// 306812 Bytes`.
///
/// The hexadecimal and the decimal must agree, or the line is not read.
/// **\[DOC\]** (`cmd/load.c`, the same line in 2014.04 and 2026.10.)
pub fn total_size(printed: &[u8]) -> Option<u64> {
    text(printed).lines().find_map(|line| {
        let rest = line.trim().strip_prefix("## Total Size")?;
        let mut values = rest.split('=').map(str::trim).skip(1);
        let hex = values.next()?.strip_prefix("0x")?;
        let decimal = values.next()?.strip_suffix("Bytes")?.trim();
        let hex = super::hex_u64(hex)?;
        (super::is_decimal(decimal) && decimal.parse::<u64>().ok()? == hex).then_some(hex)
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

    /// The first two lines of the RAWB page unit 1's stock loader (AXON 2.5) showed
    /// with `md.b 0x81800000 0x200`, as it printed them.
    const AXON_MD: &[u8] = b"81800000: 52 41 57 42 06 00 00 00 01 01 ff ff 00 04 00 00    \
        RAWB............\r\n\
        81800010: 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00    ................\r\n";

    #[test]
    fn md_b_output_from_a_2014_loader_reads_back_into_its_bytes() {
        let bytes = memory_display(AXON_MD, 0x8180_0000, 0x20).expect("it reads");
        assert_eq!(&bytes[..12], b"RAWB\x06\x00\x00\x00\x01\x01\xff\xff");
        assert_eq!(bytes[12..16], [0x00, 0x04, 0x00, 0x00]);
        assert!(bytes[16..].iter().all(|&b| b == 0));
    }

    /// Mainline prints two spaces before the text, and a short last line pads its
    /// hex to the text column. Text that looks like hex is not read as bytes.
    #[test]
    fn md_b_output_from_mainline_with_a_short_last_line_reads() {
        let printed = b"40200000: de ad be ef 61 62 20 63 64 00 01 02 03 04 05 06  \
            ....ab cd.......\r\n\
            40200010: ab cd                                            ..\r\n";
        let bytes = memory_display(printed, 0x4020_0000, 18).expect("it reads");
        assert_eq!(&bytes[..4], &[0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(&bytes[16..], &[0xab, 0xcd]);
    }

    /// A line lost, a line garbled, or a count that does not come out right is a
    /// disagreement, named by address and never by the bytes.
    #[test]
    fn md_b_output_that_does_not_add_up_is_refused_by_address() {
        let second_only = &AXON_MD[AXON_MD.len() / 2..];
        let err = memory_display(second_only, 0x8180_0000, 0x20).unwrap_err();
        assert!(
            err.contains("0x81800010") && err.contains("0x81800000"),
            "{err}"
        );

        let garbled = b"81800000: 52 41 5g 42\r\n";
        let err = memory_display(garbled, 0x8180_0000, 4).unwrap_err();
        assert!(err.contains("0x4"), "{err}");
        assert!(!err.contains("52"), "the bytes are not quoted: {err}");

        let err = memory_display(AXON_MD, 0x8180_0000, 0x10).unwrap_err();
        assert!(err.contains("runs past"), "{err}");
        let err = memory_display(AXON_MD, 0x8180_0000, 0x30).unwrap_err();
        assert!(err.contains("0x20 bytes"), "{err}");

        let err = memory_display(b"Unknown command 'md.b' - try 'help'\r\n", 0, 1).unwrap_err();
        assert!(err.contains("Unknown command"), "{err}");
        assert!(unknown_command(b"Unknown command 'crc32' - try 'help'"));
        assert!(!unknown_command(b"crc32 for 0 ... f ==> 1"));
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

    /// Part of what `help` printed at the stock loader of a Gemtek W1700K.
    const AXON_HELP: &[u8] = b"?       - alias for 'help'\r\n\
        crc32   - checksum calculation\r\n\
        efuse   - efuse - efuse command\r\n\
        \r\n\
        fip_test- fip_test - test command\r\n\
        \r\n\
        flash   - flash - flash command\r\n\
        \r\n\
        loady   - load binary file over serial line (ymodem mode)\r\n\
        md      - memory display\r\n";

    #[test]
    fn the_commands_help_lists_are_read_by_name() {
        assert_eq!(
            commands(AXON_HELP),
            ["?", "crc32", "efuse", "fip_test", "flash", "loady", "md"]
        );
        assert!(commands(b"Unknown command 'help' - try 'help'").is_empty());
    }

    #[test]
    fn the_size_loady_reports_is_read_where_it_agrees_with_itself() {
        let printed = b"## Total Size      = 0x0004ae7c = 306812 Bytes\r\n\
            ## Start Addr      = 0x81800000\r\n";
        assert_eq!(total_size(printed), Some(306_812));
        assert_eq!(
            total_size(b"## Total Size      = 0x0004ae7c = 306813 Bytes"),
            None
        );
        assert_eq!(total_size(b"## Binary (ymodem) download aborted"), None);
    }
}
