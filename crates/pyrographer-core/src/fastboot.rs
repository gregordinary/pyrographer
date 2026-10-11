//! Fastboot: the driver that speaks to an Android bootloader or fastbootd.
//!
//! A device in fastboot writes named partitions, boots an image from RAM, and
//! reboots. It reads no partition back, so it has no
//! [`FlashAgent`](crate::agent::FlashAgent). It is a driver beside the block
//! surface, as StarFive's [`recovery`](crate::recovery) is, and every write it
//! makes is planned with that said.
//!
//! [`Fastboot`] sends commands built by
//! [`codec::fastboot`](crate::codec::fastboot) over the [`Transport`] seam, and
//! reads their replies. A command ends in `OKAY`, `FAIL`,
//! or `DATA`. `INFO` and `TEXT` lines arriving first are handed to a
//! [`MessageSink`], because a bootloader explains what it is doing in them.
//!
//! A refusal (`FAIL`) leaves the conversation intact, and the next command goes
//! out as usual. A reply that never comes, a malformed one, or a device that
//! leaves the bus mid-command leaves the host unsure where the device is. The
//! driver then refuses every further command with
//! [`Desynchronized`](Error::Desynchronized), as a flash agent does.

use std::time::Duration;

use crate::codec::fastboot::{self, MAX_REPLY_LEN, Reply, Variables};
use crate::transport::{BULK_DEADLINE, Transport};
use crate::{Error, Result};

/// How long a reply to a quick command is waited for: a variable, a reboot, a
/// slot change. It is the seam's [`BULK_DEADLINE`].
pub const QUICK_REPLY: Duration = BULK_DEADLINE;

/// How long a reply to a command that does slow work is waited for.
///
/// A `flash:` answers once the partition is written, and an `erase:` once it is
/// erased. An unlock answers once a person has confirmed it on the phone's screen.
/// The deadline is generous, so a slow eMMC or a person reading the phone's
/// warning is not cut off. It still ends a wait on a device that will never
/// answer. Each `INFO` line a device sends while it works starts the wait again.
/// It is not measured against a phone. **\[WEAK\]**
pub const SLOW_REPLY: Duration = Duration::from_secs(10 * 60);

/// Where the `INFO` and `TEXT` lines a device sends are handed, as they arrive.
pub type MessageSink<'a> = &'a mut dyn FnMut(&str);

/// The variables asked one at a time when a device does not answer
/// `getvar:all`. They are the ones a plan reads.
pub const STANDARD_VARIABLES: [&str; 10] = [
    "product",
    "serialno",
    "version-bootloader",
    "version-baseband",
    "secure",
    "unlocked",
    "max-download-size",
    "current-slot",
    "slot-count",
    "is-userspace",
];

/// What a device's variables say, as label and value pairs for a person to read.
///
/// The rows come in the order a plan reads them, and a value the device left out
/// reads "not reported" rather than a guess. The CLI and the window both lay the
/// variables out from this one list, so they word each row the same.
pub fn summary(variables: &Variables) -> Vec<(&'static str, String)> {
    let said = |value: Option<&str>| value.unwrap_or(NOT_REPORTED).to_string();
    let yes_no = |value: Option<bool>| match value {
        Some(true) => "yes".to_string(),
        Some(false) => "no".to_string(),
        None => NOT_REPORTED.to_string(),
    };
    vec![
        (
            "Answered by",
            match variables.is_userspace() {
                Some(true) => "fastbootd, in Android's userspace",
                Some(false) => "the bootloader",
                None => NOT_REPORTED,
            }
            .to_string(),
        ),
        ("Product", said(variables.product())),
        ("Serial", said(variables.serial())),
        ("Bootloader", said(variables.bootloader_version())),
        ("Unlocked", yes_no(variables.unlocked())),
        ("Secure", yes_no(variables.secure())),
        (
            "Slots",
            match (variables.slot_count(), variables.current_slot()) {
                (Some(count), Some(slot)) if count > 1 => format!("{count}, active {slot}"),
                (Some(count), None) if count > 1 => format!("{count}"),
                (Some(_), _) => "none".to_string(),
                (None, Some(slot)) => format!("active {slot}"),
                (None, None) => NOT_REPORTED.to_string(),
            },
        ),
    ]
}

