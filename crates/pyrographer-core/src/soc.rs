//! The SoCs the wrong-loader gate knows, and the `K_FW_GET_CHIP_VER` bytes
//! pinned for them.
//!
//! The wrong-loader gate compares the loader's own answer to which SoC it runs
//! on with the SoC the caller named. This module holds the table the gate
//! consults. The gate matches **exact pinned bytes**. An entry holds the bytes a
//! real board answered with at the start of its reply, and the length of the
//! whole reply. A reply matches when it has that length and starts with those
//! bytes. A SoC without an entry cannot be named at all.
//!
//! Nothing here decodes a reply into meaning. Both pinned replies open with the
//! SoC's ASCII digits byte-reversed, and they differ after that. The RK3576's SPL
//! loader sends twelve zeros, and its entry pins all sixteen bytes. The RK3588's
//! usbplug loader sends twelve bytes that change from one boot to the next, on
//! the same board with the same loader file. Its entry pins the four digits and
//! nothing after them, because a byte that changes between boots identifies
//! nothing.
//!
//! Adding a SoC is one entry here. Run `pyrographer chipver` against a board
//! whose part is known, across more than one boot, and pin the bytes that stayed
//! the same.
//!
//! An entry also records the sector where rockusb reads stop being served on
//! that SoC, where boards have shown one. Every RK3576 loader measured answers a
//! read at or past sector 65536 with constant fill and a success status. A write
//! there lands, and its read-back cannot confirm it, so the write plans refuse a
//! range that reaches the limit, as [`Soc::read_limit`] describes.
//!
//! And an entry says whether an image write to that SoC has run on a board, in
//! the words the book's hardware-support page records it. A write plan quotes it,
//! as [`Soc::image_write_on_hardware`] describes, and a test holds the two to the
//! same answer.

use crate::{Error, Result};

/// A SoC the wrong-loader gate can be armed for.
///
/// A value of this type means the pinned table holds `K_FW_GET_CHIP_VER` bytes a
/// real board of this SoC answered with. The gate can therefore make the comparison.
/// [`Soc::parse`] is the only way to get one, and it refuses names with no pinned
/// entry. A plan's `Option<Soc>` that is `Some` therefore carries everything the
/// gate needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Soc {
    /// The canonical name: `"rk3576"`.
    name: &'static str,
    /// The bytes the gate compares, from the start of the reply, as a real board
    /// of this SoC answered them.
    pinned: &'static [u8],
    /// The length of the whole reply, which the gate also compares.
    length: usize,
    /// The four bytes an RKBOOT container for this SoC carries in its chip
    /// field, or `None` where no container has been measured.
    ///
    /// Pinned separately from `pinned`, and never derived from it. On both pinned
    /// SoCs, they agree. An RK3576 container says `"6753"`, and an RK3576 loader
    /// answers `"6753"` and twelve zeros. That agreement is a measurement, not a
    /// rule for computing one from the other.
    ///
    /// A SoC pinned by a board but by no container is `None` here. Its container
    /// cannot be judged before an upload, which is a different answer from judging
    /// it and finding a mismatch.
    container_chip: Option<&'static [u8]>,
    /// The first sector at which every rockusb loader measured on this SoC
    /// returns constant fill for a read, or `None` where no board has shown one.
    read_limit: Option<u64>,
    /// What an image write to this SoC has run on, as a sentence, or `None` where
    /// none has run on a board.
    image_write: Option<&'static str>,
}

