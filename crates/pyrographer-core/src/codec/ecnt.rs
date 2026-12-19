//! What an EcoNet vendor U-Boot prints, and the two tables its NAND layer keeps.
//!
//! The stock loader of a Gemtek W1700K (Airoha AN7581) is U-Boot 2014.04 with
//! EcoNet's vendor layer. Its banner ends in `AXON`, its prompt is `ECNT> `, and its
//! `flash` command reads, erases and writes SPI-NAND through the vendor's own
//! bad-block layer. Everything here reads what that loader prints, or a table it
//! keeps on the chip, and performs no I/O.
//!
//! # The banner
//!
//! The loader names its flash once, at boot, and no command names it afterward.
//! [`banner`] reads those lines out of the boot log:
//!
//! ```text
//! U-Boot 2014.04-rc1 (May 07 2026 - 04:11:46) AXON 2.5
//! Now running in RAM - U-Boot at: ffdb7000
//! Detected SPI NAND Flash :  _SPI_NAND_DEVICE_ID_W25N04L, Flash Size=0x20000000
//! bmt pool size: 163
//! ```
//!
//! # The `flash` command
//!
//! `flash read <flash> <length> <ram>`, `flash erase <flash> <length>` and
//! `flash write <flash> <length> <ram>` each answer with one line that repeats
//! their values, which [`FlashCommand::echo`] reads back. Every number is
//! hexadecimal. `flash write` follows its line with a row of dots and no line break.
//!
//! The vendor layer can change its own tables during any of the three. A read that
//! meets a worn page retires its block to the pool, and a failed program moves the
//! block. Each prints a line [`REMAP_LINES`] names. [`verdict`] reports one of them
//! before anything else, because it means the medium changed underneath the
//! command.
//!
//! # The tables
//!
//! The vendor layer keeps two tables in page 0 of two blocks at the top of the
//! chip. [`rawb`] reads the factory bad-block table, whose count of factory-bad
//! blocks shifts every later logical block. [`bmt`] reads the remap table, which
//! substitutes a pool block for a block that went bad in service. Each carries a
//! checksum, and a table that fails it does not read. **\[DOC\]** (the vendor driver,
//! Ansuel/atf-airoha at `705478c`, `bmt.c`, read for behavior.) Unit 1's own pages
//! pin both layouts in the tests.
//!
//! Each line quoted here is one the stock loader of unit 1 (a W1700K with a
//! W25N04LV) printed on 2026-12-04.

use super::console::text;

/// What the boot banner says about the loader and its flash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Banner {
    /// The loader's version line, as in `U-Boot 2014.04-rc1 (May 07 2026 -
    /// 04:11:46) AXON 2.5`, where the boot log holds one.
    pub version: Option<String>,
    /// The vendor's name for the flash chip, as in `_SPI_NAND_DEVICE_ID_W25N04L`.
    pub chip: String,
    /// The chip's size in bytes, as the banner gives it.
    pub flash_size: u64,
    /// How many blocks at the top of the chip the vendor keeps as its pool.
    pub pool_blocks: u32,
    /// Where U-Boot relocated itself in RAM, where the boot log says.
    pub relocated_at: Option<u64>,
}

/// The line that names the flash chip and its size.
const DETECTED: &str = "Detected SPI NAND Flash :";

/// The line that gives the pool's size in blocks.
const POOL: &str = "bmt pool size:";

/// The line that gives U-Boot's address in RAM after relocation.
const RELOCATED: &str = "Now running in RAM - U-Boot at:";

/// Read the banner out of a boot log.
///
/// The log can hold more than one boot. The last flash line is read, with the
/// pool line that follows it and the version and relocation lines before it. A log
/// with no flash line, or no pool line after it, reads as [`None`].
pub fn banner(boot_log: &[u8]) -> Option<Banner> {
    let log = text(boot_log);
    let lines: Vec<&str> = log.lines().map(str::trim).collect();
    let detected = lines.iter().rposition(|line| line.starts_with(DETECTED))?;

    let (chip, size) = lines[detected]
        .strip_prefix(DETECTED)?
        .trim()
        .split_once(", Flash Size=")?;
    let chip = chip.trim();
    if chip.is_empty() {
        return None;
    }
    let flash_size = hex(size)?;

    let pool_blocks = lines[detected + 1..].iter().find_map(|line| {
        line.strip_prefix(POOL)
            .and_then(|count| count.trim().parse::<u32>().ok())
    })?;

    let before = &lines[..detected];
    let version = before
        .iter()
        .rev()
        .find(|line| line.starts_with("U-Boot "))
        .map(|line| line.to_string());
    let relocated_at = before
        .iter()
        .rev()
        .find_map(|line| line.strip_prefix(RELOCATED).and_then(hex));

    Some(Banner {
        version,
        chip: chip.to_string(),
        flash_size,
        pool_blocks,
        relocated_at,
    })
}