/// What a summary row reads when the device left the value out.
pub const NOT_REPORTED: &str = "not reported";

/// Where a reboot from fastboot takes the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebootTarget {
    /// A normal boot of the installed system: `reboot`.
    System,
    /// The bootloader's own fastboot: `reboot-bootloader`.
    Bootloader,
    /// fastbootd, the fastboot in Android's userspace: `reboot-fastboot`.
    Fastboot,
    /// The recovery: `reboot-recovery`.
    Recovery,
}

impl RebootTarget {
    /// Every target, in the order a front-end offers them.
    pub const ALL: [RebootTarget; 4] = [
        RebootTarget::System,
        RebootTarget::Bootloader,
        RebootTarget::Fastboot,
        RebootTarget::Recovery,
    ];

    /// The command that reboots to this target. `reboot` and `reboot-bootloader`
    /// are **\[DOC\]**. `reboot-fastboot` and `reboot-recovery` are
    /// **\[COMMUNITY\]**: AOSP's host sends them, and a bootloader that does not
    /// know one refuses it.
    pub fn command(self) -> &'static str {
        match self {
            RebootTarget::System => "reboot",
            RebootTarget::Bootloader => "reboot-bootloader",
            RebootTarget::Fastboot => "reboot-fastboot",
            RebootTarget::Recovery => "reboot-recovery",
        }
    }

    /// The target's name, as a person and the CLI write it.
    pub fn name(self) -> &'static str {
        match self {
            RebootTarget::System => "system",
            RebootTarget::Bootloader => "bootloader",
            RebootTarget::Fastboot => "fastboot",
            RebootTarget::Recovery => "recovery",
        }
    }

    /// The target a name means, or `None` for a name that is none of them.
    pub fn parse(name: &str) -> Option<RebootTarget> {
        RebootTarget::ALL
            .into_iter()
            .find(|target| target.name() == name)
    }
}

/// A fastboot device, and where the conversation with it stands.
pub struct Fastboot<T: Transport> {
    transport: T,
    desynchronized: bool,
}

