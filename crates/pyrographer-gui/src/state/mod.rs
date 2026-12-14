//! Everything the GUI knows, and none of how it looks.
//!
//! This module holds no `egui` type. It is the part of the front-end where the
//! reasoning lives, and therefore the part worth testing:
//!
//! - The connection state machine
//! - The job lifecycle
//! - The plan-to-confirmation flow
//! - The comparison that decides whether a person agreed to a write
//!
//! It is tested against core's scripted transport. The tests pin completed and
//! canceled jobs, a desynchronized agent and a mistyped confirmation, with
//! neither a board nor a window.
//!
//! [`ui`](crate::ui) renders what is here. It is thin, so the code left untested
//! holds none of the reasoning.

mod android;
mod job;
mod terminal;

pub use android::{AndroidJob, AndroidReport, AndroidTask, AndroidWork};
pub use terminal::{
    Clock, Enter, NamedKey, Reopen, Stage, Status, TerminalJob, TerminalWork, Transfer, WIRE_LINES,
};

pub use job::{
    Aim, BackedUp, Backup, BootstrapJob, BootstrapWork, ConsoleJob, ConsoleReport, ConsoleTask,
    ConsoleWork, Ended, IngenicBootstrapWork, Job, LayoutSource, Measured, Outcome,
    OwnedMediatekBoot, OwnedRecoveryRequest, OwnedUartBoot, RecoveryJob, RecoveryWork, Report,
    RomTask, Stoppable, Task, Work,
};

pub(crate) use crate::platform::lock;

use pyrographer_core::Error;
use pyrographer_core::adb::{self, ConfirmedSideload, SideloadPlan};
use pyrographer_core::agent::{Caps, FlashAgent, FlashInfo};
use pyrographer_core::block::BlockDevice;
use pyrographer_core::bootstrap::ingenic::CarriedIdentity;
use pyrographer_core::bootstrap::ingenic::IngenicLoader;
use pyrographer_core::bootstrap::{mediatek, starfive};
use pyrographer_core::codec::ingenic_boot::BootRomIdentity;
use pyrographer_core::codec::rkboot::LoaderImage;
use pyrographer_core::discovery::DeviceInfo;
use pyrographer_core::fastboot::{self, ConfirmedFlash, ConfirmedUnlock, FlashPlan, UnlockPlan};
use pyrographer_core::partition::PartitionTable;
use pyrographer_core::recovery::{self, ConfirmedRecovery, RecoveryPlan};
use pyrographer_core::soc::Soc;
use pyrographer_core::transport::{Serial, Transport};
use pyrographer_core::uboot::agent::{PullRoute, UBootAgent};
use pyrographer_core::uboot::sysrq::{ConfirmedReboot, LinuxReboot};
use pyrographer_core::uboot::{BootPlan, ConfirmedBoot, InterruptAt, InterruptKeys};
use pyrographer_core::verbs::{
    self, ClonePlan, ConfirmedClone, ConfirmedFirmwareWrite, ConfirmedSegmentedWrite,
    ConfirmedWrite, FirmwarePlan, SegmentedPlan, WritePlan,
};

use crate::platform::{self, Handle, PickedBlob, PickedImage, Wake};

/// How often the bus is rescanned when nothing is running, in seconds.
///
/// Often enough that a board appears promptly when it is plugged in, and rarely
/// enough that the scan does not run constantly.
pub(crate) const RESCAN_SECONDS: f64 = 1.0;

/// A tab's bounded re-asking of the browser for its boards, after a maskrom
/// upload.
///
/// Natively the bus is polled, and the board that re-enumerates in loader mode
/// appears in the next scan. A tab cannot scan. It can ask the browser which boards
/// this page may use, which needs no gesture, and a loader appears there only if
/// the browser kept a permission for it. A loader presents a serial string, and a
/// browser keeps the permission of a device with one **\[UNVERIFIED\]**. So after an
/// upload the tab asks again once a second, for the ten seconds the CLI's watcher
/// waits, and stops once a Rockchip loader is listed.
///
/// It holds no clock. The caller passes the frame time, as everything here does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoaderWatch {
    until: f64,
    next: f64,
    /// How many Rockchip loaders were listed as the watch began.
    before: usize,
}

impl LoaderWatch {
    /// How long the tab keeps asking, in seconds: the window the CLI's watcher
    /// waits after `db`.
    pub const SECONDS: f64 = 10.0;

    /// How often the tab asks, in seconds.
    pub const EVERY: f64 = 1.0;

    /// A watch that starts now. The first question is one interval away, because
    /// the board has only just started to leave the bus.
    ///
    /// `listed` is what the browser listed then. A second board already in loader
    /// mode is in it, and does not end the watch for the one that was bootstrapped.
    pub fn start(now: f64, listed: &[DeviceInfo]) -> Self {
        Self {
            until: now + Self::SECONDS,
            next: now + Self::EVERY,
            before: Self::loaders(listed),
        }
    }

    /// Whether to ask the browser now, and if so, when to ask next.
    ///
    /// It answers `true` at most once per interval, and never once the watch has
    /// run its course.
    pub fn due(&mut self, now: f64) -> bool {
        if now >= self.next && !self.expired(now) {
            self.next = now + Self::EVERY;
            true
        } else {
            false
        }
    }

    /// Whether the watch has run its course.
    pub fn expired(&self, now: f64) -> bool {
        now >= self.until
    }

    /// When the next question is due, so the caller can ask for a frame then.
    pub fn next_at(&self) -> f64 {
        self.next
    }

    /// Whether a listing holds what the watch waits for: one more Rockchip board in
    /// loader mode than when it began.
    pub fn satisfied_by(&self, devices: &[DeviceInfo]) -> bool {
        Self::loaders(devices) > self.before
    }

    /// How many Rockchip boards in loader mode a listing holds.
    fn loaders(devices: &[DeviceInfo]) -> usize {
        devices
            .iter()
            .filter(|device| {
                device.vendor == pyrographer_core::discovery::Vendor::Rockchip
                    && device.mode == pyrographer_core::discovery::Mode::Loader
            })
            .count()
    }
}

/// Where a connection to one board stands.
///
/// **Busy is a state, not an absence.** A job borrows the agent and hands it
/// back when it ends, because an agent must outlive the errors it reports. A
/// desynchronized agent refuses every command after the error, and that refusal
/// means something only to a consumer that still holds the agent. A CLI never
/// has to be that consumer, because an error ends the process. A GUI always is.
pub enum Connection<T: Transport> {
    /// Nothing is open.
    Disconnected,
    /// A board is open and answering.
    Idle(FlashAgent<T>),
    /// A job holds the agent. It comes back when the job ends.
    Busy,
    /// The host lost track of where the device is in the conversation, and this
    /// connection is finished. The board must be reopened, as the hint on
    /// [`Error::Desynchronized`] says.
    Desynchronized,
}

impl<T: Transport> Connection<T> {
    /// Whether a job can start on this board at this moment.
    pub fn is_idle(&self) -> bool {
        matches!(self, Connection::Idle(_))
    }

    /// Whether a job holds the agent.
    pub fn is_busy(&self) -> bool {
        matches!(self, Connection::Busy)
    }

    /// Whether this connection is finished and has to be reopened.
    pub fn is_desynchronized(&self) -> bool {
        matches!(self, Connection::Desynchronized)
    }

    /// Whether nothing is open on this connection.
    pub fn is_disconnected(&self) -> bool {
        matches!(self, Connection::Disconnected)
    }

    /// The agent, while nothing is using it.
    pub fn agent(&self) -> Option<&FlashAgent<T>> {
        match self {
            Connection::Idle(agent) => Some(agent),
            _ => None,
        }
    }

    /// Open a board.
    pub fn opened(&mut self, agent: FlashAgent<T>) {
        *self = Connection::Idle(agent);
    }

    /// Close a board, dropping the agent and with it the handle on the device.
    pub fn close(&mut self) {
        *self = Connection::Disconnected;
    }

    /// Lend the agent to a job, and go [`Busy`](Connection::Busy).
    fn take(&mut self) -> Option<FlashAgent<T>> {
        match std::mem::replace(self, Connection::Busy) {
            Connection::Idle(agent) => Some(agent),
            not_idle => {
                *self = not_idle;
                None
            }
        }
    }

    /// Take the agent back from a job that has ended.
    ///
    /// **The agent decides where this lands, and the outcome does not.** An
    /// error says what went wrong, but not which board it went wrong on, and a
    /// clone touches two. The agent that came back records whether it is
    /// finished. A board that left the bus poisons its agent as it goes, so it
    /// also lands in [`Desynchronized`](Connection::Desynchronized). The device
    /// list notices that the board is gone at the next rescan.
    fn restore(&mut self, agent: FlashAgent<T>) {
        *self = if agent.is_desynchronized() {
            Connection::Desynchronized
        } else {
            Connection::Idle(agent)
        };
    }
}

/// What the device answered when it was asked for its partition table.
///
/// The type has three states rather than two. Core already draws one
/// distinction: [`verbs::partitions`] answers `Ok(None)` for a board that has no
/// table, which is a finding rather than a failure. A screen also has to tell an
/// unasked question from an empty table, because the two look identical on it.
///
/// A table that is present and fails its checksum is in none of these states. It
/// is an [`Error::CorruptTable`], and the screen shows it as damage.
#[derive(Default)]
pub enum Table {
    /// Nobody has asked.
    #[default]
    Unknown,
    /// The board has none, which is a valid state for a board.
    Absent,
    /// The board has one, and this is it.
    Read(PartitionTable),
}

impl Table {
    /// The table, if there is one.
    pub fn get(&self) -> Option<&PartitionTable> {
        match self {
            Table::Read(table) => Some(table),
            _ => None,
        }
    }
}

/// What a slot is pointed at: a board on the bus, or a disk the host owns.
///
/// It names the same two things the CLI's own `Chosen` names, for the same reason
/// and with the same weight on the difference. A board in a bootstrap mode
/// belongs to pyrographer alone, and nothing else on the host addresses it. A
/// disk is shared with the operating system, which mounts filesystems on it and
/// caches its sectors. A disk is the only target on which a mistake destroys the
/// machine this runs on rather than the board.
///
/// The two share the agent. [`FlashAgent::Block`] carries no transport, so both
/// open into the same `FlashAgent<T>`, and the whole verb surface is drawn once
/// for both. A disk is therefore not a flow of its own, as StarFive recovery is.
/// A recovery target has no LBAs, no table and no geometry, so it has none of the
/// uniform surface to disable. A disk has all of it.
///
/// **The vendor flash behind a stock loader is the third kind**, for the same
/// reason. A Gemtek W1700K's stock loader reads and writes its flash through its
/// own `flash` command, and the agent that types it has LBAs, a geometry and a
/// read-back. It is opened from a power-on over a serial port, and the verbs are
/// the same ones.
#[derive(Debug, Clone)]
pub enum Chosen {
    /// A board on the USB bus, classified from its descriptors.
    Usb(DeviceInfo),
    /// A block device the host operating system also owns.
    Block(BlockDevice),
    /// The vendor flash behind an EcoNet stock loader's `ECNT> ` prompt, by the
    /// name of the serial port it answers on.
    Ecnt(String),
}

impl Chosen {
    /// The board this names, where it names one.
    pub fn usb(&self) -> Option<&DeviceInfo> {
        match self {
            Chosen::Usb(device) => Some(device),
            Chosen::Block(_) | Chosen::Ecnt(_) => None,
        }
    }

    /// The disk this names, where it names one.
    pub fn disk(&self) -> Option<&BlockDevice> {
        match self {
            Chosen::Block(device) => Some(device),
            Chosen::Usb(_) | Chosen::Ecnt(_) => None,
        }
    }

