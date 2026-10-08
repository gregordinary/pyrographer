//! The MediaTek BootROM's UART protocol, as a host speaks it to load and run a
//! program.
//!
//! A MediaTek SoC's BootROM listens on its debug UART for a handshake for a short
//! time after power-on. A host that answers in time can ask what chip it is, load a
//! program into SRAM as a "download agent", and jump to it. The MediaTek RAM boot
//! loads TF-A's BL2 this way. This module is the sans-I/O half. It holds the
//! handshake, the command bytes, the layout of each answer, the status words, and
//! the BootROM's checksum.
//!
//! The protocol echoes. After the handshake, every byte the host sends comes back,
//! a field at a time. The host checks each echo before it sends the next field.
//! Fields and answers are big-endian, and a status word of [`OK`] is success. The
//! driver in [`bootstrap::mediatek`](crate::bootstrap::mediatek) runs the exchanges.
//! This module frames and parses them, so the tests assert exact bytes with no
//! serial line.
//!
//! | Command | Byte | The host sends | The BootROM answers |
//! |---|---|---|---|
//! | [`GET_HW_CODE`] | `FD` | -- | code, status |
//! | [`GET_VERSIONS`] | `FC` | -- | sub-code, hardware version, software version, status |
//! | [`GET_TARGET_CONFIG`] | `D8` | -- | config (`u32`), status |
//! | [`SET_BAUD`] | `DC` | rate (`u32`) | status |
//! | [`SEND_DA`] | `D7` | address, length, signature length (`u32` each), then the bytes | status, then checksum and status |
//! | [`JUMP_DA64`] | `DE` | address (`u32`), [`MODE_AARCH64`], [`CONFIRM_AARCH64`] | a status after each of the last two |
//!
//! # Confidence
//!
//! The command bytes, the answers' layouts, the target-config bits and the status
//! words come from community tools, mtkclient and mtk_uartboot, read for their
//! behavior. **\[COMMUNITY\]**
//!
//! The [`checksum`] is mtkclient's algorithm, and agrees with a public log of an
//! MT7986 UART boot. The BootROM there answered `0xaf88` for a BL2 whose words XOR
//! to exactly that.
//!
//! The AArch64 jump is **\[CONTESTED\]**. mtk_uartboot, which runs on this family,
//! sends [`CONFIRM_AARCH64`] after the mode byte and reads a second status.
//! mtkclient sends neither. This module follows mtk_uartboot. The value `0x64` is
//! also the one U-Boot's `tools/mtk_image.h` gives the BootROM's own setting for an
//! AArch64 jump, `GFH_BROM_CFG_JUMP_BL_ARM64`.
//!
//! No board has answered pyrographer yet. Everything here is **\[UNVERIFIED\]**
//! until a wire log from one pins it.

use crate::{Error, Result};

/// The four bytes the host sends, one at a time, to reach the BootROM.
///
/// The BootROM answers each with [`answer`], its bitwise complement. A wrong
/// answer, or none, means the host starts again from the first byte.
/// **\[COMMUNITY\]**
pub const HANDSHAKE: [u8; 4] = [0xa0, 0x0a, 0x50, 0x05];

/// The BootROM's answer to one handshake byte: its bitwise complement.
///
/// `0xa0` is answered `0x5f`, and so on through `0xfa`.
pub const fn answer(sent: u8) -> u8 {
    !sent
}

/// Ask for the chip's hardware code.
pub const GET_HW_CODE: u8 = 0xfd;
/// Ask for the chip's sub-code and its hardware and software versions.
pub const GET_VERSIONS: u8 = 0xfc;
/// Ask whether secure boot or an authorization is required.
pub const GET_TARGET_CONFIG: u8 = 0xd8;
/// Change the line's rate. mtkclient names it `UART1_SET_BAUDRATE`. MediaTek
/// numbers its UARTs from 1, so this is the debug UART the host is on.
pub const SET_BAUD: u8 = 0xdc;
/// Load a download agent into memory.
pub const SEND_DA: u8 = 0xd7;
/// Jump to a loaded agent, in the mode the next byte names.
pub const JUMP_DA64: u8 = 0xde;

/// The mode byte [`JUMP_DA64`] takes for an AArch64 jump.
pub const MODE_AARCH64: u8 = 0x01;

/// The byte that confirms an AArch64 jump, sent after the mode byte's status.
/// **\[CONTESTED\]**, as the module documentation says.
pub const CONFIRM_AARCH64: u8 = 0x64;

/// The status word that means success.
pub const OK: u16 = 0;

