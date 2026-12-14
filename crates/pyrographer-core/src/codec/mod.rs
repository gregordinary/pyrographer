//! Sans-I/O codecs: pure byte layouts with no transport.
//!
//! These build and parse byte layouts and perform no I/O. They are therefore
//! unit-tested by asserting exact bytes, with no hardware attached. The module
//! groups them by that property, not by the kind of layout they describe.
//!
//! # Wire formats
//!
//! [`bot`] is the vendor-neutral USB Mass-Storage envelope, and [`rockusb`] is the
//! Rockchip command block carried inside it. [`dfu`] is the standard USB DFU 1.1
//! class protocol an Ingenic board speaks once a DFU-capable U-Boot is running. DFU
//! uses control transfers to an interface, not a bulk pair. [`dfu`] therefore frames
//! SETUP fields rather than a command block.
//!
//! # On-flash formats
//!
//! [`gpt`] is the UEFI GUID Partition Table, [`rkparam`] is Rockchip's own
//! parameter block, and [`mbr`] is the PC's partition table in sector 0. A device
//! stores these, and they are read back through the block interface like any other
//! sectors. They are parsed here for the same reason the wire formats are. Each has
//! an endianness and a layout to get wrong, and testing them needs no device.
//!
//! [`dfu_alt`] is the third partition source, a DFU board's own alt-settings. The
//! device reports these as interface strings and does not store them on the flash.
//! This codec therefore parses a name and an optional range. It also owns the LBA
//! packing that lets a set of alt-settings share the verbs' one flat address space.
//!
//! [`contents`] names what a run of bytes holds, from the magic numbers at its
//! start. A write plan reads it for each partition the write lands in. A raw write
//! reads it to refuse an image that is compressed or archived.
//!
//! [`fat`] reads a FAT volume's boot sector, and finds a name in a FAT12 or FAT16
//! root directory. [`contents`] names a FAT volume through it, and the Block
//! backend reads a UF2 bootloader's drive with it.
//!
//! [`fit`] lists the images in a FIT, U-Boot's Flattened Image Tree, and where
//! each image's bytes lie. A write plan reads it where a Rockchip board keeps
//! U-Boot, to name the images a write covers.
//!
//! [`uf2`] is the file a UF2 bootloader unpacks as it is copied to the bootloader's
//! drive. It is a list of blocks, each naming the flash address it goes to.
//! [`contents`] names one by its first block. [`uimage`] is the header U-Boot's
//! legacy image carries, with a CRC-32 of itself and one of its data.
//! [`uboot_env`] is the block U-Boot saves its variables in, found by the size its
//! CRC-32 holds at.
//!
//! # Bootstrap
//!
//! [`rkboot`] is the loader container `db` takes, and the payload the maskrom
//! download-boot uploads from it: verbatim section bytes plus a trailing CRC-16.
//! The upload sends stored bytes, and does not use [`rc4`].
//!
//! # The ID block and the firmware package
//!
//! [`idb`] lays out the ID block a BootROM reads from sector 64, from a loader
//! container's flash stages. It unscrambles them with [`rc4`], places each image
//! where its `RKNS` header says, and checks every [`sha256`] the header records.
//! [`rkfw`] is the firmware package an SDK build ends in (`update.img`): an `RKFW`
//! header around an `RKAF` archive of partition images.
//!
//! [`ingenic_boot`] is the XBurst boot ROM's `VR_*` vendor command layer. Its six
//! endpoint-0 control requests upload a DRAM-init stage and a DFU-capable U-Boot
//! into memory and jump to it. The board then re-enumerates as a DFU gadget and
//! speaks [`dfu`]. Like [`rkboot`], this layer ends once the board is in a state a
//! flash agent can drive.
//!
//! # StarFive recovery
//!
//! [`xmodem`] is the block the JH7110 BootROM, its recovery agent and a U-Boot SPL
//! receive over UART, and the two YMODEM batch blocks. [`splhdr`] is the 1024-byte
//! header the ROM requires on the first image it loads.
//!
//! # MediaTek RAM boot
//!
//! [`mtk_brom`] is the MediaTek BootROM's UART protocol. It covers the handshake,
//! the commands that identify the chip and load and run a download agent, and the
//! BootROM's checksum. [`mtk_uartdl`] is the UART
//! download in MediaTek's TF-A BL2, which takes the FIP over the same line. The two
//! protocols come from different authors, and each module says what its facts rest
//! on.
//!
//! # Android
//!
//! [`fastboot`] is the fastboot wire: command packets, the five reply prefixes, and
//! the variables a device lists for `getvar:all`. [`sparse`] is the Android sparse
//! image: its chunks indexed, its expanded runs, and its split into downloads that
//! fit a device's limit. [`android_image`] reads what an image file is from its
//! first bytes, and which partitions it belongs in. [`adb`] is the ADB message,
//! the banner a device connects with, and recovery's sideload requests.
//! [`zip`] finds the one stored file an update package names its devices in.
//!
//! # Console
//!
//! [`console`] is the accumulator and byte-oriented matcher a serial console is read
//! through. It holds a transcript, a cursor into it, and the rule that the earliest
//! occurrence in the stream wins. Console output carries no framing, so this codec
//! builds none. It owns the search, which is the part of reading a console that a
//! test can exercise without a board.
//!
//! [`wire`] renders what crossed a serial line, in both directions, as lines of hex
//! and ASCII for a wire log.
//!
//! [`screen`] turns what a serial line printed into lines a person reads, acting on
//! the few control sequences a bootloader draws with. A boot menu therefore reads as
//! its menu, with the selected entry marked, in a window that has no terminal
//! emulator.
//!
//! [`uboot_reply`] reads what U-Boot prints for the commands pyrographer types at its
//! prompt. The value `crc32` prints is one, and the size a TFTP load reports is
//! another.
//!
//! [`ecnt`] reads what an EcoNet vendor U-Boot prints: the boot banner that names
//! its flash, and the answers of its `flash` command. It also reads the two tables
//! the vendor's NAND layer keeps on the chip, the factory bad-block table and the
//! remap table.
//!
//! # Network
//!
//! [`tftp`] is TFTP's packets and its option extension. It also holds both ends of
//! a transfer as state machines: which blocks a sender sends next, and when a
//! receiver acknowledges them.
//!
//! # Checksums
//!
//! [`crc`] is the checksum arithmetic for the on-flash tables, the maskrom payload,
//! the firmware package's archive, and the StarFive header and blocks. Its four
//! checksums are defined together because they are easy to confuse. Two CRC-32s
//! have polynomials one bit apart, and two CRC-16s differ only in their seed.
//! [`sha256`] is the hash an ID block's header names its images by.

