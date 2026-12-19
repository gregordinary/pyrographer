//! The ADB wire: the message header, the connect banner, and recovery's sideload
//! requests.
//!
//! ADB moves messages. Each is a 24-byte header of six little-endian `u32`s, and a
//! payload of the length the header names. **\[DOC\]** AOSP
//! `packages/modules/adb`: `adb.h` and `docs/dev/protocol.md`.
//!
//! | Field | Meaning |
//! |---|---|
//! | `command` | `CNXN`, `AUTH`, `OPEN`, `OKAY`, `CLSE` or `WRTE` |
//! | `arg0`, `arg1` | The command's two arguments |
//! | `data_length` | The payload's length |
//! | `data_check` | The byte sum of the payload, below version `0x01000001` |
//! | `magic` | `command` XOR `0xFFFFFFFF` |
//!
//! Over USB, the header and the payload travel as separate transfers. This module
//! builds and parses both, and moves no bytes. [`crate::adb`] is the driver.

use crate::{Error, Result};

/// The length of a message header.
pub const HEADER_LEN: usize = 24;

/// `CNXN`: open a connection, carrying a version, a payload limit and a banner.
pub const A_CNXN: u32 = 0x4e58_4e43;
/// `AUTH`: authentication, a token or a signature or a public key.
pub const A_AUTH: u32 = 0x4854_5541;
/// `OPEN`: open a stream to a service.
pub const A_OPEN: u32 = 0x4e45_504f;
/// `OKAY`: a stream is open, or a write was taken.
pub const A_OKAY: u32 = 0x5941_4b4f;
/// `CLSE`: a stream is closed, or an open was refused.
pub const A_CLSE: u32 = 0x4553_4c43;
/// `WRTE`: data on a stream.
pub const A_WRTE: u32 = 0x4554_5257;

/// The protocol version the host speaks. From this version on, the payload check
/// is skipped **\[DOC\]**.
pub const VERSION: u32 = 0x0100_0001;

/// The largest payload the host offers to take, as AOSP's host offers
/// (`MAX_PAYLOAD`) **\[DOC\]**. A session uses the smaller of this and the
/// device's offer.
pub const HOST_MAX_PAYLOAD: u32 = 1024 * 1024;

/// The most a `CNXN` or `AUTH` payload carries. Older devices hard-code a payload
/// limit of 4096 before a connection says otherwise **\[DOC\]**.
pub const PRE_CONNECT_MAX_PAYLOAD: usize = 4096;

/// The banner the host connects with. It offers no feature, because sideload and
/// reboot need none.
pub const HOST_BANNER: &str = "host::features=";

/// The block size the host asks a sideload to use, as AOSP's host does
/// (`CHUNK_SIZE`, 64 KiB) **\[DOC\]**.
pub const SIDELOAD_BLOCK: u32 = 64 * 1024;

/// A message header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// The command.
    pub command: u32,
    /// The first argument.
    pub arg0: u32,
    /// The second argument.
    pub arg1: u32,
    /// The payload's length.
    pub data_length: u32,
}

impl Header {
    /// The command's name, for a message about it.
    pub fn name(&self) -> String {
        command_name(self.command)
    }
}

/// A command's name: its four bytes as text, or its value in hex.
pub fn command_name(command: u32) -> String {
    let bytes = command.to_le_bytes();
    if bytes.iter().all(u8::is_ascii_uppercase) {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        format!("{command:#010x}")
    }
}

/// The byte sum of a payload, which a device below [`VERSION`] checks.
///
/// The protocol document calls the field a CRC-32. The code sums the bytes
/// **\[DOC\]** (`calculate_apacket_checksum`). The host always sends the sum, which
/// a device of any version accepts.
pub fn checksum(payload: &[u8]) -> u32 {
    payload
        .iter()
        .fold(0u32, |sum, &byte| sum.wrapping_add(u32::from(byte)))
}

/// Lay out the header of a message carrying `payload`.
pub fn header(command: u32, arg0: u32, arg1: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN);
    out.extend_from_slice(&command.to_le_bytes());
    out.extend_from_slice(&arg0.to_le_bytes());
    out.extend_from_slice(&arg1.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&checksum(payload).to_le_bytes());
    out.extend_from_slice(&(command ^ 0xffff_ffff).to_le_bytes());
    out
}