/// How many bytes answer [`GET_HW_CODE`]: the code and a status.
pub const HW_CODE_ANSWER: usize = 4;
/// How many bytes answer [`GET_VERSIONS`]: three words and a status.
pub const VERSIONS_ANSWER: usize = 8;
/// How many bytes answer [`GET_TARGET_CONFIG`]: the config word and a status.
pub const TARGET_CONFIG_ANSWER: usize = 6;
/// How many bytes a status word takes.
pub const STATUS: usize = 2;
/// How many bytes answer the end of a [`SEND_DA`]: the checksum and a status.
pub const SEND_DA_ANSWER: usize = 4;

/// What the BootROM says the chip is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    /// The hardware code, which names the chip: `0x7986` for an MT7986.
    pub hw_code: u16,
    /// The hardware sub-code.
    pub sub_code: u16,
    /// The hardware version, which names the silicon revision.
    pub hw_version: u16,
    /// The BootROM's software version.
    pub sw_version: u16,
}

impl Identity {
    /// Read the identity out of the answers to [`GET_HW_CODE`] and
    /// [`GET_VERSIONS`].
    ///
    /// Either answer with a status other than [`OK`] is refused with a sentence
    /// that names the status.
    pub fn parse(
        code: &[u8; HW_CODE_ANSWER],
        versions: &[u8; VERSIONS_ANSWER],
    ) -> Result<Identity> {
        check_status("the request for its hardware code", word(code, 2))?;
        check_status("the request for its versions", word(versions, 6))?;
        Ok(Identity {
            hw_code: word(code, 0),
            sub_code: word(versions, 0),
            hw_version: word(versions, 2),
            sw_version: word(versions, 4),
        })
    }
}

impl std::fmt::Display for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "hardware code {:#06x}, sub-code {:#06x}, hardware version {:#06x}, software \
             version {:#06x}",
            self.hw_code, self.sub_code, self.hw_version, self.sw_version
        )
    }
}

/// What the BootROM requires before it runs an agent.
///
/// Its low three bits are the ones a host acts on. Any of them set means the
/// BootROM wants a signed agent or an authorization exchange. **\[COMMUNITY\]**
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetConfig(pub u32);

impl TargetConfig {
    /// Secure boot: the BootROM runs only a signed agent.
    const SECURE_BOOT: u32 = 1 << 0;
    /// Serial link authorization: the host must answer a challenge first.
    const SERIAL_LINK_AUTHORIZATION: u32 = 1 << 1;
    /// Download agent authorization: the agent must carry an authorization.
    const AGENT_AUTHORIZATION: u32 = 1 << 2;

    /// Read the config out of the answer to [`GET_TARGET_CONFIG`].
    ///
    /// An answer with a status other than [`OK`] is refused.
    pub fn parse(answer: &[u8; TARGET_CONFIG_ANSWER]) -> Result<TargetConfig> {
        check_status("the request for its target config", word(answer, 4))?;
        Ok(TargetConfig(u32::from_be_bytes([
            answer[0], answer[1], answer[2], answer[3],
        ])))
    }

    /// Whether secure boot is on.
    pub fn secure_boot(&self) -> bool {
        self.0 & Self::SECURE_BOOT != 0
    }

    /// Whether serial link authorization is on.
    pub fn serial_link_authorization(&self) -> bool {
        self.0 & Self::SERIAL_LINK_AUTHORIZATION != 0
    }

    /// Whether download agent authorization is on.
    pub fn agent_authorization(&self) -> bool {
        self.0 & Self::AGENT_AUTHORIZATION != 0
    }

    /// Why an unsigned agent cannot run on this chip, or `None` when it can.
    ///
    /// A host that sends an unsigned agent and answers no authorization is refused
    /// by any of the three bits. The sentence names each one that is set.
    pub fn refusal(&self) -> Option<String> {
        let set: Vec<&str> = [
            (self.secure_boot(), "secure boot"),
            (
                self.serial_link_authorization(),
                "serial link authorization",
            ),
            (self.agent_authorization(), "download agent authorization"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
        if set.is_empty() {
            return None;
        }
        Some(format!(
            "the BootROM has {} on, so it runs only a signed agent, after an authorization \
             this host does not perform. A RAM boot sends an unsigned BL2, and cannot run on \
             this board",
            set.join(" and ")
        ))
    }
}

impl std::fmt::Display for TargetConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = |on: bool| if on { "on" } else { "off" };
        write!(
            f,
            "target config {:#010x}: secure boot {}, serial link authorization {}, download \
             agent authorization {}",
            self.0,
            state(self.secure_boot()),
            state(self.serial_link_authorization()),
            state(self.agent_authorization())
        )
    }
}

