//! UF2, the file a UF2 bootloader takes: a list of 512-byte blocks, each naming the
//! flash address its payload goes to.
//!
//! A UF2 bootloader presents a USB drive, and unpacks a file copied to it as the
//! file arrives. Each block's payload is written at the address the block names,
//! and the file itself is never stored. Written raw, a UF2 file puts its block
//! headers on the flash with its payloads. [`contents`](super::contents) names a
//! UF2 file from its first block, and
//! [`image_refusal`](crate::verbs::image_refusal) refuses one for a raw write.
//!
//! The layout is Microsoft's UF2 specification **\[DOC\]**. Every field is a
//! little-endian `u32`:
//!
//! | Offset | Field |
//! |---|---|
//! | 0 | `0x0A324655`, which reads `UF2` and a line feed |
//! | 4 | `0x9E5D5157` |
//! | 8 | Flags |
//! | 12 | The flash address the payload goes to |
//! | 16 | The payload's length, at most 476 |
//! | 20 | The block's number, counted from 0 |
//! | 24 | How many blocks the file holds |
//! | 28 | A family ID, a file size, or zero, as the flags say |
//! | 32 | The payload, padded with zeros to 476 bytes |
//! | 508 | `0x0AB16F30` |
//!
//! A family ID names the microcontroller family a file is built for. A bootloader
//! skips a block whose family is not its own, so one file can carry images for
//! several families. [`family_name`] names the common families from the
//! specification's list.

/// How long a UF2 block is.
pub const BLOCK_LEN: usize = 512;

/// The first magic number, at byte 0.
pub const MAGIC_START0: u32 = 0x0a32_4655;

/// The second magic number, at byte 4.
pub const MAGIC_START1: u32 = 0x9e5d_5157;

/// The final magic number, at byte 508.
pub const MAGIC_END: u32 = 0x0ab1_6f30;

/// The longest payload a block carries.
pub const PAYLOAD_MAX: usize = 476;

/// The flag that marks a block a bootloader skips, such as embedded source or
/// debug information.
pub const FLAG_NOT_MAIN_FLASH: u32 = 0x0000_0001;

/// The flag that marks a block of a file container, whose word at 28 is a file
/// size.
pub const FLAG_FILE_CONTAINER: u32 = 0x0000_1000;

/// The flag that says the word at 28 is a family ID.
pub const FLAG_FAMILY_ID: u32 = 0x0000_2000;

/// One UF2 block, read from its 512 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block<'a> {
    /// The block's flags.
    pub flags: u32,
    /// The flash address the payload goes to.
    pub address: u32,
    /// The payload, as long as the block says it is.
    pub payload: &'a [u8],
    /// The block's number, counted from 0.
    pub number: u32,
    /// How many blocks the file holds, as this block records it.
    pub count: u32,
    /// The family the block is built for, when its flags say it names one.
    pub family: Option<u32>,
}

impl<'a> Block<'a> {
    /// Read the block that begins `bytes`, or `None` when `bytes` does not begin
    /// with one.
    ///
    /// A block carries all three magic numbers, and a payload no longer than its
    /// data area.
    pub fn parse(bytes: &'a [u8]) -> Option<Block<'a>> {
        if !is_block(bytes) {
            return None;
        }
        let length = word(bytes, 16)? as usize;
        if length > PAYLOAD_MAX {
            return None;
        }
        let flags = word(bytes, 8)?;
        Some(Block {
            flags,
            address: word(bytes, 12)?,
            payload: &bytes[32..32 + length],
            number: word(bytes, 20)?,
            count: word(bytes, 24)?,
            family: (flags & FLAG_FAMILY_ID != 0)
                .then(|| word(bytes, 28))
                .flatten(),
        })
    }
}

/// Whether `bytes` begins with the three magic numbers of a UF2 block.
///
/// It reads the magic numbers alone. [`Block::parse`] also checks the payload's
/// length.
pub fn is_block(bytes: &[u8]) -> bool {
    word(bytes, 0) == Some(MAGIC_START0)
        && word(bytes, 4) == Some(MAGIC_START1)
        && word(bytes, 508) == Some(MAGIC_END)
}

/// The name of the microcontroller family `id` stands for, or `None` for an ID
/// this list does not hold.
///
/// The IDs are the specification's family list **\[DOC\]**, for the families of
/// Raspberry Pi, Nordic, Microchip, Espressif, ST, NXP and Renesas parts.
pub fn family_name(id: u32) -> Option<&'static str> {
    FAMILIES
        .iter()
        .find(|(family, _)| *family == id)
        .map(|(_, name)| *name)
}

