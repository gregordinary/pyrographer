//! A U-Boot environment as U-Boot saves it to a medium.
//!
//! U-Boot keeps its variables in RAM and writes them out as one block when
//! `saveenv` runs. The block is a CRC-32, then a flag byte when the board keeps two
//! copies, then the variables. Each variable is a `name=value` string ended by a NUL,
//! and an empty string follows the last. Padding fills the rest of the block, and the
//! CRC covers the padding too. **\[DOC\]** U-Boot v2026.10's `include/env_internal.h`
//! and `env_export` in `env/common.c`.
//!
//! | Offset | Field |
//! |---|---|
//! | 0 | The standard CRC-32 ([`crc32`](super::crc::crc32)) of everything after the header |
//! | 4 | The flag byte, in one copy of a redundant pair only |
//! | 4 or 5 | The variables, then padding to the end of the block |
//!
//! The block does not record its size. The size is a build setting,
//! `CONFIG_ENV_SIZE`. Boards set 4 KiB to 512 KiB, and some set sizes such as
//! `0x3000` or `0x4200`. So [`find`] computes the CRC once, from the header forward,
//! and compares it at every 512-byte boundary. The size it names is the one where
//! the CRC holds. U-Boot stores the CRC in the CPU's byte order, so both orders are
//! compared, and a big-endian board's is named as one.
//!
//! U-Boot pads a saved block with zeros. `mkenvimage` pads with `0xff` unless told
//! otherwise. The CRC covers either.
//!
//! A redundant pair's flag byte says which copy is newer. Each save increments it,
//! and the copy with the higher flag is read first. NOR flash keeps 1 in the active
//! copy and 0 in the obsolete one. **\[DOC\]** `env_check_redund` and `env_export` in
//! `env/common.c`, and `env/flash.c`.
//!
//! [`resembles`] reads the variables alone. It is for a block whose CRC cannot be
//! checked, because the block reaches past the bytes read.
//!
//! Values are never read out. An environment can hold a board's credentials, so
//! this module counts the variables and reports nothing else about them.

use super::crc::crc32_update;

/// The step between the sizes [`find`] tries, and the smallest of them.
pub const SIZE_STEP: usize = 512;

/// The largest size [`find`] tries. It is the largest `CONFIG_ENV_SIZE` common
/// among U-Boot's board configurations, and the BPI-R3's.
pub const MAX_SIZE: usize = 0x8_0000;

/// How many variables [`resembles`] needs before text reads as an environment.
pub const RESEMBLING_VARIABLES: u32 = 2;

/// Where an environment's variables start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// One copy: the variables follow the CRC.
    Single,
    /// One copy of a redundant pair, with the flag byte between the CRC and the
    /// variables.
    Redundant {
        /// The flag byte, which says which copy of the pair is newer.
        flag: u8,
    },
}

/// An environment whose CRC holds, as [`find`] reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Environment {
    /// One copy, or one of a redundant pair.
    pub layout: Layout,
    /// The block's size, header included: the length the CRC holds at.
    pub size: u32,
    /// Whether the CRC is stored big-endian, as a big-endian board stores it.
    pub big_endian: bool,
    /// How many variables the block holds.
    pub variables: u32,
}

/// Find an environment at the start of `bytes` whose CRC holds.
///
/// It tries the single layout and then the redundant one. For each it tries every
/// multiple of [`SIZE_STEP`] up to [`MAX_SIZE`] that `bytes` reaches and the
/// variables fit inside. A size past the end of `bytes` cannot be checked, so a
/// block longer than `bytes` is not found here. [`resembles`] reads one.
pub fn find(bytes: &[u8]) -> Option<Environment> {
    let stored: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
    let little = u32::from_le_bytes(stored);
    let big = u32::from_be_bytes(stored);
    let end = bytes.len().min(MAX_SIZE);

    for header in [4, 5] {
        let Some(List::Ended { count, len }) = bytes
            .get(header..)
            .and_then(|data| variables(data, Values::Any))
        else {
            continue;
        };
        let layout = match header {
            4 => Layout::Single,
            _ => Layout::Redundant { flag: bytes[4] },
        };

        let mut crc = 0;
        let mut covered = header;
        for size in (SIZE_STEP..=end).step_by(SIZE_STEP) {
            crc = crc32_update(crc, &bytes[covered..size]);
            covered = size;
            if size - header < len {
                continue;
            }
            let big_endian = if crc == little {
                false
            } else if crc == big {
                true
            } else {
                continue;
            };
            return Some(Environment {
                layout,
                size: u32::try_from(size).ok()?,
                big_endian,
                variables: count,
            });
        }
    }
    None
}