    /// The serial port a vendor flash answers on, where this names one.
    pub fn ecnt(&self) -> Option<&str> {
        match self {
            Chosen::Ecnt(port) => Some(port),
            Chosen::Usb(_) | Chosen::Block(_) => None,
        }
    }
}

/// One board: the device, the connection to it, and what it has told us.
pub struct Board<T: Transport> {
    /// What it takes to open this board.
    ///
    /// A place on the bus natively, and the browser's own device object in a tab.
    /// [`Handle`] is the acquisition seam, and the one thing here that differs
    /// between the two builds.
    pub handle: Option<Handle>,
    /// What it takes to open a vendor flash's serial port, where the slot holds
    /// one: a path natively, and the browser's port object in a tab.
    pub port: Option<platform::PortHandle>,
    /// What this slot is pointed at, for the screen. See [`Chosen`].
    ///
    /// For a board, that is its vendor, product and mode, and natively its place
    /// on the bus. For a disk, it is the node path with its capacity, bus and
    /// mounts.
    pub device: Option<Chosen>,
    /// Where the connection stands.
    pub connection: Connection<T>,
    /// What the backend can do, read once when the board was opened.
    ///
    /// It is cached because a job takes the agent away with it. A button that
    /// grays itself out only when nothing is running flickers.
    pub caps: Option<Caps>,
    /// Why an erase is refused, cached at open for the same reason as
    /// [`caps`](Self::caps). The grayed `erase` button gives its reason in the
    /// backend's own words. A reason that vanished whenever a job held the agent
    /// would flicker, as the button would without its cache.
    pub erase_reason: Option<&'static str>,
    /// Why a write that addresses a device-wide LBA space is refused, cached at
    /// open for the same reason as [`caps`](Self::caps).
    ///
    /// It is [`verbs::raw_lba_refusal`]'s sentence. The partition table section
    /// grays its tools on it and draws it, and every table plan refuses on the same
    /// answer.
    pub raw_lba_reason: Option<&'static str>,
    /// The flash geometry, once it has been read.
    pub flash: Option<FlashInfo>,
    /// The partition table, once it has been asked for.
    pub table: Table,
    /// What the loader last answered when asked which SoC it is on, raw.
    pub chip_version: Option<Vec<u8>>,
}

impl<T: Transport> Default for Board<T> {
    fn default() -> Self {
        Self {
            handle: None,
            port: None,
            device: None,
            connection: Connection::Disconnected,
            caps: None,
            erase_reason: None,
            raw_lba_reason: None,
            flash: None,
            table: Table::Unknown,
            chip_version: None,
        }
    }
}

impl<T: Transport> Board<T> {
    /// Point this board at a device, forgetting whatever the last one said.
    ///
    /// Everything cached here was one device's answer. Carrying `uboot at LBA
    /// 16384` over from the previously selected board would aim the next write by a
    /// table that belongs to a different board.
    pub fn select(&mut self, handle: Handle, device: DeviceInfo) {
        *self = Board {
            handle: Some(handle),
            device: Some(Chosen::Usb(device)),
            ..Board::default()
        };
    }

    /// Point this slot at a disk, forgetting whatever the last device said.
    ///
    /// **The slot gets no [`Handle`], by design.** A handle is what it takes to
    /// reopen a board found by scanning a bus, and a disk is not found that way. A
    /// [`BlockDevice`] is both what the row shows and what
    /// [`platform::blocks::open`] takes, so the device chosen and the device
    /// reopened are one value. A second identity carried alongside it would be a
    /// weaker copy of what the exclusive open already guarantees.
    pub fn select_disk(&mut self, disk: BlockDevice) {
        *self = Board {
            device: Some(Chosen::Block(disk)),
            ..Board::default()
        };
    }

    /// Point this slot at the vendor flash behind the stock loader on `port`,
    /// forgetting whatever the last device said. `name` is what the port is called
    /// on screen.
    pub fn select_ecnt(&mut self, port: platform::PortHandle, name: String) {
        *self = Board {
            port: Some(port),
            device: Some(Chosen::Ecnt(name)),
            ..Board::default()
        };
    }

    /// Open the board, and read off what the backend can do.
    ///
    /// The caps and both refusal reasons are read here, while the agent is in
    /// hand. A job that borrows the agent later then does not take a button's
    /// explanation with it.
    pub fn opened(&mut self, agent: FlashAgent<T>) {
        self.caps = Some(agent.caps());
        self.erase_reason = verbs::erase_refusal(&agent);
        self.raw_lba_reason = verbs::raw_lba_refusal(&agent);
        self.connection.opened(agent);
    }

    /// Close the board, forgetting what it said.
    ///
    /// The board is still chosen, as the row a person clicked, so what it takes to
    /// reopen it stays. What the board reported is forgotten.
    ///
    /// A board whose agent is out on a job is left alone. The agent comes back to
    /// this slot, and a slot closed meanwhile would take it in as something else.
    pub fn close(&mut self) {
        if self.connection.is_busy() {
            return;
        }
        *self = Board {
            handle: self.handle.clone(),
            port: self.port.clone(),
            device: self.device.clone(),
            ..Board::default()
        };
    }

    /// Why a write to this board would be refused before a plan exists, or `None`
    /// if it would not.
    ///
    /// This asks [`verbs::write_refusal`], the half of the wrong-loader gate that
    /// needs only an agent and a name. It refuses when no SoC is named at all.
    /// The comparison itself needs a plan, and [`Pending::refused`] carries that
    /// verdict once a plan exists. The front-end asks both before it collects a
    /// confirmation, so no person confirms a write that the gate will refuse.
    pub fn write_refusal(&self, soc: Option<Soc>) -> Option<String> {
        self.connection
            .agent()
            .and_then(|agent| verbs::write_refusal(agent, soc))
    }

    /// The sector size the backend addresses in.
    ///
    /// It is the backend's sector size, not the board's, so it is known without
    /// asking the device. A caller can therefore check an image against a
    /// partition before it runs a single command. `None` when nothing is open.
    /// There is no sensible default, and a wrong guess of 512 checks an image
    /// against the wrong length.
    pub fn sector_size(&self) -> Option<u32> {
        self.connection.agent().map(FlashAgent::sector_size)
    }
}

/// Open the vendor flash behind the stock loader on `serial`, from a power-on, and
/// set up the network route where `network` names one.
///
/// It is the open both builds run and the tests drive, so the window's open is
/// the CLI's: [`UBootAgent::open_vendor_flash`], then
/// [`UBootAgent::route_by_pull`]. The boot log goes to `sink` as it arrives, and
/// `cancel` stops the wait for the power-on. A network route that cannot be proved
/// fails the open, with the reason, rather than leaving a console route a person
/// did not choose.
pub async fn open_ecnt<T: Transport>(
    serial: T::Line,
    network: Option<(T::Net, PullRoute)>,
    sink: pyrographer_core::console::ConsoleSink<'_>,
    cancel: &pyrographer_core::progress::Cancel,
) -> Result<FlashAgent<T>, Error> {
    let mut agent = UBootAgent::open_vendor_flash(serial, sink, cancel).await?;
    if let Some((net, route)) = network {
        agent.route_by_pull(net, route).await?;
    }
    Ok(FlashAgent::UBoot(Box::new(agent)))
}

/// How this build asks a person to confirm a write.
///
/// The rule is that a confirmation must be an act the UI cannot perform for a
/// person. Reflex must not be able to perform it without the person's attention.
///
/// The two builds apply the rule differently, because the two platforms offer
/// different means. This enum records which build is running. It is data rather
/// than a `cfg`, so both forms are testable in one place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmBy {
    /// Type the destination's coordinate, in the native window.
    ///
    /// A board's coordinate is its `bus:address`, such as `003:12` on Linux, and a
    /// disk's is its node path. Each is short and already the vocabulary: the
    /// device list prints it, and the CLI aims with it. It varies per device, so
    /// reflex cannot learn it. A clone with its source and destination swapped
    /// names a different board, asks for a different string, and is refused.
    /// That case is the main reason for typing. Careful reading cannot catch a
    /// swapped source and destination, because both boards are real and both
    /// halves of the plan are true.
    Coordinate,

    /// Re-pick the destination from the browser's chooser, in the web flasher.
    ///
    /// This is not because picking is stronger than typing. On the web there is
    /// nothing short and stable to transcribe. `navigator.usb.requestDevice()`
    /// also opens a dialog the page did not draw, and the page cannot script it or
    /// pre-select a row in it. The page cannot open it without a real user gesture
    /// either. Re-picking is strong on the web for the reason it would be worthless
    /// natively.
    ///
    /// Natively, the device list is drawn by the window itself, with the
    /// destination already highlighted under the mouse that chose it. A second
    /// click next to the first is not a confirmation.
    Repick,
}

/// The act that turns a plan into a write, and whether it has been performed.
pub enum Confirmation {
    /// The destination's coordinate on the bus, and what has been typed so far.
    Typed {
        /// What the destination is called, such as `003:12` or `/dev/sdb`.
        expected: String,
        /// What a person has typed.
        typed: String,
    },
    /// Whether the destination has been picked again from the browser's chooser.
    Repicked {
        /// Set when the chooser gave back the same board.
        done: bool,
    },
}

impl Confirmation {
    /// The act this build asks for, against the device that would be overwritten.
    ///
    /// Natively, the string to type is a board's `bus:address` or a disk's node
    /// path. Both are places, both are printed in the list a person is looking at,
    /// and both differ between two devices that are otherwise identical. See
    /// [`coordinate`].
    pub fn asked_of(how: ConfirmBy, destination: &Chosen) -> Self {
        match how {
            ConfirmBy::Coordinate => Confirmation::Typed {
                expected: coordinate(destination),
                typed: String::new(),
            },
            ConfirmBy::Repick => Confirmation::Repicked { done: false },
        }
    }

    /// The act this build asks for before recovering the board on `port`.
    ///
    /// The serial counterpart of [`asked_of`](Self::asked_of). A StarFive recovery
    /// has no bus coordinate, because a serial port is a path a person named
    /// rather than a device on a bus. The string typed is therefore the **port
    /// path itself**, which names the destination of the write. When several
    /// USB-serial adapters are present, the path also says which adapter it is.
    ///
    /// On the web the act is a re-pick of the port, as it is at the USB gate. The
    /// reason is the same: a browser hands back a port object, not a place.
    /// [`ConfirmBy::Repick`] yields the same [`Repicked`](Confirmation::Repicked)
    /// here that it yields for a write.
    ///
    /// The port is trimmed, so a trailing space is not a different port. An empty
    /// port yields an empty expectation, which [`is_satisfied`](Self::is_satisfied)
    /// never accepts. A recovery is not planned with an empty port in any case.
    pub fn for_port(how: ConfirmBy, port: &str) -> Self {
        match how {
            ConfirmBy::Coordinate => Confirmation::Typed {
                expected: port.trim().to_string(),
                typed: String::new(),
            },
            ConfirmBy::Repick => Confirmation::Repicked { done: false },
        }
    }

    /// Whether it has been performed.
    ///
    /// The typed text is trimmed, because a trailing space is not a different
    /// board. Nothing else is forgiven. A coordinate that is one character off
    /// names either no board or the wrong one.
    ///
    /// **An empty expectation is never satisfied**, whatever is typed against it.
    /// No board in a browser has a coordinate to give. Without this check, an
    /// empty text field would confirm a write to such a board. The web build asks
    /// for [`Repicked`](Confirmation::Repicked) for that reason. If a build asks
    /// for the wrong act, this check makes the result a refusal rather than an
    /// open gate.
    pub fn is_satisfied(&self) -> bool {
        match self {
            Confirmation::Typed { expected, typed } => {
                !expected.is_empty() && typed.trim() == expected
            }
            Confirmation::Repicked { done } => *done,
        }
    }
}