impl<T: Transport> Fastboot<T> {
    /// Drive a device over `transport`, opened on its fastboot interface.
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            desynchronized: false,
        }
    }

    /// Give the transport back.
    pub fn into_transport(self) -> T {
        self.transport
    }

    /// Whether the host has lost track of where the device is, so every further
    /// command is refused.
    pub fn is_desynchronized(&self) -> bool {
        self.desynchronized
    }

    /// Send one command and return the text of the `OKAY` that ends it.
    ///
    /// `wait` is how long each reply is waited for: [`QUICK_REPLY`] or
    /// [`SLOW_REPLY`]. `INFO` and `TEXT` lines go to `messages` as they arrive.
    /// A `FAIL` is [`DeviceRefused`](Error::DeviceRefused), with the device's
    /// reason. A `DATA` reply belongs to a download, and here it is a
    /// [`Protocol`](Error::Protocol) error.
    pub async fn run(
        &mut self,
        text: &str,
        wait: Duration,
        messages: MessageSink<'_>,
    ) -> Result<String> {
        match self.exchange(text, wait, messages).await? {
            Reply::Okay(answer) => Ok(answer),
            Reply::Fail(reason) => Err(Error::DeviceRefused {
                command: text.to_string(),
                reason,
            }),
            Reply::Data(len) => {
                self.desynchronized = true;
                Err(Error::Protocol(format!(
                    "the device answered `{text}` with a {len}-byte data phase, which only a \
                     download opens"
                )))
            }
            Reply::Info(_) | Reply::Text(_) => unreachable!("exchange returns a reply that ends"),
        }
    }

    /// Read one variable, or `None` when the device does not know it.
    ///
    /// An unknown variable is answered with `FAIL`, or with an empty `OKAY` on
    /// older devices **\[DOC\]**. Both read as no answer.
    pub async fn getvar(&mut self, name: &str) -> Result<Option<String>> {
        match self
            .run(&format!("getvar:{name}"), QUICK_REPLY, &mut |_| {})
            .await
        {
            Ok(value) if value.is_empty() => Ok(None),
            Ok(value) => Ok(Some(value)),
            Err(Error::DeviceRefused { .. }) => Ok(None),
            Err(other) => Err(other),
        }
    }

    /// Read every variable the device lists.
    ///
    /// `getvar:all` answers with one `INFO` line per variable. A device that
    /// refuses it is asked for the [`STANDARD_VARIABLES`] one at a time instead,
    /// so a plan has what it reads either way.
    pub async fn variables(&mut self) -> Result<Variables> {
        let mut lines = Vec::new();
        let ended = self
            .exchange("getvar:all", QUICK_REPLY, &mut |line| {
                lines.push(line.to_string())
            })
            .await?;
        match ended {
            Reply::Okay(_) => Ok(Variables::from_lines(lines.iter().map(String::as_str))),
            Reply::Fail(_) => {
                let mut variables = Variables::default();
                for name in STANDARD_VARIABLES {
                    if let Some(value) = self.getvar(name).await? {
                        variables.insert(name, &value);
                    }
                }
                Ok(variables)
            }
            Reply::Data(len) => {
                self.desynchronized = true;
                Err(Error::Protocol(format!(
                    "the device answered `getvar:all` with a {len}-byte data phase, which only a \
                     download opens"
                )))
            }
            Reply::Info(_) | Reply::Text(_) => unreachable!("exchange returns a reply that ends"),
        }
    }

    /// Reboot the device to `target`.
    ///
    /// A device can leave the bus before its `OKAY` arrives, because a reboot is
    /// what it was asked for. Once the command has gone out, a device that
    /// disconnects or falls silent has rebooted, and the call succeeds. A `FAIL`
    /// is the device refusing the target, and is reported.
    pub async fn reboot(&mut self, target: RebootTarget) -> Result<()> {
        self.ready()?;
        let packet = fastboot::command(target.command())?;
        self.send(&packet).await?;
        match self.reply(QUICK_REPLY, &mut |_| {}).await {
            Ok(Reply::Okay(_)) => Ok(()),
            Ok(Reply::Fail(reason)) => Err(Error::DeviceRefused {
                command: target.command().to_string(),
                reason,
            }),
            Ok(other) => {
                self.desynchronized = true;
                Err(Error::Protocol(format!(
                    "the device answered `{}` with {other:?}",
                    target.command()
                )))
            }
            // The device left as it was told to. Nothing more is sent to it.
            Err(Error::Disconnected | Error::Timeout { .. }) => {
                self.desynchronized = true;
                Ok(())
            }
            Err(other) => Err(other),
        }
    }

    /// Send a command and read replies until one ends it.
    async fn exchange(
        &mut self,
        text: &str,
        wait: Duration,
        messages: MessageSink<'_>,
    ) -> Result<Reply> {
        self.ready()?;
        let packet = fastboot::command(text)?;
        self.send(&packet).await?;
        self.reply(wait, messages).await
    }

    /// Refuse a command on a conversation that is finished.
    fn ready(&self) -> Result<()> {
        if self.desynchronized {
            Err(Error::Desynchronized)
        } else {
            Ok(())
        }
    }

    /// Write one packet, marking the conversation lost if the write fails.
    async fn send(&mut self, packet: &[u8]) -> Result<()> {
        self.transport
            .write_bulk(packet)
            .await
            .inspect_err(|_| self.desynchronized = true)
    }

    /// Read replies until one ends the command, handing `INFO` and `TEXT` lines
    /// to `messages`. Each reply is waited for up to `wait`.
    async fn reply(&mut self, wait: Duration, messages: MessageSink<'_>) -> Result<Reply> {
        loop {
            let bytes = self
                .transport
                .read_bulk_within(MAX_REPLY_LEN, wait)
                .await
                .inspect_err(|_| self.desynchronized = true)?;
            let reply =
                fastboot::parse_reply(&bytes).inspect_err(|_| self.desynchronized = true)?;
            match reply {
                Reply::Info(line) | Reply::Text(line) => messages(&line),
                ended => return Ok(ended),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::testing::{ScriptedTransport, Step};

    fn write(text: &str) -> Step {
        Step::ExpectWrite(text.as_bytes().to_vec())
    }

    fn reply(text: &str) -> Step {
        Step::Reply(text.as_bytes().to_vec())
    }

    #[test]
    fn a_variable_is_the_text_of_its_okay() {
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("getvar:product"),
            reply("OKAYhammerhead"),
        ]));
        let value = pollster::block_on(device.getvar("product")).unwrap();
        assert_eq!(value.as_deref(), Some("hammerhead"));
        device.into_transport().assert_drained();
    }

    /// A refused variable and an empty answer are both no answer, and neither
    /// ends the conversation.
    #[test]
    fn an_unknown_variable_is_no_answer_whichever_way_it_is_refused() {
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("getvar:has-slot:boot"),
            reply("FAILunknown variable"),
            write("getvar:current-slot"),
            reply("OKAY"),
            write("getvar:product"),
            reply("OKAYdumpling"),
        ]));
        pollster::block_on(async {
            assert_eq!(device.getvar("has-slot:boot").await.unwrap(), None);
            assert_eq!(device.getvar("current-slot").await.unwrap(), None);
            assert_eq!(
                device.getvar("product").await.unwrap().as_deref(),
                Some("dumpling")
            );
        });
        assert!(!device.is_desynchronized());
        device.into_transport().assert_drained();
    }

    #[test]
    fn every_variable_comes_back_from_getvar_all() {
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("getvar:all"),
            reply("INFOversion-bootloader: HHZ20h"),
            reply("INFOproduct: hammerhead"),
            reply("INFOpartition-size:boot: 0x0000000001680000"),
            reply("INFOpartition-type:boot: raw"),
            reply("OKAY"),
        ]));
        let variables = pollster::block_on(device.variables()).unwrap();
        assert_eq!(variables.product(), Some("hammerhead"));
        assert_eq!(variables.bootloader_version(), Some("HHZ20h"));
        assert_eq!(variables.partition_size("boot"), Some(0x0168_0000));
        device.into_transport().assert_drained();
    }

    /// A device that refuses `getvar:all` is asked for what a plan reads, one
    /// variable at a time.
    #[test]
    fn a_device_without_getvar_all_is_asked_one_variable_at_a_time() {
        let mut steps = vec![write("getvar:all"), reply("FAILunknown command")];
        for name in STANDARD_VARIABLES {
            steps.push(write(&format!("getvar:{name}")));
            steps.push(match name {
                "product" => reply("OKAYdumpling"),
                "unlocked" => reply("OKAYyes"),
                _ => reply("FAILunknown variable"),
            });
        }
        let mut device = Fastboot::new(ScriptedTransport::new(steps));
        let variables = pollster::block_on(device.variables()).unwrap();
        assert_eq!(variables.product(), Some("dumpling"));
        assert_eq!(variables.unlocked(), Some(true));
        assert_eq!(variables.entries().len(), 2);
        device.into_transport().assert_drained();
    }

    /// The device's lines reach the sink in order, and a refusal carries the
    /// device's own reason.
    #[test]
    fn info_and_text_reach_the_sink_and_a_fail_carries_its_reason() {
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("oem device-info"),
            reply("INFO\tDevice tampered: false"),
            reply("TEXTDevice unlocked: true\0"),
            reply("FAILnot finished"),
        ]));
        let mut seen = Vec::new();
        let result = pollster::block_on(device.run("oem device-info", SLOW_REPLY, &mut |line| {
            seen.push(line.to_string())
        }));
        assert_eq!(
            seen,
            vec![
                "\tDevice tampered: false".to_string(),
                "Device unlocked: true".to_string()
            ]
        );
        match result {
            Err(Error::DeviceRefused { command, reason }) => {
                assert_eq!(command, "oem device-info");
                assert_eq!(reason, "not finished");
            }
            other => panic!("expected the refusal, got {other:?}"),
        }
        assert!(
            !device.is_desynchronized(),
            "a refusal leaves the conversation intact"
        );
        device.into_transport().assert_drained();
    }

    /// A reply that never comes leaves the host unsure where the device is, so
    /// nothing more is sent.
    #[test]
    fn a_reply_that_never_comes_ends_the_conversation() {
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("getvar:product"),
            Step::Timeout,
        ]));
        pollster::block_on(async {
            assert!(matches!(
                device.getvar("product").await,
                Err(Error::Timeout { .. })
            ));
            assert!(device.is_desynchronized());
            assert!(matches!(
                device.getvar("product").await,
                Err(Error::Desynchronized)
            ));
        });
        device.into_transport().assert_drained();
    }

    /// The wait a caller names is the wait the read is given.
    #[test]
    fn a_slow_command_waits_the_slow_deadline() {
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("flash:recovery"),
            Step::Timeout,
        ]));
        let result = pollster::block_on(device.run("flash:recovery", SLOW_REPLY, &mut |_| {}));
        match result {
            Err(Error::Timeout { waited, .. }) => assert_eq!(waited, SLOW_REPLY),
            other => panic!("expected a timeout, got {other:?}"),
        }
    }

    #[test]
    fn a_malformed_reply_ends_the_conversation() {
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("getvar:product"),
            reply("HUH?"),
        ]));
        assert!(matches!(
            pollster::block_on(device.getvar("product")),
            Err(Error::Protocol(_))
        ));
        assert!(device.is_desynchronized());
    }

    #[test]
    fn a_data_phase_nobody_asked_for_ends_the_conversation() {
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("getvar:product"),
            reply("DATA00001000"),
        ]));
        assert!(matches!(
            pollster::block_on(device.getvar("product")),
            Err(Error::Protocol(_))
        ));
        assert!(device.is_desynchronized());
    }

    /// A command an old bootloader would cut short goes nowhere.
    #[test]
    fn a_command_too_long_to_send_is_refused_before_anything_is_written() {
        let mut device = Fastboot::new(ScriptedTransport::new(vec![]));
        let long = format!("oem {}", "x".repeat(80));
        assert!(matches!(
            pollster::block_on(device.run(&long, QUICK_REPLY, &mut |_| {})),
            Err(Error::InvalidRequest(_))
        ));
        assert!(!device.is_desynchronized());
        device.into_transport().assert_drained();
    }

    #[test]
    fn each_reboot_target_sends_its_command() {
        for target in RebootTarget::ALL {
            let mut device = Fastboot::new(ScriptedTransport::new(vec![
                write(target.command()),
                reply("OKAY"),
            ]));
            pollster::block_on(device.reboot(target)).unwrap();
            device.into_transport().assert_drained();
            assert_eq!(RebootTarget::parse(target.name()), Some(target));
        }
        assert_eq!(RebootTarget::parse("download"), None);
    }

    /// A device that leaves the bus before it answers has done what it was told.
    #[test]
    fn a_device_that_leaves_before_its_okay_has_rebooted() {
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("reboot-bootloader"),
            Step::Disconnect,
        ]));
        pollster::block_on(device.reboot(RebootTarget::Bootloader)).unwrap();
        assert!(
            device.is_desynchronized(),
            "nothing more goes to a device that rebooted"
        );
    }

    #[test]
    fn a_refused_reboot_target_is_reported() {
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("reboot-fastboot"),
            reply("FAILunknown command"),
        ]));
        assert!(matches!(
            pollster::block_on(device.reboot(RebootTarget::Fastboot)),
            Err(Error::DeviceRefused { .. })
        ));
    }

    /// The summary says what the device reported, in the order a plan reads it,
    /// and says so where it reported nothing.
    #[test]
    fn the_summary_says_what_was_reported_and_what_was_not() {
        let variables = Variables::from_lines([
            "product: hammerhead",
            "unlocked: no",
            "slot-count: 2",
            "current-slot: b",
            "is-userspace: yes",
        ]);
        let rows = summary(&variables);
        let row = |label: &str| {
            rows.iter()
                .find(|(name, _)| *name == label)
                .map(|(_, value)| value.clone())
                .unwrap()
        };
        assert_eq!(row("Answered by"), "fastbootd, in Android's userspace");
        assert_eq!(row("Product"), "hammerhead");
        assert_eq!(row("Serial"), NOT_REPORTED);
        assert_eq!(row("Unlocked"), "no");
        assert_eq!(row("Secure"), NOT_REPORTED);
        assert_eq!(row("Slots"), "2, active b");

        let single = summary(&Variables::from_lines(["slot-count: 0"]));
        assert!(single.contains(&("Slots", "none".to_string())));
    }
}