/// A `flash` command, with the values it is typed with.
///
/// Every offset is a byte offset into the vendor's logical flash, and every
/// address is in the board's RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashCommand {
    /// Copy `len` bytes from the flash at `flash` to RAM at `ram`.
    Read {
        /// Where on the flash.
        flash: u64,
        /// How many bytes.
        len: u64,
        /// Where in RAM.
        ram: u64,
    },
    /// Erase `len` bytes of the flash at `flash`, whole blocks.
    Erase {
        /// Where on the flash.
        flash: u64,
        /// How many bytes.
        len: u64,
    },
    /// Program `len` bytes from RAM at `ram` into the flash at `flash`.
    ///
    /// The vendor's write does not erase first. **\[DOC\]**
    Write {
        /// Where on the flash.
        flash: u64,
        /// How many bytes.
        len: u64,
        /// Where in RAM.
        ram: u64,
    },
}

impl FlashCommand {
    /// The line typed at the prompt: `flash read 0x1d740000 0x1000 0x81800000`.
    ///
    /// The argument order is the flash offset, the length, then the RAM address,
    /// for read and write alike.
    pub fn command(&self) -> String {
        match *self {
            FlashCommand::Read { flash, len, ram } => {
                format!("flash read {flash:#x} {len:#x} {ram:#x}")
            }
            FlashCommand::Erase { flash, len } => format!("flash erase {flash:#x} {len:#x}"),
            FlashCommand::Write { flash, len, ram } => {
                format!("flash write {flash:#x} {len:#x} {ram:#x}")
            }
        }
    }

    /// Whether `line` is this command's own answer, with the values it was typed
    /// with.
    ///
    /// The loader repeats the values under names of its own, and for a write the
    /// source is RAM and the destination is the flash:
    ///
    /// ```text
    /// read: src=0x1d740000, len=0x1000, dst=0x81800000
    /// erase: addr=0x600000, len=0x100000
    /// write: src=0x89000000, len=0x100000, dst=0x600000
    /// ```
    ///
    /// The values are compared as numbers, so `0` and `0x0` both read.
    pub fn echo(&self, line: &str) -> bool {
        let fields = |prefix: &str, names: &[&str]| -> Option<Vec<u64>> {
            let rest = line.trim().strip_prefix(prefix)?;
            let parts: Vec<&str> = rest.split(',').map(str::trim).collect();
            if parts.len() != names.len() {
                return None;
            }
            parts
                .iter()
                .zip(names)
                .map(|(part, name)| part.strip_prefix(name)?.strip_prefix('=').and_then(hex))
                .collect()
        };
        match *self {
            FlashCommand::Read { flash, len, ram } => {
                fields("read:", &["src", "len", "dst"]) == Some(vec![flash, len, ram])
            }
            FlashCommand::Erase { flash, len } => {
                fields("erase:", &["addr", "len"]) == Some(vec![flash, len])
            }
            FlashCommand::Write { flash, len, ram } => {
                fields("write:", &["src", "len", "dst"]) == Some(vec![ram, len, flash])
            }
        }
    }
}

/// What the vendor layer prints when it changes its own tables, or tries to:
///
/// - `exceeded threshold` and `read fail at page`: a read met a page whose ECC
///   corrected too many bit flips. The driver retires the block to a pool block,
///   copies nothing, and writes a new remap table.
/// - `write fail at page`: a program failed, and the driver moves the block.
/// - `Update BMT`: the remap table was rewritten, with `success` or `fail` after it.
///
/// **\[DOC\]** (the vendor driver, read for behavior.) None has been seen on a
/// board.
pub const REMAP_LINES: [&str; 4] = [
    "exceeded threshold",
    "read fail at page",
    "write fail at page",
    "Update BMT",
];