/// How a board is named, and the string a confirmation is compared against.
///
/// For a board, it is the bus and the address the operating system gave it. The
/// device list prints them, and the CLI's `--device` takes them, in exactly this
/// form.
/// This string exists to tell two identical boards apart. It is not the product
/// ID, because two identical boards share one.
///
/// It is not a friendly name either, because none exists here. `DeviceInfo`
/// carries no serial and no product string, and reading more descriptors would
/// not supply one. A Rockchip board in maskrom reports a generic string or none,
/// and **two identical boards report the identical string**. A name would be the
/// same word for both boards, and would confirm nothing in the case this string
/// exists to catch.
///
/// **It is empty in a browser**, which has no bus and no address to give. WebUSB
/// hands back a device object, not a place. The gap is not filled with an invented
/// value. The web build therefore confirms a write by re-picking the destination
/// rather than by transcribing it, and [`Confirmation::is_satisfied`] refuses an
/// empty expectation outright.
///
/// **A disk gives its node path**, such as `/dev/sdb`. A node path is a place in
/// the same sense a bus coordinate is. The CLI's `--device` takes it, and the
/// device list prints it. It is also the serial flow's answer, because a port is
/// likewise a path a person named. It is not the model string, for the reason a
/// board's coordinate is not its product ID. Two identical card readers report
/// the identical model.
///
/// **A vendor flash gives `ecnt@` and its port**, as the CLI's `--device` takes
/// it. The port is the place, and the medium in front of it says what is behind
/// the port, as the CLI's spelling does.
pub fn coordinate(device: &Chosen) -> String {
    match device {
        Chosen::Usb(device) => usb_coordinate(device),
        Chosen::Block(disk) => disk.node.clone(),
        Chosen::Ecnt(port) => format!("ecnt@{port}"),
    }
}

/// The board half of [`coordinate`], for the device list, which draws its rows
/// from a bus scan rather than from a chosen slot.
pub fn usb_coordinate(device: &DeviceInfo) -> String {
    if device.bus_id.is_empty() {
        return String::new();
    }
    format!("{}:{}", device.bus_id, device.device_address)
}

/// An Android plan: what an act on a phone would do, read from the phone.
#[derive(Clone)]
pub enum AndroidPlan {
    /// An unlock, which erases the phone.
    Unlock(UnlockPlan),
    /// A sideload, which installs an update package.
    Sideload(SideloadPlan),
    /// A flash of an image to a named partition, which is not read back.
    Flash(FlashPlan),
}

impl AndroidPlan {
    /// Why this plan would be refused anyway, or `None`. Core gives the same
    /// answer when the confirmed act runs.
    fn refusal(&self) -> Option<String> {
        match self {
            AndroidPlan::Unlock(plan) => fastboot::unlock_refusal(plan),
            AndroidPlan::Sideload(plan) => adb::sideload_refusal(plan),
            AndroidPlan::Flash(plan) => fastboot::flash_refusal(plan),
        }
    }

    /// Agree to the plan.
    fn confirm(self) -> AndroidConfirmed {
        match self {
            AndroidPlan::Unlock(plan) => AndroidConfirmed::Unlock(plan.confirm()),
            AndroidPlan::Sideload(plan) => AndroidConfirmed::Sideload(plan.confirm()),
            AndroidPlan::Flash(plan) => AndroidConfirmed::Flash(plan.confirm()),
        }
    }
}

/// An Android plan a person agreed to: the only thing an unlock or a sideload
/// job is made from.
pub enum AndroidConfirmed {
    /// An unlock.
    Unlock(ConfirmedUnlock),
    /// A sideload. The job reads the package again, through the image the person
    /// chose, and core refuses one whose length changed since the plan.
    Sideload(ConfirmedSideload),
    /// A flash, which reads the image again on the same terms.
    Flash(ConfirmedFlash),
}

/// An Android plan waiting for a person to agree to it.
///
/// It is the Android counterpart of [`Pending`], with the same confirmation: the
/// phone's coordinate typed back natively, or the phone picked again in a tab.
/// There is no agent to ask, so the refusal is the plan's own.
pub struct AndroidPending {
    /// What the act would do. This is the screen a person reads.
    pub plan: AndroidPlan,
    /// The phone the plan was read from.
    pub device: DeviceInfo,
    /// The handle the act opens the phone through.
    pub handle: Handle,
    /// What a person does to say yes.
    pub confirmation: Confirmation,
    /// Why the act would be refused anyway, or `None` if it would not.
    pub refused: Option<String>,
}

impl AndroidPending {
    /// Whether the button that says yes is live.
    pub fn can_confirm(&self) -> bool {
        self.refused.is_none() && self.confirmation.is_satisfied()
    }
}

/// A plan waiting for a person to agree to it.
///
/// **The dry run is this plan and nothing after it.** It is the write's own call,
/// stopped one step earlier, rather than a separate path.
pub struct Pending {
    /// What the board said a write would do. This is the screen a person reads.
    pub plan: Plan,
    /// What they have to do to say yes.
    pub confirmation: Confirmation,
    /// Why the write would be refused anyway, or `None` if it would not.
    ///
    /// Core is asked before any person is, and it gives the same answer the write
    /// itself will give. Collecting a confirmation for a write the gate will refuse
    /// would teach a person to treat the gate as theater.
    pub refused: Option<String>,
}

/// A write, a clone, a table repair, or a firmware write that a board has
/// described and nobody has agreed to yet.
#[derive(Clone)]
pub enum Plan {
    /// An image onto this board.
    Write(WritePlan),
    /// Another board onto this one.
    Clone(ClonePlan),
    /// A table repair or authoring: a damaged GPT or parameter copy rewritten from
    /// an intact one, or a fresh table written from a layout.
    Table(SegmentedPlan),
    /// A firmware package, or a loader's ID block alone.
    Firmware(FirmwarePlan),
}

impl Plan {
    /// Whether this planned write would be refused, with `agent` in hand. `None`
    /// means it would go ahead.
    ///
    /// This is the whole wrong-loader gate, from the same call the write will
    /// make. The screen a person reads and the refusal the write enforces
    /// therefore cannot drift apart.
    fn refusal<T: Transport>(&self, agent: &FlashAgent<T>) -> Option<Error> {
        match self {
            Plan::Write(plan) => verbs::plan_refusal(agent, plan),
            Plan::Clone(plan) => verbs::clone_refusal(agent, plan),
            Plan::Table(plan) => verbs::segmented_refusal(agent, plan),
            Plan::Firmware(plan) => verbs::firmware_refusal(agent, plan),
        }
    }
}

/// A plan a person agreed to, and the only thing that reaches a write.
pub enum Confirmed {
    /// An image onto a board.
    Write(ConfirmedWrite),
    /// A board onto another board.
    Clone(ConfirmedClone),
    /// A table repair or authoring.
    Table(ConfirmedSegmentedWrite),
    /// A firmware package, or an ID block alone.
    Firmware(ConfirmedFirmwareWrite),
}

impl Pending {
    /// Whether the button that says yes is live.
    pub fn can_confirm(&self) -> bool {
        self.refused.is_none() && self.confirmation.is_satisfied()
    }

    /// Mint the confirmation.
    ///
    /// It is private, and reachable only through [`Session::confirm`], which
    /// checks that a person performed the act. Consuming the plan keeps one
    /// confirmation from buying two writes.
    fn into_confirmed(self) -> Confirmed {
        match self.plan {
            Plan::Write(plan) => Confirmed::Write(plan.confirm()),
            Plan::Clone(plan) => Confirmed::Clone(plan.confirm()),
            Plan::Table(plan) => Confirmed::Table(plan.confirm()),
            Plan::Firmware(plan) => Confirmed::Firmware(plan.confirm()),
        }
    }
}

/// A StarFive recovery waiting for a person to agree to it.
///
/// The serial counterpart of [`Pending`], simpler in one way. A recovery has no
/// wrong-loader gate to be refused by, because the ROM in recovery only receives.
/// There is therefore no `refused` field. It carries the **port**, which a
/// [`Pending`] does not, because a serial recovery has no [`DeviceInfo`]. The port
/// is where the write goes and, in the native window, the string typed to confirm
/// it.
pub struct RecoveryPending {
    /// What the recovery would do, from [`recovery::plan_recover`]. This is the
    /// screen a person reads. It carries the one fact a person confirming a
    /// StarFive recovery needs that no other write has: the write is not read back.
    pub plan: RecoveryPlan,
    /// The serial port the recovery goes to, named by the person.
    pub port: String,
    /// What they have to do to say yes: type the port path, in the native window.
    pub confirmation: Confirmation,
}

impl RecoveryPending {
    /// Whether the button that says yes is live.
    ///
    /// It checks the confirmation alone, because a recovery has no refusal gate.
    /// [`Pending::can_confirm`] also asks whether the write would be refused.
    pub fn can_confirm(&self) -> bool {
        self.confirmation.is_satisfied()
    }
}

/// The StarFive flow's state: the files it would send, a recovery plan waiting to
/// be agreed to, and the job in flight.
///
/// It is one struct because it is one flow, the serial one, beside the USB flow's
/// state on [`Session`]. The files are held as [`Session::image`] is: picked once,
/// and read when the job runs. A recovery blob is small, so it is held whole
/// rather than behind a handle. The same SPL and U-Boot serve both of the flow's
/// jobs: a recovery writes them to flash through the agent, and a RAM boot runs
/// them without the agent and writes nothing.
#[derive(Default)]
pub struct Recovery {
    /// The recovery agent (`jh7110-recovery-*.bin`), uploaded first. A recovery
    /// needs it, and a RAM boot does not.
    pub agent: Option<PickedBlob>,
    /// The SPL, as `u-boot-spl.bin` or `u-boot-spl.bin.normal.out`. A recovery
    /// needs at least one of this and [`uboot`](Self::uboot), and a RAM boot needs
    /// both.
    pub spl: Option<PickedBlob>,
    /// A U-Boot FIT payload, on the same terms as `spl`.
    pub uboot: Option<PickedBlob>,
    /// A MediaTek BL2, the raw `bl2.bin` of a RAM-boot TF-A build. A MediaTek RAM
    /// boot needs it and [`fip`](Self::fip).
    pub bl2: Option<PickedBlob>,
    /// The FIP a MediaTek BL2 loads, which holds BL31 and U-Boot.
    pub fip: Option<PickedBlob>,
    /// A recovery plan waiting to be agreed to.
    pub pending: Option<RecoveryPending>,
    /// The job in flight, if there is one.
    pub job: Option<RecoveryJob>,
    /// What the board printed during the last job, kept after it ends. The
    /// agent's own words are the best account of a write that failed.
    pub transcript: String,
    /// The end of the last job's transfer events, kept after it ends beside the
    /// transcript, one line each.
    pub transfer: String,
}

impl Recovery {
    /// Whether the serial flow has anything in it: a file chosen, a plan waiting,
    /// or a job running.
    ///
    /// The GUI reveals the serial form only when a person asks for it. A JH7110 in
    /// UART recovery cannot be discovered the way a USB board is. This check keeps
    /// the form from collapsing back to its entry point once it is in use.
    pub fn is_active(&self) -> bool {
        self.agent.is_some()
            || self.spl.is_some()
            || self.uboot.is_some()
            || self.bl2.is_some()
            || self.fip.is_some()
            || self.pending.is_some()
            || self.job.is_some()
    }
}

