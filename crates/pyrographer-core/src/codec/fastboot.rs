//! The fastboot wire: commands, replies, and the variables a device reports.
//!
//! Fastboot is a host-driven protocol over one bulk pipe pair. The host sends a
//! command as one packet of ASCII. The device answers with one or more replies,
//! each one packet beginning with a four-byte prefix. **\[DOC\]** AOSP
//! `system/core/fastboot/README.md`, unless a fact is tagged otherwise.
//!
//! | Prefix | Meaning |
//! |---|---|
//! | `OKAY` | The command succeeded. Its text, if any, is the answer. |
//! | `FAIL` | The command failed. Its text says why. |
//! | `DATA` | Eight hex digits follow: the length of a data phase that now begins. |
//! | `INFO` | A line to show, and another reply follows. |
//! | `TEXT` | Text to show as it is, and another reply follows. |
//!
//! This module builds the command packets and parses the replies, and it reads
//! the variables a device lists for `getvar:all`. It moves no bytes, so every
//! layout here is pinned with scripted bytes. [`crate::fastboot`] is the driver
//! that sends them.

use crate::{Error, Result};

/// The longest command this module builds, in bytes.
///
/// The README allows 4096 bytes. Older bootloaders take 64, and LineageOS's
/// fastboot.js refuses anything longer **\[COMMUNITY\]**. Every command
/// pyrographer sends fits in 64. A longer one is refused before it is sent, rather
/// than cut short by a device that reads only 64.
pub const MAX_COMMAND_LEN: usize = 64;

/// The longest reply a device sends, in bytes: the four-byte prefix and up to
/// 252 bytes of text.
pub const MAX_REPLY_LEN: usize = 256;

/// The longest data phase one `download:` can announce: eight hex digits.
pub const MAX_DOWNLOAD_LEN: u64 = u32::MAX as u64;

/// Build a command packet from its text.
///
/// The text is sent as it is, with no terminator. A command is refused when it is
/// empty, when it is longer than [`MAX_COMMAND_LEN`], or when it holds a byte
/// outside printable ASCII. A control byte or a byte of UTF-8 sent to a
/// bootloader is a command nobody can read back from the screen that showed it.
pub fn command(text: &str) -> Result<Vec<u8>> {
    if text.is_empty() {
        return Err(Error::InvalidRequest(
            "a fastboot command cannot be empty".to_string(),
        ));
    }
    if text.len() > MAX_COMMAND_LEN {
        return Err(Error::InvalidRequest(format!(
            "the fastboot command `{text}` is {} bytes long. Older bootloaders read only \
             {MAX_COMMAND_LEN}, so it is not sent",
            text.len()
        )));
    }
    if let Some(byte) = text.bytes().find(|byte| !(0x20..=0x7e).contains(byte)) {
        return Err(Error::InvalidRequest(format!(
            "the fastboot command `{}` holds the byte {byte:#04x}, which is not printable ASCII",
            text.escape_debug()
        )));
    }
    Ok(text.as_bytes().to_vec())
}

/// Build the `download:` command that announces a data phase of `len` bytes.
///
/// The length is eight hex digits, so a phase is at most [`MAX_DOWNLOAD_LEN`]
/// bytes. A device's own `max-download-size` is usually far smaller, and the
/// caller splits an image to fit it. An empty phase is refused, because it stages
/// nothing.
pub fn download(len: u64) -> Result<Vec<u8>> {
    if len == 0 {
        return Err(Error::InvalidRequest(
            "a fastboot download of zero bytes stages nothing".to_string(),
        ));
    }
    if len > MAX_DOWNLOAD_LEN {
        return Err(Error::InvalidRequest(format!(
            "a fastboot download carries at most {MAX_DOWNLOAD_LEN} bytes, and {len} were asked \
             for"
        )));
    }
    command(&format!("download:{len:08x}"))
}

