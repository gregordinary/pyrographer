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

use crate::codec::android_image::ImageKind;
use crate::codec::fastboot::{self, MAX_REPLY_LEN, Reply, Variables};
use crate::codec::sparse::Piece;
use crate::image::ReadAt;
use crate::progress::Cancel;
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

/// Where a data phase reports the bytes it has just sent, for a caller tallying
/// progress across several downloads.
pub type SentSink<'a> = &'a mut dyn FnMut(u64);

/// How many bytes one bulk write carries in a data phase.
///
/// LineageOS's fastboot.js sends 16 KiB at a time **\[COMMUNITY\]**. A device
/// counts the bytes whatever the size of each write **\[DOC\]**, so a size small
/// enough for the oldest bootloader costs only transfers.
pub const DATA_WRITE: usize = 16 * 1024;

/// How many bytes of an image are read and sent between two checks for a cancel.
const DATA_WINDOW: usize = 1 << 20;

/// What a person is told before an unlock, on every front-end.
///
/// The erase is **\[DOC\]**: an unlock wipes the user data partition. The phone's
/// own confirmation is **\[COMMUNITY\]**.
pub const UNLOCK_WARNING: &str = "Unlocking erases everything on the phone: every app, account, \
     photo and file. The phone also asks on its own screen, usually answered with its volume and \
     power keys. A phone that was never set to allow unlocking refuses.";

/// Which command unlocks a bootloader.
///
/// Phones differ, and neither command is tried after the other fails. A second
/// command sent after a refusal is a second destructive act the person did not
/// agree to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnlockVia {
    /// `flashing unlock`, the command current bootloaders take **\[DOC\]**.
    Flashing,
    /// `oem unlock`, the older command. A Nexus 5 and a OnePlus 5T take it
    /// **\[COMMUNITY\]**.
    Oem,
}

impl UnlockVia {
    /// Both spellings, in the order a front-end offers them.
    pub const ALL: [UnlockVia; 2] = [UnlockVia::Flashing, UnlockVia::Oem];

    /// The command this spelling sends.
    pub fn command(self) -> &'static str {
        match self {
            UnlockVia::Flashing => "flashing unlock",
            UnlockVia::Oem => "oem unlock",
        }
    }

    /// The spelling's name, as the CLI takes it.
    pub fn name(self) -> &'static str {
        match self {
            UnlockVia::Flashing => "flashing",
            UnlockVia::Oem => "oem",
        }
    }

    /// The spelling a name means, or `None`.
    pub fn parse(name: &str) -> Option<UnlockVia> {
        UnlockVia::ALL.into_iter().find(|via| via.name() == name)
    }
}

/// What an unlock would send, and what the device says about itself now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnlockPlan {
    /// Which command is sent.
    pub via: UnlockVia,
    /// The variables the device reported when the plan was made.
    pub variables: Variables,
}

impl UnlockPlan {
    /// The exact command the unlock sends.
    pub fn command(&self) -> &'static str {
        self.via.command()
    }

    /// Agree to this plan. The only way to make a [`ConfirmedUnlock`].
    pub fn confirm(self) -> ConfirmedUnlock {
        ConfirmedUnlock(self)
    }
}

/// An [`UnlockPlan`] a person has agreed to, and the only thing
/// [`Fastboot::unlock`] takes.
// Not `Clone`: one confirmation, one unlock.
#[derive(Debug)]
pub struct ConfirmedUnlock(UnlockPlan);

impl ConfirmedUnlock {
    /// The plan that was agreed to.
    pub fn plan(&self) -> &UnlockPlan {
        &self.0
    }
}

/// Why this unlock would be refused, or `None`.
///
/// A bootloader that reports itself unlocked already has nothing to unlock. The
/// command would still erase the phone on some bootloaders **\[COMMUNITY\]**.
pub fn unlock_refusal(plan: &UnlockPlan) -> Option<String> {
    (plan.variables.unlocked() == Some(true)).then(|| {
        "the bootloader reports that it is unlocked already, so there is nothing to unlock".into()
    })
}