/// The serial line a console session runs on, pinned when the session starts.
///
/// The fields are held together rather than read from a form when needed, and
/// the boot override depends on that. Its plan is produced by **asking the
/// board**, so a person can edit the port field between the question and the
/// answer. The line travels with the plan, so the override runs over the line
/// that was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleLine {
    /// The serial port: `/dev/ttyUSB0`, `COM3`.
    pub port: String,
    /// The rate to open it at.
    pub baud: u32,
    /// The prompt to match. Boards use different prompts, so it is named rather
    /// than assumed.
    pub prompt: String,
    /// How many quiet reads in a row each wait allows.
    pub reads: u32,
    /// When the first Ctrl-C goes out.
    pub interrupt_at: InterruptAt,
    /// The keys that answer the countdown.
    pub interrupt_keys: InterruptKeys,
}

/// A boot override waiting for a person to agree to it.
///
/// The console flow's counterpart of [`Pending`] and [`RecoveryPending`], and
/// deliberately the plainest of the three: **there is no [`Confirmation`] here**.
/// The confirmation is a plain yes. A typed coordinate exists because careful
/// reading does not catch a clone with its source and destination swapped. An
/// override has no second board and destroys nothing. It changes volatile RAM on
/// one board for one boot. If a harmless act carried the same ceremony as a
/// dangerous one, people would stop reading the ceremony on the dangerous one.
pub struct BootPending {
    /// What the board answered, and what an override would set. It is produced by
    /// asking the board, so it arrives as a job's report rather than from a pure
    /// call.
    pub plan: BootPlan,
    /// The line it was asked over, and the line the override will run over.
    pub line: ConsoleLine,
}

/// A reboot of the Linux a board runs, waiting for a person to agree to it.
///
/// The reboot reaches the bootloader with no login, by SysRq, and stops every
/// program on the board without warning. It is agreed to **before the port opens**,
/// because the first thing the session sends is the first key. Nothing is asked of
/// the board to make the plan, so it is drawn the moment it is asked for.
///
/// The confirmation is a plain yes, as a boot override's is, and for the same
/// reason: one board, and nothing pyrographer chose is written.
///
/// The session it starts ends at the bootloader's prompt. Every other U-Boot action
/// then starts there, as a boot override's second session does, so no action
/// reboots a board that has already left Linux.
pub struct RebootPending {
    /// What a person agrees to.
    pub plan: LinuxReboot,
    /// The line the reboot will run over, read from the form when the plan was
    /// asked for.
    pub line: ConsoleLine,
}

/// The serial console flow's state: a pending boot override, the session in
/// flight, and the transcript the last session left on screen.
///
/// A sibling of [`Recovery`] rather than part of it, and inside the same flow. A
/// console is reached exactly as a recovery is: a person names a port. The number
/// of flows is bounded by how a board is physically reached, not by what answers
/// on the other end.
#[derive(Default)]
pub struct Console {
    /// A boot override waiting to be agreed to.
    pub pending: Option<BootPending>,
    /// A reboot of the board's Linux waiting to be agreed to.
    pub reboot: Option<RebootPending>,
    /// The session in flight, if there is one.
    pub job: Option<ConsoleJob>,
    /// The line the running session was started over.
    ///
    /// It is kept beside the job rather than inside it, because a planned boot
    /// override needs it. The plan comes back as the job's report, and the
    /// override that follows has to run over the same line the plan was asked over.
    pub line: Option<ConsoleLine>,
    /// What the last finished session said, kept on screen after its job is gone.
    /// A console's answer is its transcript, so it outlives the job that read it.
    pub transcript: String,
    /// The terminal, running or ended. An ended one is kept until it is closed, so
    /// what the board said stays on screen.
    pub terminal: Option<TerminalJob>,
}

impl Console {
    /// Whether the console section has anything in it that must stay on screen: a
    /// plan or a reboot waiting, a session running, or a transcript worth keeping.
    ///
    /// A terminal is not in that list. Its pane is drawn below the section rather
    /// than inside it, so the section can be shut while a terminal runs, which
    /// brings the terminal up the page.
    pub fn is_active(&self) -> bool {
        self.pending.is_some()
            || self.reboot.is_some()
            || self.job.is_some()
            || !self.transcript.is_empty()
    }

    /// Whether a terminal is running, and holds the port.
    pub fn is_terminal_running(&self) -> bool {
        self.terminal.as_ref().is_some_and(TerminalJob::is_running)
    }

    /// Throw away the transcript the last session left.
    ///
    /// A transcript keeps the section open after a session ends. It is the
    /// session's answer, so it must not vanish on its own. A person therefore needs
    /// a way to dismiss it once it is read.
    pub fn clear_transcript(&mut self) {
        self.transcript.clear();
    }
}

/// The machine's disks, and whether a person has asked to see them.
///
/// **The list is shown only when asked for.** A board is on the bus because a
/// person put it there, and listing it tells them what they already did. The
/// machine's disks are different. Drawing them beside a board with no distinction
/// is the start of the mistake this backend exists to refuse. The section is
/// therefore closed until it is opened, the window's form of the CLI's `list`
/// against `list --blocks`.
///
/// **The list is not polled.** The bus is rescanned every second so that a board
/// appears promptly when it is plugged in. A disk list is enumerated on demand
/// instead. It is a walk of `/sys/block` per disk rather than a bus scan, and it
/// barely changes. A list of destructive targets also must not reshuffle under
/// the mouse.
#[derive(Default)]
pub struct Disks {
    /// Whether the section is open.
    pub show: bool,
    /// Whether a listing has been made at all, so an empty list can be told from
    /// a question nobody has asked.
    pub asked: bool,
    /// The disks, as of the last listing.
    pub listed: Vec<BlockDevice>,
    /// Why there is no list, where there is none.
    ///
    /// It is kept as a sentence rather than collapsed into an empty list. An empty
    /// list says *this machine has no disks*, which is false on every machine. It
    /// would send a person looking for the disk they can see, instead of telling
    /// them the backend is not built for this platform.
    pub problem: Option<String>,
}

impl Disks {
    /// Take the answer to a listing, whichever it is.
    pub fn seen(&mut self, listed: Result<Vec<BlockDevice>, Error>) {
        self.asked = true;
        match listed {
            Ok(disks) => {
                self.listed = disks;
                self.problem = None;
            }
            Err(error) => {
                self.listed.clear();
                self.problem = Some(error.to_string());
            }
        }
    }
}

/// How long a carried identity waits for its DFU gadget to appear, in seconds.
///
/// U-Boot probes its storage before it starts the gadget, and thingino-dfu reports
/// eight to ten seconds **\[COMMUNITY\]**. A gadget that has not appeared in a
/// minute is not coming, and the identity is dropped.
pub const CARRY_WAIT_SECONDS: f64 = 60.0;

/// An identity a bootstrap carried, waiting for the DFU gadget it is for.
#[derive(Debug, Clone)]
pub struct Carried {
    /// The identity, bound to its board's port.
    pub identity: CarriedIdentity,
    /// When the bootstrap that read it ended, on the frame clock.
    pub since: f64,
    /// The gadget, once it has been seen on the bus.
    ///
    /// It is kept as the device and not as a yes, because a port is not a board. A
    /// second board plugged into the same port while a job holds off the scan comes
    /// up at another address, and inherits nothing.
    pub gadget: Option<Handle>,
    /// Whether the boot ROM that was bootstrapped has been seen gone from its port.
    ///
    /// A boot ROM there after that is the board resetting, or another board, and the
    /// identity is not known to be its own.
    pub left: bool,
}

impl Carried {
    /// Whether `board` is the gadget the identity is for: the first one seen on the
    /// bootstrapped board's port, or one that fits while none has been seen.
    fn fits(&self, board: &Handle) -> bool {
        platform::carried_fits(&self.identity, board)
            && self
                .gadget
                .as_ref()
                .is_none_or(|gadget| platform::same_board(gadget, board))
    }
}

/// Everything one window knows.
pub struct Session<T: Transport> {
    /// The devices last seen on the bus, natively. A browser cannot scan a bus,
    /// and is handed the single device a person picked from a chooser.
    pub devices: Vec<DeviceInfo>,
    /// The machine's disks, and whether a person has asked to see them. See
    /// [`Disks`].
    pub disks: Disks,
    /// The board every verb acts on, and for a clone the board that is
    /// overwritten.
    pub target: Board<T>,
    /// The board a clone copies. Only a clone uses it, and it is only read, so a
    /// clone cannot damage the board being copied.
    pub source: Board<T>,
    /// The job in flight, if there is one.
    pub job: Option<Job<T>>,
    /// A maskrom bootstrap in flight, if there is one. It is separate from
    /// [`job`](Self::job) because it holds no agent and hands none back. A maskrom
    /// board is not a [`FlashAgent`], and it re-enumerates as a new device at the
    /// end of the upload.
    pub bootstrap: Option<BootstrapJob>,
    /// An Ingenic boot-ROM bootstrap in flight, if there is one. It is separate
    /// from [`bootstrap`](Self::bootstrap) because its success carries what the
    /// boot ROM said about the chip, not a bare `()`. A person records that value,
    /// and a `soc` gate entry is pinned from it.
    pub ingenic_bootstrap: Option<BootstrapJob<BootRomIdentity>>,
    /// What the last Ingenic bootstrap's boot ROM said about the chip, bound to the
    /// port its board was on, until the DFU gadget there has come and gone.
    ///
    /// A DFU gadget can be asked nothing about the chip, so the write gate compares
    /// this instead. It goes only to the gadget on the same port
    /// ([`carry_into`](Self::carry_into)). It is dropped when that gadget leaves the
    /// bus, when another bootstrap starts, and when no gadget appears within
    /// [`CARRY_WAIT_SECONDS`].
    pub carried: Option<Carried>,
    /// An Android action in flight, if there is one. It is separate from
    /// [`job`](Self::job) because an Android device has no [`FlashAgent`] to lend
    /// or hand back: the action opens the device, runs, and drops it.
    pub android: Option<AndroidJob>,
    /// An Android plan waiting to be agreed to: the gate for an act on a phone.
    pub android_pending: Option<AndroidPending>,
    /// A plan waiting to be agreed to.
    pub pending: Option<Pending>,
    /// The StarFive recovery flow: files, plan, and the recovery in flight. It is a
    /// serial flow, the second beside the USB flow of [`target`](Self::target) and
    /// [`source`](Self::source). It runs over a port a person names rather than a
    /// bus that is scanned.
    pub recovery: Recovery,
    /// The serial console flow: a boot override waiting to be agreed to, the
    /// session in flight, and the transcript it left. It belongs to the serial flow
    /// beside [`recovery`](Self::recovery), because a console is reached the same
    /// way a recovery is: a person names a port. Only what answers on the port
    /// differs.
    pub console: Console,
    /// The image a write would write, or a verify would compare against.
    pub image: Option<PickedImage>,
    /// How many times a file a plan reads has been chosen or forgotten: the image,
    /// or a file of the firmware section.
    ///
    /// A plan job reads its file on its own thread, and a person can choose another
    /// before the plan comes back. [`set_image`](Self::set_image) and
    /// [`files_changed`](Self::files_changed) count each change, and a plan that
    /// comes back made against an earlier count is dropped.
    picks: u64,
    /// The count of [`picks`](Self::picks) when the plan job in flight started, for
    /// a plan that reads a picked file.
    planned_at: Option<u64>,
    /// What the last job produced, or what went wrong. Set through
    /// [`conclude`](Self::conclude).
    pub last: Option<Outcome>,
    /// Failures that came before [`last`](Self::last) and were not on screen yet
    /// when it arrived.
    ///
    /// Jobs on different flows run at once, and every one of them ends here. A
    /// write that ends in a mismatch while a recovery's plan holds the window would
    /// otherwise be replaced by the recovery's outcome before anybody saw it.
    pub earlier: Vec<Outcome>,
    /// Whether [`last`](Self::last) has been drawn.
    last_drawn: bool,
    /// How this build asks a person to confirm a write.
    how: ConfirmBy,
    /// When the bus was last scanned, on the frame clock.
    scanned_at: f64,
    /// Whether it has ever been scanned.
    scanned: bool,
}