/// One reply from a fastboot device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// The command succeeded. The text is its answer, empty for most commands.
    Okay(String),
    /// The command failed, and the text says why.
    Fail(String),
    /// A data phase of this many bytes begins.
    Data(u32),
    /// A line to show, before the reply that ends the command.
    Info(String),
    /// Text to show as it is, before the reply that ends the command.
    Text(String),
}

impl Reply {
    /// Whether this reply ends the command it answers.
    pub fn ends_command(&self) -> bool {
        matches!(self, Reply::Okay(_) | Reply::Fail(_) | Reply::Data(_))
    }
}

/// Parse one reply packet.
///
/// The text after the prefix is decoded as UTF-8, with any bytes that are not
/// replaced, and with trailing NUL bytes and line breaks removed. `TEXT` is
/// NUL-terminated by the README, and some bootloaders pad other replies the same
/// way **\[COMMUNITY\]**. Every reply's text is shown as one line, so each control
/// character left in it but a tab is replaced, as [`shown`] says. A device's
/// escape sequence then cannot rewrite a plan on the terminal that shows it.
///
/// Four packets are a [`Protocol`](Error::Protocol) error:
///
/// - One shorter than its prefix
/// - One longer than [`MAX_REPLY_LEN`]
/// - One with a prefix the protocol does not define
/// - A `DATA` whose length is not eight hex digits
///
/// The host and the device then disagree about where they are in the
/// conversation.
pub fn parse_reply(bytes: &[u8]) -> Result<Reply> {
    if bytes.len() < 4 {
        return Err(Error::Protocol(format!(
            "a fastboot reply of {} bytes is shorter than its four-byte prefix",
            bytes.len()
        )));
    }
    if bytes.len() > MAX_REPLY_LEN {
        return Err(Error::Protocol(format!(
            "a fastboot reply of {} bytes is longer than the {MAX_REPLY_LEN} the protocol allows",
            bytes.len()
        )));
    }
    let (prefix, rest) = bytes.split_at(4);
    let text = shown(String::from_utf8_lossy(rest).trim_end_matches(['\0', '\r', '\n']));
    match prefix {
        b"OKAY" => Ok(Reply::Okay(text)),
        b"FAIL" => Ok(Reply::Fail(text)),
        b"INFO" => Ok(Reply::Info(text)),
        b"TEXT" => Ok(Reply::Text(text)),
        b"DATA" => {
            let digits = text.trim_end();
            if digits.len() != 8 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(Error::Protocol(format!(
                    "a fastboot DATA reply carries `{}` where eight hex digits belong",
                    digits.escape_debug()
                )));
            }
            u32::from_str_radix(digits, 16)
                .map(Reply::Data)
                .map_err(|e| Error::Protocol(format!("a fastboot DATA length did not parse: {e}")))
        }
        other => Err(Error::Protocol(format!(
            "a fastboot reply begins `{}`, which is none of OKAY, FAIL, DATA, INFO or TEXT",
            String::from_utf8_lossy(other).escape_debug()
        ))),
    }
}

/// `text` with each control character but a tab replaced, through
/// [`printable`](super::printable).
///
/// A bootloader can indent a line with a tab. A tab moves the cursor forward and
/// rewrites nothing, so it is kept.
pub fn shown(text: &str) -> String {
    text.split('\t')
        .map(super::printable)
        .collect::<Vec<_>>()
        .join("\t")
}

/// Read a number the way fastboot variables write one: `0x` and hex, or decimal.
pub fn parse_number(value: &str) -> Option<u64> {
    let value = value.trim();
    match value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        Some(hex) => super::hex_u64(hex),
        None if super::is_decimal(value) => value.parse().ok(),
        None => None,
    }
}

/// Read a `partition-size` value, which is hex with or without its `0x`.
///
/// Some bootloaders leave the prefix out, and a Nexus 5's is one. AOSP's host reads
/// every value of this variable as hex for that reason **\[DOC\]** (`fastboot`'s
/// `fb_fix_numeric_var`). Read as decimal, a size that happens to have no letters in
/// it would be too small, and an image that fits would be refused.
pub fn parse_partition_size(value: &str) -> Option<u64> {
    let value = value.trim();
    super::hex_u64(
        value
            .strip_prefix("0x")
            .or_else(|| value.strip_prefix("0X"))
            .unwrap_or(value),
    )
}

