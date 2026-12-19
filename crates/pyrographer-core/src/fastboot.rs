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

use crate::codec::android_image::{self, ImageKind};
use crate::codec::fastboot::{self, MAX_REPLY_LEN, Reply, Variables};
use crate::codec::sparse::{self, Piece, SparseIndex, Split};
use crate::image::ReadAt;
use crate::progress::{Cancel, SentSink};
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

/// The most `INFO` and `TEXT` lines one command is answered with before the reply
/// that ends it: 16,384, at most 4 MiB of text.
///
/// Each line restarts the wait for the next. A device that never stops sending
/// them would hold a command forever, and fill memory with its lines. `getvar:all`
/// is one line per variable, a few hundred on a phone with slots. The limit is a
/// judgment rather than a measured bound **\[WEAK\]**.
pub const MAX_MESSAGES: usize = 1 << 14;

/// Where the `INFO` and `TEXT` lines a device sends are handed, as they arrive.
pub type MessageSink<'a> = &'a mut dyn FnMut(&str);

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

/// How an unlock ended, as far as the phone said.
///
/// Neither says the bootloader is unlocked. Many phones answer `OKAY` and then ask
/// their question on the screen **\[COMMUNITY\]**. A phone whose cable was pulled
/// leaves the bus, and so does one that is erasing itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnlockEnd {
    /// The phone answered that it took the command.
    Taken,
    /// The phone left the bus without an answer.
    LeftTheBus,
}

impl UnlockEnd {
    /// What happened and what to do about it, as sentences both front-ends show.
    pub fn describe(self) -> &'static str {
        match self {
            UnlockEnd::Taken => {
                "The phone took the command. It can still be asking on its own screen, and it \
                 erases its data once it unlocks."
            }
            UnlockEnd::LeftTheBus => {
                "The phone left the bus without answering, as one does when it erases itself and \
                 reboots. If the cable came out instead, nothing says whether it unlocked."
            }
        }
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

/// Which slot a flash aims at, on a partition that has slots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotChoice {
    /// The active slot, which AOSP's host aims at unless told otherwise
    /// **\[COMMUNITY\]**.
    Active,
    /// The slot that is not active, on a device with two.
    Other,
    /// A slot by its letter.
    Named(String),
}

impl SlotChoice {
    /// The choice a name means: `active`, `other`, or a slot's letter.
    pub fn parse(name: &str) -> Option<SlotChoice> {
        match name {
            "active" => Some(SlotChoice::Active),
            "other" => Some(SlotChoice::Other),
            letter if is_slot_name(letter) => Some(SlotChoice::Named(letter.to_string())),
            _ => None,
        }
    }
}

/// What a flash would write, read from the device and the file before anything
/// is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashPlan {
    /// The partition as the person named it.
    pub partition: String,
    /// The partition the device is sent: the name with its slot's suffix, on a
    /// partition with slots.
    pub target: String,
    /// The slot the flash lands in, on a partition with slots.
    pub slot: Option<String>,
    /// What the file is, from its first bytes.
    pub kind: ImageKind,
    /// The file's length.
    pub image_size: u64,
    /// How many bytes the image lays down: a sparse image's expanded size, or a
    /// raw image's length.
    pub written_size: u64,
    /// The partition's size, as the device reports it.
    pub partition_size: Option<u64>,
    /// The most one download stages, as the device reports it.
    pub max_download: Option<u64>,
    /// Whether the partition is a logical one, inside `super`.
    pub is_logical: Option<bool>,
    /// What the device reports it is.
    pub product: Option<String>,
    /// The device's serial number, as it reports it. The flash asks for it again,
    /// and refuses another phone's.
    pub serial: Option<String>,
    /// The product the person named, which the device must answer.
    pub named_product: Option<String>,
    /// Whether the bootloader is unlocked.
    pub unlocked: Option<bool>,
    /// Whether the device left `has-slot` for the partition unanswered.
    slots_unanswered: bool,
    /// Whether the device counts more than one slot.
    device_has_slots: bool,
    /// Whether the slot choice named a slot on a partition that has none.
    slot_without_slots: bool,
    /// The downloads, in order.
    splits: Vec<Split>,
}

impl FlashPlan {
    /// The downloads the flash sends, each followed by `flash:`.
    pub fn splits(&self) -> &[Split] {
        &self.splits
    }

    /// Agree to this plan. The only way to make a [`ConfirmedFlash`].
    pub fn confirm(self) -> ConfirmedFlash {
        ConfirmedFlash(self)
    }
}

/// A [`FlashPlan`] a person has agreed to, and the only thing
/// [`Fastboot::flash`] takes.
// Not `Clone`: one confirmation, one flash.
#[derive(Debug)]
pub struct ConfirmedFlash(FlashPlan);

impl ConfirmedFlash {
    /// The plan that was agreed to.
    pub fn plan(&self) -> &FlashPlan {
        &self.0
    }
}

/// What a flash plan says about reading back, in one sentence both front-ends
/// show.
pub const NOT_READ_BACK: &str = "Fastboot reads no partition back. The device's OKAY says it \
     took the image and wrote it, not that the partition holds it.";

/// What to look at before agreeing to this flash, or `None`.
///
/// It is a device that counts its slots and does not say whether the partition has
/// them. The bare name goes to the device, as AOSP's host sends it **\[DOC\]**, and
/// the bootloader decides which partition that is. Nothing is refused on it. A
/// name that carries a slot's suffix already says which.
pub fn flash_caution(plan: &FlashPlan) -> Option<String> {
    let suffixed = plan
        .partition
        .rsplit_once('_')
        .is_some_and(|(name, slot)| !name.is_empty() && is_slot_name(slot));
    (plan.slots_unanswered && plan.device_has_slots && !plan.slot_without_slots && !suffixed).then(
        || {
            format!(
                "The device has slots, and does not say whether `{0}` has them. The flash goes \
                 to `{0}` as named, and the bootloader decides which slot's partition that is. \
                 To be sure, name the partition with its slot, as in `{0}_a`.",
                plan.partition
            )
        },
    )
}