/// What a `flash` command's output says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The command's own line, with the values typed, and nothing else but a write's
    /// dots.
    Done,
    /// A line from [`REMAP_LINES`]: the vendor layer changed its tables, or tried
    /// to.
    Remapped(String),
    /// Output that is neither, quoted.
    Unread(String),
}

/// Read what `command` printed.
///
/// A [`REMAP_LINES`] line anywhere wins. Otherwise the first line must be the
/// command's own answer, as [`FlashCommand::echo`] reads it, and any line after it
/// must be dots and nothing else. Anything else is [`Verdict::Unread`], because a
/// verdict the agent cannot read is not one it can act on.
pub fn verdict(printed: &[u8], command: &FlashCommand) -> Verdict {
    let lines: Vec<&[u8]> = printed
        .split(|&b| b == b'\n')
        .map(|line| line.trim_ascii())
        .filter(|line| !line.is_empty())
        .collect();

    for line in &lines {
        let line = text(line);
        if REMAP_LINES.iter().any(|marker| line.contains(marker)) {
            return Verdict::Remapped(line);
        }
    }

    let Some((first, rest)) = lines.split_first() else {
        return Verdict::Unread("nothing".to_string());
    };
    if !command.echo(&text(first)) {
        return Verdict::Unread(text(printed).trim().to_string());
    }
    // A raw byte comparison: an unprintable byte shown as text would read as a dot.
    if rest.iter().all(|line| line.iter().all(|&b| b == b'.')) {
        Verdict::Done
    } else {
        Verdict::Unread(text(printed).trim().to_string())
    }
}

/// How many bytes of a page the factory bad-block table takes.
pub const RAWB_LEN: usize = 512;

/// How many block numbers the factory bad-block table has room for.
pub const RAWB_ENTRIES: usize = 250;

/// Where the factory bad-block table's block numbers begin.
const RAWB_TABLE: usize = 12;

/// The factory bad-block table: the blocks the chip shipped bad.
///
/// Every logical block past a factory-bad block is shifted up one physical block,
/// from block 1 on. Block 0 never moves. **\[DOC\]**
///
/// | Offset | Size | Field |
/// |---|---|---|
/// | 0x000 | 4 | `RAWB` |
/// | 0x004 | 4 | Checksum, u32 little-endian |
/// | 0x008 | 1 | Version |
/// | 0x009 | 1 | Count of factory-bad blocks, at most 250 |
/// | 0x00A | 2 | Reserved |
/// | 0x00C | 500 | 250 block numbers, u16 little-endian, ascending |
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rawb {
    /// The table's version.
    pub version: u8,
    /// The factory-bad blocks, in ascending order.
    pub bad: Vec<u16>,
}

/// Read the factory bad-block table from the start of a page.
///
/// It reads only where every check holds:
///
/// - The signature and the checksum
/// - A nonzero version
/// - A count of at most 250
/// - Block numbers that ascend and lie below `system_blocks`, the first block of
///   the pool
///
/// The checksum is a 16-bit sum of the version byte, the count byte, and all 500
/// table bytes, stored in a u32. **\[DOC\]**
pub fn rawb(page: &[u8], system_blocks: u32) -> Option<Rawb> {
    let page = page.get(..RAWB_LEN)?;
    if &page[..4] != b"RAWB" {
        return None;
    }
    let stored = u32::from_le_bytes(page[4..8].try_into().ok()?);
    let version = page[8];
    let count = usize::from(page[9]);
    let sum = page[RAWB_TABLE..].iter().fold(
        u16::from(version).wrapping_add(u16::from(page[9])),
        |sum, &b| sum.wrapping_add(u16::from(b)),
    );
    if stored != u32::from(sum) || version == 0 || count > RAWB_ENTRIES {
        return None;
    }

    let bad: Vec<u16> = page[RAWB_TABLE..RAWB_TABLE + 2 * count]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect();
    let ascending = bad.windows(2).all(|pair| pair[0] < pair[1]);
    let inside = bad.iter().all(|&block| u32::from(block) < system_blocks);
    (ascending && inside).then_some(Rawb { version, bad })
}