impl<T: Transport> Session<T> {
    /// A session that has opened nothing.
    pub fn new(how: ConfirmBy) -> Self {
        Self {
            devices: Vec::new(),
            disks: Disks::default(),
            target: Board::default(),
            source: Board::default(),
            job: None,
            bootstrap: None,
            ingenic_bootstrap: None,
            carried: None,
            android: None,
            android_pending: None,
            pending: None,
            recovery: Recovery::default(),
            console: Console::default(),
            image: None,
            picks: 0,
            planned_at: None,
            last: None,
            earlier: Vec::new(),
            last_drawn: true,
            how,
            scanned_at: 0.0,
            scanned: false,
        }
    }

    /// Whether anything at all is running, across every flow.
    ///
    /// Six slots hold a job, because the kinds of job carry different things back.
    /// They carry an agent, a boot ROM's identity, a transcript, a device's report, or
    /// nothing. None of them collapses into the others. The window needs an
    /// answer none of them gives alone. It asks whether a job is in flight whose
    /// progress and cancellation a person must be able to see. That holds whichever
    /// part of the window the person is looking at.
    pub fn anything_running(&self) -> bool {
        self.job.is_some()
            || self.bootstrap.is_some()
            || self.ingenic_bootstrap.is_some()
            || self.android.is_some()
            || self.recovery.job.is_some()
            || self.console.job.is_some()
            || self.console.is_terminal_running()
    }

    /// Whether to scan the bus at this frame.
    ///
    /// **Never during a job.** A job needs the bus quiet, and a person watching
    /// one needs the list still. A device list that reshuffles during a running
    /// write can move the row a person is watching.
    pub fn wants_rescan(&self, now: f64) -> bool {
        self.job.is_none()
            && self.bootstrap.is_none()
            && self.ingenic_bootstrap.is_none()
            && self.android.is_none()
            && (!self.scanned || now - self.scanned_at >= RESCAN_SECONDS)
    }

    /// Take a fresh device list.
    ///
    /// A selected board that has left the bus and is not open is forgotten. It is
    /// not left as a row naming a device that is not there. A selected board that
    /// is still *open* is left alone. The agent is the authority on whether it
    /// still works, and reports a failure the moment it is used.
    pub fn devices_seen(&mut self, devices: Vec<DeviceInfo>, now: f64) {
        self.devices = devices;
        self.scanned_at = now;
        self.scanned = true;

        // A carried identity lasts as long as the gadget it was carried for: until
        // that gadget has appeared and then left, or until it has had its chance to
        // appear and has not. A board swapped onto the same port afterward inherits
        // nothing.
        if let Some(carried) = self.carried.as_mut() {
            let boot_rom = self
                .devices
                .iter()
                .any(|seen| platform::carried_port_again(&carried.identity, seen));
            carried.left |= !boot_rom;
            let swapped = boot_rom && carried.left && carried.gadget.is_none();
            let present = self
                .devices
                .iter()
                .map(platform::handle_of)
                .find(|seen| carried.fits(seen));
            match present {
                Some(gadget) => carried.gadget = Some(gadget),
                None if swapped
                    || carried.gadget.is_some()
                    || now - carried.since >= CARRY_WAIT_SECONDS =>
                {
                    self.carried = None;
                }
                None => {}
            }
        }

        // A phone's plan is run over a fresh open, at the address the phone had. One
        // that has left is not there to run it on, and whatever comes up there next is
        // another device.
        if let Some(pending) = &self.android_pending
            && !self
                .devices
                .iter()
                .any(|seen| platform::same_board(&platform::handle_of(seen), &pending.handle))
        {
            self.android_pending = None;
            self.conclude(Err(Error::InvalidRequest(
                "the phone left the bus while its plan was on the screen, so the plan was set \
                 aside. Plan again once it is back"
                    .to_string(),
            )));
        }

        for board in [&mut self.target, &mut self.source] {
            // Keyed on the handle, not on what the row says. A handle is what
            // identity *means* in each build -- a place on the bus natively, the
            // browser's own device object in a tab -- and two identical boards
            // agree on every other field.
            //
            // A chosen *disk* carries no handle, so it falls through untouched:
            // this is the bus, and a disk is not on it. The disk list has its own
            // refresh, and a bus scan has nothing to say about one either way.
            let gone = match (board.device.as_ref(), board.handle.as_ref()) {
                (Some(_), Some(chosen)) => !self
                    .devices
                    .iter()
                    .any(|seen| platform::same_board(&platform::handle_of(seen), chosen)),
                _ => false,
            };

            // The whole slot, handle included: a handle left behind would name a
            // device that is not there to anything that asks the slot for one.
            if gone && matches!(board.connection, Connection::Disconnected) {
                *board = Board::default();
            }
        }
    }

    /// Point the target board at a device, unless a job is holding its agent.
    ///
    /// Returns whether the board was re-pointed. **A [`Busy`](Connection::Busy)
    /// board is refused and left exactly as it is.** A job has that board's agent
    /// on a thread, and hands it back through `restore` when it ends. Re-pointing
    /// the board during the job would attach the old board's agent to a new
    /// board's identity. The plan screen would then name one board while the write
    /// reaches another. That is the one cross-attach the typed-coordinate gate
    /// cannot catch, because both boards are real.
    ///
    /// An idle, disconnected or desynchronized board is re-pointed freely. No
    /// agent is on a thread to come back to the wrong board, and switching an open
    /// board drops its agent, which closes it. The one state the session cannot
    /// see is a board *mid-open*, with an agent on its way through the frame loop's
    /// `collect_opened`. Only the frame loop knows that state, so
    /// [`App::can_select`](crate::app::App::can_select) gates that case instead.
    pub fn select_target(&mut self, handle: Handle, device: DeviceInfo) -> bool {
        if self.target.connection.is_busy() {
            return false;
        }
        self.target.select(handle, device);
        // The plan named a board, and this is a different one.
        self.dismiss_plan();
        true
    }

    /// Point the source board, the one a clone copies, at a device, unless a job
    /// is holding its agent.
    ///
    /// A [`Busy`](Connection::Busy) source is refused for the reason
    /// [`select_target`](Self::select_target) gives. A clone holds both boards busy
    /// while it runs.
    pub fn select_source(&mut self, handle: Handle, device: DeviceInfo) -> bool {
        if self.source.connection.is_busy() {
            return false;
        }
        self.source.select(handle, device);
        self.dismiss_plan();
        true
    }

    /// Point the target slot at a disk. The disk counterpart of
    /// [`select_target`](Self::select_target), refusing a busy slot for exactly
    /// the same reason.
    pub fn select_target_disk(&mut self, disk: BlockDevice) -> bool {
        if self.target.connection.is_busy() {
            return false;
        }
        self.target.select_disk(disk);
        self.dismiss_plan();
        true
    }

    /// Point the target slot at the vendor flash behind a stock loader. The
    /// counterpart of [`select_target`](Self::select_target), refusing a busy slot
    /// for exactly the same reason.
    pub fn select_target_ecnt(&mut self, port: platform::PortHandle, name: String) -> bool {
        if self.target.connection.is_busy() {
            return false;
        }
        self.target.select_ecnt(port, name);
        self.dismiss_plan();
        true
    }

    /// Point the source slot, the one a clone copies from, at a disk.
    ///
    /// A clone with a disk is useful in both directions: a card cloned onto a
    /// board, and a board's flash cloned onto a card. The one write loop serves
    /// both. A clone is the write path fed by a different image source, and the
    /// source is only read.
    pub fn select_source_disk(&mut self, disk: BlockDevice) -> bool {
        if self.source.connection.is_busy() {
            return false;
        }
        self.source.select_disk(disk);
        self.dismiss_plan();
        true
    }

    /// Stop pointing at a board to copy, unless a job is holding its agent.
    ///
    /// The counterpart of the two `select_source` methods. A slot that can be
    /// filled has to be emptiable. Otherwise the panel that draws it stays on the
    /// screen for the rest of the session. The agent goes with it, which closes the
    /// board. That is intended, because a person usually empties the slot to give
    /// a board back.
    ///
    /// A busy source is refused for the reason
    /// [`select_source`](Self::select_source) refuses one. A clone has that
    /// board's agent on a thread, and hands it back through `restore`.
    pub fn forget_source(&mut self) -> bool {
        if self.source.connection.is_busy() {
            return false;
        }
        self.source = Board::default();
        // A clone plan named two boards, and one of them is gone.
        self.dismiss_plan();
        true
    }

    /// Take a fresh disk listing, however it turned out.
    ///
    /// **A chosen disk is left exactly as it is.** A board is forgotten when the
    /// bus stops reporting it. A disk that has gone is different, because its open
    /// fails and reports why. The slot is also the only record of the node path a
    /// person is about to type into the write gate. Clearing it during a
    /// confirmation would be worse than a row that is briefly wrong.
    pub fn disks_seen(&mut self, listed: Result<Vec<BlockDevice>, Error>) {
        self.disks.seen(listed);
    }

    /// Put a finished job's outcome where the next frame shows it.
    ///
    /// A failure that has not been drawn yet is kept beside it, in
    /// [`earlier`](Self::earlier).
    pub fn conclude(&mut self, outcome: Outcome) {
        if self.last_drawn {
            self.earlier.clear();
        } else if matches!(self.last, Some(Err(_)))
            && let Some(unseen) = self.last.take()
        {
            self.earlier.push(unseen);
        }
        self.last = Some(outcome);
        self.last_drawn = false;
    }

    /// Say the outcomes were drawn, and whether this is the first frame that drew
    /// them. The page scrolls to them then, because they are drawn below the form
    /// that started the job.
    pub fn outcome_drawn(&mut self) -> bool {
        !std::mem::replace(&mut self.last_drawn, true)
    }

    /// Whether closing the window now would stop work partway: a job on a board, a
    /// bootstrap, an act on a phone, or a BootROM job. A console session and a
    /// terminal lose nothing by it.
    pub fn closing_stops_work(&self) -> bool {
        self.job.is_some()
            || self.bootstrap.is_some()
            || self.ingenic_bootstrap.is_some()
            || self.android.is_some()
            || self.recovery.job.is_some()
    }

    /// Ask every job [`closing_stops_work`](Self::closing_stops_work) counts to stop
    /// at its next safe point.
    pub fn cancel_work(&self) {
        if let Some(job) = &self.job {
            job.cancel();
        }
        if let Some(job) = &self.bootstrap {
            job.cancel();
        }
        if let Some(job) = &self.ingenic_bootstrap {
            job.cancel();
        }
        if let Some(job) = &self.android {
            job.cancel();
        }
        if let Some(job) = &self.recovery.job {
            job.cancel();
        }
    }

    /// Take an image, or take it away.
    ///
    /// **Changing the image discards any plan made against the old one.** A plan
    /// says how many bytes go where, and [`verbs::flash`] streams exactly that many
    /// from whatever it is handed. A plan confirmed against one image and fed
    /// another would write the wrong length of the wrong file. It would land in
    /// sectors a person approved for something else. The plan and the image are
    /// agreed to together, or not at all.
    ///
    /// A plan still being made when the image changes is dropped when it comes back,
    /// for the same reason.
    pub fn set_image(&mut self, image: Option<PickedImage>) {
        self.image = image;
        self.files_changed();
    }

    /// Say that a file a plan reads was chosen or forgotten.
    ///
    /// The firmware section's package and loader are held by the window, not here,
    /// so the window calls this when either changes. A plan on screen is thrown
    /// away, and a plan job in flight has its answer dropped when it lands, as
    /// [`set_image`](Self::set_image) says.
    pub fn files_changed(&mut self) {
        self.picks = self.picks.wrapping_add(1);
        self.dismiss_plan();
    }