/// Whether `bytes` begin as an environment's text does, with its CRC unchecked.
///
/// The variables after either header must be printable `name=value` strings, and
/// at least [`RESEMBLING_VARIABLES`] of them must be whole within `bytes`. A list
/// can run past the end of `bytes`, because the block can. Without a CRC this is a
/// reading of text, and a caller says so.
pub fn resembles(bytes: &[u8]) -> bool {
    [4, 5].into_iter().any(|header| {
        bytes
            .get(header..)
            .and_then(|data| variables(data, Values::Printable))
            .is_some_and(|list| list.count() >= RESEMBLING_VARIABLES)
    })
}

/// What a value can hold.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Values {
    /// Any byte but a NUL, which is all U-Boot requires. A CRC that holds is the
    /// evidence.
    Any,
    /// Printable ASCII, a tab and line ends. With no CRC, the text is the only
    /// evidence, so it is held to what a person types.
    Printable,
}

/// The variable list at the start of the data.
enum List {
    /// The list ends with its empty string, `len` bytes from the start.
    Ended { count: u32, len: usize },
    /// The bytes end inside the list, after `count` whole variables.
    Cut { count: u32 },
}

impl List {
    fn count(&self) -> u32 {
        match *self {
            List::Ended { count, .. } | List::Cut { count } => count,
        }
    }
}

/// Read the `name=value` strings at the start of `data`, or `None` where a string
/// is not one.
///
/// A name is one or more printable ASCII characters other than `=` and a space.
fn variables(data: &[u8], values: Values) -> Option<List> {
    let mut count = 0u32;
    let mut at = 0;
    loop {
        let rest = &data[at..];
        let Some(nul) = rest.iter().position(|&b| b == 0) else {
            // A list cut short by the end of the bytes read: the partial string
            // still has to start as a variable does.
            let cut = rest.iter().position(|&b| b == b'=').unwrap_or(rest.len());
            return rest[..cut]
                .iter()
                .all(|&b| is_name_byte(b))
                .then_some(List::Cut { count });
        };
        if nul == 0 {
            return Some(List::Ended { count, len: at + 1 });
        }
        let string = &rest[..nul];
        let equals = string.iter().position(|&b| b == b'=')?;
        if equals == 0 || !string[..equals].iter().all(|&b| is_name_byte(b)) {
            return None;
        }
        if values == Values::Printable
            && !string[equals + 1..]
                .iter()
                .all(|&b| matches!(b, 0x20..=0x7e | b'\t' | b'\n' | b'\r'))
        {
            return None;
        }
        count = count.checked_add(1)?;
        at += nul + 1;
    }
}

