//! Error and result types.
//!
//! Errors carry enough structure for a caller to react, and an optional
//! [`hint`](Error::hint): an actionable next step in prose. Core never prints, so
//! the hint is returned as data. The CLI writes it after the error, and the GUI
//! shows it in a callout.
//!
//! Each variant names one thing that went wrong, and every variant has a caller
//! that raises it. A distinction the code does not draw has no variant. The
//! variant is added with the code that draws the distinction.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

/// The result type used throughout the crate.
pub type Result<T> = std::result::Result<T, Error>;

/// An error from a pyrographer operation.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// No device matching the request was found.
    DeviceNotFound,

    /// The device was found, but the operating system denied access to it.
    AccessDenied {
        /// The device's USB vendor ID.
        vendor_id: u16,
        /// The device's USB product ID.
        product_id: u16,
    },

    /// The device is held by another process or by a kernel driver.
    Busy(String),

    /// The device left the bus.
    Disconnected,

    /// The device did not answer a transfer before the host stopped waiting.
    ///
    /// The host cannot tell a wedged device from a slow one, except by how long it
    /// waits. This error means the host's deadline expired, and the device reported
    /// no fault. What the device does next is unknown, so the agent that hit the
    /// timeout is [`Desynchronized`](Error::Desynchronized) from then on.
    Timeout {
        /// What was being moved: `"bulk IN"`, `"control OUT"`.
        what: &'static str,
        /// How long the host waited.
        waited: Duration,
    },

    /// A failure from the underlying USB or serial transport.
    Transport(String),

    /// A failure from this machine's network, on a UDP socket. A board's USB or
    /// serial connection has no part in it.
    Network(String),

    /// A protocol frame or response was malformed, or was well-formed and left the
    /// exchange with no valid next step.
    ///
    /// One example is a device answering a DFU `GETSTATUS` with a state a download
    /// never leaves. Another is a device answering with the same busy state until
    /// the poll budget runs out.
    Protocol(String),

    /// The device stalled a transfer: it refused the request outright.
    ///
    /// It is the device's answer, not the host giving up, so it is kept apart from
    /// [`Timeout`](Error::Timeout). A caller that knows a device refuses a request
    /// once and then recovers can tell this refusal from every other failure. The
    /// DFU agent's first block of a region is that case.
    Stalled {
        /// What was refused: `"control OUT"`, `"bulk IN"`.
        what: &'static str,
    },

    /// The host can no longer tell where the device is in the conversation, so
    /// the agent that raised this refuses every further command.
    ///
    /// A command is several transfers, and a failure partway through can leave the
    /// device with bytes still to send. The next command would read them as its own
    /// reply and misdiagnose the device. An agent that is desynchronized therefore
    /// stays desynchronized until the device is reopened.
    Desynchronized,

    /// The device is not in a mode that can serve the requested operation.
    WrongMode {
        /// The mode the device is in.
        found: &'static str,
        /// The mode the operation needs.
        needed: &'static str,
    },

    /// The device accepted a command and reported that it failed.
    CommandFailed {
        /// The command that failed.
        command: &'static str,
        /// The device's own code for the failure: a rockusb loader's `bCSWStatus`,
        /// or a DFU device's `bStatus`. [`command`](Error::CommandFailed::command)
        /// says which protocol it is from.
        status: u8,
    },

    /// The flash differs from the image.
    ///
    /// The conversation with the device is intact. The flash and the image
    /// disagree, which is the outcome a read-back exists to find. It is therefore
    /// not a [`Protocol`](Error::Protocol) error.
    VerifyMismatch {
        /// Where the first difference is, in bytes from the start of the range
        /// that was compared.
        offset: u64,
        /// The byte the flash holds.
        found: u8,
        /// The byte the image holds.
        expected: u8,
    },

    /// A write checked only after it was committed read back different from what
    /// was sent.
    ///
    /// It is [`VerifyMismatch`](Error::VerifyMismatch)'s counterpart for a backend
    /// whose protocol serves no read while a write is in flight, as
    /// [`ReadBack::AfterCommit`](crate::agent::ReadBack::AfterCommit) describes. It
    /// names the window, not the byte. The check compares a digest of what was sent
    /// with a digest of what came back. The image was streamed once and never held,
    /// so no expected bytes remain to point at. The window says where to look.
    ///
    /// The region **was written**. A per-window mismatch stops before the next
    /// window goes out, but this one is found after the whole region is committed.
    /// The flash holds something other than what was intended, and the region must
    /// be written again.
    CommitMismatch {
        /// Where the first differing window starts, in bytes from the start of the
        /// range that was written.
        offset: u64,
        /// How many bytes that window covers.
        window_bytes: u64,
    },

    /// A loader asked to switch its storage medium did not confirm the switch.
    ///
    /// The switch command reports no result of its own. A switch is confirmed by
    /// asking the loader which medium it addresses afterwards, and this is the
    /// answer that did not confirm it. The agent stays in step with the device.
    StorageNotSwitched {
        /// The medium the loader was asked to address.
        asked: crate::codec::rockusb::StorageMedium,
        /// What it answered afterwards, or `None` where it refused the question.
        answered: Option<crate::codec::rockusb::StorageMedium>,
    },

    /// The loader's storage medium changed after the write was planned.
    ///
    /// Every sector number in a plan names a place on the medium the loader
    /// addressed when the plan was made. A switch since then points the same
    /// numbers at another medium. The write is refused before anything is
    /// written. Planning it again aims it at the medium the loader addresses now.
    MediumChanged {
        /// The medium the plan was made against.
        planned: crate::codec::rockusb::StorageMedium,
        /// The medium the loader last confirmed, or `None` where a switch was sent
        /// and nothing has confirmed where it left the loader.
        now: Option<crate::codec::rockusb::StorageMedium>,
    },

    /// Reading the flash back returned one repeated byte where the image differs.
    ///
    /// It is [`VerifyMismatch`](Error::VerifyMismatch) with the shape of a silent
    /// read failure. Every byte read back is the same, from the sector holding the
    /// first difference to the end of the window. That byte is neither `0x00` nor
    /// `0xff`. A device that cannot serve a read can answer this way
    /// with a success status, as the [`fill`](crate::fill) module describes. The
    /// flash can hold the image there, or not. Nothing has confirmed either, and
    /// the write or comparison stops at that window.
    ConstantReadBack {
        /// Where the constant run starts, in bytes from the start of the range
        /// that was compared. It is the start of the sector holding the first
        /// difference.
        offset: u64,
        /// The byte every position of the run read back as.
        byte: u8,
        /// How many bytes the run covers, to the end of the window.
        bytes: u64,
    },

    /// A range reaches the sector where the SoC's rockusb loaders stop serving
    /// reads, so nothing written or read there can be trusted.
    ///
    /// Every rockusb loader measured on the SoC answers a read at or past
    /// [`limit`](Error::ReadLimit::limit) with constant fill and a success status,
    /// as [`Soc::read_limit`](crate::soc::Soc::read_limit) describes. A write there
    /// lands, and its mandatory read-back cannot confirm it. A clone reading its
    /// source there would copy the fill onto the destination. The plan is refused
    /// before anything is written.
    ReadLimit {
        /// What reaches the limit, in words for a person: "this write", or a
        /// run such as "the backup GPT in the device's last sectors".
        what: String,
        /// The SoC whose loaders show the limit, canonical: `"rk3576"`.
        soc: &'static str,
        /// The first sector a read stops being served from.
        limit: u64,
        /// The last sector the range covers.
        last: u64,
        /// Whether the range is read from, as a clone's source is, rather than
        /// written.
        read: bool,
    },

    /// The wrong-loader gate's refusal: asked `K_FW_GET_CHIP_VER`, the loader
    /// answered as something other than the SoC the write was planned for.
    ///
    /// The loader that answered is the loader that would have done the writing. A
    /// loader for the wrong SoC writes to the wrong offsets, and reports a plausible
    /// status for every command. Nothing was written. The gate compares the
    /// answer's length, and its first bytes byte for byte, with what is pinned for
    /// the named SoC. It compares measured bytes and decodes no meaning from them,
    /// as [`Soc`](crate::soc::Soc) explains.
    LoaderMismatch {
        /// The SoC the write was planned for, canonical: `"rk3576"`.
        named: &'static str,
        /// The bytes pinned for that SoC, which a matching reply starts with.
        expected: Vec<u8>,
        /// The length of the whole reply pinned for that SoC.
        length: usize,
        /// What this loader answered, whole.
        answered: Vec<u8>,
    },

    /// The loader file names a different SoC from the one the upload was aimed at.
    ///
    /// It is [`LoaderMismatch`](Error::LoaderMismatch)'s counterpart one stage
    /// earlier, and the only gate the maskrom download-boot can have. Nothing was
    /// uploaded. A maskrom board answers no chip-version query, and its SRAM cannot
    /// be read back. Once the wrong loader is running, nothing is left to compare.
    /// The check is therefore made against the container's own claim, before a byte
    /// goes out.
    ///
    /// This gate is weaker than the loader gate. Whoever built the file wrote the
    /// claim. It catches the wrong file picked from a disk that holds several, and
    /// it is not proof of what the blob does.
    LoaderBlobMismatch {
        /// The SoC the upload was aimed at, canonical: `"rk3576"`.
        named: &'static str,
        /// The chip field pinned for that SoC.
        expected: Vec<u8>,
        /// What this container's chip field actually holds.
        found: Vec<u8>,
    },

    /// StarFive's recovery agent reported that it failed to write a file.
    ///
    /// The agent prints a verdict after every file it writes, and this is the
    /// failing one. The transfer itself completed. The agent's write routine
    /// returned an error, or the file was larger than the agent writes. Part of the
    /// region can be erased or written.
    AgentWriteFailed {
        /// What was being written: `"SPL"` or `"U-Boot"`.
        stage: &'static str,
        /// The agent's own line, ending in its verdict.
        said: String,
    },

    /// StarFive's recovery agent opened its OTP fuse menu, and pyrographer stopped
    /// sending.
    ///
    /// pyrographer never chooses that menu. It is reached by a line that reads
    /// exactly `4`, so seeing it means the agent read something as typing. Once it
    /// is open, almost any line the agent reads burns fuses that cannot be restored.
    /// Nothing more was sent after it appeared.
    FuseMenuOpened {
        /// The end of the console transcript, which shows how the menu was reached.
        transcript: String,
    },

    /// A StarFive recovery stopped after it had written part of the flash.
    ///
    /// The SPL and U-Boot are two writes, and the SPL's backup copy lands inside
    /// U-Boot's region. A plan refuses to write the SPL without the U-Boot that goes
    /// with it. A stop between the two leaves the flash in that same state. The
    /// board can fail to boot from its flash until a whole recovery has run.
    RecoveryHalfWritten {
        /// What reached the flash, in words that finish "the recovery stopped after
        /// it ...". A stage sent whose verdict was never read is named as such.
        state: String,
        /// What stopped the recovery.
        cause: Box<Error>,
    },

    /// A StarFive recovery agent answered a block with text, so it was reading a
    /// line and not receiving a file.
    ///
    /// The last block reached it as typing: up to 133 bytes went into its line
    /// reader. The sender stopped at once, before anything more went out. The
    /// agent's next line can still open the OTP fuse menu, as
    /// [`FuseMenuOpened`](Error::FuseMenuOpened) describes.
    TypedIntoAgent {
        /// The end of the console transcript, which shows what the agent printed.
        transcript: String,
    },

    /// A board's Linux printed no answer to a SysRq key sent after a BREAK, and
    /// nothing more was sent.
    ///
    /// The kernel takes SysRq from its serial console only when SysRq is on, the
    /// kernel is built with `CONFIG_MAGIC_SYSRQ_SERIAL`, and the port is its console.
    /// Otherwise the key reaches the tty as ordinary input, with no Enter.
    SysrqUnanswered {
        /// The key that went unanswered.
        key: char,
        /// The end of the console transcript.
        transcript: String,
    },

    /// A board's Linux refused SysRq's reboot, because its SysRq mask leaves the
    /// reboot off. The board is still running Linux.
    SysrqRebootRefused {
        /// Whether the kernel took the remount, so the board's filesystems are
        /// read-only now, or are being made so.
        remounted: bool,
    },

    /// A vendor's flash layer reported that it changed its own bad-block tables, and
    /// the agent stopped.
    ///
    /// A NAND loader's flash command can retire a worn block, or move one that
    /// failed to program, during an ordinary read or write. The block's bytes are
    /// then out of the command's reach, though they are still on the chip. Nothing
    /// more was sent after the line appeared, and the agent refuses every command
    /// after it.
    FlashRemapped {
        /// The command that was running.
        command: String,
        /// The line the vendor layer printed.
        said: String,
    },

    /// A partition table was found on the flash, and it fails its own CRC or
    /// structural validation.
    ///
    /// The conversation with the device is intact, and the content of the flash is
    /// wrong. It is therefore not a [`Protocol`](Error::Protocol) error.
    ///
    /// It is also distinct from a device with no table at all. A device with no
    /// table is a finding a caller can act on. A device whose table has a signature
    /// but a CRC that disagrees with it has damage. Reporting that as "no
    /// partitions" would hide it behind an empty list.
    CorruptTable {
        /// The format the table announced itself as, as [`TableFormat::name`]
        /// spells it: `"GPT"`, `"Rockchip parameter"` or `"MBR"`.
        ///
        /// [`TableFormat::name`]: crate::partition::TableFormat::name
        format: &'static str,
        /// The check the table failed, and the values it compared.
        detail: String,
    },

    /// The device refused a command, and said why.
    ///
    /// The conversation is intact: the device read the command and answered it
    /// with a refusal. A fastboot `FAIL` is one, carrying the bootloader's own
    /// words. It is therefore not a [`Protocol`](Error::Protocol) error, and the
    /// device takes the next command as it would have.
    DeviceRefused {
        /// The command the device refused, as it was sent.
        command: String,
        /// The device's reason, in its own words. Empty when it gave none.
        reason: String,
    },

    /// The device has a partition table, and it has no partition by that name.
    NoSuchPartition {
        /// The name that was asked for.
        wanted: String,
        /// The names the table does have, in the order the table lists them.
        available: Vec<String>,
    },

    /// Nothing listens at a network address that was sent a datagram.
    ///
    /// The far end's host answered with an ICMP port-unreachable, and the local
    /// network stack reported it. On Linux, only a connected socket reports one, on
    /// its next call. A send that reports it did not transmit. The address is the
    /// socket's peer, or where its last datagram went.
    NotListening(SocketAddr),

    /// A network peer sent nothing back before the host stopped waiting.
    ///
    /// Three causes look alike from the host's side:
    ///
    /// - A board's TFTP server that is not running
    /// - An address that is not the board's
    /// - A host with no address on the board's subnet
    ///
    /// U-Boot never sends an ICMP port-unreachable, so a U-Boot that stops listening
    /// reads as silence too.
    Unanswered {
        /// The address that was waited on.
        peer: SocketAddr,
        /// How long the host waited, in all.
        waited: Duration,
    },

    /// No board asked the host's TFTP server for the file a U-Boot prompt was told
    /// to fetch.
    ///
    /// U-Boot sends its request to its `serverip`, from its `ipaddr`, out of its
    /// own network port. The causes look alike from the host's side:
    ///
    /// - A cable that is not in the board's network port, or a port with no link
    /// - A host with no address on the board's subnet, on the port wired to it
    /// - A firewall on the host that drops the request
    NoRequest {
        /// The file name U-Boot was told to fetch.
        name: String,
        /// Where the host listened.
        listening: SocketAddr,
        /// How long the host listened, in all.
        waited: Duration,
    },

    /// Binding a socket to a port needs a privilege this program does not have.
    ///
    /// On Linux, a port below the first unprivileged one (1024 unless a sysctl
    /// lowers it) needs root or `CAP_NET_BIND_SERVICE`. A TFTP server listens on
    /// port 69.
    PrivilegedPort(SocketAddr),

    /// This machine does not carry the address a socket was asked to bind.
    ///
    /// A board in a recovery mode talks to a fixed address. Binding that address is
    /// the check that the host has it.
    AddressMissing(IpAddr),

    /// Another program already holds the port a socket was asked to bind, such as
    /// a TFTP server running on this machine.
    PortInUse(SocketAddr),

    /// This machine has no route to a network address.
    NoRoute(IpAddr),

    /// What a board loaded into its RAM has a different CRC-32 from the file that
    /// was sent.
    ///
    /// The board computed its checksum with U-Boot's `crc32`, over the address and
    /// length the transfer reported. The load is checked before anything that
    /// writes storage runs, so this load reached no storage. In a vendor flash
    /// write, the blocks before it were written and read back.
    LoadMismatch {
        /// Where the board holds what it loaded.
        address: u64,
        /// How many bytes the checksum covers.
        bytes: u64,
        /// The board's CRC-32.
        board: u32,
        /// The file's CRC-32.
        file: u32,
    },

    /// The bytes held from an earlier capture are not what the board holds now.
    ///
    /// A resumed capture asks the board's `crc32` of the range it already holds,
    /// and the two CRC-32s differ. The held bytes come from another capture, or the
    /// board's RAM there has changed since they were read. Nothing more was read.
    ResumeMismatch {
        /// Where the held bytes begin on the board.
        address: u64,
        /// How many bytes are held.
        bytes: u64,
        /// The board's CRC-32 of those bytes.
        board: u32,
        /// The CRC-32 of the bytes held.
        held: u32,
    },

    /// A vendor flash block was erased, and the write that follows the erase did
    /// not finish.
    ///
    /// The stock loader's `flash write` does not erase, so each block is erased
    /// first. The block's bytes were in the board's RAM, checked by the board's own
    /// `crc32`, before the erase ran. A failure after it leaves the block erased
    /// and unwritten. A board whose loader is the only route to its flash can then
    /// fail to boot after a power cycle. Only a programmer brings it back. One `flash write` typed at the prompt finishes the block.
    BlockErased {
        /// Where on the flash the block begins.
        flash: u64,
        /// How many bytes it holds.
        len: u64,
        /// The line that writes the checked bytes from RAM into the block.
        write: String,
        /// What stopped the write.
        cause: Box<Error>,
    },

    /// An image read for a write is not the bytes its plan was made from.
    ///
    /// A plan describes the image it read, and a write streams the image again. A
    /// file replaced, still being downloaded, or chosen again between the two
    /// would otherwise go out under a plan made for other bytes. The write checks
    /// each piece against the plan before the piece is written, so nothing at or
    /// after `offset` was written. What the plan put down before it, was.
    ImageChanged {
        /// Where the piece that differs begins, in bytes from the start of the file.
        offset: u64,
    },

    /// The caller asked for something the backend cannot address.
    ///
    /// Examples are a read that is not a whole number of sectors, and a range that
    /// runs past the last sector the protocol can name. Nothing malfunctioned, and
    /// nothing was sent. The request itself is wrong, and only the caller can fix
    /// it.
    InvalidRequest(String),

    /// A failure reading or writing the local file or buffer an operation streams
    /// to.
    Io(String),

    /// The host tool itself failed: the task driving an operation died before
    /// it reported an outcome.
    ///
    /// The fault is pyrographer's own, so it says nothing about the device or the
    /// request. The GUI raises it for a worker task that panics. A task that dies
    /// silently leaves its button spinning forever, and a reported fault can be
    /// acted on.
    Internal(String),

    /// The copy of what a write overwrites did not finish, so the write did not
    /// start, and the flash is as it was.
    ///
    /// [`verbs::back_up`](crate::verbs::back_up) raises it around whatever stopped
    /// the copy, a cancel included. A front-end raises it for a copy it could not
    /// finish writing out. The error inside is what went wrong.
    BackupFailed(Box<Error>),

    /// An operation of several steps stopped with some of them done.
    ///
    /// A bootstrap uploads one stage after another. A large fastboot flash sends its
    /// image in parts, and recovery reads an update package as it installs it. The error
    /// says which step stopped, and keeps the error that stopped it, a cancel
    /// included. The remedy for a lost device is that error's, so
    /// [`hint`](Error::hint) gives it.
    StoppedPartway {
        /// What failed and how far it got, in words for a person: "uploading CODE471
        /// (UsbHead) to the maskrom board failed at byte 4096 of 791033".
        what: String,
        /// What stopped it.
        cause: Box<Error>,
        /// What the device needs now, as a sentence, or `None`.
        then: Option<String>,
    },

    /// The caller canceled the operation.
    Canceled,

    /// The operation is recognized but not yet implemented.
    NotImplemented(&'static str),

    /// The device or the backend has no such operation, and no version of
    /// pyrographer will give it one.
    ///
    /// A disk has no loader to reset, and a board at its prompt has no storage
    /// medium to switch. It is kept apart from
    /// [`NotImplemented`](Error::NotImplemented), so a person is not told to wait for
    /// something that is not coming.
    Unsupported(&'static str),
}

impl Error {
    /// An actionable next step for this failure, or `None`.
    ///
    /// A hint is prose for a person, built from the error's own fields. The udev
    /// rule an [`AccessDenied`](Error::AccessDenied) hint prescribes names the
    /// vendor ID the device itself reported. The advice is therefore correct for
    /// every vendor pyrographer scans for.
    ///
    /// The USB enumeration advice rests on how a boot-mode board behaves. A board
    /// in a boot mode is always a USB-2 gadget, driven by a small USB stack in its
    /// on-chip boot code. A modern all-xHCI host handles it differently from the
    /// EHCI controllers those stacks were validated against. A powered USB-2 hub
    /// inline is the fix that works most often.
    pub fn hint(&self) -> Option<String> {
        match self {
            Error::AccessDenied { vendor_id, .. } => Some(format!(
                "the operating system denied access to the device.\n\
                 On Linux, grant access with a udev rule covering its vendor ID:\n\
                 \n    \
                 SUBSYSTEM==\"usb\", ATTR{{idVendor}}==\"{vendor_id:04x}\", MODE=\"0660\", \
                 TAG+=\"uaccess\"\n\
                 \n\
                 Write it to /etc/udev/rules.d/99-pyrographer.rules, then reload and replug:\n\
                 \n    \
                 sudo udevadm control --reload-rules && sudo udevadm trigger\n\
                 \n\
                 A vendor-wide rule also covers SoCs that do not exist yet, and a per-product-ID \
                 rule does not. Running pyrographer with sudo also works."
            )),
            Error::Desynchronized => Some(
                "the host can no longer tell where the device is in the protocol exchange, so \
                 this connection refuses every further command. Reopen the device. If reopening \
                 does not clear the error, replug the board."
                    .to_string(),
            ),
            Error::CorruptTable { format, .. } => {
                let fix = if *format == "MBR" {
                    "An MBR keeps a single copy, and pyrographer reads one without repairing or \
                     authoring it. Rewrite it with a partitioning tool, or write a whole-disk \
                     image over it. Dump the device first, so the damaged table is preserved."
                        .to_string()
                } else {
                    format!(
                        "A {format} keeps more than one copy, so a repair can rewrite a damaged \
                         copy from an intact one. A repair refuses, and says why, when no intact \
                         copy remains. In that case, author a fresh table from a layout you \
                         supply. Dump the device first, so the damaged table is preserved."
                    )
                };
                Some(format!(
                    "pyrographer cannot determine the partition layout of this device, so \
                     operations that name a partition cannot run. Operations that take a raw LBA \
                     (dump, flash, and verify) do not read the table and still work. A write \
                     through them is planned against the flash geometry alone, so its plan \
                     cannot show which partition the write lands in.\n\
                     \n\
                     {fix}"
                ))
            }
            Error::ReadLimit { limit, read, .. } => Some(if *read {
                format!(
                    "copy a range that ends before sector {limit}, or read the source through \
                     U-Boot instead. A U-Boot that RAM-boots over maskrom can start its USB \
                     mass-storage gadget, and the host then reads the whole medium as a disk."
                )
            } else {
                format!(
                    "keep the write below sector {limit}, or write the medium through U-Boot \
                     instead. A U-Boot that RAM-boots over maskrom can start its USB \
                     mass-storage gadget, and the host then writes the medium as a disk, reading \
                     back every window."
                )
            }),
            Error::ConstantReadBack { .. } => Some(
                "every window before this one read back and matched. To learn what the flash \
                 holds here, read it through a path that does not share this loader's read \
                 handler, such as U-Boot's USB mass-storage gadget."
                    .to_string(),
            ),
            Error::LoaderBlobMismatch { named, .. } => Some(format!(
                "check which loader file was chosen. A {named} board needs a {named} loader, and \
                 this file names a different SoC. If the file is the right one, its container was \
                 built with a different chip name, and the pinned bytes need review. Report what \
                 the file holds."
            )),
            Error::LoaderMismatch { named, .. } => Some(format!(
                "either this board is not a {named}, or the loader running on it is not a \
                 {named} loader. First check which board is connected. Then read the loader's \
                 chip version to see what it answers. If the board is a {named}, that reply comes \
                 from a loader build that is not pinned yet. Report the reply."
            )),
            // A maskrom board where a loader is needed is raised only by the
            // open-time probe: the flag claimed maskrom, and nothing answered
            // TEST_UNIT_READY on the bulk endpoints. Any other operation handed a
            // maskrom board, such as a fastboot command, made no probe. A BootROM presents the same endpoints a loader does,
            // with nothing behind them, so this is what a maskrom board looks
            // like from the probe's side.
            Error::WrongMode {
                found: "maskrom",
                needed: "loader",
            } => Some(
                "the mode flag reports maskrom, and nothing answered a rockusb probe on the bulk \
                 endpoints. A maskrom board behaves this way: the BootROM presents the same \
                 endpoints a loader does, but nothing serves them. Upload a loader to bring the \
                 board to loader mode. If a loader is running, the failed probe points to the \
                 USB path instead. A powered USB-2 hub inline is the fix that works most often."
                    .to_string(),
            ),
            // Every transport raises this, a serial port as well as a USB board, so
            // the remedy names what they share and says where replugging helps.
            Error::Busy(_) => Some(
                "another program or a kernel driver holds the device. Close any other terminal \
                 or flashing tool that has it open. A USB board that a kernel driver holds can \
                 need replugging."
                    .to_string(),
            ),
            Error::AgentWriteFailed { .. } => Some(
                "the region the agent was writing can now be partly erased, so the board may not \
                 boot from flash until a recovery completes. Leave the board strapped into UART \
                 recovery, power it off and on again, and run the recovery again. If it fails the \
                 same way, the agent's own line above gives its reason."
                    .to_string(),
            ),
            Error::SysrqUnanswered { key: 's', .. } => Some(
                "the kernel takes SysRq from this console only when SysRq is on, the kernel is \
                 built with CONFIG_MAGIC_SYSRQ_SERIAL, and this port is the kernel's console. \
                 Otherwise the s reached whatever reads the console, as ordinary input with \
                 no Enter, and so did the BREAK on a kernel built without that option. Reboot \
                 the board by its power instead, then run this again without --from-linux."
                    .to_string(),
            ),
            Error::SysrqUnanswered { .. } => Some(
                "the kernel answered the keys before this one, so it takes SysRq from this \
                 console. Its answer to this one did not appear before the line fell quiet. \
                 Reboot the board by its power, then run this again without --from-linux."
                    .to_string(),
            ),
            Error::SysrqRebootRefused { remounted } => Some(format!(
                "{}Reboot the board by its power, then run this again without --from-linux. Or \
                 allow the reboot first: at the board's shell, `sysctl kernel.sysrq=1` turns \
                 every SysRq key on until the next boot.",
                if *remounted {
                    "the kernel took the remount, so the board's filesystems are read-only now. "
                } else {
                    ""
                }
            )),
            Error::RecoveryHalfWritten { cause, .. } => {
                // The fuse menu comes first: a board about to burn fuses has to be
                // off before anything else matters.
                let first = match **cause {
                    Error::FuseMenuOpened { .. } | Error::TypedIntoAgent { .. } => cause
                        .hint()
                        .map(|hint| format!("{hint}\n\n"))
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                Some(format!(
                    "{first}the flash holds part of this recovery and not all of it, so the board \
                     can fail to boot from its flash. Run the whole recovery again, with the SPL \
                     and U-Boot together, before you power the board to boot from its flash."
                ))
            }
            Error::TypedIntoAgent { .. } => Some(
                "power the board off now. Part of the file reached the recovery agent as typing, \
                 and a line it reads can open its OTP fuse menu, where almost any line burns \
                 fuses that cannot be undone. Do not open a terminal on this port while the board \
                 is on. Power it on again in recovery mode and start the recovery over."
                    .to_string(),
            ),
            Error::FuseMenuOpened { .. } => Some(
                "power the board off now. The agent is waiting for a line at its OTP fuse menu, \
                 and almost any line it reads burns fuses, which cannot be undone. Do not open a \
                 terminal on this port while the board is on. pyrographer chooses only the menu \
                 entries that write flash, by the text the agent prints, so the transcript shows \
                 how the agent came to read something else. Report it."
                    .to_string(),
            ),
            Error::Disconnected | Error::Transport(_) | Error::Timeout { .. } => Some(
                "the device stopped answering.\n\
                 \n\
                 If it connects over USB: a board in a boot mode is a USB-2 gadget with a minimal \
                 BootROM USB stack. Modern hosts use xHCI, which drives those stacks differently \
                 from the EHCI controllers they were validated against. Try these fixes in order, \
                 most effective first. Put a powered USB-2 hub between the PC and the board. Use \
                 a known-good USB-2 data cable. Use a rear-panel port rather than a front-panel \
                 port, a dock, or a hub with an active retimer.\n\
                 \n\
                 If it connects over a serial line (StarFive recovery): check that the board is \
                 strapped into UART recovery and powered on. Check that TX, RX, and GND are \
                 wired, and that TX and RX are not swapped. Check that the adapter is set to \
                 115200 8N1."
                    .to_string(),
            ),
            Error::StoppedPartway { cause, .. } => cause.hint(),
            Error::NotListening(_) => Some(
                "nothing at that address listens for this transfer. A TFTP server that has not \
                 started yet, or has ended, answers this way. Start the board's TFTP server, such \
                 as U-Boot's tftpsrv or the board's recovery mode, and run this again."
                    .to_string(),
            ),
            Error::Unanswered { .. } => Some(
                "check that the board is in the mode that runs its TFTP server, and that the \
                 address is the board's. This machine needs an address on the board's subnet, on \
                 the port wired to the board. A firewall on this machine can also drop the \
                 board's replies."
                    .to_string(),
            ),
            Error::NoRequest { listening, .. } => Some(format!(
                "check that a cable joins the board's network port to this machine, and that \
                 this machine has an address on the board's subnet on that port. pyrographer \
                 told U-Boot to ask {listening}. A firewall here can drop the request. Where \
                 another of this machine's ports, such as its Wi-Fi, is on the same subnet, the \
                 replies can leave by that port and never reach the board: take that port off \
                 the subnet for the transfer. The board is back at its prompt."
            )),
            Error::PrivilegedPort(addr) => Some(privileged_port_hint(*addr)),
            Error::AddressMissing(ip) => Some(format!(
                "a board in a recovery mode talks to a fixed address, so this machine needs \
                 {ip} on the port wired to the board. Give that port the address, on the board's \
                 subnet, then run this again. On Linux, for a /24 subnet:\n\
                 \n    \
                 sudo ip addr add {ip}/24 dev <interface>"
            )),
            Error::PortInUse(_) => Some(
                "another program already listens on that port, such as a TFTP server like \
                 tftpd-hpa or dnsmasq. Stop it while pyrographer listens, or bind another \
                 address."
                    .to_string(),
            ),
            Error::NoRoute(_) => Some(
                "give the port wired to the board an address on the board's subnet, then run \
                 this again."
                    .to_string(),
            ),
            Error::LoadMismatch { .. } => Some(
                "the board received other bytes than the file holds. U-Boot checks neither a TFTP \
                 load nor a YMODEM one end to end, so damage on the way arrives unnoticed. This \
                 load reached no storage: it is checked before anything is written from it. In a \
                 vendor flash write, the blocks before this one were written and read back. Send \
                 the file again."
                    .to_string(),
            ),
            Error::BlockErased { write, cause, .. } => {
                let remapped = if matches!(**cause, Error::FlashRemapped { .. }) {
                    " The vendor's flash layer also retired a block during this write, so it moved \
                     data on its own. Verify the whole range afterwards, not this block alone."
                } else {
                    ""
                };
                Some(format!(
                    "do not power-cycle the board. The block reads as erased now, and the loader \
                     that can write it again starts only from a flash that boots. Its bytes are \
                     still in the board's RAM, checked. Close pyrographer's hold on the port, open \
                     a terminal on the console (pyrographer term), press Ctrl-C until the prompt \
                     answers, and type:\n\
                     \n    {write}\n\n\
                     Then open the board again and verify the range.{remapped}"
                ))
            }
            Error::ImageChanged { .. } => Some(
                "nothing at or after that byte was written, and what the write laid down before \
                 it was read back. The file changed after the plan read it. Wait until it is \
                 complete, check it, and plan the write again."
                    .to_string(),
            ),
            Error::ResumeMismatch { .. } => Some(
                "the bytes held are not this range's. They are from another capture, or the \
                 board's RAM there changed since they were read: RAM that a command filled from \
                 flash holds other bytes after a reset, until it is filled again. Nothing more \
                 was read. Capture the range from the beginning."
                    .to_string(),
            ),
            Error::FlashRemapped { .. } => Some(
                "stop here. A block the vendor retires reads as erased through its flash command \
                 from now on, and its own bytes stay on the chip. Take a physical backup before \
                 anything else reads or writes this flash, from an OpenWrt initramfs's nanddump or \
                 with a programmer. Power-cycle the board to open it again."
                    .to_string(),
            ),
            Error::Internal(_) => Some(
                "this is a fault in pyrographer itself, not in the device or the request. The \
                 details are printed to the terminal pyrographer was started from, if any. Start \
                 pyrographer from a terminal to capture them, and include them in a report."
                    .to_string(),
            ),
            // What stopped the copy has the remedy, where there is one.
            Error::BackupFailed(why) => why.hint(),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::DeviceNotFound => write!(f, "no matching device found"),
            Error::AccessDenied {
                vendor_id,
                product_id,
            } => write!(f, "access denied opening {vendor_id:04x}:{product_id:04x}"),
            Error::Busy(m) => write!(f, "device is busy: {m}"),
            Error::Disconnected => write!(f, "device left the bus"),
            Error::Timeout { what, waited } => write!(
                f,
                "the device did not answer {what} within {:.1}s",
                waited.as_secs_f64()
            ),
            Error::Transport(m) => write!(f, "transport error: {m}"),
            Error::Network(m) => write!(f, "network error: {m}"),
            Error::Protocol(m) => write!(f, "protocol error: {m}"),
            Error::Stalled { what } => {
                write!(
                    f,
                    "the device stalled {what}: it refused the command outright"
                )
            }
            Error::Desynchronized => {
                write!(f, "the device and the host are no longer synchronized")
            }
            Error::WrongMode { found, needed } => {
                write!(
                    f,
                    "device is in {found} mode, and this operation needs {needed} mode"
                )
            }
            Error::CommandFailed { command, status } => {
                write!(f, "device reported {command} failed (status {status})")
            }
            Error::VerifyMismatch {
                offset,
                found,
                expected,
            } => write!(
                f,
                "flash differs from the image at byte {offset}: read {found:#04x}, expected \
                 {expected:#04x}"
            ),
            Error::CommitMismatch {
                offset,
                window_bytes,
            } => write!(
                f,
                "the flash differs from what was written, in the {window_bytes}-byte window at \
                 byte {offset}. This backend can be read back only after a write is committed, so \
                 the difference was found after the region was written. The region does not hold \
                 the image and must be written again"
            ),
            Error::StorageNotSwitched {
                asked,
                answered: Some(answered),
            } => write!(
                f,
                "the loader was asked to address {}, and answers that it addresses {}. The \
                 switch did not take, and the loader's answer is the medium a write would land \
                 on",
                asked.name(),
                answered.name()
            ),
            Error::StorageNotSwitched {
                asked,
                answered: None,
            } => write!(
                f,
                "the loader was asked to address {}, and refused the question that confirms a \
                 switch, so which medium it addresses is unknown",
                asked.name()
            ),
            Error::MediumChanged { planned, now } => {
                let now = match now {
                    Some(now) => format!("has since been switched to {}", now.name()),
                    None => "has since been sent a switch that nothing confirmed".to_string(),
                };
                write!(
                    f,
                    "the plan was made while the loader addressed {}, and the loader {now}. \
                     Every sector number in the plan names a place on {}, so the write is \
                     refused. Plan it again to aim it at the medium the loader addresses now",
                    planned.name(),
                    planned.name()
                )
            }
            Error::ConstantReadBack {
                offset,
                byte,
                bytes,
            } => write!(
                f,
                "reading the flash back from byte {offset} returned {bytes} bytes of constant \
                 {byte:#04x}, where the image holds other bytes. A device that cannot serve a \
                 read can answer this way with a success status, so whether the flash holds the \
                 image there is unknown. Nothing has confirmed it"
            ),
            Error::ReadLimit {
                what,
                soc,
                limit,
                last,
                read: false,
            } => write!(
                f,
                "{what} runs to sector {last}, and every rockusb loader measured on an {soc} \
                 answers a read at or past sector {limit} with constant fill and a success \
                 status. A write there lands, and its read-back cannot confirm it, so the plan \
                 is refused before anything is written. U-Boot's USB mass-storage gadget reads \
                 the whole medium, and a write through it is read back in full"
            ),
            Error::ReadLimit {
                what,
                soc,
                limit,
                last,
                read: true,
            } => write!(
                f,
                "{what} is read to sector {last}, and it answers as an {soc} loader. Every \
                 rockusb loader measured on an {soc} answers a read at or past sector {limit} \
                 with constant fill and a success status, so the copy would write that fill onto \
                 the destination. The plan is refused before anything is written. U-Boot's USB \
                 mass-storage gadget reads the whole medium"
            ),
            Error::LoaderMismatch {
                named,
                expected,
                length,
                answered,
            } => {
                let pinned = if expected.len() == *length {
                    bytes_for_reading(expected)
                } else {
                    format!(
                        "{length} bytes that start with {}",
                        bytes_for_reading(expected)
                    )
                };
                write!(
                    f,
                    "the loader does not match {named}, the SoC this write was planned for. \
                     Loaders for {named} answer {pinned}, and this loader answered {}. A loader \
                     for the wrong SoC writes to the wrong offsets, so nothing was written",
                    bytes_for_reading(answered)
                )
            }
            Error::LoaderBlobMismatch {
                named,
                expected,
                found,
            } => write!(
                f,
                "this loader file is not for {named}, the SoC the upload names. Containers built \
                 for {named} carry {}, and this file's chip field holds {}. A loader built for \
                 another SoC would run the wrong code in SRAM without reporting an error, so \
                 nothing was uploaded",
                bytes_for_reading(expected),
                bytes_for_reading(found)
            ),
            Error::DeviceRefused { command, reason } if reason.is_empty() => {
                write!(f, "the device refused `{command}` and gave no reason")
            }
            Error::DeviceRefused { command, reason } => {
                write!(f, "the device refused `{command}`: {reason}")
            }
            Error::AgentWriteFailed { stage, said } => write!(
                f,
                "the recovery agent reported that writing the {stage} failed. It said: {said}"
            ),
            Error::FlashRemapped { command, said } => write!(
                f,
                "the vendor's flash layer changed its own tables during `{command}`, and \
                 pyrographer sent nothing more. It said: {said}"
            ),
            Error::SysrqUnanswered { key, transcript } => write!(
                f,
                "the board's Linux printed no answer to SysRq {key} after a BREAK, and \
                 pyrographer sent nothing more. Recent console output:\n{transcript}"
            ),
            Error::SysrqRebootRefused { .. } => write!(
                f,
                "the board's Linux refused SysRq's reboot: its SysRq mask leaves the reboot off"
            ),
            Error::RecoveryHalfWritten { state, cause } => {
                write!(f, "the recovery stopped after it {state}: {cause}")
            }
            Error::TypedIntoAgent { transcript } => write!(
                f,
                "the recovery agent answered with text, so it is reading input rather than \
                 receiving a file, and pyrographer stopped sending at once. Recent console \
                 output:\n{transcript}"
            ),
            Error::FuseMenuOpened { transcript } => write!(
                f,
                "the recovery agent opened its OTP fuse menu, and pyrographer sent nothing more. \
                 Recent console output:\n{transcript}"
            ),
            Error::CorruptTable { format, detail } => write!(
                f,
                "the {format} partition table on this device is damaged: {detail}"
            ),
            Error::NoSuchPartition { wanted, available } => {
                write!(f, "this device has no partition named '{wanted}'")?;
                if available.is_empty() {
                    write!(f, ". Its table lists no partitions")
                } else {
                    write!(f, ". Its partitions are: {}", available.join(", "))
                }
            }
            Error::NotListening(addr) => write!(
                f,
                "nothing listens at {addr}: the network reported the port closed"
            ),
            Error::Unanswered { peer, waited } => write!(
                f,
                "nothing answered from {peer} within {:.0}s",
                waited.as_secs_f64()
            ),
            Error::NoRequest {
                name,
                listening,
                waited,
            } => write!(
                f,
                "no board asked {listening} for {name:?} within {:.0}s",
                waited.as_secs_f64()
            ),
            Error::PrivilegedPort(addr) => write!(
                f,
                "binding UDP port {} on {} needs a privilege this program does not have",
                addr.port(),
                addr.ip()
            ),
            Error::AddressMissing(ip) => write!(f, "this machine does not have the address {ip}"),
            Error::PortInUse(addr) => write!(
                f,
                "UDP port {} on {} is already in use by another program",
                addr.port(),
                addr.ip()
            ),
            Error::NoRoute(ip) => write!(f, "this machine has no route to {ip}"),
            Error::LoadMismatch {
                address,
                bytes,
                board,
                file,
            } => write!(
                f,
                "the board's RAM at {address:#x} has a CRC-32 of {board:08x} over {bytes} bytes, \
                 and the file's is {file:08x}"
            ),
            Error::ResumeMismatch {
                address,
                bytes,
                board,
                held,
            } => write!(
                f,
                "the board's RAM at {address:#x} has a CRC-32 of {board:08x} over {bytes} bytes, \
                 and the bytes held from an earlier capture have {held:08x}"
            ),
            Error::BlockErased {
                flash, len, cause, ..
            } => write!(
                f,
                "the flash at {flash:#x} ({len:#x} bytes) was erased, and its write did not \
                 finish: {cause}"
            ),
            Error::ImageChanged { offset } => write!(
                f,
                "the file's bytes at byte {offset} are not the ones the plan was made from"
            ),
            Error::InvalidRequest(m) => write!(f, "invalid request: {m}"),
            Error::Io(m) => write!(f, "I/O error: {m}"),
            Error::Internal(m) => write!(f, "internal fault: {m}"),
            Error::BackupFailed(why) => write!(
                f,
                "the copy of what the write overwrites did not finish, so nothing was written \
                 to the flash: {why}"
            ),
            Error::StoppedPartway { what, cause, then } => {
                // A protocol error's own sentence, without its prefix a second time.
                match &**cause {
                    Error::Protocol(message) => write!(f, "{what}: {message}")?,
                    other => write!(f, "{what}: {other}")?,
                }
                match then {
                    Some(then) => write!(f, ". {then}"),
                    None => Ok(()),
                }
            }
            Error::Canceled => write!(f, "canceled"),
            Error::NotImplemented(m) => write!(f, "not yet implemented: {m}"),
            Error::Unsupported(m) => write!(f, "not supported: {m}"),
        }
    }
}

impl std::error::Error for Error {}

/// The remedy for a port this program may not bind, for the system it runs on.
///
/// On Linux it names three remedies, the capability first, with this program's own
/// path in the `setcap` line. Elsewhere it names the one that holds on every
/// system. Windows and macOS have not been measured. **\[UNVERIFIED\]**
fn privileged_port_hint(addr: SocketAddr) -> String {
    if cfg!(target_os = "linux") {
        let program = std::env::current_exe()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "<path to pyrographer>".to_string());
        format!(
            "on Linux, a port below 1024 needs root or the CAP_NET_BIND_SERVICE capability. \
             Grant the capability to this program. An install replaces the file, so grant it \
             again after each one:\n\
             \n    \
             sudo setcap cap_net_bind_service=+ep {program}\n\
             \n\
             Or let every program bind from port {port} up:\n\
             \n    \
             sudo sysctl net.ipv4.ip_unprivileged_port_start={port}\n\
             \n\
             Running pyrographer with sudo also works. A push to a board's server needs none \
             of these.",
            port = addr.port()
        )
    } else {
        "the operating system refused this program the port. Run pyrographer as an \
         administrator. A push to a board's server needs no privilege."
            .to_string()
    }
}

/// A byte string as a person reads one: hex pairs, then the printable ASCII.
///
/// It matches the format `chipver` prints, because [`Error::LoaderMismatch`] asks
/// a person to compare its bytes with that command's output.
fn bytes_for_reading(bytes: &[u8]) -> String {
    let hex = bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    let ascii: String = bytes
        .iter()
        .map(|&b| {
            if (0x20..0x7f).contains(&b) {
                b as char
            } else {
                '.'
            }
        })
        .collect();
    format!("{hex} (\"{ascii}\")")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hint carries the vendor ID from the error that raised it. A rule naming
    /// the wrong vendor looks correct and grants access to nothing.
    #[test]
    fn the_access_denied_hint_prescribes_a_rule_for_the_vendor_that_was_denied() {
        let rockchip = Error::AccessDenied {
            vendor_id: 0x2207,
            product_id: 0x350e,
        };
        let hint = rockchip.hint().expect("access denied carries a hint");
        assert!(hint.contains("2207"), "{hint}");

        // The vendor Ingenic support will bring. Nothing about the hint is
        // Rockchip-shaped, so it needs no change when that lands.
        let ingenic = Error::AccessDenied {
            vendor_id: 0xa108,
            product_id: 0x4d44,
        };
        let hint = ingenic.hint().expect("access denied carries a hint");
        assert!(hint.contains("a108"), "{hint}");
        assert!(
            !hint.contains("2207"),
            "an Ingenic device was told to write a Rockchip rule: {hint}"
        );
    }

    /// A damaged GPT or parameter is pointed at a repair, and a damaged MBR is
    /// not, because pyrographer repairs no MBR and an MBR keeps no second copy.
    #[test]
    fn a_damaged_mbr_is_not_promised_a_repair() {
        let gpt = Error::CorruptTable {
            format: "GPT",
            detail: String::new(),
        };
        let hint = gpt.hint().expect("a damaged table carries a hint");
        assert!(hint.contains("A GPT keeps more than one copy"), "{hint}");

        let mbr = Error::CorruptTable {
            format: "MBR",
            detail: String::new(),
        };
        let hint = mbr.hint().expect("a damaged table carries a hint");
        assert!(hint.contains("An MBR keeps a single copy"), "{hint}");
        assert!(!hint.contains("repair can"), "{hint}");
    }

    /// A timeout gets the same advice as any device that stopped answering,
    /// whatever made it stop. That advice addresses this failure: a BootROM USB
    /// stack on a host that drives it differently from the host it was validated
    /// against.
    #[test]
    fn a_timeout_is_told_what_a_device_that_stopped_answering_is_told() {
        let timeout = Error::Timeout {
            what: "bulk IN",
            waited: Duration::from_secs(10),
        };

        let hint = timeout.hint().expect("a device gone quiet has a next step");
        assert!(hint.contains("powered USB-2 hub"), "{hint}");
        assert!(timeout.to_string().contains("bulk IN"), "{timeout}");

        // And it is not a cancellation: nobody asked for this.
        assert!(Error::Canceled.hint().is_none());
        assert!(
            Error::BackupFailed(Box::new(Error::Canceled))
                .hint()
                .is_none()
        );
    }

    /// A refusal shows what is pinned. Where the pin is the whole reply, it shows
    /// the bytes. Where it is the start of a longer reply, it gives the length,
    /// so four bytes are not read as the whole of what a loader answers.
    #[test]
    fn a_loader_mismatch_says_how_much_of_the_reply_is_pinned() {
        let mut answered = b"6753".to_vec();
        answered.extend([0x00; 12]);

        let whole = Error::LoaderMismatch {
            named: "rk3576",
            expected: answered.clone(),
            length: 16,
            answered: b"8853".to_vec(),
        }
        .to_string();
        assert!(whole.contains("answer 36 37 35 33 00"), "{whole}");
        assert!(!whole.contains("bytes that start with"), "{whole}");

        let start = Error::LoaderMismatch {
            named: "rk3588",
            expected: b"8853".to_vec(),
            length: 16,
            answered,
        }
        .to_string();
        assert!(
            start.contains("answer 16 bytes that start with 38 38 35 33 (\"8853\")"),
            "{start}"
        );
        assert!(
            start.contains("this loader answered 36 37 35 33"),
            "{start}"
        );
    }

    /// A desynchronized agent refuses every further command, and only a fresh
    /// connection recovers. Reopening is a next step, so the error carries it as a
    /// hint.
    #[test]
    fn a_desynchronized_agent_is_told_to_reopen_the_device() {
        let hint = Error::Desynchronized
            .hint()
            .expect("falling out of step has a way out");
        assert!(hint.contains("Reopen the device"), "{hint}");
    }

    /// A hint is a next step, not a restatement of the error. Only the caller
    /// knows what to do about a request it got wrong, or an image the flash
    /// disagrees with. These errors therefore carry no hint.
    #[test]
    fn a_failure_with_no_next_step_offers_none() {
        assert!(Error::Canceled.hint().is_none());
        assert!(
            Error::BackupFailed(Box::new(Error::Canceled))
                .hint()
                .is_none()
        );
        assert!(Error::NotImplemented("rockusb write").hint().is_none());
        assert!(
            Error::InvalidRequest("not a whole sector".to_string())
                .hint()
                .is_none()
        );
        assert!(
            Error::VerifyMismatch {
                offset: 0,
                found: 0x00,
                expected: 0xff,
            }
            .hint()
            .is_none()
        );
    }
}