/// Parse a message header.
///
/// A header whose magic is not its command inverted, or whose command the protocol
/// does not define, is a [`Protocol`](Error::Protocol) error. The host and the
/// device then disagree about where a message begins.
pub fn parse_header(bytes: &[u8]) -> Result<Header> {
    if bytes.len() != HEADER_LEN {
        return Err(Error::Protocol(format!(
            "an ADB header is {HEADER_LEN} bytes, and {} arrived",
            bytes.len()
        )));
    }
    let word =
        |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    let header = Header {
        command: word(0),
        arg0: word(4),
        arg1: word(8),
        data_length: word(12),
    };
    if word(20) != header.command ^ 0xffff_ffff {
        return Err(Error::Protocol(format!(
            "an ADB header's magic {:#010x} is not its command {} inverted",
            word(20),
            header.name()
        )));
    }
    if ![A_CNXN, A_AUTH, A_OPEN, A_OKAY, A_CLSE, A_WRTE].contains(&header.command) {
        return Err(Error::Protocol(format!(
            "an ADB header carries the command {}, which pyrographer does not take",
            header.name()
        )));
    }
    Ok(header)
}

/// The payload of an `OPEN`: the service's name, ending in a NUL **\[DOC\]**.
pub fn service(name: &str) -> Vec<u8> {
    let mut out = name.as_bytes().to_vec();
    out.push(0);
    out
}

/// The service that starts a sideload of `size` bytes, asked for in blocks of
/// [`SIDELOAD_BLOCK`] **\[DOC\]** (`client/commandline.cpp`).
pub fn sideload_service(size: u64) -> String {
    format!("sideload-host:{size}:{SIDELOAD_BLOCK}")
}

/// What a device says about itself as it connects.
///
/// The banner reads `<state>:<serial>:<properties>`, the properties being
/// `key=value` pairs separated by `;` **\[DOC\]** (`adb.cpp`). The state is
/// `device` for a running phone, `recovery`, `sideload` or `rescue`.
///
/// adbd writes the serial field empty, as `<state>::<properties>` **\[DOC\]**
/// (`get_connection_string`). A phone's serial number reaches the host in its USB
/// serial string instead, which [`Transport::serial_number`] reports and a
/// sideload plan records. So the banner keeps no serial.
///
/// [`Transport::serial_number`]: crate::transport::Transport::serial_number
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Banner {
    /// What the device is doing: `device`, `recovery`, `sideload`, `rescue`.
    pub state: String,
    /// The properties it listed, in order.
    pub properties: Vec<(String, String)>,
}

impl Banner {
    /// Parse a banner.
    ///
    /// The device wrote every field, and the state and properties are shown to a
    /// person, so each control character in them is replaced, through
    /// [`printable`](crate::codec::printable).
    pub fn parse(bytes: &[u8]) -> Banner {
        let text = String::from_utf8_lossy(bytes);
        let text = text.trim_end_matches('\0');
        let mut fields = text.splitn(3, ':');
        let state = crate::codec::printable(fields.next().unwrap_or_default());
        let _serial = fields.next();
        let properties = fields
            .next()
            .unwrap_or_default()
            .split(';')
            .filter_map(|pair| pair.split_once('='))
            .map(|(key, value)| (crate::codec::printable(key), crate::codec::printable(value)))
            .collect();
        Banner { state, properties }
    }

    /// One property's value, or `None`.
    pub fn property(&self, key: &str) -> Option<&str> {
        self.properties
            .iter()
            .find(|(known, _)| known == key)
            .map(|(_, value)| value.as_str())
            .filter(|value| !value.is_empty())
    }

    /// The device's codename, from `ro.product.device`.
    pub fn device(&self) -> Option<&str> {
        self.property("ro.product.device")
    }
}

/// What a device asks for during a sideload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideloadRequest {
    /// The block with this number, from zero.
    Block(u64),
    /// The transfer is over: `DONEDONE`.
    ///
    /// **It does not say the install worked.** Recovery sends it at the end of every
    /// sideload, whatever the install did **\[DOC\]** (`minadbd_services.cpp`: "we
    /// always send kMinadbdServicesExitSuccess (i.e. "DONEDONE") regardless of the
    /// install result").
    Done,
    /// The transfer is over, and the install failed: `FAILFAIL`. Recovery sends it
    /// for its rescue mode, and not for a sideload **\[DOC\]**.
    Failed,
}