    /// Whether a plan job is reading a picked file. The rows that choose those
    /// files are greyed meanwhile.
    pub fn is_planning_from_a_file(&self) -> bool {
        self.job.is_some() && self.planned_at.is_some()
    }

    /// Take the recovery agent, or take it away.
    ///
    /// **Changing any recovery input discards a recovery plan made against the old
    /// inputs**, for the reason [`set_image`](Self::set_image) gives. The plan
    /// counts the exact bytes each transfer sends. A plan confirmed against one set
    /// of files and handed another would send the wrong lengths, under menu options
    /// a person approved for different files.
    pub fn set_recovery_agent(&mut self, agent: Option<PickedBlob>) {
        self.recovery.agent = agent;
        self.recovery.pending = None;
    }

    /// Take the SPL, or take it away. See
    /// [`set_recovery_agent`](Self::set_recovery_agent).
    pub fn set_recovery_spl(&mut self, spl: Option<PickedBlob>) {
        self.recovery.spl = spl;
        self.recovery.pending = None;
    }

    /// Take the U-Boot payload, or take it away. See
    /// [`set_recovery_agent`](Self::set_recovery_agent).
    pub fn set_recovery_uboot(&mut self, uboot: Option<PickedBlob>) {
        self.recovery.uboot = uboot;
        self.recovery.pending = None;
    }

    /// Take a MediaTek BL2, or take it away.
    ///
    /// A MediaTek RAM boot has no plan to discard, because it writes nothing. Its
    /// files are checked when the boot is asked for.
    pub fn set_recovery_bl2(&mut self, bl2: Option<PickedBlob>) {
        self.recovery.bl2 = bl2;
    }

    /// Take a MediaTek FIP, or take it away. See
    /// [`set_recovery_bl2`](Self::set_recovery_bl2).
    pub fn set_recovery_fip(&mut self, fip: Option<PickedBlob>) {
        self.recovery.fip = fip;
    }

    /// Plan a StarFive recovery: the dry run.
    ///
    /// It is pure and **synchronous**. Unlike a USB
    /// [`plan_write`](verbs::plan_write), it has no device to ask. A serial
    /// receiver in recovery cannot report geometry or a table, and cannot be read.
    /// It is therefore [`recovery::plan_recover`] over the picked files. Its answer
    /// becomes a screen waiting to be agreed to. The screen carries the one fact a
    /// person recovering a board needs that no other write states: the write is
    /// not read back.
    ///
    /// It refuses up front what it can. A recovery with no port, no agent, or
    /// neither an SPL nor a U-Boot is refused. The plan and the port are remembered
    /// together, because the confirmation is typed against the port.
    pub fn plan_recovery(&mut self, port: String) -> Result<(), Error> {
        let port = port.trim().to_string();
        if port.is_empty() {
            return Err(Error::InvalidRequest(
                "name the serial port the board is on, for example /dev/ttyUSB0".to_string(),
            ));
        }
        let Some(agent) = self.recovery.agent.as_ref() else {
            return Err(Error::InvalidRequest(
                "choose the recovery agent (a jh7110-recovery-*.bin) to upload first".to_string(),
            ));
        };

        // `plan_recover` is what refuses a recovery that writes neither an SPL nor
        // a U-Boot, so that check is not duplicated here.
        let request = recovery::RecoveryRequest {
            agent: &agent.bytes,
            spl: self.recovery.spl.as_ref().map(|blob| blob.bytes.as_slice()),
            uboot: self
                .recovery
                .uboot
                .as_ref()
                .map(|blob| blob.bytes.as_slice()),
        };
        let plan = recovery::plan_recover(&request)?;

        self.recovery.pending = Some(RecoveryPending {
            confirmation: Confirmation::for_port(self.how, &port),
            plan,
            port,
        });
        Ok(())
    }

    /// Throw away a recovery plan nobody agreed to.
    pub fn dismiss_recovery_plan(&mut self) {
        self.recovery.pending = None;
    }

    /// Say yes to the recovery plan on the screen.
    ///
    /// **This is the whole recovery gate.** A [`ConfirmedRecovery`] is minted here
    /// and nowhere else. A recovery no person agreed to is therefore, as in the
    /// CLI, a value that cannot be built. It hands back the port and the owned
    /// bytes to write alongside the consent. The job needs all three, and producing
    /// them spends the plan.
    ///
    /// `None` when the port has not been typed, or, defensively, when a file is
    /// missing. The plan then stays on the screen. A button that was not supposed
    /// to act must not remove the plan a person is reading.
    pub fn confirm_recovery(
        &mut self,
    ) -> Option<(String, OwnedRecoveryRequest, ConfirmedRecovery)> {
        if !self
            .recovery
            .pending
            .as_ref()
            .is_some_and(RecoveryPending::can_confirm)
        {
            return None;
        }

        // The files the plan was made against, cloned into owned bytes the job
        // holds across a thread. Their presence was checked when the plan was made,
        // and changing any of them threw the plan away -- so if the plan is still
        // here, the agent is too. The `?` is a belt to that braces.
        let agent = self.recovery.agent.as_ref()?.bytes.clone();
        let spl = self.recovery.spl.as_ref().map(|blob| blob.bytes.clone());
        let uboot = self.recovery.uboot.as_ref().map(|blob| blob.bytes.clone());

        let pending = self.recovery.pending.take()?;
        let request = OwnedRecoveryRequest { agent, spl, uboot };
        Some((pending.port, request, pending.plan.confirm()))
    }

    /// The files a RAM boot sends, checked and owned for the job.
    ///
    /// A RAM boot writes nothing, so it has no plan screen and no confirmation, as
    /// a maskrom upload has none. What it does have is the same check of its files
    /// a recovery's plan makes, here, before the port is opened: an SPL and a U-Boot
    /// given in each other's place are refused. `prompt` is the prompt of the U-Boot
    /// being sent, where the job stops it.
    pub fn prepare_ram_boot(&self, port: &str, prompt: &str) -> Result<OwnedUartBoot, Error> {
        if port.trim().is_empty() {
            return Err(Error::InvalidRequest(
                "name the serial port the board is on, for example /dev/ttyUSB0".to_string(),
            ));
        }
        let (Some(spl), Some(uboot)) = (&self.recovery.spl, &self.recovery.uboot) else {
            return Err(Error::InvalidRequest(
                "a RAM boot sends an SPL and a U-Boot payload. Choose both".to_string(),
            ));
        };
        starfive::plan_uart_boot(&starfive::UartBootRequest {
            spl: &spl.bytes,
            uboot: &uboot.bytes,
        })?;
        Ok(OwnedUartBoot {
            spl: spl.bytes.clone(),
            uboot: uboot.bytes.clone(),
            prompt: prompt.to_string(),
        })
    }

    /// The files a MediaTek RAM boot sends, checked and owned for the job.
    ///
    /// The MediaTek counterpart of [`prepare_ram_boot`](Self::prepare_ram_boot). It
    /// makes the same check of its files the boot's plan makes, before the port is
    /// opened: a BL2 for a flash medium, and a BL2 and a FIP given in each other's
    /// place, are refused. `prompt` is the prompt of the U-Boot in the FIP, where the
    /// job stops it.
    pub fn prepare_mediatek_boot(
        &self,
        port: &str,
        chip: mediatek::Chip,
        rates: mediatek::Rates,
        prompt: &str,
    ) -> Result<OwnedMediatekBoot, Error> {
        if port.trim().is_empty() {
            return Err(Error::InvalidRequest(
                "name the serial port the board is on, for example /dev/ttyUSB0".to_string(),
            ));
        }
        let (Some(bl2), Some(fip)) = (&self.recovery.bl2, &self.recovery.fip) else {
            return Err(Error::InvalidRequest(
                "a MediaTek RAM boot sends BL2 and a FIP. Choose both".to_string(),
            ));
        };
        mediatek::plan_uart_boot(&mediatek::UartBootRequest {
            chip,
            bl2: &bl2.bytes,
            fip: &fip.bytes,
            rates,
        })?;
        Ok(OwnedMediatekBoot {
            chip,
            bl2: bl2.bytes.clone(),
            fip: fip.bytes.clone(),
            rates,
            prompt: prompt.to_string(),
        })
    }