/// Every pinned reply: one entry per SoC a real board has answered for.
const PINNED: &[Soc] = &[
    // H96 Max M9, rkbin SPL loader v1.12.108, 2026-07-16: "6753" -- the SoC's
    // ASCII digits byte-reversed -- and twelve zeros. All sixteen are pinned.
    Soc {
        name: "rk3576",
        pinned: &[
            0x36, 0x37, 0x35, 0x33, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ],
        length: 16,
        // Measured at offset 21 of five RK3576 containers: rkbin's own
        // `rk3576_spl_loader_v1.12.108.bin`, three built by `boot_merger` from an
        // `.ini` whose `[CHIP_NAME] NAME=RK3576` is what puts the bytes there, and
        // an earlier rkbin SPL loader released 2025-04-11, the one the edk2-webflash
        // page uploads to the ROCK 4D and the CM5 IO. All five carry `"6753"`, and
        // the fifth parses, passes this gate and lays out an ID block whose hashes
        // all check.
        container_chip: Some(b"6753"),
        // Sector 65536, 32 MiB in. On the H96 Max M9 (eMMC), rkbin's SPL loader and
        // the factory U-Boot's rockusb gadget both answer every read from there on
        // with constant 0xcc and a success status, and U-Boot's mass-storage
        // gadget reads real data at the same sectors (2026-07-16 to 2026-07-18).
        // On a ROCK 4D, a write to its SD card through rkbin's loader read back as
        // 0xcc from 32 MiB on, and the card booted (Roxora Imager, 2026-11-15)
        // [COMMUNITY]. The writes land; the reads do not report them.
        read_limit: Some(65536),
        image_write: None,
    },
    // NanoPi R6S, an RK3588S, through the usbplug loader in the
    // `MiniLoaderAll.bin` on FriendlyELEC's RK3588 eflasher card (2025-12-22):
    // "8853" -- the SoC's ASCII digits byte-reversed -- and twelve more bytes.
    // Those twelve were all 0xff on 2026-10-05. On 2026-10-14, with the same
    // loader file on the same board, one boot answered 0xef in the fifteenth
    // byte and the next boot answered all 0xff again. Only the digits are
    // pinned. The RK3588S is the RK3588 in a smaller package, and answers as one.
    Soc {
        name: "rk3588",
        pinned: &[0x38, 0x38, 0x35, 0x33],
        length: 16,
        // Measured at offset 21 of one container: the same `MiniLoaderAll.bin`,
        // whose loader gave the reply above.
        container_chip: Some(b"8853"),
        // A 168 MiB image was written to the R6S's eMMC with every window read
        // back, so its usbplug loader serves reads well past 32 MiB.
        read_limit: None,
        // OpenWrt (168 MiB, 2026-10-05) and Debian 13 (7.26 GiB, 2026-10-14) onto
        // the R6S's eMMC through the usbplug loader. Both read back and booted.
        image_write: Some(
            "Image writes to an RK3588S have run on a board: two images onto a NanoPi R6S's \
             eMMC, each read back window by window, and both booted.",
        ),
    },
];

impl Soc {
    /// Look a name up: `"rk3576"`, `"RK3576"`, and `"3576"` all name the same
    /// entry.
    ///
    /// A name with no pinned entry returns [`Error::InvalidRequest`], whether it
    /// names an unmeasured Rockchip part or no part at all. The gate cannot compare
    /// against bytes it does not have. The refusal comes before a device is opened
    /// or a plan is made, so a write never carries a name the gate would refuse
    /// later.
    pub fn parse(name: &str) -> Result<Soc> {
        let trimmed = name.trim().to_ascii_lowercase();
        let bare = trimmed.strip_prefix("rk").unwrap_or(&trimmed);

        // Both sides drop a leading `rk` if they carry one, then compare. Stripping
        // only the entry side would make an entry whose name does not start with
        // `rk` -- a future non-Rockchip part, `jh7110` say -- unmatchable by any
        // name at all.
        PINNED
            .iter()
            .copied()
            .find(|soc| soc.name.strip_prefix("rk").unwrap_or(soc.name) == bare)
            .ok_or_else(|| {
                Error::InvalidRequest(format!(
                    "the chip-version reply for '{name}' is not pinned against hardware, so the \
                     wrong-loader gate cannot be armed for it. Pinned so far: {}. To pin a new \
                     SoC, read the chip version of a board whose part is known, and report the \
                     reply",
                    names()
                ))
            })
    }