/// Why this flash would be refused, or `None`.
///
/// It is the check both front-ends show and [`Fastboot::flash`] enforces, from
/// one function:
///
/// - The file against the partition, by [`android_image::refusal`]
/// - The image's size against the partition's, where the device reports one
/// - The product the person named against the device's own answer
/// - A slot named for a partition that has none, or that the device does not say
///   has slots
/// - A logical partition, which needs resizing before a flash, and pyrographer
///   does not resize one
/// - An image of no bytes
pub fn flash_refusal(plan: &FlashPlan) -> Option<String> {
    if plan.image_size == 0 {
        return Some("the image is empty, so there is nothing to flash".to_string());
    }
    if let Some(why) = android_image::refusal(&plan.target, plan.kind) {
        return Some(why);
    }
    if plan.slot_without_slots {
        return Some(if plan.slots_unanswered {
            format!(
                "the device does not say whether `{0}` has slots, so the slot named for it \
                 cannot be resolved. Name the partition with its slot, as in `{0}_a`",
                plan.partition
            )
        } else {
            format!(
                "`{}` has no slots, and a slot was named for it",
                plan.partition
            )
        });
    }
    if let Some(size) = plan.partition_size
        && plan.written_size > size
    {
        return Some(format!(
            "the image lays down {} bytes, and `{}` holds {size}",
            plan.written_size, plan.target
        ));
    }
    if let Some(named) = &plan.named_product {
        match &plan.product {
            Some(product) if product == named => {}
            Some(product) => {
                return Some(format!(
                    "the flash names the product {named}, and the device says it is {product}"
                ));
            }
            None => {
                return Some(format!(
                    "the flash names the product {named}, and the device reports no product to \
                     check it against"
                ));
            }
        }
    }
    if plan.is_logical == Some(true) {
        return Some(format!(
            "`{}` is a logical partition inside super, which needs resizing before a flash. \
             pyrographer does not resize logical partitions",
            plan.target
        ));
    }
    None
}

/// Whether a slot name is one a device can be told to make active: one lower-case
/// letter, as `a` and `b` are.
pub fn is_slot_name(slot: &str) -> bool {
    slot.len() == 1 && slot.bytes().all(|byte| byte.is_ascii_lowercase())
}

/// Index a sparse image's chunks, reading each chunk header where the index
/// says it lies.
async fn index_sparse(image: &mut dyn ReadAt, header: sparse::Header) -> Result<SparseIndex> {
    let size = image.size();
    let mut index = SparseIndex::new(header, size)?;
    let mut buffer = Vec::new();
    while let Some(at) = index.next_offset() {
        let len = (index.chunk_read_len() as u64).min(size.saturating_sub(at)) as usize;
        buffer.resize(len, 0);
        image.read_at(at, &mut buffer).await?;
        index.push(&buffer)?;
    }
    index.finish()?;
    Ok(index)
}

/// The variables that say which phone this is. A plan asks for each by name, whatever
/// `getvar:all` listed.
///
/// The act asks for them by name again, and compares. Nothing makes a bootloader word
/// a value the same way in its list and on its own, so both answers come from the same
/// question.
pub(crate) const IDENTITY_VARIABLES: [&str; 2] = ["serialno", "product"];