/// Where the remap table's entries begin.
pub const BMT_HEADER_LEN: usize = 20;

/// How many bytes the remap table takes for a pool of `pool_blocks`.
///
/// A pool too large for a `usize` to count saturates rather than wraps. On a
/// 32-bit target such as `wasm32`, it then names a length no page holds, and
/// [`bmt`] reads no table.
pub fn bmt_len(pool_blocks: u32) -> usize {
    (pool_blocks as usize)
        .saturating_mul(4)
        .saturating_add(BMT_HEADER_LEN)
}

/// The remap table: which pool block stands in for each block that went bad in
/// service.
///
/// | Offset | Size | Field |
/// |---|---|---|
/// | 0x000 | 3 | `BMT` |
/// | 0x003 | 1 | Version |
/// | 0x004 | 1 | A count the writer never fills, `ff` |
/// | 0x005 | 1 | How many entries are in use |
/// | 0x006 | 1 | Checksum, u8 |
/// | 0x014 | 4 each | One entry per pool block: u16 `from`, u16 `to`, little-endian |
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bmt {
    /// The table's version.
    pub version: u8,
    /// The entries in use: a block, and the pool block that stands in for it.
    pub mapped: Vec<(u16, u16)>,
}

/// Read the remap table from the start of a page, for a pool of `pool_blocks`.
///
/// It reads only where the signature and the checksum hold, and the count of
/// entries in use fits the pool. A reader that assumes a pool of 250 blocks reads
/// a W25N04LV unit's table as damaged, because its pool is 163.
///
/// The checksum is an 8-bit sum of the version byte, the count, and the bytes of
/// one entry for each block of the pool. **\[DOC\]**
pub fn bmt(page: &[u8], pool_blocks: u32) -> Option<Bmt> {
    let page = page.get(..bmt_len(pool_blocks))?;
    if &page[..3] != b"BMT" {
        return None;
    }
    let version = page[3];
    let count = page[5];
    let sum = page[BMT_HEADER_LEN..]
        .iter()
        .fold(version.wrapping_add(count), |sum, &b| sum.wrapping_add(b));
    if sum != page[6] || u32::from(count) > pool_blocks {
        return None;
    }
    let mapped = page[BMT_HEADER_LEN..]
        .as_chunks::<4>()
        .0
        .iter()
        .take(usize::from(count))
        .map(|&[a, b, c, d]| (u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d])))
        .collect();
    Some(Bmt { version, mapped })
}