    /// The canonical name: `"rk3576"`.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The bytes the gate compares, from the start of the reply.
    ///
    /// They are the whole reply where every byte of it is pinned, and fewer where
    /// a board answered bytes that change between boots.
    pub fn pinned(&self) -> &'static [u8] {
        self.pinned
    }

    /// The length of the whole reply the gate expects.
    pub fn reply_length(&self) -> usize {
        self.length
    }

    /// The four bytes an RKBOOT container for this SoC carries, where one has
    /// been measured.
    pub fn container_chip(&self) -> Option<&'static [u8]> {
        self.container_chip
    }

    /// Whether a container's chip field claims this SoC.
    ///
    /// There are three answers:
    ///
    /// - `Some(true)`: the container claims this SoC.
    /// - `Some(false)`: it claims something else.
    /// - `None`: **nothing has pinned what a container for this SoC looks
    ///   like**. The question cannot be answered and must not be guessed at.
    ///
    /// A caller must not collapse `None` into either answer. A caller that
    /// collapsed it into `false` would refuse every upload for a SoC nobody has a
    /// container sample of. One that collapsed it into `true` would report a check
    /// it never made.
    pub fn claimed_by_container(&self, chip: &[u8]) -> Option<bool> {
        self.container_chip.map(|pinned| pinned == chip)
    }

    /// The first sector at which a rockusb read on this SoC returns constant fill,
    /// where boards have shown one, or `None`.
    ///
    /// Every RK3576 loader measured has one at sector 65536, 32 MiB in. Two
    /// loaders on one board show it: rkbin's SPL loader and a factory U-Boot's
    /// rockusb gadget. A second board shows it through rkbin's loader on an SD
    /// card **\[COMMUNITY\]**. Each answers every read from that sector on with
    /// constant `0xcc` and a success status, while U-Boot's mass-storage gadget
    /// reads real data there. A write past the limit lands, and its read-back
    /// returns fill, so nothing confirms it.
    ///
    /// The write plans refuse a range that reaches the limit, because a write that
    /// cannot be read back is refused rather than reported as unverified. A write
    /// through U-Boot's mass-storage gadget is read back in full, and reaches the
    /// rest of the medium.
    pub fn read_limit(&self) -> Option<u64> {
        self.read_limit
    }

    /// What an image write to this SoC has run on, as a sentence for a plan.
    /// `None` where no image write to it has run on a board.
    ///
    /// `None` is not a refusal. The write path is the same one, and the SoC's reply
    /// is pinned. It says that a person writing this SoC is the first to do it, and
    /// a plan says so before anybody agrees.
    pub fn image_write_on_hardware(&self) -> Option<&'static str> {
        self.image_write
    }

    /// Whether the loader's answer matches this SoC's pinned bytes.
    ///
    /// A match is a reply of the pinned length that starts with the pinned bytes.
    /// A reply with the right digits at a length nobody has seen comes from a
    /// loader build nobody has measured. It returns `false`, as any unknown reply
    /// does, until a board pins it.
    pub fn matches(&self, answered: &[u8]) -> bool {
        answered.len() == self.length && answered.starts_with(self.pinned)
    }
}

/// The pinned SoC a container's chip field claims, or `None`.
///
/// It is the reverse lookup of [`Soc::claimed_by_container`]. It lets a front-end
/// say *this loader says it is for rk3576* from a file alone, with no SoC named
/// and no device open. `None` means no pinned SoC claims those bytes: an
/// unmeasured part, or an older container holding something else in the field.
/// It is not a finding against the file. It means only that the table has no
/// entry for those bytes.
pub fn by_container_chip(chip: &[u8]) -> Option<Soc> {
    PINNED
        .iter()
        .copied()
        .find(|soc| soc.container_chip == Some(chip))
}

/// The pinned SoC whose digits a chip-version reply begins with, or `None`.
///
/// It asks less than [`Soc::matches`], and it is not the wrong-loader gate. It is for
/// a loader nobody named a SoC for, such as a clone's source, which is only read. The
/// first four bytes of a reply are the SoC's digits, and the rest has changed between
/// boots of one board. A caution that applies to a SoC whatever its loader build,
/// such as [`Soc::read_limit`], is keyed on this.
pub fn by_digits(answered: &[u8]) -> Option<Soc> {
    PINNED.iter().copied().find(|soc| {
        soc.pinned
            .get(..DIGITS)
            .is_some_and(|digits| answered.starts_with(digits))
    })
}