/// Read the checksum out of the answer that ends a [`SEND_DA`].
///
/// An answer with a status other than [`OK`] is refused. The checksum is
/// meaningless then.
pub fn send_da_checksum(answer: &[u8; SEND_DA_ANSWER]) -> Result<u16> {
    check_status("the agent it received", word(answer, 2))?;
    Ok(word(answer, 0))
}

/// The checksum the BootROM computes over an agent it received.
///
/// It is the XOR of the agent's little-endian 16-bit words. The BootROM sends it
/// big-endian. An odd last byte would count as the low byte of a last word, but how
/// the BootROM itself folds one is unknown. A RAM boot's plan therefore refuses an
/// agent of odd length.
///
/// mtkclient computes it this way, and a public log of an MT7986 UART boot agrees.
/// The BootROM there answered `0xaf88` for a BL2 whose words XOR to exactly that.
/// **\[COMMUNITY\]**
pub fn checksum(agent: &[u8]) -> u16 {
    agent
        .chunks(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair.get(1).copied().unwrap_or(0)]))
        .fold(0, |sum, word| sum ^ word)
}

/// Refuse a status other than [`OK`], with a sentence that names it.
///
/// `what` is what the BootROM was answering, as in "the request for its hardware
/// code". A status that community tools name is given that name too.
pub fn check_status(what: &str, status: u16) -> Result<()> {
    if status == OK {
        return Ok(());
    }
    let meaning = match describe_status(status) {
        Some(meaning) => format!(" ({meaning})"),
        None => String::new(),
    };
    Err(Error::Protocol(format!(
        "the BootROM refused {what} with status {status:#06x}{meaning}"
    )))
}

/// What a non-zero status word means, where community tools name it.
///
/// The names come from mtkclient's table, and `0x1d1d` from mtk_uartboot.
/// **\[COMMUNITY\]**
pub fn describe_status(status: u16) -> Option<&'static str> {
    Some(match status {
        0x1d0c => "no authorization is needed",
        0x1d0d => "an authorization is required",
        0x1d0e => "the agent overlaps memory the BootROM uses",
        0x1d0f => "the BootROM will not jump to that address",
        0x1d11 => "the address is not 16-bit aligned",
        0x1d12 => "the BootROM will not load that address and length",
        0x1d1d => "the rate is too high for the BootROM",
        _ => return None,
    })
}

/// The names a BootROM boot header starts with, for every medium it boots from.
///
/// A BL2 built for a flash medium carries one of these headers, which the BootROM
/// reads when it boots from that medium. OpenWrt publishes such a BL2 as
/// `*-preloader.bin`. It cannot run from where a RAM boot loads it, which is the
/// address of the code the header precedes. The names are the ones U-Boot's
/// `tools/mtk_image.h` and `tools/mtk_nand_headers.h` write. **\[COMMUNITY\]**
const BOOT_HEADERS: &[(&[u8], &str)] = &[
    (b"EMMC_BOOT", "an eMMC boot header"),
    (b"SDMMC_BOOT", "an SD card boot header"),
    (b"SF_BOOT", "a SPI NOR boot header"),
    (b"BRLYT", "a BootROM layout header"),
    (b"BOOTLOADER!", "a NAND boot header"),
    (b"NANDCFG!", "a NAND boot header"),
    (b"SPINAND!", "a SPI NAND boot header"),
    // A file-info header's magic, "MMM" and then a version byte.
    (b"MMM", "a BootROM file-info header"),
];

/// The BootROM boot header an image starts with, if it starts with one.
///
/// It returns what the header is, in words a refusal can use: "an eMMC boot
/// header". A raw BL2 starts with code, which none of these names collides with.
pub fn boot_header(image: &[u8]) -> Option<&'static str> {
    BOOT_HEADERS
        .iter()
        .find(|(name, _)| image.starts_with(name))
        .map(|(_, what)| *what)
}