/// Parse what a device wrote during a sideload: eight ASCII digits naming a
/// block, `DONEDONE`, or `FAILFAIL` **\[DOC\]** (`minadbd/fuse_adb_provider.cpp`).
pub fn parse_sideload_request(bytes: &[u8]) -> Result<SideloadRequest> {
    match bytes {
        b"DONEDONE" => Ok(SideloadRequest::Done),
        b"FAILFAIL" => Ok(SideloadRequest::Failed),
        digits if digits.len() == 8 && digits.iter().all(u8::is_ascii_digit) => {
            let number = std::str::from_utf8(digits)
                .ok()
                .and_then(|text| text.parse().ok())
                .ok_or_else(|| Error::Protocol("a sideload block number did not parse".into()))?;
            Ok(SideloadRequest::Block(number))
        }
        other => Err(Error::Protocol(format!(
            "during a sideload the device wrote `{}`, which is neither a block number nor an \
             ending",
            String::from_utf8_lossy(other).escape_debug()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The constants are the four ASCII letters of their names, little-endian.
    #[test]
    fn each_command_is_its_name_in_ascii() {
        for (command, name) in [
            (A_CNXN, "CNXN"),
            (A_AUTH, "AUTH"),
            (A_OPEN, "OPEN"),
            (A_OKAY, "OKAY"),
            (A_CLSE, "CLSE"),
            (A_WRTE, "WRTE"),
        ] {
            assert_eq!(command.to_le_bytes(), name.as_bytes());
            assert_eq!(command_name(command), name);
        }
        assert_eq!(command_name(0x1234), "0x00001234");
    }

    #[test]
    fn a_header_carries_its_length_its_sum_and_its_inverted_command() {
        let bytes = header(A_OPEN, 1, 0, b"abc");
        assert_eq!(bytes.len(), HEADER_LEN);
        assert_eq!(&bytes[0..4], b"OPEN");
        assert_eq!(&bytes[4..8], &1u32.to_le_bytes());
        assert_eq!(&bytes[12..16], &3u32.to_le_bytes());
        assert_eq!(&bytes[16..20], &(97u32 + 98 + 99).to_le_bytes());
        assert_eq!(&bytes[20..24], &(A_OPEN ^ 0xffff_ffff).to_le_bytes());

        let parsed = parse_header(&bytes).unwrap();
        assert_eq!(parsed.command, A_OPEN);
        assert_eq!(parsed.arg0, 1);
        assert_eq!(parsed.data_length, 3);
    }

    #[test]
    fn a_header_with_a_wrong_magic_or_an_unknown_command_is_a_protocol_error() {
        let mut bytes = header(A_WRTE, 1, 2, &[]);
        bytes[20] ^= 1;
        assert!(matches!(parse_header(&bytes), Err(Error::Protocol(_))));

        let stls = 0x534c_5453u32;
        let bytes = header(stls, 0, 0, &[]);
        assert!(matches!(parse_header(&bytes), Err(Error::Protocol(_))));

        assert!(matches!(parse_header(&[0; 23]), Err(Error::Protocol(_))));
    }

    #[test]
    fn the_checksum_is_a_byte_sum_that_wraps() {
        assert_eq!(checksum(&[]), 0);
        assert_eq!(checksum(&[0xff; 4]), 4 * 0xff);
        assert_eq!(checksum(&[1, 2, 3]), 6);
    }

    #[test]
    fn a_service_ends_in_a_nul() {
        assert_eq!(
            service("reboot:bootloader"),
            b"reboot:bootloader\0".to_vec()
        );
        assert_eq!(sideload_service(1234), "sideload-host:1234:65536");
    }

    /// A banner names the state and lists the properties, with the device's
    /// codename among them.
    #[test]
    fn a_banner_reads_the_state_and_the_device() {
        let banner = Banner::parse(
            b"sideload::ro.product.name=lineage_dumpling;ro.product.model=ONEPLUS A5010;\
              ro.product.device=dumpling;features=cmd\0",
        );
        assert_eq!(banner.state, "sideload");
        assert_eq!(banner.device(), Some("dumpling"));
        assert_eq!(banner.property("ro.product.model"), Some("ONEPLUS A5010"));

        let bare = Banner::parse(b"sideload::");
        assert_eq!(bare.state, "sideload");
        assert_eq!(bare.device(), None);
    }

    /// The device wrote the banner, and a person reads its state and its device on
    /// a plan. An escape sequence in either comes back with no control character.
    #[test]
    fn a_banner_carries_no_control_character() {
        let banner = Banner::parse(
            b"side\x1b[2Jload::ro.product.device=dump\x1b]0x\x07ling;ro.product.mo\x9bdel=A\0",
        );
        let clean = |text: &str| !text.chars().any(char::is_control);
        assert!(clean(&banner.state), "{:?}", banner.state);
        for (key, value) in &banner.properties {
            assert!(clean(key) && clean(value), "{key:?}={value:?}");
        }
        assert_eq!(banner.state, "side\u{fffd}[2Jload");
        assert_eq!(banner.device(), Some("dump\u{fffd}]0x\u{fffd}ling"));
    }

    #[test]
    fn a_sideload_request_is_a_block_or_an_ending() {
        assert_eq!(
            parse_sideload_request(b"00000023").unwrap(),
            SideloadRequest::Block(23)
        );
        assert_eq!(
            parse_sideload_request(b"DONEDONE").unwrap(),
            SideloadRequest::Done
        );
        assert_eq!(
            parse_sideload_request(b"FAILFAIL").unwrap(),
            SideloadRequest::Failed
        );
        assert!(parse_sideload_request(b"0000002").is_err());
        assert!(parse_sideload_request(b"0000002x").is_err());
    }
}