/// Why booting this file from RAM would be refused, or `None`.
///
/// Only a boot image boots. A file larger than the device says it can stage is
/// refused too, because `boot` takes one download and cannot be split.
pub fn boot_refusal(kind: ImageKind, size: u64, variables: &Variables) -> Option<String> {
    if kind != ImageKind::Boot {
        return Some(format!(
            "this file is {}, and only a boot image boots from RAM",
            kind.name()
        ));
    }
    match variables.max_download_size() {
        Some(limit) if size > limit => Some(format!(
            "this image is {size} bytes, and the device stages at most {limit} in one download. \
             A boot from RAM cannot be split"
        )),
        _ => None,
    }
}

/// Whether a slot name is one a device can be told to make active: one lower-case
/// letter, as `a` and `b` are.
pub fn is_slot_name(slot: &str) -> bool {
    slot.len() == 1 && slot.bytes().all(|byte| byte.is_ascii_lowercase())
}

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
        self.left_or_answered(target.command(), QUICK_REPLY, &mut |_| {})
            .await
    }

    /// Stage `pieces` on the device in one data phase.
    ///
    /// `download:` announces the length, and the device answers `DATA` with the
    /// length it will take, or `FAIL` when it cannot. The pieces then go out in
    /// writes of [`DATA_WRITE`], read from `image` a window at a time, and the
    /// device ends the phase with `OKAY`. Each window's bytes go to `sent`.
    ///
    /// A cancel is honored before the first byte goes out. One that arrives during
    /// the phase stops it at the next window. The device is then left waiting for
    /// bytes, so the conversation is over.
    pub async fn download(
        &mut self,
        image: &mut dyn ReadAt,
        pieces: &[Piece],
        sent: SentSink<'_>,
        cancel: &Cancel,
    ) -> Result<()> {
        if cancel.is_canceled() {
            return Err(Error::Canceled);
        }
        let len: u64 = pieces.iter().map(Piece::len).sum();
        let announce = fastboot::download(len)?;
        let announced = String::from_utf8_lossy(&announce).into_owned();
        self.ready()?;
        self.send(&announce).await?;
        match self.reply(QUICK_REPLY, &mut |_| {}).await? {
            Reply::Data(taken) if u64::from(taken) == len => {}
            Reply::Data(taken) => {
                self.desynchronized = true;
                return Err(Error::Protocol(format!(
                    "the device answered a {len}-byte download with a {taken}-byte data phase"
                )));
            }
            Reply::Fail(reason) => {
                return Err(Error::DeviceRefused {
                    command: announced,
                    reason,
                });
            }
            other => {
                self.desynchronized = true;
                return Err(Error::Protocol(format!(
                    "the device answered `{announced}` with {other:?}, where a data phase belongs"
                )));
            }
        }

        let mut window = Vec::with_capacity(DATA_WINDOW);
        for piece in pieces {
            let mut at = 0u64;
            while at < piece.len() {
                if cancel.is_canceled() {
                    self.desynchronized = true;
                    return Err(Error::Canceled);
                }
                let take = (piece.len() - at).min(DATA_WINDOW as u64) as usize;
                window.clear();
                window.resize(take, 0);
                match piece {
                    Piece::Bytes(bytes) => {
                        window.copy_from_slice(&bytes[at as usize..at as usize + take])
                    }
                    Piece::Source { offset, .. } => {
                        image
                            .read_at(offset + at, &mut window)
                            .await
                            .inspect_err(|_| self.desynchronized = true)?;
                    }
                    Piece::Zeros(_) => {}
                }
                for part in window.chunks(DATA_WRITE) {
                    self.send(part).await?;
                }
                at += take as u64;
                sent(take as u64);
            }
        }

        match self.reply(QUICK_REPLY, &mut |_| {}).await? {
            Reply::Okay(_) => Ok(()),
            Reply::Fail(reason) => Err(Error::DeviceRefused {
                command: announced,
                reason,
            }),
            other => {
                self.desynchronized = true;
                Err(Error::Protocol(format!(
                    "the device ended a data phase with {other:?}"
                )))
            }
        }
    }

    /// Stage a boot image and boot it from RAM. Nothing is written to flash.
    ///
    /// The caller checks the file with [`boot_refusal`] first. A device can leave
    /// the bus as it boots, before its `OKAY` arrives, and that is a boot.
    pub async fn boot(
        &mut self,
        image: &mut dyn ReadAt,
        sent: SentSink<'_>,
        cancel: &Cancel,
    ) -> Result<()> {
        let pieces = [Piece::Source {
            offset: 0,
            len: image.size(),
        }];
        self.download(image, &pieces, sent, cancel).await?;
        self.ready()?;
        self.send(&fastboot::command("boot")?).await?;
        self.left_or_answered("boot", QUICK_REPLY, &mut |_| {})
            .await
    }

    /// Make `slot` the active one.
    pub async fn set_active(&mut self, slot: &str) -> Result<()> {
        if !is_slot_name(slot) {
            return Err(Error::InvalidRequest(format!(
                "`{slot}` is not a slot. A slot is one letter, as in a or b"
            )));
        }
        self.run(&format!("set_active:{slot}"), QUICK_REPLY, &mut |_| {})
            .await
            .map(|_| ())
    }

    /// Read what an unlock needs to say before a person agrees to it.
    pub async fn plan_unlock(&mut self, via: UnlockVia) -> Result<UnlockPlan> {
        Ok(UnlockPlan {
            via,
            variables: self.variables().await?,
        })
    }

    /// Unlock the bootloader, as a person agreed to. **The phone erases its user
    /// data as it unlocks.**
    ///
    /// The phone asks on its own screen first, so the reply is waited for as long
    /// as [`SLOW_REPLY`]. A phone that leaves the bus once it has its answer, to
    /// erase and reboot, has unlocked. A refusal carries the phone's own reason.
    pub async fn unlock(
        &mut self,
        confirmed: ConfirmedUnlock,
        messages: MessageSink<'_>,
    ) -> Result<()> {
        let plan = confirmed.0;
        if let Some(why) = unlock_refusal(&plan) {
            return Err(Error::InvalidRequest(why));
        }
        self.ready()?;
        self.send(&fastboot::command(plan.command())?).await?;
        match self.reply(SLOW_REPLY, messages).await {
            Ok(Reply::Okay(_)) => Ok(()),
            Ok(Reply::Fail(reason)) => Err(Error::DeviceRefused {
                command: plan.command().to_string(),
                reason,
            }),
            Ok(other) => {
                self.desynchronized = true;
                Err(Error::Protocol(format!(
                    "the device answered `{}` with {other:?}",
                    plan.command()
                )))
            }
            Err(Error::Disconnected) => {
                self.desynchronized = true;
                Ok(())
            }
            Err(other) => Err(other),
        }
    }

    /// Read the reply to a command that can end with the device leaving the bus,
    /// as a reboot and a boot do. Leaving, or falling silent, is the device doing
    /// what it was told.
    async fn left_or_answered(
        &mut self,
        command: &str,
        wait: Duration,
        messages: MessageSink<'_>,
    ) -> Result<()> {
        match self.reply(wait, messages).await {
            Ok(Reply::Okay(_)) => Ok(()),
            Ok(Reply::Fail(reason)) => Err(Error::DeviceRefused {
                command: command.to_string(),
                reason,
            }),
            Ok(other) => {
                self.desynchronized = true;
                Err(Error::Protocol(format!(
                    "the device answered `{command}` with {other:?}"
                )))
            }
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

    /// A data phase sends each piece as the device was told it would: the
    /// announcement, the device's DATA, the bytes, and the OKAY that ends it.
    #[test]
    fn a_download_sends_its_pieces_in_one_data_phase() {
        let mut image: Vec<u8> = (0..8).collect();
        let pieces = [
            Piece::Bytes(vec![0xaa; 4]),
            Piece::Source { offset: 2, len: 4 },
            Piece::Zeros(3),
        ];
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("download:0000000b"),
            reply("DATA0000000b"),
            Step::ExpectWrite(vec![0xaa; 4]),
            Step::ExpectWrite(vec![2, 3, 4, 5]),
            Step::ExpectWrite(vec![0; 3]),
            reply("OKAY"),
        ]));
        let mut total = 0;
        pollster::block_on(device.download(
            &mut image,
            &pieces,
            &mut |n| total += n,
            &Cancel::new(),
        ))
        .unwrap();
        assert_eq!(total, 11);
        device.into_transport().assert_drained();
    }

    /// A piece larger than one write goes out in writes of [`DATA_WRITE`].
    #[test]
    fn a_large_piece_goes_out_in_writes_the_oldest_bootloader_takes() {
        let len = DATA_WRITE * 2 + 100;
        let mut image: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let mut steps = vec![
            write(&format!("download:{len:08x}")),
            reply(&format!("DATA{len:08x}")),
        ];
        for part in image.chunks(DATA_WRITE) {
            steps.push(Step::ExpectWrite(part.to_vec()));
        }
        steps.push(reply("OKAY"));
        let mut device = Fastboot::new(ScriptedTransport::new(steps));
        let pieces = [Piece::Source {
            offset: 0,
            len: len as u64,
        }];
        pollster::block_on(device.download(&mut image, &pieces, &mut |_| {}, &Cancel::new()))
            .unwrap();
        device.into_transport().assert_drained();
    }

    #[test]
    fn a_device_that_will_not_stage_the_download_refuses_it() {
        let mut image = vec![0u8; 16];
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("download:00000010"),
            reply("FAILdata too large"),
        ]));
        let pieces = [Piece::Source { offset: 0, len: 16 }];
        let result =
            pollster::block_on(device.download(&mut image, &pieces, &mut |_| {}, &Cancel::new()));
        assert!(
            matches!(result, Err(Error::DeviceRefused { .. })),
            "{result:?}"
        );
        assert!(!device.is_desynchronized());
    }

    /// A device that would take a different length than was announced has
    /// misread the announcement, and nothing is sent.
    #[test]
    fn a_data_phase_of_another_length_ends_the_conversation() {
        let mut image = vec![0u8; 16];
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("download:00000010"),
            reply("DATA00000008"),
        ]));
        let pieces = [Piece::Source { offset: 0, len: 16 }];
        let result =
            pollster::block_on(device.download(&mut image, &pieces, &mut |_| {}, &Cancel::new()));
        assert!(matches!(result, Err(Error::Protocol(_))), "{result:?}");
        assert!(device.is_desynchronized());
    }

    #[test]
    fn a_download_canceled_before_it_starts_sends_nothing() {
        let mut image = vec![0u8; 16];
        let mut device = Fastboot::new(ScriptedTransport::new(vec![]));
        let cancel = Cancel::new();
        cancel.cancel();
        let pieces = [Piece::Source { offset: 0, len: 16 }];
        let result = pollster::block_on(device.download(&mut image, &pieces, &mut |_| {}, &cancel));
        assert!(matches!(result, Err(Error::Canceled)));
        assert!(!device.is_desynchronized());
        device.into_transport().assert_drained();
    }

    /// A RAM boot stages the image and boots it, and a device that leaves as it
    /// boots has booted.
    #[test]
    fn a_boot_stages_the_image_and_boots_it() {
        let mut image = b"ANDROID!kernel".to_vec();
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("download:0000000e"),
            reply("DATA0000000e"),
            Step::ExpectWrite(image.clone()),
            reply("OKAY"),
            write("boot"),
            Step::Disconnect,
        ]));
        pollster::block_on(device.boot(&mut image, &mut |_| {}, &Cancel::new())).unwrap();
        device.into_transport().assert_drained();
    }

    #[test]
    fn only_a_boot_image_that_fits_one_download_boots() {
        let fits = Variables::from_lines(["max-download-size: 0x1000"]);
        assert!(boot_refusal(ImageKind::Boot, 0x1000, &fits).is_none());
        assert!(boot_refusal(ImageKind::Boot, 0x1001, &fits).is_some());
        assert!(boot_refusal(ImageKind::Zip, 10, &fits).is_some());
        assert!(boot_refusal(ImageKind::Unrecognized, 10, &fits).is_some());
        let silent = Variables::default();
        assert!(boot_refusal(ImageKind::Boot, 1 << 40, &silent).is_none());
    }

    #[test]
    fn a_slot_is_made_active_by_its_letter() {
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("set_active:b"),
            reply("OKAY"),
        ]));
        pollster::block_on(device.set_active("b")).unwrap();
        device.into_transport().assert_drained();

        let mut device = Fastboot::new(ScriptedTransport::new(vec![]));
        for bad in ["", "ab", "B", "_b", "1"] {
            assert!(matches!(
                pollster::block_on(device.set_active(bad)),
                Err(Error::InvalidRequest(_))
            ));
        }
        device.into_transport().assert_drained();
    }

    fn unlock_plan(via: UnlockVia, unlocked: &str) -> UnlockPlan {
        UnlockPlan {
            via,
            variables: Variables::from_lines([unlocked]),
        }
    }

    /// The unlock sends the spelling the plan names, waits as long as a person
    /// takes at the phone, and hands the phone's lines to the sink.
    #[test]
    fn an_unlock_sends_the_spelling_agreed_to() {
        for via in UnlockVia::ALL {
            let mut device = Fastboot::new(ScriptedTransport::new(vec![
                write(via.command()),
                reply("INFOWaiting for confirmation on the device"),
                reply("OKAY"),
            ]));
            let mut seen = Vec::new();
            let plan = unlock_plan(via, "unlocked: no");
            pollster::block_on(
                device.unlock(plan.confirm(), &mut |line| seen.push(line.to_string())),
            )
            .unwrap();
            assert_eq!(seen, vec!["Waiting for confirmation on the device"]);
            device.into_transport().assert_drained();
            assert_eq!(UnlockVia::parse(via.name()), Some(via));
        }
    }

    #[test]
    fn an_unlock_waits_the_slow_deadline() {
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("flashing unlock"),
            Step::Timeout,
        ]));
        let plan = unlock_plan(UnlockVia::Flashing, "unlocked: no");
        match pollster::block_on(device.unlock(plan.confirm(), &mut |_| {})) {
            Err(Error::Timeout { waited, .. }) => assert_eq!(waited, SLOW_REPLY),
            other => panic!("expected a timeout, got {other:?}"),
        }
    }

    /// A bootloader already unlocked is not sent the command at all.
    #[test]
    fn an_unlocked_bootloader_is_not_unlocked_again() {
        let plan = unlock_plan(UnlockVia::Oem, "unlocked: yes");
        assert!(unlock_refusal(&plan).is_some());
        let mut device = Fastboot::new(ScriptedTransport::new(vec![]));
        assert!(matches!(
            pollster::block_on(device.unlock(plan.confirm(), &mut |_| {})),
            Err(Error::InvalidRequest(_))
        ));
        device.into_transport().assert_drained();
    }

    #[test]
    fn a_phone_that_leaves_to_erase_has_unlocked_and_one_that_refuses_says_why() {
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("oem unlock"),
            Step::Disconnect,
        ]));
        let plan = unlock_plan(UnlockVia::Oem, "unlocked: no");
        pollster::block_on(device.unlock(plan.confirm(), &mut |_| {})).unwrap();

        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("flashing unlock"),
            reply("FAILflashing unlock is not allowed"),
        ]));
        let plan = unlock_plan(UnlockVia::Flashing, "unlocked: no");
        match pollster::block_on(device.unlock(plan.confirm(), &mut |_| {})) {
            Err(Error::DeviceRefused { reason, .. }) => {
                assert_eq!(reason, "flashing unlock is not allowed")
            }
            other => panic!("expected the refusal, got {other:?}"),
        }
    }

    /// The plan reads the device first, so it can show the lock state it found.
    #[test]
    fn an_unlock_plan_reads_the_device_first() {
        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            write("getvar:all"),
            reply("INFOunlocked: no"),
            reply("INFOproduct: dumpling"),
            reply("OKAY"),
        ]));
        let plan = pollster::block_on(device.plan_unlock(UnlockVia::Oem)).unwrap();
        assert_eq!(plan.command(), "oem unlock");
        assert_eq!(plan.variables.unlocked(), Some(false));
        assert_eq!(plan.variables.product(), Some("dumpling"));
        assert!(unlock_refusal(&plan).is_none());
    }
}