/// Whether `byte` can be part of a variable's name.
fn is_name_byte(byte: u8) -> bool {
    matches!(byte, 0x21..=0x7e) && byte != b'='
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::uboot_env;

    /// The variables the reference images hold, as `mkenvimage` reads them from a
    /// file of `name=value` lines.
    const VARIABLES: &[(&str, &str)] = &[
        ("arch", "arm"),
        ("baudrate", "115200"),
        ("bootcmd", "run distro_bootcmd"),
    ];

    /// The fixture builder lays out a block exactly as `mkenvimage` does. Each
    /// header here is what `mkenvimage` from u-boot-tools wrote for [`VARIABLES`],
    /// with the options named, so the layout and the CRC's coverage are pinned
    /// against U-Boot's own tool.
    #[test]
    fn blocks_match_what_mkenvimage_writes() {
        let cases: &[(usize, bool, u8, bool, &[u8])] = &[
            // size, redundant, padding, big-endian, header
            (0x1000, false, 0xff, false, &[0x8a, 0xa1, 0x33, 0x35]),
            (0x1000, true, 0xff, false, &[0xf1, 0x00, 0x63, 0x89, 0x01]),
            (0x1000, false, 0x00, false, &[0x29, 0x5e, 0xc5, 0x37]),
            (0x1000, false, 0xff, true, &[0x35, 0x33, 0xa1, 0x8a]),
            (0x1_0000, false, 0xff, false, &[0x04, 0x5d, 0xfb, 0x02]),
            (0x4000, true, 0xff, true, &[0x1a, 0x57, 0xec, 0x0e, 0x01]),
        ];
        for &(size, redundant, pad, big_endian, header) in cases {
            let flag = redundant.then_some(1);
            let block = uboot_env(VARIABLES, size, flag, pad, big_endian);
            assert_eq!(
                &block[..header.len()],
                header,
                "{size:#x} {redundant} {pad}"
            );
            assert_eq!(
                find(&block),
                Some(Environment {
                    layout: match flag {
                        Some(flag) => Layout::Redundant { flag },
                        None => Layout::Single,
                    },
                    size: size as u32,
                    big_endian,
                    variables: 3,
                }),
                "{size:#x} {redundant} {pad}"
            );
        }
    }

    /// An empty environment is one NUL and padding. `mkenvimage` writes this
    /// header for an empty file at 8 KiB.
    #[test]
    fn an_empty_environment_holds_no_variables() {
        let block = uboot_env(&[], 0x2000, None, 0xff, false);
        assert_eq!(&block[..5], &[0x23, 0x09, 0xde, 0x78, 0x00]);
        let found = find(&block).expect("an empty environment's CRC holds");
        assert_eq!((found.size, found.variables), (0x2000, 0));
    }

    /// A size that is not a power of two is found where it is.
    #[test]
    fn an_odd_size_is_found_where_its_crc_holds() {
        let block = uboot_env(VARIABLES, 0x4200, None, 0x00, false);
        assert_eq!(find(&block).map(|found| found.size), Some(0x4200));

        // Bytes past the block do not move it.
        let mut longer = block.clone();
        longer.extend_from_slice(&[0x5a; 0x2000]);
        assert_eq!(find(&longer).map(|found| found.size), Some(0x4200));
    }

    /// A block longer than the bytes read cannot have its CRC checked, so it is
    /// not found. Its text still resembles an environment.
    #[test]
    fn a_block_past_the_bytes_read_resembles_one_and_is_not_found() {
        let block = uboot_env(VARIABLES, 0x8_0000, None, 0x00, false);
        let read = &block[..0x1_1000];
        assert_eq!(find(read), None);
        assert!(resembles(read));
        assert_eq!(find(&block).map(|found| found.size), Some(0x8_0000));
    }

    /// One changed byte anywhere in the block, padding included, fails the CRC at
    /// every size.
    #[test]
    fn a_damaged_block_is_not_found() {
        let mut block = uboot_env(VARIABLES, 0x2000, Some(7), 0xff, false);
        block[0x1fff] ^= 0x01;
        assert_eq!(find(&block), None);
        assert!(resembles(&block), "its text still reads as an environment");
    }

    /// Runs of one byte, text that is not a list of NUL-ended variables, and a
    /// header with nothing after it are none of them environments.
    #[test]
    fn other_data_is_neither_found_nor_resembling() {
        for byte in [0x00, 0xff, 0x41] {
            let run = vec![byte; 0x1_1000];
            assert_eq!(find(&run), None, "a run of {byte:#04x}");
            assert!(!resembles(&run), "a run of {byte:#04x}");
        }
        let script = b"\x00\x00\x00\x00#!/bin/sh\nexport A=1\nexport B=2\n";
        assert!(!resembles(script));
        assert!(!resembles(b"\x01\x02\x03\x04=value\x00b=c\x00\x00"));
        assert!(!resembles(b"\x01\x02\x03\x04a b=1\x00c=d\x00\x00"));
        assert_eq!(find(&[0x8a, 0xa1, 0x33]), None);
        assert!(!resembles(&[]));
    }

    /// Text alone needs two whole variables and printable values. The CRC path
    /// takes any value, because the CRC is the evidence there.
    #[test]
    fn text_alone_is_held_to_printable_values() {
        assert!(!resembles(b"\x01\x02\x03\x04arch=arm\x00\x00"));
        assert!(!resembles(b"\x01\x02\x03\x04arch=arm\x00bootcmd=boot"));
        assert!(resembles(
            b"\x01\x02\x03\x04arch=arm\x00baudrate=115200\x00bootc"
        ));
        assert!(!resembles(b"\x01\x02\x03\x04a=\x1b[2J\x00b=c\x00\x00"));

        let block = uboot_env(&[("a", "\x1b[2J"), ("b", "c")], 0x1000, None, 0, false);
        assert_eq!(find(&block).map(|found| found.variables), Some(2));
    }
}