/// How many bytes at the start of a chip-version reply are the SoC's digits.
const DIGITS: usize = 4;

/// The pinned names, comma-separated, for a message that lists them.
fn names() -> String {
    PINNED
        .iter()
        .map(|soc| soc.name)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether an image write to a SoC has run on a board is said in two places:
    /// here, for a plan to quote, and in the book's hardware-support table, in the
    /// `flash`, `verify` row. They give the same answer for every pinned SoC.
    #[test]
    fn the_hardware_record_agrees_with_the_books_table() {
        let page = include_str!("../../../docs/src/getting-started/hardware-support.md");
        let cells = |line: &str| -> Vec<String> {
            line.trim()
                .trim_matches('|')
                .split('|')
                .map(|cell| cell.trim().to_string())
                .collect()
        };
        let header = page
            .lines()
            .find(|line| line.starts_with("| Command | RK"))
            .map(cells)
            .expect("the Rockchip table's header");
        let row = page
            .lines()
            .find(|line| line.starts_with("| `flash`, `verify` |"))
            .map(cells)
            .expect("the image write's row");

        for soc in PINNED {
            let column = header
                .iter()
                .position(|cell| cell.to_lowercase().starts_with(soc.name()))
                .unwrap_or_else(|| panic!("the table has no column for {}", soc.name()));
            let measured = row[column].starts_with("Measured");
            assert_eq!(
                measured,
                soc.image_write_on_hardware().is_some(),
                "{}: the book says {:?}",
                soc.name(),
                row[column]
            );
        }
    }

    #[test]
    fn a_name_is_normalized_before_it_is_looked_up() {
        for spelling in ["rk3576", "RK3576", "3576", " rk3576 ", "Rk3576"] {
            let soc = Soc::parse(spelling).expect("every spelling names the pinned entry");
            assert_eq!(soc.name(), "rk3576", "{spelling}");
        }
    }

    /// There are three answers, and `None` is distinct from `Some(false)`.
    #[test]
    fn a_container_claim_is_matched_named_or_left_unjudged() {
        let rk3576 = Soc::parse("rk3576").expect("pinned");
        assert_eq!(rk3576.claimed_by_container(b"6753"), Some(true));
        assert_eq!(rk3576.claimed_by_container(b"8853"), Some(false));
        // An older container may hold an enumerated device type rather than
        // ASCII. That is not this SoC's pinned value, so it is a mismatch --
        // there is nothing tentative about bytes that are pinned.
        assert_eq!(
            rk3576.claimed_by_container(&[0x50, 0x00, 0x00, 0x00]),
            Some(false)
        );
    }

    /// The reverse lookup names what a file claims, with no device and no SoC
    /// argument. For bytes no entry pins, it returns `None` rather than guessing.
    #[test]
    fn a_container_claim_names_a_pinned_soc_or_nothing() {
        assert_eq!(
            by_container_chip(b"6753").map(|soc| soc.name()),
            Some("rk3576")
        );
        assert_eq!(
            by_container_chip(b"8853").map(|soc| soc.name()),
            Some("rk3588")
        );
        assert_eq!(
            by_container_chip(b"9933").map(|soc| soc.name()),
            None,
            "no entry pins these bytes, so nothing claims them"
        );
        assert_eq!(by_container_chip(&[]).map(|soc| soc.name()), None);
    }

    /// The container value is pinned in its own right, not computed from the
    /// chipver reply. The two agree on both SoCs where both are measured. This
    /// test asserts that agreement as an observation, not a derivation.
    #[test]
    fn the_container_value_is_pinned_separately_from_the_chipver_reply() {
        for (name, chip) in [("rk3576", b"6753"), ("rk3588", b"8853")] {
            let soc = Soc::parse(name).expect("pinned");
            let container = soc.container_chip().expect("measured from a file");
            assert_eq!(container, chip);
            assert_eq!(
                container,
                &soc.pinned()[..4],
                "on {name} the two measurements agree; that is an observation, and \
                 nothing computes one from the other"
            );
        }
    }

    /// The RK3576 carries the read limit its boards showed, and the RK3588, whose
    /// usbplug read back a 168 MiB write, carries none.
    #[test]
    fn the_read_limit_is_the_measured_one_and_only_where_measured() {
        assert_eq!(
            Soc::parse("rk3576").expect("pinned").read_limit(),
            Some(65536)
        );
        assert_eq!(Soc::parse("rk3588").expect("pinned").read_limit(), None);
    }

    /// A reply's first four bytes name the SoC, whatever the rest of it is.
    #[test]
    fn a_reply_names_the_pinned_soc_its_digits_are_or_nothing() {
        let rk3576 = [0x36, 0x37, 0x35, 0x33, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(by_digits(&rk3576).map(|soc| soc.name()), Some("rk3576"));
        let mut rk3588 = vec![0x38, 0x38, 0x35, 0x33];
        rk3588.extend([0xff; 12]);
        assert_eq!(by_digits(&rk3588).map(|soc| soc.name()), Some("rk3588"));
        assert_eq!(
            by_digits(&[]).map(|soc| soc.name()),
            None,
            "a disk's empty reply"
        );
        assert_eq!(
            by_digits(&rk3576[..4]).map(|soc| soc.name()),
            Some("rk3576"),
            "the digits alone are enough to say which SoC it is"
        );
        assert_eq!(by_digits(&rk3576[..3]).map(|soc| soc.name()), None);
    }

    /// A SoC nobody has measured cannot be named. The refusal lists the pinned
    /// SoCs and says how to pin a new one.
    #[test]
    fn an_unpinned_soc_is_refused_with_the_pinned_list_named() {
        for stranger in ["rk3399", "rk3566", "banana"] {
            let error = Soc::parse(stranger).expect_err("no board has pinned this");
            let Error::InvalidRequest(message) = error else {
                panic!("an unpinned SoC is a caller problem, not a device one");
            };
            assert!(message.contains("rk3576"), "{message}");
            assert!(message.contains("read the chip version"), "{message}");
        }
    }

    /// The comparison is exact over every pinned byte. The RK3576 pins its whole
    /// reply, so another tail does not match. The right digits at the wrong
    /// length come from a loader build nobody has measured, and they do not match
    /// either.
    #[test]
    fn the_match_is_exact_bytes_not_a_shape() {
        let soc = Soc::parse("rk3576").expect("pinned");
        assert_eq!(soc.pinned().len(), soc.reply_length());

        let measured = [0x36, 0x37, 0x35, 0x33, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(soc.matches(&measured));

        let mut other_tail = measured;
        other_tail[14] = 0xef;
        assert!(!soc.matches(&other_tail), "a pinned tail byte differs");
        assert!(!soc.matches(&[0x36, 0x37, 0x35, 0x33]), "short reply");
        assert!(
            !soc.matches(&[0x38, 0x38, 0x35, 0x33, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            "another SoC's digits"
        );
        assert!(!soc.matches(&[]), "an empty reply");
    }

    /// The RK3588 pins its digits and its length. Its usbplug loader's tail
    /// changed between two boots of one board, so both measured tails match, and
    /// a reply of another length or with other digits does not.
    #[test]
    fn the_rk3588_entry_pins_the_digits_and_the_length() {
        let soc = Soc::parse("RK3588").expect("pinned");
        assert_eq!(soc.name(), "rk3588");
        assert_eq!(soc.pinned(), b"8853");
        assert_eq!(soc.reply_length(), 16);

        let mut all_ff = vec![0x38, 0x38, 0x35, 0x33];
        all_ff.extend([0xff; 12]);
        assert!(
            soc.matches(&all_ff),
            "2026-10-05, and the second boot of 2026-10-14"
        );

        let mut one_ef = all_ff.clone();
        one_ef[14] = 0xef;
        assert!(soc.matches(&one_ef), "the first boot of 2026-10-14");

        let mut other_digits = all_ff.clone();
        other_digits[..4].copy_from_slice(b"6753");
        assert!(!soc.matches(&other_digits), "another SoC's digits");

        let mut long = all_ff.clone();
        long.push(0xff);
        assert!(!soc.matches(&long), "a longer reply");
        assert!(!soc.matches(&[0x38, 0x38, 0x35, 0x33]), "no tail");
    }
}