/// The family IDs [`family_name`] knows, and the parts each stands for.
const FAMILIES: &[(u32, &str)] = &[
    (0xe48b_ff56, "the Raspberry Pi RP2040"),
    (
        0xe48b_ff57,
        "Raspberry Pi microcontrollers, as an absolute download",
    ),
    (
        0xe48b_ff58,
        "Raspberry Pi microcontrollers, as a data partition download",
    ),
    (
        0xe48b_ff59,
        "the Raspberry Pi RP2350, as a secure Arm image",
    ),
    (0xe48b_ff5a, "the Raspberry Pi RP2350, as a RISC-V image"),
    (
        0xe48b_ff5b,
        "the Raspberry Pi RP2350, as a non-secure Arm image",
    ),
    (0x1b57_745f, "the Nordic nRF52"),
    (0xada5_2840, "the Nordic nRF52840"),
    (0x621e_937a, "the Nordic nRF52833"),
    (0x7272_1d4e, "the Nordic nRF52832-xxAA"),
    (0x6f75_2678, "the Nordic nRF52832-xxAB"),
    (0x820d_9a5f, "the Nordic nRF52820"),
    (0x68ed_2b88, "the Microchip SAMD21"),
    (0x5511_4460, "the Microchip SAMD51"),
    (0x1851_780a, "the Microchip SAML21"),
    (0x1c5f_21b0, "the ESP32"),
    (0xbfdd_4eee, "the ESP32-S2"),
    (0xc47e_5767, "the ESP32-S3"),
    (0xd42b_a06c, "the ESP32-C3"),
    (0x2b88_d29c, "the ESP32-C2"),
    (0x540d_df62, "the ESP32-C6"),
    (0x3327_26f6, "the ESP32-H2"),
    (0x3d30_8e94, "the ESP32-P4"),
    (0xf71c_0343, "the ESP32-C5"),
    (0x77d8_50c4, "the ESP32-C61"),
    (0x7eab_61ed, "the ESP8266"),
    (0x6478_24b6, "the ST STM32F0"),
    (0x5ee2_1072, "the ST STM32F103"),
    (0x5d1a_0a2e, "the ST STM32F2"),
    (0x6b84_6188, "the ST STM32F3"),
    (0x5775_5a57, "the ST STM32F4"),
    (0x6d09_22fa, "the ST STM32F407"),
    (0x53b8_0f00, "the ST STM32F7"),
    (0x300f_5633, "the ST STM32G0"),
    (0x4c71_240a, "the ST STM32G4"),
    (0x6db6_6082, "the ST STM32H7"),
    (0x202e_3a91, "the ST STM32L0"),
    (0x1e1f_432d, "the ST STM32L1"),
    (0x00ff_6919, "the ST STM32L4"),
    (0x0424_0bdf, "the ST STM32L5"),
    (0x70d1_6653, "the ST STM32WB"),
    (0x2146_0ff0, "the ST STM32WL"),
    (0x2abc_77ec, "the NXP LPC55"),
    (0x4fb2_d5bd, "the NXP i.MX RT10xx"),
    (0x7be8_976d, "the Renesas RA4M1"),
];

/// A little-endian `u32` at `at`, or `None` past the end.
fn word(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::uf2_block as block;

    #[test]
    fn a_block_reads_its_fields() {
        let bytes = block(
            FLAG_FAMILY_ID,
            0x1000_0000,
            &[0xaa; 256],
            3,
            1024,
            0xe48b_ff56,
        );
        let parsed = Block::parse(&bytes).expect("a block");
        assert_eq!(parsed.flags, FLAG_FAMILY_ID);
        assert_eq!(parsed.address, 0x1000_0000);
        assert_eq!(parsed.payload, &[0xaa; 256][..]);
        assert_eq!(parsed.number, 3);
        assert_eq!(parsed.count, 1024);
        assert_eq!(parsed.family, Some(0xe48b_ff56));
        assert_eq!(family_name(0xe48b_ff56), Some("the Raspberry Pi RP2040"));
    }

    /// The word at 28 is a family only when the flags say so.
    #[test]
    fn the_word_at_28_is_a_family_only_when_flagged() {
        let sized = block(FLAG_FILE_CONTAINER, 0, &[1, 2, 3, 4], 0, 1, 4096);
        assert_eq!(Block::parse(&sized).expect("a block").family, None);
        let bare = block(0, 0x2000, &[0; 256], 0, 1, 0);
        assert_eq!(Block::parse(&bare).expect("a block").family, None);
    }

    #[test]
    fn a_block_needs_all_three_magics_and_a_payload_that_fits() {
        let good = block(0, 0, &[0; 256], 0, 1, 0);
        for at in [0, 4, 508] {
            let mut broken = good.clone();
            broken[at] ^= 0xff;
            assert!(!is_block(&broken), "magic at {at}");
            assert_eq!(Block::parse(&broken), None, "magic at {at}");
        }
        assert!(!is_block(&good[..511]), "a block cut short");

        let mut long = good.clone();
        long[16..20].copy_from_slice(&(PAYLOAD_MAX as u32 + 1).to_le_bytes());
        assert!(is_block(&long));
        assert_eq!(Block::parse(&long), None);
    }

    #[test]
    fn an_unlisted_family_has_no_name() {
        assert_eq!(family_name(0x1234_5678), None);
        assert_eq!(family_name(0xada5_2840), Some("the Nordic nRF52840"));
    }
}