    /// Make a BootROM job over an opened serial port.
    ///
    /// The serial counterpart of [`start_bootstrap`](Self::start_bootstrap). It
    /// takes an opened [`Serial`] transport rather than lending an agent, because
    /// the job holds no [`FlashAgent`] and hands none back. `None` when a BootROM
    /// job is already running, and the transport it was handed is then dropped,
    /// closing the port. A USB job can run alongside one, because they use
    /// different transports on different flows and do not contend.
    ///
    /// Starting a job clears the transcript the last one left, because a transcript
    /// holding two jobs reads as one.
    pub fn start_recovery<S: Serial + 'static>(
        &mut self,
        serial: S,
        task: RomTask,
        now: f64,
        wake: Wake,
    ) -> Option<RecoveryWork<S>> {
        if self.recovery.job.is_some() {
            return None;
        }
        self.recovery.transcript.clear();
        self.recovery.transfer.clear();
        let (work, job) = RecoveryWork::new(serial, task, now, wake);
        self.recovery.job = Some(job);
        Some(work)
    }

    /// Start a console session over an opened serial port.
    ///
    /// The console counterpart of [`start_recovery`](Self::start_recovery). It
    /// holds no [`FlashAgent`] for the same reason: a console is a serial line, not
    /// a block backend. `None` when a session is already running, and the
    /// transport it was handed is then dropped, closing the port. A USB job can run
    /// alongside a session, because they use different transports on different
    /// flows and do not contend.
    ///
    /// Starting a session clears the transcript the last one left, because a
    /// transcript holding two sessions reads as one.
    pub fn start_console<S: Serial + 'static>(
        &mut self,
        serial: S,
        line: &ConsoleLine,
        task: ConsoleTask,
        now: f64,
        wake: Wake,
    ) -> Option<ConsoleWork<S>> {
        if self.console.job.is_some() {
            return None;
        }
        self.console.transcript.clear();
        self.console.line = Some(line.clone());
        let (work, job) = ConsoleWork::new(serial, line.clone(), task, now, wake);
        self.console.job = Some(job);
        Some(work)
    }

    /// Start a terminal over an opened serial port.
    ///
    /// `None` when a console session or another terminal holds the port, and the
    /// transport it was handed is then dropped, closing the port. An ended terminal
    /// still on screen is replaced, and its screen with it.
    #[allow(clippy::too_many_arguments)]
    pub fn start_terminal<S: Serial + 'static>(
        &mut self,
        serial: S,
        port: String,
        baud: u32,
        reopen: Option<Reopen<S>>,
        clock: Clock,
        now: f64,
        wake: Wake,
    ) -> Option<TerminalWork<S>> {
        if self.console.job.is_some() || self.console.is_terminal_running() {
            return None;
        }
        let (work, job) = TerminalWork::new(serial, port, baud, reopen, clock, now, wake);
        self.console.terminal = Some(job);
        Some(work)
    }

    /// Close the terminal's pane, stopping its session if it is still running.
    pub fn close_terminal(&mut self) {
        if let Some(job) = self.console.terminal.take() {
            job.cancel();
        }
    }

    /// Take back a finished console session, if it has finished.
    ///
    /// As with [`harvest_recovery`](Self::harvest_recovery), there is no agent to
    /// restore, because the port is dropped when the session ends. Two things
    /// differ. The **transcript is kept**, because a console's answer is what it
    /// printed, and it must not vanish with the job that read it. A **planned boot
    /// override does not become a report**. It is the screen a person agrees to, so
    /// it goes to [`console.pending`](Console::pending) instead. Any previous report
    /// is cleared, so that the plan is what is on screen.
    pub fn harvest_console(&mut self) -> bool {
        let Some(job) = &self.console.job else {
            return false;
        };
        let Some(outcome) = job.take_ended() else {
            return false;
        };
        // Taken before the job is dropped: what it printed is the answer.
        self.console.transcript = job.transcript();
        let line = self.console.line.take();
        self.console.job = None;

        match outcome {
            Ok(ConsoleReport::BootPlanned(plan)) => {
                // The dry run's answer is a screen, not a report. A failure nobody has
                // seen yet stays, to be read once the plan is answered.
                if self.last_drawn {
                    self.last = None;
                    self.earlier.clear();
                }
                self.console.pending = line.map(|line| BootPending { plan, line });
            }
            outcome => self.conclude(outcome.map(Report::Console)),
        }
        true
    }

    /// Throw away a boot override nobody agreed to.
    pub fn dismiss_boot_plan(&mut self) {
        self.console.pending = None;
    }

    /// Put a reboot of the board's Linux on screen, to be agreed to.
    ///
    /// Nothing is asked of the board, so the plan needs no session. The line rides
    /// with it, and the reboot runs over that line, not over whatever the form holds
    /// when somebody says yes.
    pub fn plan_reboot(&mut self, line: ConsoleLine) {
        self.console.reboot = Some(RebootPending {
            plan: LinuxReboot::plan(),
            line,
        });
    }

    /// Throw away a reboot nobody agreed to.
    pub fn dismiss_reboot(&mut self) {
        self.console.reboot = None;
    }

    /// Say yes to the reboot on the screen.
    ///
    /// A [`ConfirmedReboot`] is minted here and nowhere else in the window, so a
    /// reboot no person agreed to is a value that cannot be built. It hands back the
    /// line the plan was made for alongside the consent.
    pub fn confirm_reboot(&mut self) -> Option<(ConsoleLine, ConfirmedReboot)> {
        let pending = self.console.reboot.take()?;
        Some((pending.line, pending.plan.confirm()))
    }

    /// Say yes to the boot override on the screen.
    ///
    /// **This is the whole of the console flow's gate.** A [`ConfirmedBoot`] is
    /// minted here and nowhere else. An override no person agreed to is therefore,
    /// as in the CLI, a value that cannot be built. It hands back the line the plan
    /// was made over alongside the consent. The override runs over that line, not
    /// over whatever the form holds at the time.
    ///
    /// The act is a plain yes. [`BootPending`] says why this one gate asks for no
    /// typed coordinate.
    pub fn confirm_boot(&mut self) -> Option<(ConsoleLine, ConfirmedBoot)> {
        let pending = self.console.pending.take()?;
        Some((pending.line, pending.plan.confirm()))
    }

    /// Say yes to the plan on the screen.
    ///
    /// **This is the whole write gate.** A [`ConfirmedWrite`], a [`ConfirmedClone`]
    /// or a [`ConfirmedSegmentedWrite`] is minted here and nowhere else in the GUI.
    /// A write no person agreed to is therefore, as in the CLI, a compile error
    /// rather than a code review.
    ///
    /// `None` when the act has not been performed (the coordinate is not typed, or
    /// the destination has not been picked again). Also `None` when the write
    /// would be refused anyway. The plan then stays on the screen a person is
    /// reading. A button that was not supposed to act must not make the plan
    /// vanish.
    pub fn confirm(&mut self) -> Option<Confirmed> {
        if !self.pending.as_ref().is_some_and(Pending::can_confirm) {
            return None;
        }
        // Taken for good, now that it is taken at all.
        self.pending.take().map(Pending::into_confirmed)
    }

    /// Throw away a plan nobody agreed to, a phone's included.
    ///
    /// Choosing another board, or another file, calls this. A plan is about the board
    /// and the file it was read from, and a phone's plan is no different.
    pub fn dismiss_plan(&mut self) {
        self.pending = None;
        self.android_pending = None;
    }

    /// Scan the bus at the next opportunity, rather than waiting for the next
    /// scheduled rescan.
    pub fn force_rescan(&mut self) {
        self.scanned = false;
    }

    /// Make a job, if the boards it needs are free.
    ///
    /// It hands back the work rather than running it. The app can then spawn it on
    /// a thread, and a test can drive it to completion inline. `None` means a board
    /// it needs is busy, closed or finished, and nothing has been taken.
    pub fn start(&mut self, task: Task, now: f64, wake: Wake) -> Option<Work<T>> {
        // **A bootstrap holds the flow as firmly as a job does.** It is not a
        // board this session can see as busy -- a maskrom or boot-ROM device is
        // not a [`FlashAgent`], so the target's connection reads `Disconnected`
        // throughout -- and while it runs the board it uploads to is on its way
        // to disappearing off the bus. Letting a verb start on some *other* board
        // in that window is how a second board's agent ends up held with no panel
        // to close it from. [`start_bootstrap`](Self::start_bootstrap) refuses
        // while a job runs; this is the other half of that.
        if self.bootstrap.is_some() || self.ingenic_bootstrap.is_some() {
            return None;
        }
        if self.job.is_some() || !self.target.connection.is_idle() {
            return None;
        }
        if task.needs_source() && !self.source.connection.is_idle() {
            return None;
        }

        let target = self.target.connection.take()?;
        let source = if task.needs_source() {
            match self.source.connection.take() {
                Some(agent) => Some(agent),
                None => {
                    // Nothing is running, so the board that was taken goes
                    // straight back rather than sitting Busy with no job.
                    self.target.connection.opened(target);
                    return None;
                }
            }
        } else {
            None
        };

        self.planned_at = task.reads_a_picked_file().then_some(self.picks);
        let (work, job) = Work::new(target, source, task, now, wake);
        self.job = Some(job);
        Some(work)
    }

    /// Make a maskrom bootstrap job over an already-open transport.
    ///
    /// Unlike [`start`](Self::start), this takes the transport rather than lending
    /// an agent, because a maskrom board is not a [`FlashAgent`]. `None` when a job
    /// or another bootstrap is already running. The transport it was handed is then
    /// dropped, which closes it.
    pub fn start_bootstrap(
        &mut self,
        transport: T,
        loader: LoaderImage,
        soc: Option<Soc>,
        board: Option<Handle>,
        now: f64,
        wake: Wake,
    ) -> Option<BootstrapWork<T>> {
        if self.job.is_some() || self.bootstrap.is_some() || self.ingenic_bootstrap.is_some() {
            return None;
        }
        let (work, job) = BootstrapWork::new(transport, loader, soc, board, now, wake);
        self.bootstrap = Some(job);
        Some(work)
    }

    /// Make an Ingenic boot-ROM bootstrap job over an already-open transport.
    ///
    /// The Ingenic counterpart of [`start_bootstrap`](Self::start_bootstrap). It
    /// takes a bare transport rather than an agent, because a boot-ROM board is not
    /// a [`FlashAgent`]. Its flash is unreachable until the uploaded loader is
    /// running. `None` when a job or either bootstrap is already running. The
    /// transport it was handed is then dropped, which closes it.
    pub fn start_ingenic_bootstrap(
        &mut self,
        transport: T,
        loader: IngenicLoader,
        board: Option<Handle>,
        now: f64,
        wake: Wake,
    ) -> Option<IngenicBootstrapWork<T>> {
        if self.job.is_some() || self.bootstrap.is_some() || self.ingenic_bootstrap.is_some() {
            return None;
        }
        let (work, job) = IngenicBootstrapWork::new(transport, loader, board, now, wake);
        self.ingenic_bootstrap = Some(job);
        self.carried = None;
        Some(work)
    }

    /// Make an Android action over an already-open transport.
    ///
    /// It takes the transport rather than lending an agent, because an Android
    /// device has no [`FlashAgent`]. `None` when another job is running. The
    /// transport it was handed is then dropped, which closes it.
    pub fn start_android(
        &mut self,
        transport: T,
        task: AndroidTask,
        board: Option<Handle>,
        now: f64,
        wake: Wake,
    ) -> Option<AndroidWork<T>> {
        if self.anything_running() {
            return None;
        }
        let (work, job) = AndroidWork::new(transport, task, board, now, wake);
        self.android = Some(job);
        Some(work)
    }

    /// Take back a finished Android action, if it has finished.
    ///
    /// What the device reported becomes the last report. A device the action
    /// rebooted has left the bus, so the slot is forgotten if it still holds that
    /// device, and the bus is rescanned for what comes back. A slot a person
    /// pointed elsewhere while the action ran is left alone.
    pub fn harvest_android(&mut self) -> bool {
        let Some(job) = &self.android else {
            return false;
        };
        let Some(outcome) = job.take_ended() else {
            return false;
        };
        let board = job.board.clone();
        let left = job.device_leaves && outcome.is_ok();
        self.android = None;

        if left {
            self.forget_bootstrapped_board(board.as_ref());
        }
        match outcome {
            Ok(AndroidReport::UnlockPlanned(plan)) => {
                self.awaiting_android(AndroidPlan::Unlock(plan), board.as_ref())
            }
            Ok(AndroidReport::SideloadPlanned(plan)) => {
                self.awaiting_android(AndroidPlan::Sideload(plan), board.as_ref())
            }
            Ok(AndroidReport::FlashPlanned(plan)) => {
                self.awaiting_android(AndroidPlan::Flash(plan), board.as_ref())
            }
            other => self.conclude(other.map(Report::Android)),
        }
        true
    }

    /// Make an Android plan the screen a person answers, if the slot still holds
    /// the phone the plan was read from.
    ///
    /// A person can point the slot elsewhere while a plan is read. The plan is then
    /// about a phone nobody is looking at, and it is dropped with a sentence rather
    /// than shown against the wrong device.
    fn awaiting_android(&mut self, plan: AndroidPlan, read_from: Option<&Handle>) {
        let still = match (read_from, self.target.handle.as_ref()) {
            (Some(read), Some(chosen)) => platform::same_board(read, chosen),
            _ => false,
        };
        let device = self.target.device.as_ref().and_then(Chosen::usb).cloned();
        let (true, Some(device), Some(handle)) = (still, device, self.target.handle.clone()) else {
            self.conclude(Err(Error::InvalidRequest(
                "the device was changed while its plan was read, so the plan is not shown. Plan again for the device you mean"
                    .to_string(),
            )));
            return;
        };
        let confirmation = Confirmation::asked_of(self.how, &Chosen::Usb(device.clone()));
        let refused = plan.refusal();
        self.android_pending = Some(AndroidPending {
            plan,
            device,
            handle,
            confirmation,
            refused,
        });
    }

    /// Turn the waiting Android plan into what a person agreed to, with the handle
    /// to open the phone through. `None` when nothing is waiting, or when
    /// the confirmation is not satisfied, and the plan then stays.
    pub fn confirm_android(&mut self) -> Option<(Handle, AndroidConfirmed)> {
        if !self
            .android_pending
            .as_ref()
            .is_some_and(AndroidPending::can_confirm)
        {
            return None;
        }
        let pending = self.android_pending.take()?;
        Some((pending.handle, pending.plan.confirm()))
    }

    /// Take back what a finished job left, if it has finished.
    ///
    /// It is called once a frame. The agents come back here, a plan becomes a
    /// screen waiting for an answer, and what a board reported is kept.
    ///
    /// **A job that ended by dying takes its agents with it.** A panic on the job
    /// thread cannot hand an agent back, so there is nothing to restore. The
    /// connections it held are landed in
    /// [`Desynchronized`](Connection::Desynchronized), and a fault is reported.
    /// Otherwise they would stay [`Busy`](Connection::Busy) forever, waiting for
    /// an agent that is gone.
    pub fn harvest(&mut self) -> bool {
        let Some(job) = &self.job else {
            return false;
        };
        let Some(ended) = job.take_ended() else {
            return false;
        };
        // A job that writes flash can have rewritten the table, whole or in part,
        // whether it finished or not. A dump and a verify aim by the names this slot
        // holds, so the table is read again before either can.
        let wrote = job.read_back.is_some();
        self.job = None;
        let planned_at = self.planned_at.take();
        if wrote {
            self.target.table = Table::Unknown;
        }

        match ended {
            Ended::Returned {
                target,
                source,
                outcome,
            } => {
                self.target.connection.restore(target);
                if let Some(source) = source {
                    self.source.connection.restore(source);
                }
                // A plan made from a file chosen again before it came back describes
                // that earlier file. Put on screen, its sizes and checks would stand
                // over the file chosen since.
                let outcome = match outcome {
                    Ok(Report::Planned(_) | Report::PlannedFirmware(_))
                        if planned_at.is_some_and(|at| at != self.picks) =>
                    {
                        Err(Error::InvalidRequest(
                            "the file was chosen again while the plan was being made, so the \
                             plan described the earlier file. Plan the write again"
                                .to_string(),
                        ))
                    }
                    outcome => outcome,
                };
                self.remember(&outcome);
                self.conclude(outcome);
            }
            Ended::Died { had_source } => {
                self.target.connection = Connection::Desynchronized;
                if had_source {
                    self.source.connection = Connection::Desynchronized;
                }
                self.conclude(Err(Error::Internal(
                    "the job ended unexpectedly, and the board's connection was lost. Reopen the board"
                        .to_string(),
                )));
            }
        }
        true
    }

    /// Take back a finished maskrom bootstrap, if it has finished.
    ///
    /// There is no agent to restore. The board re-enumerates on success, and can
    /// be wedged on failure. This method therefore forgets the target board, if
    /// the slot still holds it, and forces a rescan. The board that reappears is
    /// then found and can be selected afresh. If the upload worked, it reappears
    /// in loader mode.
    ///
    /// The re-enumeration is verified on hardware: an RK3576 reappeared as a
    /// loader after the `0x0472` jump. This GUI flow driving it end to end is
    /// **\[UNVERIFIED\]**. The verbs it calls are pinned against a scripted
    /// transport, but no board has run the button.
    pub fn harvest_bootstrap(&mut self) -> bool {
        let Some(job) = &self.bootstrap else {
            return false;
        };
        let Some(outcome) = job.take_ended() else {
            return false;
        };
        let uploaded_to = job.board.clone();
        let chip = job.chip.clone();
        let sign_flag = job.sign_flag;
        self.bootstrap = None;

        self.forget_bootstrapped_board(uploaded_to.as_ref());

        self.conclude(outcome.map(|()| Report::Bootstrapped { chip, sign_flag }));
        true
    }

    /// Forget the target slot, but only if it still holds the board the bootstrap
    /// uploaded to.
    ///
    /// The device the upload spoke to is gone. On success it re-enumerates as a
    /// different device, so the old selection names a board that has left the bus.
    /// The bus is rescanned either way, so the board that reappears is found and
    /// can be selected afresh.
    ///
    /// **It does not clear a slot a person re-pointed while the upload ran.**
    /// Nothing prevents that re-pointing. A maskrom or boot-ROM board is not a
    /// [`FlashAgent`], so the target's connection reads `Disconnected` throughout,
    /// and every `Use` button in the list stays live. Replacing the whole
    /// [`Board`] regardless would drop a second board's identity while its agent
    /// is still held. That agent is an open USB interface or a disk under
    /// `O_EXCL`, with no panel drawn and no way to close it. The handle is
    /// therefore compared, and a slot holding anything else is left as it is.
    fn forget_bootstrapped_board(&mut self, uploaded_to: Option<&Handle>) {
        let still_the_same = match (uploaded_to, self.target.handle.as_ref()) {
            (Some(uploaded), Some(chosen)) => platform::same_board(uploaded, chosen),
            // A bootstrap with no handle to compare, or a slot pointed at
            // something with none (a disk), is not the board that was uploaded to.
            _ => false,
        };
        if still_the_same {
            self.target = Board::default();
        }
        self.force_rescan();
    }

    /// Take back a finished Ingenic boot-ROM bootstrap, if it has finished.
    ///
    /// The Ingenic counterpart of [`harvest_bootstrap`](Self::harvest_bootstrap).
    /// It forgets the target and forces a rescan for the same reason. On success
    /// the `VR_PROGRAM_START2` jump removes the boot-ROM device, and a DFU gadget
    /// re-enumerates in its place as a different device. The old selection then
    /// names a board that has left the bus.
    ///
    /// It differs in what it keeps. The outcome carries the [`BootRomIdentity`] the
    /// boot ROM reported, and it goes into the report unchanged. A `soc` gate entry
    /// is pinned from its gate bytes, so reading it from a real board is what the
    /// run is for. The identity is also bound to the board's port as
    /// [`carried`](Self::carried), for the DFU gadget that comes up there. `now` is
    /// the frame clock, which starts the wait for that gadget. The GUI flow driving
    /// this end to end is **\[UNVERIFIED\]**.
    /// The verbs it calls are pinned against a scripted transport, but no Ingenic
    /// board has run the button.
    pub fn harvest_ingenic_bootstrap(&mut self, now: f64) -> bool {
        let Some(job) = &self.ingenic_bootstrap else {
            return false;
        };
        let Some(outcome) = job.take_ended() else {
            return false;
        };
        let uploaded_to = job.board.clone();
        self.ingenic_bootstrap = None;

        // The boot-ROM device the upload spoke to is gone: on success it comes back
        // as a DFU gadget, a different device, so the old selection is stale -- but
        // only if the slot still holds it. See `forget_bootstrapped_board`.
        self.forget_bootstrapped_board(uploaded_to.as_ref());

        // What the boot ROM said is bound to the port its board was on, for the
        // gadget that comes up there.
        if let (Ok(identity), Some(board)) = (&outcome, uploaded_to.as_ref()) {
            self.carried = platform::carry(board, identity.clone()).map(|identity| Carried {
                identity,
                since: now,
                gadget: None,
                left: false,
            });
        }

        self.conclude(outcome.map(Report::IngenicBootstrapped));
        true
    }

    /// Hand a freshly opened agent the identity a bootstrap carried, where it is the
    /// DFU gadget on the port that bootstrap's board was on.
    ///
    /// Any other agent, and any other board, is left as it is. The carried identity
    /// stays until the gadget leaves the bus, so the same gadget closed and opened
    /// again gets it again.
    pub fn carry_into(&self, agent: &mut FlashAgent<T>, board: Option<&Handle>) {
        if let (Some(carried), Some(board), FlashAgent::Dfu(dfu)) =
            (self.carried.as_ref(), board, agent)
            && carried.fits(board)
        {
            dfu.carry_identity(carried.identity.identity().clone());
        }
    }

    /// Take back a finished StarFive job, if it has finished.
    ///
    /// As with [`harvest_bootstrap`](Self::harvest_bootstrap), there is no agent
    /// to restore, so this reports the outcome and keeps the transcript. The port
    /// is dropped. After a recovery, the board needs to be powered off and
    /// re-strapped rather than addressed again. After a RAM boot, U-Boot waits at
    /// its prompt for the console flow. The picked files are kept, because a person
    /// recovering a second board uses the same agent and payloads.
    pub fn harvest_recovery(&mut self) -> bool {
        let Some(job) = &self.recovery.job else {
            return false;
        };
        let Some(outcome) = job.take_ended() else {
            return false;
        };
        // Taken before the job is dropped: the agent's own words are the best
        // account of a write that failed.
        self.recovery.transcript = job.transcript();
        self.recovery.transfer = job.transfer();
        self.recovery.job = None;
        self.conclude(outcome);
        true
    }

    /// Keep what a job learned where the next frame can find it.
    fn remember(&mut self, outcome: &Outcome) {
        let Ok(report) = outcome else {
            return;
        };

        match report {
            Report::Info(flash) => self.target.flash = Some(flash.clone()),

            Report::Partitions(table) => {
                self.target.table = match table {
                    Some(table) => Table::Read(table.clone()),
                    None => Table::Absent,
                };
            }

            Report::ChipVersion(version) => self.target.chip_version = Some(version.clone()),

            // The loader's account of itself and which medium it addresses are
            // both reports rather than facts the board panel keeps: nothing is
            // gated on either, and a plan asks the medium again each time.
            Report::Capability(_) | Report::StorageMedium(_) => {}

            // The geometry and the table the panel holds were the old medium's.
            // Kept, they would describe a medium the sector numbers no longer
            // name, so they are dropped and asked for again on demand.
            Report::StorageSwitched(_) => {
                self.target.flash = None;
                self.target.table = Table::Unknown;
            }

            // The dry run's answer becomes the screen. It carries the loader's
            // account of itself, so that is worth keeping too -- it is the same
            // bytes `chipver` prints, and the plan is where a person reads them.
            Report::Planned(plan) => {
                self.target.chip_version = Some(plan.chip_version.clone());
                self.pending = self.awaiting(Plan::Write(plan.clone()));
            }

            Report::PlannedClone(plan) => {
                self.target.chip_version = Some(plan.destination.chip_version.clone());
                self.pending = self.awaiting(Plan::Clone(plan.clone()));
            }

            Report::PlannedTable(plan) => {
                self.target.chip_version = Some(plan.chip_version.clone());
                self.pending = self.awaiting(Plan::Table(plan.clone()));
            }

            Report::PlannedFirmware(plan) => {
                self.target.chip_version = Some(plan.chip_version.clone());
                self.pending = self.awaiting(Plan::Firmware(plan.clone()));
            }

            // A board that has taken a reset has left, under every mode -- and the
            // three that are not a plain reboot leave it somewhere no verb here
            // can reach. Everything it told us was about a board no longer there.
            Report::Reset { .. } => self.target.close(),

            // A bootstrap, a recovery, a console session and an Android action
            // never reach here: each is harvested by its own method, which sets
            // `last` directly, because there is no agent for the normal harvest to
            // restore. A finished repair is an ordinary returned job, but it kept
            // nothing to remember here -- the read-back was its own proof, and the
            // table it rewrote is re-read on demand.
            Report::Console(_)
            | Report::Android(_)
            | Report::Dumped { .. }
            | Report::Verified { .. }
            | Report::Wrote { .. }
            | Report::Cloned { .. }
            | Report::Bootstrapped { .. }
            | Report::IngenicBootstrapped(_)
            | Report::Recovered
            | Report::UartBooted
            | Report::MediatekBooted { .. }
            | Report::TableWritten { .. }
            | Report::FirmwareWritten { .. } => {}
        }
    }

    /// A plan, and the act this build asks for before it becomes a write.
    ///
    /// The confirmation is always against the board that is *overwritten*, which
    /// for a clone is the target and not the board being copied. A swapped clone
    /// is refused for that reason alone. With the two boards swapped, the string to
    /// be typed names a different board.
    fn awaiting(&self, plan: Plan) -> Option<Pending> {
        let destination = self.target.device.as_ref()?;
        // The whole gate, plan in hand: the same comparison the write will
        // make, from the same call. A refused plan still gets its screen -- the
        // screen is the explanation -- but not a confirmation field that
        // pretends typing could unlock it.
        let refused = self
            .target
            .connection
            .agent()
            .and_then(|agent| plan.refusal(agent))
            .map(|error| error.to_string());
        Some(Pending {
            plan,
            confirmation: Confirmation::asked_of(self.how, destination),
            refused,
        })
    }
}

#[cfg(test)]
mod tests;