/// The other variables a plan cannot do without, asked for by name where a device
/// leaves them out of `getvar:all`.
///
/// Some bootloaders list less than they know **\[COMMUNITY\]**. Without the download
/// limit, a large image would go out in one piece the device cannot take.
pub(crate) const PLAN_VARIABLES: [&str; 2] = ["unlocked", "max-download-size"];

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

    /// [`variables`](Self::variables), with [`IDENTITY_VARIABLES`] asked for by name,
    /// and each of [`PLAN_VARIABLES`] the device left out.
    async fn variables_for_a_plan(&mut self) -> Result<Variables> {
        let mut variables = self.variables().await?;
        for name in IDENTITY_VARIABLES {
            if let Some(value) = self.getvar(name).await? {
                variables.insert(name, &value);
            }
        }
        for name in PLAN_VARIABLES {
            if variables.get(name).is_none()
                && let Some(value) = self.getvar(name).await?
            {
                variables.insert(name, &value);
            }
        }
        Ok(variables)
    }

    /// Refuse an act on a phone that is not the one it was planned for.
    ///
    /// A window opens the phone again to run what a person agreed to, at the address
    /// the planned one had. Another phone can be there by then. `planned` is each
    /// variable with the answer the plan recorded. An answer on one side and none on
    /// the other is a difference, as two answers that differ are. Where neither side
    /// has one, there is nothing to compare, and the plan showed it as not reported.
    async fn same_phone(&mut self, planned: [(&str, Option<&str>); 2]) -> Result<()> {
        for (name, was) in planned {
            let was = was.map(str::trim);
            let now = self.getvar(name).await?;
            let now = now.as_deref().map(str::trim);
            if now != was {
                let now = match now {
                    Some(value) => format!("its {name} is {value}"),
                    None => format!("it has no {name}"),
                };
                let was = match was {
                    Some(value) => format!("it was {value}"),
                    None => "it had none".to_string(),
                };
                return Err(Error::InvalidRequest(format!(
                    "the phone says {now}, and {was} when this was planned. Plan it again for \
                     the phone that is connected now"
                )));
            }
        }
        Ok(())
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
    /// length it will take, or `FAIL` when it cannot. The pieces then go out as one
    /// run of bytes, read from `image` a window at a time. The device ends the phase
    /// with `OKAY`. Each window's bytes go to `sent`.
    ///
    /// Every write but the last is [`DATA_WRITE`] bytes, wherever one piece ends and
    /// the next begins. A short USB packet ends a transfer. A bootloader that posted
    /// one read for the whole phase would take a sparse header's few bytes for all of
    /// it. AOSP's host joins its pieces the same way **\[DOC\]**.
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
        // Saturating, so pieces that add up past a `u64` are refused as too long
        // for a download rather than wrapping into a length that looks small.
        let len = pieces
            .iter()
            .fold(0u64, |sum, piece| sum.saturating_add(piece.len()));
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

        // At most one write short of full, between one window and the next.
        let mut window = Vec::with_capacity(DATA_WINDOW + DATA_WRITE);
        for piece in pieces {
            let mut at = 0u64;
            while at < piece.len() {
                if cancel.is_canceled() {
                    self.desynchronized = true;
                    return Err(Error::Canceled);
                }
                let take = (piece.len() - at).min(DATA_WINDOW as u64) as usize;
                let held = window.len();
                window.resize(held + take, 0);
                match piece {
                    Piece::Bytes(bytes) => {
                        window[held..].copy_from_slice(&bytes[at as usize..at as usize + take])
                    }
                    Piece::Source { offset, .. } => {
                        image
                            .read_at(offset + at, &mut window[held..])
                            .await
                            .inspect_err(|_| self.desynchronized = true)?;
                    }
                    Piece::Zeros(_) => {}
                }
                let whole = window.len() - window.len() % DATA_WRITE;
                for part in window[..whole].chunks(DATA_WRITE) {
                    self.send(part).await?;
                }
                window.drain(..whole);
                at += take as u64;
                sent(take as u64);
            }
        }
        if !window.is_empty() {
            self.send(&window).await?;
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

    /// Plan a flash of `image` to `partition`: ask the device and read the file,
    /// sending nothing that writes.
    ///
    /// The slot is resolved the way AOSP's host resolves it. A partition whose
    /// `has-slot` is `yes` takes the active slot's suffix, or the one `slot`
    /// names. AOSP reads a `has-slot` the device does not answer as `no`
    /// **\[DOC\]** (`fastboot.cpp`), and so does the plan. A slot the person names is
    /// then refused, because nothing resolves it. On a device that counts its slots,
    /// the bare name is ambiguous, and [`flash_caution`] says so.
    ///
    /// A sparse image is indexed, so its expanded size is checked against
    /// the partition. An image larger than one download is planned as several,
    /// each a sparse image under the device's limit. A device that reports no
    /// limit is sent the image in one download, and refuses it if it cannot take
    /// it. One download carries at most [`MAX_DOWNLOAD_LEN`](fastboot::MAX_DOWNLOAD_LEN)
    /// bytes whatever the device says, so an image past that is split too.
    pub async fn plan_flash(
        &mut self,
        image: &mut dyn ReadAt,
        partition: &str,
        slot: SlotChoice,
        named_product: Option<String>,
    ) -> Result<FlashPlan> {
        let variables = self.variables_for_a_plan().await?;
        let has_slot = match variables.has_slot(partition) {
            Some(answer) => Some(answer),
            None => self
                .getvar(&format!("has-slot:{partition}"))
                .await?
                .and_then(|value| fastboot::parse_yes_no(&value)),
        };
        // U-Boot answers `current-slot` with `a` whether or not it has slots
        // [UNVERIFIED], so only a count of slots says the device has them.
        let device_has_slots = variables.slot_count().is_some_and(|count| count > 1);

        let (target, resolved, slot_without_slots) = if has_slot == Some(true) {
            let active = match variables.current_slot() {
                Some(slot) => Some(slot.to_string()),
                None => self
                    .getvar("current-slot")
                    .await?
                    .map(|slot| slot.trim_start_matches('_').to_string()),
            };
            let chosen = match &slot {
                SlotChoice::Named(letter) => letter.clone(),
                SlotChoice::Active => active.ok_or_else(|| {
                    Error::InvalidRequest(format!(
                        "`{partition}` has slots, and the device reports no active one. Name a \
                         slot"
                    ))
                })?,
                SlotChoice::Other => match active.as_deref() {
                    Some("a") => "b".to_string(),
                    Some("b") => "a".to_string(),
                    _ => {
                        return Err(Error::InvalidRequest(format!(
                            "`{partition}` has slots, and the device reports no active slot of a \
                             and b to take the other of. Name a slot"
                        )));
                    }
                },
            };
            (format!("{partition}_{chosen}"), Some(chosen), false)
        } else {
            (
                partition.to_string(),
                None,
                matches!(slot, SlotChoice::Named(_) | SlotChoice::Other),
            )
        };

        let partition_size = match variables.partition_size(&target) {
            Some(size) => Some(size),
            None => self
                .getvar(&format!("partition-size:{target}"))
                .await?
                .and_then(|value| fastboot::parse_partition_size(&value)),
        };
        let is_logical = match variables.is_logical(&target) {
            Some(answer) => Some(answer),
            None => self
                .getvar(&format!("is-logical:{target}"))
                .await?
                .and_then(|value| fastboot::parse_yes_no(&value)),
        };

        let image_size = image.size();
        // Taken in `u64`, because a 32-bit `usize` cuts the length of a large image.
        let mut first = vec![0u8; image_size.min(sparse::FILE_HEADER_LEN as u64) as usize];
        image.read_at(0, &mut first).await?;
        let kind = android_image::identify(&first);
        let index = match sparse::Header::parse(&first)? {
            Some(header) => Some(index_sparse(image, header).await?),
            None => None,
        };
        let written_size = index
            .as_ref()
            .map_or(image_size, |index| index.header().expanded_len());

        let max_download = variables.max_download_size();
        let limit = max_download
            .unwrap_or(fastboot::MAX_DOWNLOAD_LEN)
            .min(fastboot::MAX_DOWNLOAD_LEN);
        let splits = match &index {
            Some(index) if image_size > limit => sparse::split_sparse(index, limit)?,
            None if image_size > limit => {
                sparse::split_raw(image_size, sparse::RAW_SPLIT_BLOCK_SIZE, limit)?
            }
            _ => vec![Split {
                pieces: vec![Piece::Source {
                    offset: 0,
                    len: image_size,
                }],
                source_bytes: image_size,
            }],
        };

        Ok(FlashPlan {
            partition: partition.to_string(),
            target,
            slot: resolved,
            kind,
            image_size,
            written_size,
            partition_size,
            max_download,
            is_logical,
            product: variables.product().map(str::to_string),
            serial: variables.serial().map(str::to_string),
            named_product,
            unlocked: variables.unlocked(),
            slot_without_slots,
            slots_unanswered: has_slot.is_none(),
            device_has_slots,
            splits,
        })
    }

    /// Flash an image as a person agreed to: each planned download, then
    /// `flash:` to the planned partition.
    ///
    /// The plan is checked again first. An image whose length changed since the plan
    /// is not sent. The phone is asked for its serial number and product again, and one
    /// that is not the phone the plan was made on is refused. Each `flash:` is waited for as long as
    /// [`SLOW_REPLY`], and the device's lines go to `messages`. Nothing is read
    /// back, as [`NOT_READ_BACK`] says.
    ///
    /// A cancel is taken between windows of a download. It cannot interrupt the phone
    /// as it writes, so one asked for then waits until the phone answers. A flash that
    /// stops with the partition written in part is [`Error::StoppedPartway`], which
    /// says how much of it was.
    pub async fn flash(
        &mut self,
        confirmed: ConfirmedFlash,
        image: &mut dyn ReadAt,
        messages: MessageSink<'_>,
        sent: SentSink<'_>,
        cancel: &Cancel,
    ) -> Result<()> {
        let plan = confirmed.0;
        if let Some(why) = flash_refusal(&plan) {
            return Err(Error::InvalidRequest(why));
        }
        if image.size() != plan.image_size {
            return Err(Error::InvalidRequest(format!(
                "the image is {} bytes now, and it was {} when the flash was planned. Plan it \
                 again",
                image.size(),
                plan.image_size
            )));
        }
        self.same_phone([
            ("serialno", plan.serial.as_deref()),
            ("product", plan.product.as_deref()),
        ])
        .await?;

        let command = format!("flash:{}", plan.target);
        let parts = plan.splits.len();
        for (index, split) in plan.splits.iter().enumerate() {
            // Whether the phone can have been writing when this part failed. A part
            // that did not arrive wrote nothing, and a `FAIL` is the phone's own word.
            // A reply that never came says neither.
            let (cause, writing) = match self.download(image, &split.pieces, sent, cancel).await {
                Err(cause) => (cause, false),
                Ok(()) => match self.run(&command, SLOW_REPLY, messages).await {
                    Ok(_) => continue,
                    Err(cause @ Error::DeviceRefused { .. }) => (cause, false),
                    Err(cause) => (cause, true),
                },
            };
            if index == 0 && !writing {
                return Err(cause);
            }
            return Err(Error::StoppedPartway {
                what: format!(
                    "`{}` is not wholly written: the phone took {index} of the image's {parts} \
                     parts",
                    plan.target
                ),
                cause: Box::new(cause),
                then: Some(
                    "Flash it again before the phone starts from it. The bootloader it is in now \
                     is what can write it"
                        .to_string(),
                ),
            });
        }
        Ok(())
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
            variables: self.variables_for_a_plan().await?,
        })
    }

    /// Unlock the bootloader, as a person agreed to. **The phone erases its user
    /// data as it unlocks.**
    ///
    /// The phone can ask on its own screen first, so the reply is waited for as long
    /// as [`SLOW_REPLY`]. [`UnlockEnd`] says how it ended, and neither ending is the
    /// phone saying it is unlocked. A refusal carries the phone's own reason. A phone
    /// other than the one the plan was read from, by its serial number and product, is
    /// not sent the command.
    pub async fn unlock(
        &mut self,
        confirmed: ConfirmedUnlock,
        messages: MessageSink<'_>,
    ) -> Result<UnlockEnd> {
        let plan = confirmed.0;
        if let Some(why) = unlock_refusal(&plan) {
            return Err(Error::InvalidRequest(why));
        }
        self.same_phone([
            ("serialno", plan.variables.serial()),
            ("product", plan.variables.product()),
        ])
        .await?;
        self.ready()?;
        self.send(&fastboot::command(plan.command())?).await?;
        match self.reply(SLOW_REPLY, messages).await {
            Ok(Reply::Okay(_)) => Ok(UnlockEnd::Taken),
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
                Ok(UnlockEnd::LeftTheBus)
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
    /// to `messages`. Each reply is waited for up to `wait`. A device that sends
    /// more than [`MAX_MESSAGES`] lines is out of step with the host, and the
    /// conversation is over.
    async fn reply(&mut self, wait: Duration, messages: MessageSink<'_>) -> Result<Reply> {
        let mut lines = 0usize;
        loop {
            let bytes = self
                .transport
                .read_bulk_within(MAX_REPLY_LEN, wait)
                .await
                .inspect_err(|_| self.desynchronized = true)?;
            let reply =
                fastboot::parse_reply(&bytes).inspect_err(|_| self.desynchronized = true)?;
            match reply {
                Reply::Info(line) | Reply::Text(line) => {
                    lines += 1;
                    if lines > MAX_MESSAGES {
                        self.desynchronized = true;
                        return Err(Error::Protocol(format!(
                            "the device sent more than {MAX_MESSAGES} lines without ending the \
                             command"
                        )));
                    }
                    messages(&line);
                }
                ended => return Ok(ended),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::fastboot_plan_variables as all;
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

    /// A device that never stops sending lines is cut off at the limit, and the
    /// conversation is over rather than held forever.
    #[test]
    fn a_device_that_never_ends_a_command_is_cut_off() {
        let mut steps = vec![write("oem log")];
        steps.extend((0..=MAX_MESSAGES).map(|_| reply("INFOmore")));
        let mut device = Fastboot::new(ScriptedTransport::new(steps));
        let mut seen = 0usize;
        let result = pollster::block_on(device.run("oem log", SLOW_REPLY, &mut |_| seen += 1));
        let error = result.expect_err("it never ended");
        assert!(matches!(error, Error::Protocol(_)), "{error}");
        assert_eq!(seen, MAX_MESSAGES);
        assert!(device.is_desynchronized());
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
            // One write: a sparse header and the chunk after it are not two
            // transfers, the first of them short.
            Step::ExpectWrite(vec![0xaa, 0xaa, 0xaa, 0xaa, 2, 3, 4, 5, 0, 0, 0]),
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

    /// Every write of a phase is full but the last, wherever one piece ends and the
    /// next begins. A short one in the middle ends the transfer for a bootloader that
    /// posted one read for the whole phase.
    #[test]
    fn only_the_last_write_of_a_phase_is_short() {
        let mut image: Vec<u8> = (0..2 * DATA_WRITE).map(|i| (i % 251) as u8).collect();
        let source = Piece::Source {
            offset: 5,
            len: (2 * DATA_WRITE - 5) as u64,
        };
        let pieces = [
            Piece::Bytes(vec![0xaa; 28]),
            Piece::Bytes(vec![0xbb; 12]),
            source,
            Piece::Zeros(7),
        ];
        let mut phase = vec![0xaa; 28];
        phase.extend([0xbb; 12]);
        phase.extend_from_slice(&image[5..]);
        phase.extend([0; 7]);
        let len = phase.len();
        let mut steps = vec![
            write(&format!("download:{len:08x}")),
            reply(&format!("DATA{len:08x}")),
        ];
        steps.extend(
            phase
                .chunks(DATA_WRITE)
                .map(|part| Step::ExpectWrite(part.to_vec())),
        );
        steps.push(reply("OKAY"));
        let mut device = Fastboot::new(ScriptedTransport::new(steps));
        let mut total = 0;
        pollster::block_on(device.download(
            &mut image,
            &pieces,
            &mut |n| total += n,
            &Cancel::new(),
        ))
        .unwrap();
        assert_eq!(total, len as u64);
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

    /// The questions an act asks before it runs, of a phone that answers neither,
    /// as the plan recorded it.
    fn unnamed_phone() -> Vec<Step> {
        vec![
            write("getvar:serialno"),
            reply("FAILunknown variable"),
            write("getvar:product"),
            reply("FAILunknown variable"),
        ]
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
            let mut steps = unnamed_phone();
            steps.extend([
                write(via.command()),
                reply("INFOWaiting for confirmation on the device"),
                reply("OKAY"),
            ]);
            let mut device = Fastboot::new(ScriptedTransport::new(steps));
            let mut seen = Vec::new();
            let plan = unlock_plan(via, "unlocked: no");
            let end = pollster::block_on(
                device.unlock(plan.confirm(), &mut |line| seen.push(line.to_string())),
            )
            .unwrap();
            assert_eq!(end, UnlockEnd::Taken);
            assert_eq!(seen, vec!["Waiting for confirmation on the device"]);
            device.into_transport().assert_drained();
            assert_eq!(UnlockVia::parse(via.name()), Some(via));
        }
    }

    #[test]
    fn an_unlock_waits_the_slow_deadline() {
        let mut steps = unnamed_phone();
        steps.extend([write("flashing unlock"), Step::Timeout]);
        let mut device = Fastboot::new(ScriptedTransport::new(steps));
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
    fn a_phone_that_leaves_is_not_called_unlocked_and_one_that_refuses_says_why() {
        let mut steps = unnamed_phone();
        steps.extend([write("oem unlock"), Step::Disconnect]);
        let mut device = Fastboot::new(ScriptedTransport::new(steps));
        let plan = unlock_plan(UnlockVia::Oem, "unlocked: no");
        let end = pollster::block_on(device.unlock(plan.confirm(), &mut |_| {})).unwrap();
        assert_eq!(end, UnlockEnd::LeftTheBus);
        assert!(end.describe().contains("nothing says whether it unlocked"));

        let mut steps = unnamed_phone();
        steps.extend([
            write("flashing unlock"),
            reply("FAILflashing unlock is not allowed"),
        ]);
        let mut device = Fastboot::new(ScriptedTransport::new(steps));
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
            // Which phone it is, asked by name whether it was listed or not. The
            // product's own answer is the one the act will compare.
            write("getvar:serialno"),
            reply("OKAYabc123"),
            write("getvar:product"),
            reply("OKAYDUMPLING"),
            // And what it did not list.
            write("getvar:max-download-size"),
            reply("FAILunknown variable"),
        ]));
        let plan = pollster::block_on(device.plan_unlock(UnlockVia::Oem)).unwrap();
        assert_eq!(plan.command(), "oem unlock");
        assert_eq!(plan.variables.unlocked(), Some(false));
        assert_eq!(plan.variables.product(), Some("DUMPLING"));
        assert_eq!(plan.variables.serial(), Some("abc123"));
        assert!(unlock_refusal(&plan).is_none());
    }

    /// An act planned for one phone is not run on another that answers at its
    /// address, whether the act is an unlock or a flash.
    #[test]
    fn an_act_planned_for_another_phone_is_refused() {
        let plan = UnlockPlan {
            via: UnlockVia::Oem,
            variables: Variables::from_lines([
                "unlocked: no",
                "serialno: abc123",
                "product: dumpling",
            ]),
        };
        let mut other = Fastboot::new(ScriptedTransport::new(vec![
            write("getvar:serialno"),
            reply("OKAYxyz789"),
        ]));
        let error = pollster::block_on(other.unlock(plan.confirm(), &mut |_| {}))
            .expect_err("another phone");
        assert!(error.to_string().contains("xyz789"), "{error}");
        assert!(!other.is_desynchronized());

        let mut image = b"ANDROID!".to_vec();
        let (plan, _) = plan_on(
            slotless(&["serialno: abc123"]),
            &mut image,
            "recovery",
            SlotChoice::Active,
            None,
        );
        let plan = plan.unwrap();
        let mut other = Fastboot::new(ScriptedTransport::new(vec![
            write("getvar:serialno"),
            reply("OKAYabc123"),
            write("getvar:product"),
            reply("OKAYcheeseburger"),
        ]));
        let error = pollster::block_on(other.flash(
            plan.clone().confirm(),
            &mut image,
            &mut |_| {},
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("another product");
        assert!(error.to_string().contains("cheeseburger"), "{error}");

        // A phone that gives no serial number where the planned one gave one is a
        // difference, not an answer that says nothing.
        let mut other = Fastboot::new(ScriptedTransport::new(vec![
            write("getvar:serialno"),
            reply("FAILunknown variable"),
        ]));
        let error = pollster::block_on(other.flash(
            plan.confirm(),
            &mut image,
            &mut |_| {},
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("no serial number now");
        let said = error.to_string();
        assert!(
            said.contains("has no serialno") && said.contains("it was abc123"),
            "{said}"
        );
    }

    /// A phone with no slots, whose `getvar:all` lists everything a plan reads.
    fn slotless(extra: &[&str]) -> Vec<Step> {
        let mut lines = vec![
            "product: hammerhead",
            "unlocked: yes",
            "max-download-size: 0x10000",
            "partition-size:recovery: 0x2000",
            "has-slot:recovery: no",
            "is-logical:recovery: no",
        ];
        lines.extend_from_slice(extra);
        all(&lines)
    }

    fn plan_on(
        steps: Vec<Step>,
        image: &mut Vec<u8>,
        partition: &str,
        slot: SlotChoice,
        product: Option<&str>,
    ) -> (Result<FlashPlan>, Fastboot<ScriptedTransport>) {
        let mut device = Fastboot::new(ScriptedTransport::new(steps));
        let plan = pollster::block_on(device.plan_flash(
            image,
            partition,
            slot,
            product.map(str::to_string),
        ));
        (plan, device)
    }

    /// A raw image that fits goes in one download, then `flash:` to the
    /// partition, and the device's lines reach the sink.
    #[test]
    fn a_raw_image_that_fits_is_planned_and_flashed_in_one_download() {
        let mut image = [b"ANDROID!".as_slice(), &[7; 8]].concat();
        let (plan, device) = plan_on(
            slotless(&[]),
            &mut image,
            "recovery",
            SlotChoice::Active,
            None,
        );
        let plan = plan.unwrap();
        assert_eq!(plan.target, "recovery");
        assert_eq!(plan.slot, None);
        assert_eq!(plan.kind, ImageKind::Boot);
        assert_eq!(plan.written_size, 16);
        assert_eq!(plan.partition_size, Some(0x2000));
        assert_eq!(plan.splits().len(), 1);
        assert!(flash_refusal(&plan).is_none());
        device.into_transport().assert_drained();

        let mut device = Fastboot::new(ScriptedTransport::new(vec![
            // The phone the plan was read from, which gave no serial number.
            write("getvar:serialno"),
            reply("FAILunknown variable"),
            write("getvar:product"),
            reply("OKAYhammerhead"),
            write("download:00000010"),
            reply("DATA00000010"),
            Step::ExpectWrite(image.clone()),
            reply("OKAY"),
            write("flash:recovery"),
            reply("INFOwriting 'recovery'..."),
            reply("OKAY"),
        ]));
        let mut seen = Vec::new();
        pollster::block_on(device.flash(
            plan.confirm(),
            &mut image,
            &mut |line| seen.push(line.to_string()),
            &mut |_| {},
            &Cancel::new(),
        ))
        .unwrap();
        assert_eq!(seen, vec!["writing 'recovery'..."]);
        device.into_transport().assert_drained();
    }

    /// On a partition with slots, the active slot's suffix is taken, or the one
    /// the person names.
    #[test]
    fn a_partition_with_slots_takes_the_active_slot_or_the_one_named() {
        let lines = [
            "current-slot: b",
            "slot-count: 2",
            "has-slot:boot: yes",
            "max-download-size: 0x1000",
            "partition-size:boot_a: 0x2000",
            "partition-size:boot_b: 0x2000",
            "is-logical:boot_a: no",
            "is-logical:boot_b: no",
        ];
        let mut image = b"ANDROID!".to_vec();
        for (choice, target) in [
            (SlotChoice::Active, "boot_b"),
            (SlotChoice::Other, "boot_a"),
            (SlotChoice::Named("a".to_string()), "boot_a"),
        ] {
            let (plan, device) = plan_on(all(&lines), &mut image, "boot", choice, None);
            let plan = plan.unwrap();
            assert_eq!(plan.target, target);
            assert!(flash_refusal(&plan).is_none());
            device.into_transport().assert_drained();
        }
    }

    /// A slot named for a partition with none is refused rather than ignored.
    #[test]
    fn a_slot_named_for_a_partition_without_slots_is_refused() {
        let mut image = b"ANDROID!".to_vec();
        let (plan, _) = plan_on(
            slotless(&[]),
            &mut image,
            "recovery",
            SlotChoice::Named("b".to_string()),
            None,
        );
        assert!(flash_refusal(&plan.unwrap()).is_some());
    }

    /// A device that leaves `has-slot` unanswered gets the bare name, as AOSP's host
    /// sends it. A device that counts its slots gets a caution on the plan as well,
    /// and a slot the person names is refused, because nothing resolves it. A name
    /// with a slot's suffix says which, and gets neither. A `current-slot` alone,
    /// as U-Boot answers one, does not count as slots.
    #[test]
    fn a_partition_whose_slots_are_unanswered_is_flashed_as_named() {
        let plan_with = |extra: &[&str], partition: &str, slot: SlotChoice| {
            let mut lines = vec!["max-download-size: 0x1000", "current-slot: a"];
            lines.extend_from_slice(extra);
            let size = format!("partition-size:{partition}: 0x2000");
            let logical = format!("is-logical:{partition}: no");
            lines.extend([size.as_str(), logical.as_str()]);
            let mut steps = all(&lines);
            steps.extend([
                write(&format!("getvar:has-slot:{partition}")),
                reply("FAILunknown variable"),
            ]);
            let mut image = b"ANDROID!".to_vec();
            let (plan, device) = plan_on(steps, &mut image, partition, slot, None);
            device.into_transport().assert_drained();
            plan.expect("a plan")
        };

        let plan = plan_with(&[], "boot", SlotChoice::Active);
        assert_eq!(plan.target, "boot");
        assert_eq!(
            flash_caution(&plan),
            None,
            "a current-slot alone is no slots"
        );
        assert_eq!(flash_refusal(&plan), None);

        let plan = plan_with(&["slot-count: 2"], "boot", SlotChoice::Active);
        assert_eq!(plan.target, "boot");
        let caution = flash_caution(&plan).expect("the device has slots");
        assert!(caution.contains("`boot_a`"), "{caution}");
        assert_eq!(flash_refusal(&plan), None);

        let plan = plan_with(
            &["slot-count: 2"],
            "boot",
            SlotChoice::Named("b".to_string()),
        );
        let why = flash_refusal(&plan).expect("a slot nothing resolves");
        assert!(why.contains("cannot be resolved"), "{why}");

        let plan = plan_with(&["slot-count: 2"], "boot_b", SlotChoice::Active);
        assert_eq!(plan.target, "boot_b");
        assert_eq!(flash_caution(&plan), None, "the suffix says which");
    }

    /// A device that does not list the per-partition variables is asked for each.
    #[test]
    fn variables_left_out_of_getvar_all_are_asked_for() {
        let mut steps = all(&["max-download-size: 0x1000"]);
        steps.extend([
            write("getvar:has-slot:recovery"),
            reply("FAILunknown variable"),
            write("getvar:partition-size:recovery"),
            reply("OKAY0x2000"),
            write("getvar:is-logical:recovery"),
            reply("OKAY"),
        ]);
        let mut image = b"ANDROID!".to_vec();
        let (plan, device) = plan_on(steps, &mut image, "recovery", SlotChoice::Active, None);
        let plan = plan.unwrap();
        assert_eq!(plan.partition_size, Some(0x2000));
        assert_eq!(plan.is_logical, None);
        device.into_transport().assert_drained();
    }

    #[test]
    fn an_image_larger_than_its_partition_is_refused() {
        let mut image = vec![0u8; 0x2001];
        let (plan, _) = plan_on(
            slotless(&[]),
            &mut image,
            "recovery",
            SlotChoice::Active,
            None,
        );
        let why = flash_refusal(&plan.unwrap()).unwrap();
        assert!(why.contains("holds"), "{why}");
    }

    /// An image of no bytes is refused at the plan, and not at the download after a
    /// person agreed to it.
    #[test]
    fn an_empty_image_is_refused_at_the_plan() {
        let mut image = Vec::new();
        let (plan, _) = plan_on(
            slotless(&[]),
            &mut image,
            "recovery",
            SlotChoice::Active,
            None,
        );
        let why = flash_refusal(&plan.unwrap()).expect("nothing to flash");
        assert!(why.contains("empty"), "{why}");
    }

    /// One download carries 32 bits of length, so an image past that is split even
    /// for a device that reports no limit, or one that reports zero.
    #[test]
    fn an_image_past_four_gibibytes_is_split_whatever_the_device_says() {
        /// An image that is its length and nothing else.
        struct Huge(u64);
        impl ReadAt for Huge {
            fn size(&self) -> u64 {
                self.0
            }
            fn read_at<'a>(
                &'a mut self,
                _offset: u64,
                buf: &'a mut [u8],
            ) -> crate::image::BoxFuture<'a, Result<()>> {
                buf.fill(0);
                Box::pin(std::future::ready(Ok(())))
            }
        }
        for said in [&[][..], &["max-download-size: 0"][..]] {
            let mut lines = vec![
                "product: hammerhead",
                "has-slot:system: no",
                "is-logical:system: no",
                "partition-size:system: 200000000",
            ];
            lines.extend_from_slice(said);
            let mut device = Fastboot::new(ScriptedTransport::new(all(&lines)));
            let plan = pollster::block_on(device.plan_flash(
                &mut Huge((4 << 30) + 4096),
                "system",
                SlotChoice::Active,
                None,
            ))
            .expect("a plan");
            assert_eq!(plan.max_download, None);
            assert_eq!(plan.partition_size, Some(0x2_0000_0000), "hex with no 0x");
            assert!(plan.splits().len() > 1);
            assert!(
                plan.splits()
                    .iter()
                    .all(|split| split.len() <= fastboot::MAX_DOWNLOAD_LEN)
            );
            assert!(flash_refusal(&plan).is_none());
        }
    }

    /// A flash that stops after the phone took one part says how much of the
    /// partition was written, and a first part that never arrived says only why.
    #[test]
    fn a_flash_that_stops_between_parts_says_the_partition_is_part_written() {
        let lines = [
            "max-download-size: 0x2000",
            "partition-size:system: 0x100000",
            "has-slot:system: no",
            "is-logical:system: no",
        ];
        // Refused at the first part: the phone said no, and nothing was written.
        let mut image = vec![0x5au8; 0x3000];
        let (plan, _) = plan_on(all(&lines), &mut image, "system", SlotChoice::Active, None);
        let plan = plan.unwrap();
        let mut steps = unnamed_phone();
        steps.extend([
            write(&format!("download:{:08x}", plan.splits()[0].len())),
            reply("FAILno"),
        ]);
        let mut device = Fastboot::new(ScriptedTransport::new(steps));
        let error = pollster::block_on(device.flash(
            plan.confirm(),
            &mut image,
            &mut |_| {},
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("refused");
        assert!(matches!(error, Error::DeviceRefused { .. }), "{error:?}");

        // The phone took the first part, and left the bus before the second.
        let (plan, _) = plan_on(all(&lines), &mut image, "system", SlotChoice::Active, None);
        let plan = plan.unwrap();
        let parts = plan.splits().len();
        assert!(parts > 1);
        let mut phase = Vec::new();
        for piece in &plan.splits()[0].pieces {
            match piece {
                Piece::Bytes(bytes) => phase.extend_from_slice(bytes),
                Piece::Source { offset, len } => {
                    phase.extend_from_slice(&image[*offset as usize..(*offset + *len) as usize])
                }
                Piece::Zeros(count) => phase.resize(phase.len() + *count as usize, 0),
            }
        }
        let first = phase.len();
        let second = plan.splits()[1].len();
        let mut steps = unnamed_phone();
        steps.extend([
            write(&format!("download:{first:08x}")),
            reply(&format!("DATA{first:08x}")),
            Step::ExpectWrite(phase),
            reply("OKAY"),
            write("flash:system"),
            reply("OKAY"),
        ]);
        steps.extend([write(&format!("download:{second:08x}")), Step::Disconnect]);
        let mut device = Fastboot::new(ScriptedTransport::new(steps));
        let error = pollster::block_on(device.flash(
            plan.confirm(),
            &mut image,
            &mut |_| {},
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the phone left");
        let said = error.to_string();
        assert!(
            said.contains(&format!("took 1 of the image's {parts} parts")),
            "{said}"
        );
        assert!(said.contains("Flash it again"), "{said}");
        assert!(
            error.hint().is_some(),
            "and the remedy for a lost device is kept"
        );
    }

    /// A raw image larger than one download is planned as several, each under
    /// the device's limit.
    #[test]
    fn a_raw_image_larger_than_one_download_is_split() {
        let lines = [
            "max-download-size: 0x2000",
            "partition-size:system: 0x100000",
            "has-slot:system: no",
            "is-logical:system: no",
        ];
        let mut image = vec![0x5au8; 0x5000];
        let (plan, _) = plan_on(all(&lines), &mut image, "system", SlotChoice::Active, None);
        let plan = plan.unwrap();
        assert!(plan.splits().len() > 1);
        assert!(plan.splits().iter().all(|split| split.len() <= 0x2000));
        let carried: u64 = plan.splits().iter().map(|split| split.source_bytes).sum();
        assert_eq!(carried, 0x5000);
    }

    /// A sparse image is checked by the size it expands to, not its length.
    #[test]
    fn a_sparse_image_is_measured_by_what_it_expands_to() {
        // A header and one don't-care chunk of 16 blocks of 4096.
        let mut image = Vec::new();
        image.extend_from_slice(&sparse::MAGIC);
        image.extend_from_slice(&1u16.to_le_bytes());
        image.extend_from_slice(&0u16.to_le_bytes());
        image.extend_from_slice(&28u16.to_le_bytes());
        image.extend_from_slice(&12u16.to_le_bytes());
        image.extend_from_slice(&4096u32.to_le_bytes());
        image.extend_from_slice(&16u32.to_le_bytes());
        image.extend_from_slice(&1u32.to_le_bytes());
        image.extend_from_slice(&0u32.to_le_bytes());
        image.extend_from_slice(&0xcac3u16.to_le_bytes());
        image.extend_from_slice(&0u16.to_le_bytes());
        image.extend_from_slice(&16u32.to_le_bytes());
        image.extend_from_slice(&12u32.to_le_bytes());

        let (plan, _) = plan_on(
            slotless(&[]),
            &mut image,
            "recovery",
            SlotChoice::Active,
            None,
        );
        let plan = plan.unwrap();
        assert_eq!(plan.kind, ImageKind::Sparse);
        assert_eq!(plan.written_size, 16 * 4096);
        let why = flash_refusal(&plan).unwrap();
        assert!(why.contains("holds"), "{why}");
    }

    #[test]
    fn a_named_product_must_be_the_one_the_device_answers() {
        let mut image = b"ANDROID!".to_vec();
        let (plan, _) = plan_on(
            slotless(&[]),
            &mut image,
            "recovery",
            SlotChoice::Active,
            Some("dumpling"),
        );
        assert!(flash_refusal(&plan.unwrap()).is_some());
        let (plan, _) = plan_on(
            slotless(&[]),
            &mut image,
            "recovery",
            SlotChoice::Active,
            Some("hammerhead"),
        );
        assert!(flash_refusal(&plan.unwrap()).is_none());
    }

    #[test]
    fn the_wrong_file_for_the_partition_is_refused() {
        let mut zip = b"PK\x03\x04 an update package".to_vec();
        let (plan, _) = plan_on(
            slotless(&[]),
            &mut zip,
            "recovery",
            SlotChoice::Active,
            None,
        );
        assert!(flash_refusal(&plan.unwrap()).is_some());

        let lines = [
            "max-download-size: 0x1000",
            "partition-size:vbmeta: 0x1000",
            "has-slot:vbmeta: no",
            "is-logical:vbmeta: no",
        ];
        let mut boot = b"ANDROID!".to_vec();
        let (plan, _) = plan_on(all(&lines), &mut boot, "vbmeta", SlotChoice::Active, None);
        assert!(flash_refusal(&plan.unwrap()).is_some());
    }

    #[test]
    fn a_logical_partition_is_refused() {
        let lines = [
            "max-download-size: 0x10000",
            "partition-size:system: 0x100000",
            "has-slot:system: no",
            "is-logical:system: yes",
        ];
        let mut image = vec![0u8; 16];
        let (plan, _) = plan_on(all(&lines), &mut image, "system", SlotChoice::Active, None);
        assert!(flash_refusal(&plan.unwrap()).unwrap().contains("logical"));
    }

    /// An image changed since the plan is not sent.
    #[test]
    fn an_image_changed_since_the_plan_is_not_sent() {
        let mut image = b"ANDROID!".to_vec();
        let (plan, _) = plan_on(
            slotless(&[]),
            &mut image,
            "recovery",
            SlotChoice::Active,
            None,
        );
        let mut longer = b"ANDROID!!".to_vec();
        let mut device = Fastboot::new(ScriptedTransport::new(vec![]));
        assert!(matches!(
            pollster::block_on(device.flash(
                plan.unwrap().confirm(),
                &mut longer,
                &mut |_| {},
                &mut |_| {},
                &Cancel::new()
            )),
            Err(Error::InvalidRequest(_))
        ));
        device.into_transport().assert_drained();
    }

    #[test]
    fn a_slot_choice_reads_active_other_or_a_letter() {
        assert_eq!(SlotChoice::parse("active"), Some(SlotChoice::Active));
        assert_eq!(SlotChoice::parse("other"), Some(SlotChoice::Other));
        assert_eq!(
            SlotChoice::parse("b"),
            Some(SlotChoice::Named("b".to_string()))
        );
        assert_eq!(SlotChoice::parse("B"), None);
    }
}