/// A number written in hexadecimal, with or without `0x`.
fn hex(digits: &str) -> Option<u64> {
    let digits = digits.trim();
    let digits = digits.strip_prefix("0x").unwrap_or(digits);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(digits, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unit 1's banner, as its stock loader printed it at every boot (log A).
    const BOOT: &[u8] = b"U-Boot 2014.04-rc1 (May 07 2026 - 04:11:46) AXON 2.5\r\n\
        \r\n\
        DRAM:  2 GiB\r\n\
        AN7581GT\r\n\
        Now running in RAM - U-Boot at: ffdb7000\r\n\
        spi_nand_probe: mfr_id=0xef, dev_id=0x8b 0x23\r\n\
        Set ECC threshold = 0x60\r\n\
        [SPI Nand] Disable BRC\r\n\
        Support SPI NAND erase statistic.\r\n\
        Using Flash ECC.\r\n\
        Detected SPI NAND Flash :  _SPI_NAND_DEVICE_ID_W25N04L, Flash Size=0x20000000\r\n\
        bmt pool size: 163 \r\n\
        BMT & BBT Init Success \r\n\
        In:    serial\r\n";

    /// Unit 1's factory bad-block table: one factory-bad block, 1024 (log C).
    fn unit1_rawb() -> Vec<u8> {
        let mut page = vec![0u8; 4096];
        page[..12].copy_from_slice(&[
            0x52, 0x41, 0x57, 0x42, 0x06, 0x00, 0x00, 0x00, 0x01, 0x01, 0xff, 0xff,
        ]);
        page[12..14].copy_from_slice(&[0x00, 0x04]);
        page[512..].fill(0xff);
        page
    }

    /// Unit 1's remap table: version 1, nothing mapped, a pool of 163 (log C).
    fn unit1_bmt() -> Vec<u8> {
        let mut page = vec![0xffu8; 4096];
        page[..7].copy_from_slice(&[0x42, 0x4d, 0x54, 0x01, 0xff, 0x00, 0x01]);
        page[20..0x2a0].fill(0);
        page
    }

    #[test]
    fn the_banner_names_the_chip_its_size_and_the_pool() {
        let banner = banner(BOOT).expect("unit 1's banner reads");
        assert_eq!(banner.chip, "_SPI_NAND_DEVICE_ID_W25N04L");
        assert_eq!(banner.flash_size, 0x2000_0000);
        assert_eq!(banner.pool_blocks, 163);
        assert_eq!(banner.relocated_at, Some(0xffdb_7000));
        assert_eq!(
            banner.version.as_deref(),
            Some("U-Boot 2014.04-rc1 (May 07 2026 - 04:11:46) AXON 2.5")
        );
    }

    #[test]
    fn the_last_boot_in_a_log_is_the_one_read() {
        let mut log = BOOT.to_vec();
        log.extend_from_slice(b"resetting ...\r\n");
        let second = String::from_utf8_lossy(BOOT).replace("pool size: 163", "pool size: 250");
        log.extend_from_slice(second.as_bytes());
        assert_eq!(banner(&log).unwrap().pool_blocks, 250);
    }

    #[test]
    fn a_log_without_the_flash_or_the_pool_has_no_banner() {
        assert_eq!(banner(b"ECNT> "), None);
        let cut = &BOOT[..BOOT.len() - 60];
        assert_eq!(banner(cut), None, "the pool line is missing");
    }

    #[test]
    fn each_command_is_typed_with_its_flash_offset_first() {
        let read = FlashCommand::Read {
            flash: 0x1d74_0000,
            len: 0x1000,
            ram: 0x8180_0000,
        };
        assert_eq!(read.command(), "flash read 0x1d740000 0x1000 0x81800000");
        let erase = FlashCommand::Erase {
            flash: 0x60_0000,
            len: 0x10_0000,
        };
        assert_eq!(erase.command(), "flash erase 0x600000 0x100000");
        let write = FlashCommand::Write {
            flash: 0x60_0000,
            len: 0x10_0000,
            ram: 0x8900_0000,
        };
        assert_eq!(write.command(), "flash write 0x600000 0x100000 0x89000000");
    }

    #[test]
    fn each_command_reads_its_own_answer_from_unit_1() {
        let read = FlashCommand::Read {
            flash: 0x1d74_0000,
            len: 0x1000,
            ram: 0x8180_0000,
        };
        assert_eq!(
            verdict(b"read: src=0x1d740000, len=0x1000, dst=0x81800000", &read),
            Verdict::Done
        );
        let erase = FlashCommand::Erase {
            flash: 0x60_0000,
            len: 0x10_0000,
        };
        assert_eq!(
            verdict(b"erase: addr=0x600000, len=0x100000", &erase),
            Verdict::Done
        );
        // The dots follow the line, and the prompt follows the dots (log D).
        let write = FlashCommand::Write {
            flash: 0x60_0000,
            len: 0x10_0000,
            ram: 0x8900_0000,
        };
        assert_eq!(
            verdict(
                b"write: src=0x89000000, len=0x100000, dst=0x600000\r\n.............",
                &write
            ),
            Verdict::Done
        );
    }

    #[test]
    fn an_answer_with_other_values_is_not_the_commands() {
        let read = FlashCommand::Read {
            flash: 0x40_0000,
            len: 0x4_0000,
            ram: 0x8180_0000,
        };
        assert!(matches!(
            verdict(b"read: src=0x400000, len=0x40000, dst=0x81900000", &read),
            Verdict::Unread(_)
        ));
        // A write's source is RAM and its destination is the flash, not the other
        // way around.
        let write = FlashCommand::Write {
            flash: 0x60_0000,
            len: 0x10_0000,
            ram: 0x8900_0000,
        };
        assert!(matches!(
            verdict(
                b"write: src=0x600000, len=0x100000, dst=0x89000000\r\n...",
                &write
            ),
            Verdict::Unread(_)
        ));
        // Zero reads in either spelling.
        let zero = FlashCommand::Read {
            flash: 0,
            len: 0x4_0000,
            ram: 0x8180_0000,
        };
        assert_eq!(
            verdict(b"read: src=0, len=0x40000, dst=0x81800000", &zero),
            Verdict::Done
        );
    }

    #[test]
    fn a_remap_line_wins_over_the_answer() {
        let read = FlashCommand::Read {
            flash: 0x40_0000,
            len: 0x4_0000,
            ram: 0x8180_0000,
        };
        let printed = b"read: src=0x400000, len=0x40000, dst=0x81800000\r\n\
            ECC exceeded threshold at page 0x1000\r\n\
            Update BMT success\r\n";
        assert_eq!(
            verdict(printed, &read),
            Verdict::Remapped("ECC exceeded threshold at page 0x1000".to_string())
        );
    }

    #[test]
    fn anything_but_dots_after_the_answer_is_unread() {
        let erase = FlashCommand::Erase {
            flash: 0x60_0000,
            len: 0x4_0000,
        };
        assert!(matches!(
            verdict(
                b"erase: addr=0x600000, len=0x40000\r\nsomething else",
                &erase
            ),
            Verdict::Unread(_)
        ));
        // An unprintable byte is not a dot, though text would show it as one.
        assert!(matches!(
            verdict(b"erase: addr=0x600000, len=0x40000\r\n..\x01..", &erase),
            Verdict::Unread(_)
        ));
        assert_eq!(verdict(b"", &erase), Verdict::Unread("nothing".to_string()));
    }

    #[test]
    fn unit_1s_factory_bad_block_table_reads() {
        let table = rawb(&unit1_rawb(), 1885).expect("unit 1's RAWB checks");
        assert_eq!(table.version, 1);
        assert_eq!(table.bad, vec![1024]);
    }

    #[test]
    fn a_factory_bad_block_table_that_fails_a_check_does_not_read() {
        let good = unit1_rawb();

        let mut sum = good.clone();
        sum[4] = 0x07;
        assert_eq!(rawb(&sum, 1885), None, "the checksum");

        let mut signature = good.clone();
        signature[0] = b'X';
        assert_eq!(rawb(&signature, 1885), None, "the signature");

        // A block at or past the pool is not a block the table can shift past.
        assert_eq!(rawb(&good, 1024), None, "inside the system blocks");

        // Two entries out of order, with the checksum made to hold.
        let mut order = good.clone();
        order[9] = 2;
        order[12..16].copy_from_slice(&[0x00, 0x04, 0x00, 0x02]);
        let sum = 1u16 + 2 + 0x04 + 0x02;
        order[4..8].copy_from_slice(&u32::from(sum).to_le_bytes());
        assert_eq!(rawb(&order, 1885), None, "ascending");

        assert_eq!(rawb(&good[..100], 1885), None, "a short page");
    }

    #[test]
    fn unit_1s_remap_table_reads_for_its_pool_of_163() {
        let table = bmt(&unit1_bmt(), 163).expect("unit 1's BMT checks");
        assert_eq!(table.version, 1);
        assert!(table.mapped.is_empty());
        assert_eq!(bmt_len(163), 0x2a0);
    }

    #[test]
    fn a_remap_table_reads_its_entries_and_holds_its_checksum() {
        let mut page = unit1_bmt();
        page[5] = 1;
        page[20..24].copy_from_slice(&[0x10, 0x00, 0xf0, 0x07]);
        page[6] = 1u8
            .wrapping_add(1)
            .wrapping_add(0x10)
            .wrapping_add(0xf0)
            .wrapping_add(0x07);
        let table = bmt(&page, 163).expect("the table checks");
        assert_eq!(table.mapped, vec![(0x10, 0x7f0)]);

        page[6] = page[6].wrapping_add(1);
        assert_eq!(bmt(&page, 163), None, "the checksum");
        // A pool of 250 sums entries the writer filled with 0xff.
        assert_eq!(bmt(&unit1_bmt(), 250), None, "the pool the checksum covers");
    }
}