/// Read a yes-or-no variable. Anything but `yes` or `no` is no answer.
pub fn parse_yes_no(value: &str) -> Option<bool> {
    match value.trim() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// The variables a device reported, in the order it reported them.
///
/// `getvar:all` answers with one `INFO` line per variable. The line's format is the
/// bootloader's own **\[COMMUNITY\]**: most write `name: value`, and some write
/// `name:value`. A name can itself hold a colon, as `partition-size:boot` does, so
/// [`parse_line`](Variables::parse_line) splits at the first `": "` and only
/// otherwise at the last colon.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Variables {
    entries: Vec<(String, String)>,
}

/// One partition, as the variables describe it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionVariable {
    /// The partition's name, with its slot suffix where it has one.
    pub name: String,
    /// Its size in bytes, from `partition-size:<name>`.
    pub size: Option<u64>,
    /// Its filesystem type, from `partition-type:<name>`, such as `raw` or
    /// `ext4`.
    pub kind: Option<String>,
}

impl Variables {
    /// Split one `getvar:all` line into a name and a value, or `None` for a line
    /// that names nothing.
    ///
    /// The device wrote both, so each control character in them but a tab is
    /// replaced, as [`shown`] does. A line from [`parse_reply`] has none left
    /// already.
    pub fn parse_line(line: &str) -> Option<(String, String)> {
        let line = line.trim();
        let (name, value) = match line.split_once(": ") {
            Some(split) => split,
            None => line.rsplit_once(':')?,
        };
        let name = name.trim();
        if name.is_empty() || name.contains(char::is_whitespace) {
            return None;
        }
        Some((shown(name), shown(value.trim())))
    }