pub mod adb;
pub mod android_image;
pub mod bot;
pub mod console;
pub mod contents;
pub mod crc;
pub mod dfu;
pub mod dfu_alt;
pub mod ecnt;
pub mod fastboot;
pub mod fat;
pub mod fit;
pub mod gpt;
pub mod idb;
pub mod ingenic_boot;
pub mod mbr;
pub mod mtk_brom;
pub mod mtk_uartdl;
pub mod rc4;
pub mod rkboot;
pub mod rkfw;
pub mod rkparam;
pub mod rockusb;
pub mod screen;
pub mod sha256;
pub mod sparse;
pub mod splhdr;
pub mod tftp;
pub mod uboot_env;
pub mod uboot_reply;
pub mod uf2;
pub mod uimage;
pub mod wire;
pub mod xmodem;
pub mod zip;

/// `text` with every control character replaced by the replacement character,
/// U+FFFD.
///
/// A name read from a device or a file is shown to a person: a partition's name,
/// a package's model, a volume's label. A control character in one is acted on by
/// the terminal that prints it. An escape sequence in a crafted partition name or
/// firmware package could move the cursor and rewrite the lines of a plan above
/// its prompt. Every such name is passed through this where it is decoded, so no
/// front-end has to remember to.
pub fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() {
                char::REPLACEMENT_CHARACTER
            } else {
                c
            }
        })
        .collect()
}

/// Whether `digits` is one or more hexadecimal digits, and nothing else.
///
/// std's `from_str_radix` also takes a leading `+`, so `"+B"` reads as eleven and
/// `"0x+10"` as sixteen once its prefix is stripped. A number a device, a file or a
/// person writes is never either, and every hexadecimal parser here asks this first.
pub fn is_hex(digits: &str) -> bool {
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `digits` is one or more decimal digits, and nothing else: the decimal
/// counterpart of [`is_hex`], since `str::parse` takes a leading `+` too.
pub fn is_decimal(digits: &str) -> bool {
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// `digits` as a hexadecimal number, or `None` where it is not one ([`is_hex`]) or
/// does not fit 64 bits.
pub fn hex_u64(digits: &str) -> Option<u64> {
    if !is_hex(digits) {
        return None;
    }
    u64::from_str_radix(digits, 16).ok()
}

#[cfg(test)]
mod tests {
    /// A sign is not a digit, in either base.
    #[test]
    fn a_number_is_its_digits_and_nothing_else() {
        assert_eq!(super::hex_u64("1f"), Some(0x1f));
        assert_eq!(super::hex_u64("+1f"), None);
        assert_eq!(super::hex_u64(""), None);
        assert!(super::is_decimal("42"));
        assert!(!super::is_decimal("+42"));
        assert!(!super::is_decimal(""));
    }

    /// A control character becomes the replacement character, and everything else
    /// is kept as it was.
    #[test]
    fn a_control_character_is_not_passed_to_a_terminal() {
        assert_eq!(
            super::printable("boot\x1b[2J\u{7f}\u{9b}A"),
            "boot\u{fffd}[2J\u{fffd}\u{fffd}A"
        );
        assert_eq!(super::printable("rootfs ä"), "rootfs ä");
    }
}