/// Read the big-endian 16-bit word at `at`.
fn word(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each handshake byte is answered by its complement, and the four answers are
    /// the ones the BootROM is reported to give.
    #[test]
    fn the_handshake_is_answered_by_complements() {
        let answers: Vec<u8> = HANDSHAKE.iter().map(|&b| answer(b)).collect();
        assert_eq!(answers, [0x5f, 0xf5, 0xaf, 0xfa]);
    }

    /// The identity is read from two answers, big-endian, with the values a public
    /// MT7986 log shows.
    #[test]
    fn the_identity_is_read_big_endian_from_two_answers() {
        let identity = Identity::parse(
            &[0x79, 0x86, 0x00, 0x00],
            &[0x8a, 0x00, 0xca, 0x01, 0x00, 0x01, 0x00, 0x00],
        )
        .unwrap();
        assert_eq!(
            identity,
            Identity {
                hw_code: 0x7986,
                sub_code: 0x8a00,
                hw_version: 0xca01,
                sw_version: 0x0001,
            }
        );
        assert_eq!(
            identity.to_string(),
            "hardware code 0x7986, sub-code 0x8a00, hardware version 0xca01, software version \
             0x0001"
        );
    }

    /// An answer that carries a refusal is refused, naming the status and, where
    /// it is known, what it means.
    #[test]
    fn a_refusing_status_is_named() {
        let Err(Error::Protocol(message)) =
            Identity::parse(&[0x79, 0x86, 0x1d, 0x0d], &[0; VERSIONS_ANSWER])
        else {
            panic!("a refusing status is an error");
        };
        assert!(message.contains("0x1d0d"), "{message}");
        assert!(message.contains("authorization is required"), "{message}");

        let Err(Error::Protocol(message)) = send_da_checksum(&[0xaf, 0x88, 0x12, 0x34]) else {
            panic!("an unknown refusing status is an error too");
        };
        assert!(message.contains("0x1234"), "{message}");
    }

    /// A clear target config runs an unsigned agent. Each bit set refuses it, and
    /// the refusal names every bit that is set.
    #[test]
    fn any_authorization_bit_refuses_an_unsigned_agent() {
        let clear = TargetConfig::parse(&[0, 0, 0, 0, 0, 0]).unwrap();
        assert_eq!(clear.refusal(), None);
        assert_eq!(
            clear.to_string(),
            "target config 0x00000000: secure boot off, serial link authorization off, \
             download agent authorization off"
        );

        for bit in 0..3 {
            let config = TargetConfig(1 << bit);
            assert!(config.refusal().is_some(), "bit {bit}");
        }
        let all = TargetConfig::parse(&[0, 0, 0, 0x07, 0, 0]).unwrap();
        let refusal = all.refusal().unwrap();
        assert!(
            refusal.contains("secure boot and serial link authorization and download agent"),
            "{refusal}"
        );
        // A bit above the three is not one a host acts on.
        assert_eq!(TargetConfig(0x08).refusal(), None);
    }

    /// The checksum is the XOR of little-endian words: swapping a word's bytes
    /// swaps the checksum's.
    #[test]
    fn the_checksum_xors_little_endian_words() {
        assert_eq!(checksum(&[]), 0);
        assert_eq!(checksum(&[0x34, 0x12]), 0x1234);
        assert_eq!(checksum(&[0x34, 0x12, 0x34, 0x12]), 0);
        assert_eq!(checksum(&[0x01, 0x00, 0x00, 0x80]), 0x8001);
        // An odd last byte is the low byte of a last word.
        assert_eq!(checksum(&[0x00, 0x00, 0xab]), 0x00ab);
    }

    /// The checksum agrees with a public MT7986 log, recomputed from the BL2 that
    /// log ran, where the file is at hand. It is a community build, kept beside the
    /// repository and never in it.
    #[test]
    fn the_checksum_agrees_with_a_public_mt7986_log() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../reference/bpi-r3-uartboot-log/bpi-r3_ram_bl2.bin"
        );
        let Ok(bl2) = std::fs::read(path) else {
            eprintln!("skipped: {path} is not present");
            return;
        };
        assert_eq!(bl2.len(), 189_696);
        assert_eq!(checksum(&bl2), 0xaf88);
        assert_eq!(boot_header(&bl2), None, "a RAM BL2 is raw code");
    }

    /// A BL2 built for a flash medium is recognized by its header's name, and raw
    /// code is not.
    #[test]
    fn a_boot_header_is_recognized_by_its_name() {
        let mut emmc = b"EMMC_BOOT\0\0\0".to_vec();
        emmc.extend([1, 0, 0, 0, 0, 2, 0, 0]);
        assert_eq!(boot_header(&emmc), Some("an eMMC boot header"));
        assert_eq!(
            boot_header(b"SPINAND!\0\0\0\0"),
            Some("a SPI NAND boot header")
        );
        assert_eq!(
            boot_header(&[0x4d, 0x4d, 0x4d, 0x01, 0x38, 0x00]),
            Some("a BootROM file-info header")
        );
        // The first instructions of an AArch64 BL2.
        assert_eq!(boot_header(&[0xf4, 0x03, 0x00, 0xaa, 0xf5, 0x03]), None);
        assert_eq!(boot_header(&[]), None);
    }
}