    /// The variables in `lines`, skipping any line that names nothing.
    pub fn from_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            entries: lines.into_iter().filter_map(Self::parse_line).collect(),
        }
    }

    /// Add one variable, as a single `getvar:<name>` answered it.
    pub fn insert(&mut self, name: &str, value: &str) {
        match self.entries.iter_mut().find(|(known, _)| known == name) {
            Some(entry) => entry.1 = value.to_string(),
            None => self.entries.push((name.to_string(), value.to_string())),
        }
    }

    /// Every variable, in the order the device reported them.
    pub fn entries(&self) -> &[(String, String)] {
        &self.entries
    }

    /// Whether the device reported nothing.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// One variable's value, or `None` when the device did not report it. An empty
    /// value is reported as `None` too, because older devices answer an unknown
    /// variable with an empty `OKAY`.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, value)| value.as_str())
            .filter(|value| !value.is_empty())
    }

    /// The device's product name: the codename a build is made for.
    pub fn product(&self) -> Option<&str> {
        self.get("product")
    }

    /// The device's serial number.
    pub fn serial(&self) -> Option<&str> {
        self.get("serialno")
    }

    /// The bootloader's version string.
    pub fn bootloader_version(&self) -> Option<&str> {
        self.get("version-bootloader")
    }

    /// The most one `download:` can stage, in bytes. A device that answers zero
    /// reports no limit, as AOSP's host reads it **\[DOC\]**.
    pub fn max_download_size(&self) -> Option<u64> {
        self.get("max-download-size")
            .and_then(parse_number)
            .filter(|&limit| limit > 0)
    }

    /// The active slot, without its underscore: `a` or `b`.
    pub fn current_slot(&self) -> Option<&str> {
        self.get("current-slot")
            .map(|slot| slot.trim_start_matches('_'))
    }

    /// How many slots the device has.
    pub fn slot_count(&self) -> Option<u64> {
        self.get("slot-count").and_then(parse_number)
    }

    /// Whether fastbootd, rather than the bootloader, answered.
    pub fn is_userspace(&self) -> Option<bool> {
        self.get("is-userspace").and_then(parse_yes_no)
    }

    /// Whether the bootloader is unlocked.
    pub fn unlocked(&self) -> Option<bool> {
        self.get("unlocked").and_then(parse_yes_no)
    }

    /// Whether the bootloader requires signed images.
    pub fn secure(&self) -> Option<bool> {
        self.get("secure").and_then(parse_yes_no)
    }

    /// Whether a partition comes in slots.
    pub fn has_slot(&self, partition: &str) -> Option<bool> {
        self.get(&format!("has-slot:{partition}"))
            .and_then(parse_yes_no)
    }

    /// A partition's size in bytes.
    pub fn partition_size(&self, partition: &str) -> Option<u64> {
        self.get(&format!("partition-size:{partition}"))
            .and_then(parse_partition_size)
    }

    /// Whether a partition is a logical one, inside `super`.
    pub fn is_logical(&self, partition: &str) -> Option<bool> {
        self.get(&format!("is-logical:{partition}"))
            .and_then(parse_yes_no)
    }

    /// Every partition the variables name, in the order the device first named
    /// each one.
    pub fn partitions(&self) -> Vec<PartitionVariable> {
        let mut names: Vec<&str> = Vec::new();
        for (name, _) in &self.entries {
            let partition = name
                .strip_prefix("partition-size:")
                .or_else(|| name.strip_prefix("partition-type:"));
            if let Some(partition) = partition
                && !partition.is_empty()
                && !names.contains(&partition)
            {
                names.push(partition);
            }
        }
        names
            .into_iter()
            .map(|name| PartitionVariable {
                name: name.to_string(),
                size: self.partition_size(name),
                kind: self
                    .get(&format!("partition-type:{name}"))
                    .map(str::to_string),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A partition's size is hex with or without its prefix. Read as decimal, one with
    /// no letters in it would be a fraction of the partition.
    #[test]
    fn a_partition_size_is_hex_with_or_without_its_prefix() {
        assert_eq!(
            parse_partition_size("0x0000000001680000"),
            Some(0x0168_0000)
        );
        assert_eq!(parse_partition_size("1680000"), Some(0x0168_0000));
        assert_eq!(parse_partition_size(" 0X1f "), Some(0x1f));
        assert_eq!(parse_partition_size(""), None);
        assert_eq!(parse_partition_size("raw"), None);
        let variables = Variables::from_lines(["partition-size:boot: 1400000"]);
        assert_eq!(variables.partition_size("boot"), Some(0x0140_0000));
        assert_eq!(
            Variables::from_lines(["max-download-size: 0"]).max_download_size(),
            None,
            "no limit, rather than a download of nothing"
        );
    }

    #[test]
    fn a_command_is_its_ascii_with_no_terminator() {
        assert_eq!(
            command("getvar:product").unwrap(),
            b"getvar:product".to_vec()
        );
    }

    /// A command a 64-byte bootloader would cut short is refused before it goes,
    /// rather than truncated into a different command.
    #[test]
    fn a_command_longer_than_an_old_bootloader_reads_is_refused() {
        let just_fits = "x".repeat(MAX_COMMAND_LEN);
        assert!(command(&just_fits).is_ok());
        let too_long = "x".repeat(MAX_COMMAND_LEN + 1);
        assert!(matches!(command(&too_long), Err(Error::InvalidRequest(_))));
    }

    #[test]
    fn an_empty_or_unprintable_command_is_refused() {
        assert!(matches!(command(""), Err(Error::InvalidRequest(_))));
        assert!(matches!(
            command("oem\nunlock"),
            Err(Error::InvalidRequest(_))
        ));
        assert!(matches!(
            command("flash:bööt"),
            Err(Error::InvalidRequest(_))
        ));
    }

    /// The length is eight lower-case hex digits, zero-padded.
    #[test]
    fn a_download_announces_its_length_in_eight_hex_digits() {
        assert_eq!(download(0x1000).unwrap(), b"download:00001000".to_vec());
        assert_eq!(
            download(0x1234_abcd).unwrap(),
            b"download:1234abcd".to_vec()
        );
        assert_eq!(
            download(MAX_DOWNLOAD_LEN).unwrap(),
            b"download:ffffffff".to_vec()
        );
    }

    #[test]
    fn a_download_of_nothing_or_too_much_is_refused() {
        assert!(matches!(download(0), Err(Error::InvalidRequest(_))));
        assert!(matches!(
            download(MAX_DOWNLOAD_LEN + 1),
            Err(Error::InvalidRequest(_))
        ));
    }

    #[test]
    fn each_prefix_parses_into_its_reply() {
        assert_eq!(
            parse_reply(b"OKAYhammerhead").unwrap(),
            Reply::Okay("hammerhead".to_string())
        );
        assert_eq!(parse_reply(b"OKAY").unwrap(), Reply::Okay(String::new()));
        assert_eq!(
            parse_reply(b"FAILunknown command").unwrap(),
            Reply::Fail("unknown command".to_string())
        );
        assert_eq!(
            parse_reply(b"INFOpartition-size:boot: 0x01000000").unwrap(),
            Reply::Info("partition-size:boot: 0x01000000".to_string())
        );
        assert_eq!(
            parse_reply(b"TEXTwaiting for confirmation\0").unwrap(),
            Reply::Text("waiting for confirmation".to_string())
        );
        assert_eq!(parse_reply(b"DATA00001000").unwrap(), Reply::Data(0x1000));
    }

    /// A device writes every reply, and each is shown as a line. An escape sequence
    /// in any of them comes back with no control character, and a trailing line
    /// break is dropped rather than shown as a replacement character.
    #[test]
    fn a_reply_carries_no_control_character() {
        for packet in [
            &b"OKAYham\x1b[2Jmerhead"[..],
            b"FAILno\x1b]0;x\x07pe\r\n",
            b"INFOserialno: AB\x9bC\n",
            b"TEXTwaiting\x08\x08\x08 for you\0",
        ] {
            let text = match parse_reply(packet).expect("parses") {
                Reply::Okay(text) | Reply::Fail(text) | Reply::Info(text) | Reply::Text(text) => {
                    text
                }
                Reply::Data(_) => unreachable!(),
            };
            assert!(!text.chars().any(char::is_control), "{text:?}");
        }
        assert_eq!(
            parse_reply(b"FAILnope\r\n").unwrap(),
            Reply::Fail("nope".to_string())
        );
        assert_eq!(
            Variables::parse_line("serial\u{1b}no: AB\u{9b}C"),
            Some(("serial\u{fffd}no".to_string(), "AB\u{fffd}C".to_string()))
        );
        assert_eq!(
            parse_reply(b"INFO\tDevice tampered: false").unwrap(),
            Reply::Info("\tDevice tampered: false".to_string())
        );
    }

    #[test]
    fn only_okay_fail_and_data_end_a_command() {
        assert!(Reply::Okay(String::new()).ends_command());
        assert!(Reply::Fail(String::new()).ends_command());
        assert!(Reply::Data(1).ends_command());
        assert!(!Reply::Info(String::new()).ends_command());
        assert!(!Reply::Text(String::new()).ends_command());
    }

    /// A reply the protocol does not define says the two ends have lost each
    /// other, so it is an error rather than a guess.
    #[test]
    fn a_malformed_reply_is_a_protocol_error() {
        assert!(matches!(parse_reply(b"OKA"), Err(Error::Protocol(_))));
        assert!(matches!(parse_reply(b"WHATever"), Err(Error::Protocol(_))));
        assert!(matches!(parse_reply(b"DATA1000"), Err(Error::Protocol(_))));
        assert!(matches!(
            parse_reply(b"DATA0000100g"),
            Err(Error::Protocol(_))
        ));
        let too_long = [b"OKAY".as_slice(), &[b'x'; MAX_REPLY_LEN - 3]].concat();
        assert!(matches!(parse_reply(&too_long), Err(Error::Protocol(_))));
    }

    #[test]
    fn numbers_are_hex_with_0x_or_decimal() {
        assert_eq!(parse_number("0x20000000"), Some(0x2000_0000));
        assert_eq!(parse_number("0X10"), Some(16));
        assert_eq!(parse_number("536870912"), Some(536_870_912));
        assert_eq!(parse_number(" 0x1000 "), Some(0x1000));
        assert_eq!(parse_number("yes"), None);
        assert_eq!(parse_number("0x"), None);
    }

    #[test]
    fn yes_and_no_are_the_only_answers() {
        assert_eq!(parse_yes_no("yes"), Some(true));
        assert_eq!(parse_yes_no("no"), Some(false));
        assert_eq!(parse_yes_no("true"), None);
    }

    /// A name holding a colon splits at the separator, in both of the line forms
    /// bootloaders write.
    #[test]
    fn a_line_splits_at_its_separator_whichever_form_it_takes() {
        assert_eq!(
            Variables::parse_line("partition-size:boot: 0x0000000001000000"),
            Some((
                "partition-size:boot".to_string(),
                "0x0000000001000000".to_string()
            ))
        );
        assert_eq!(
            Variables::parse_line("partition-size:boot_a:0x4000000"),
            Some(("partition-size:boot_a".to_string(), "0x4000000".to_string()))
        );
        assert_eq!(
            Variables::parse_line("version-bootloader: HHZ20h"),
            Some(("version-bootloader".to_string(), "HHZ20h".to_string()))
        );
        assert_eq!(
            Variables::parse_line("variant: SDM EMMC"),
            Some(("variant".to_string(), "SDM EMMC".to_string()))
        );
        assert_eq!(Variables::parse_line("no separator here"), None);
        assert_eq!(Variables::parse_line(": value"), None);
    }

    /// The accessors read what a bootloader lists.
    #[test]
    fn the_variables_answer_what_a_plan_asks() {
        let variables = Variables::from_lines([
            "version-bootloader: HHZ20h",
            "product: hammerhead",
            "serialno: 0123456789abcdef",
            "max-download-size: 0x40000000",
            "secure: yes",
            "unlocked: no",
            "partition-size:boot: 0x0000000001680000",
            "partition-type:boot: raw",
            "partition-size:userdata: 0x00000006ad000000",
            "partition-type:userdata: ext4",
            "current-slot: _b",
            "has-slot:boot: yes",
            "is-userspace: no",
            "is-logical:system: ",
        ]);
        assert_eq!(variables.product(), Some("hammerhead"));
        assert_eq!(variables.serial(), Some("0123456789abcdef"));
        assert_eq!(variables.bootloader_version(), Some("HHZ20h"));
        assert_eq!(variables.max_download_size(), Some(0x4000_0000));
        assert_eq!(variables.secure(), Some(true));
        assert_eq!(variables.unlocked(), Some(false));
        assert_eq!(variables.partition_size("boot"), Some(0x0168_0000));
        assert_eq!(variables.current_slot(), Some("b"));
        assert_eq!(variables.has_slot("boot"), Some(true));
        assert_eq!(variables.has_slot("recovery"), None);
        assert_eq!(variables.is_userspace(), Some(false));
        // An empty answer is no answer, as an older device gives one.
        assert_eq!(variables.is_logical("system"), None);
        assert_eq!(variables.get("is-logical:system"), None);

        assert_eq!(
            variables.partitions(),
            vec![
                PartitionVariable {
                    name: "boot".to_string(),
                    size: Some(0x0168_0000),
                    kind: Some("raw".to_string()),
                },
                PartitionVariable {
                    name: "userdata".to_string(),
                    size: Some(0x0006_ad00_0000),
                    kind: Some("ext4".to_string()),
                },
            ]
        );
    }

    /// A single answer is added, or replaces the one already held.
    #[test]
    fn an_inserted_answer_adds_or_replaces() {
        let mut variables = Variables::default();
        assert!(variables.is_empty());
        variables.insert("product", "dumpling");
        variables.insert("product", "cheeseburger");
        assert_eq!(variables.entries().len(), 1);
        assert_eq!(variables.product(), Some("cheeseburger"));
    }
}
