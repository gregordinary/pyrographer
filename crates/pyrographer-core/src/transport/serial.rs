//! The native serial transport, backed by serial2.
//!
//! serial2 calls the operating system's serial stack, so this module is compiled
//! on native targets only. [`WebSerialTransport`](super::WebSerialTransport) is
//! the browser's implementation of the same [`Serial`] seam.
//!
//! Setting a baud rate is irreducible platform FFI on every OS: termios and ioctl
//! on Unix, and the Win32 equivalent on Windows. serial2 confines that unsafe code
//! to itself, through libc on Unix and windows-sys on Windows. This crate
//! therefore keeps `#![forbid(unsafe_code)]`.
//!
//! **This transport blocks the thread it is driven on**, as
//! [`UsbTransport`](super::UsbTransport) does. A read has a wall-clock deadline,
//! and serial2 enforces it by blocking until bytes arrive or the deadline passes.
//! The methods are `async` because the seam is async. Web Serial suspends a read,
//! and this transport blocks instead, which costs nothing under `pollster`.
//!
//! The line is opened at 8N1 (8 data bits, no parity, one stop bit) with no flow
//! control, at a baud rate the caller names. serial2 applies exactly that from a
//! bare baud rate: a `u32` selects raw mode, 8N1, and no flow control.
//!
//! A read waits [`READ_DEADLINE`], the seam's one deadline, unless the caller names
//! a shorter one with [`read_within`](Serial::read_within). The browser transport
//! reads the same constant, so a budget counted in reads lasts as long in either
//! build.
//!
//! [`DEFAULT_BAUD`] is 115200, the JH7110 recovery UART's rate. A board's console
//! runs at whatever rate its build sets, and an RK3576's runs at 1500000.
//! [`SerialTransport::open`] uses the default, and [`SerialTransport::open_at`]
//! takes the rate as a parameter.
//!
//! The transport claims its port as it opens it. [`SerialTransport`] says how, and
//! why.
//!
//! # Finding a port again
//!
//! A port's path is not its identity. On Linux, an adapter that is unplugged and
//! plugged back in can return as `ttyUSB1` where it was `ttyUSB0`. udev also names
//! each USB-serial adapter by its USB identity, under `/dev/serial/by-id/`, and
//! that name follows the adapter. **\[DOC\]**
//!
//! [`stable_name`] finds that name, and [`serial_ports`] lists every port with its
//! name. A lost port is reopened by [`SerialTransport::reopen`] once it comes back.
//! There is no such directory on macOS or Windows, so a port there is found again
//! by its path.

use serial2::SerialPort;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{DEFAULT_BAUD, READ_DEADLINE, Serial, Signal};
use crate::progress::Cancel;
use crate::{Error, Result};

/// How often [`SerialTransport::reopen`] tries a port that has not come back.
///
/// An adapter plugged back in takes a moment to enumerate. udev then takes longer
/// to hand its node to the `dialout` group. A quicker retry gains little.
/// **\[WEAK\]**
pub const REOPEN_EVERY: Duration = Duration::from_millis(250);

/// Where udev keeps a stable name for each USB-serial adapter, on Linux.
const BY_ID: &str = "/dev/serial/by-id";

/// The longest a single write takes before it is abandoned.
///
/// A write goes into the OS serial buffer and returns quickly, so this limit is a
/// backstop against a wedged port, not a throttle. **\[WEAK\]**
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// The native serial transport, backed by serial2.
///
/// # Claiming the port
///
/// serial2 opens a port and claims nothing. Another program with the same port open
/// reads from the same line, and the two programs split the bytes between them.
/// During a transfer, a terminal left open in another window takes the receiver's
/// `ACK`s. The transfer then fails, and the failure looks like the board's.
///
/// On Unix the transport therefore takes an exclusive lock on the port as it opens
/// it, and refuses a port another program has locked. The operating system is
/// asked, not told, as with a block device's exclusive open. The terminal programs
/// take the same lock: tio on every port it opens, and picocom in its usual build.
/// Each of them and pyrographer therefore refuse a port the other holds.
/// **\[UNVERIFIED\]**
///
/// The lock is advisory. A program that takes no lock, such as `cat` or `screen`,
/// can still open the port, and the transport cannot see it.
///
/// On Windows the transport takes no lock. A COM port's driver refuses a second
/// open while the port is open. serial2 asks for no exclusive access of its own, so
/// the refusal is the driver's. **\[UNVERIFIED\]**
pub struct SerialTransport {
    port: SerialPort,
    /// The read deadline the port is set to now.
    ///
    /// It is kept so that a read changes the port's setting only when its deadline
    /// differs from the last one. On Windows the change is a system call, and a
    /// console session makes thousands of reads at the one deadline.
    read_deadline: Duration,
    /// The port's lock, held for as long as the transport is.
    #[cfg(unix)]
    _claim: std::fs::File,
}

impl SerialTransport {
    /// Open the serial port at `path` at [`DEFAULT_BAUD`].
    ///
    /// A serial port is a path a person names (`/dev/ttyUSB0`, `COM3`), not a
    /// device on a bus with a USB identity. There is nothing to scan or classify.
    /// This is the serial counterpart of
    /// [`UsbTransport::open`](super::UsbTransport::open), with no discovery step
    /// before it. The read and write deadlines are set here, so every transfer a
    /// driver makes over this transport is bounded.
    pub fn open(path: &str) -> Result<Self> {
        Self::open_at(path, DEFAULT_BAUD)
    }

    /// Open the serial port at `path` at `baud`.
    ///
    /// This is [`open`](Self::open) with the rate named. A JH7110 recovery UART
    /// runs at 115200, the rate its ROM sets. A board's console runs at whatever
    /// rate its build sets, so the rate is a parameter here, and the console flow
    /// asks for it.
    ///
    /// A port another program holds is refused with [`Error::Busy`], as
    /// [`SerialTransport`] describes.
    ///
    /// **Nothing about the line changes until the port is claimed.** A terminal's
    /// settings belong to the device, not to one program's handle on it. Opened at
    /// a rate, the port would be switched to that rate before the lock was asked.
    /// A refusal as busy would then leave the program holding the lock running at
    /// another rate. So the port is opened keeping its settings, claimed, and only
    /// then made raw at `baud`.
    pub fn open_at(path: &str, baud: u32) -> Result<Self> {
        let mut port =
            SerialPort::open(path, serial2::KeepSettings).map_err(|e| open_error(e, path))?;
        #[cfg(unix)]
        let claim = claim(&port, path)?;
        let mut settings = port.get_configuration().map_err(|e| open_error(e, path))?;
        settings.set_raw();
        settings
            .set_baud_rate(baud)
            .map_err(|e| open_error(e, path))?;
        port.set_configuration(&settings)
            .map_err(|e| open_error(e, path))?;
        port.set_read_timeout(READ_DEADLINE)
            .map_err(|e| open_error(e, path))?;
        port.set_write_timeout(WRITE_TIMEOUT)
            .map_err(|e| open_error(e, path))?;
        Ok(Self {
            port,
            read_deadline: READ_DEADLINE,
            #[cfg(unix)]
            _claim: claim,
        })
    }

    /// Open the port at `path` once it is there to be opened.
    ///
    /// It tries [`open_at`](Self::open_at) every [`REOPEN_EVERY`] until the port
    /// opens or `cancel` is set. Every error is retried. A node that has only just
    /// appeared belongs to root until udev gives it to its group. A port another
    /// program has taken can be let go. After each failed try, `waiting` is told
    /// why, so a front-end can say what it is waiting for and can stop the wait.
    ///
    /// A front-end passes the port's [`stable_name`] where it has one, which finds
    /// the adapter under whatever name it comes back as.
    ///
    /// It blocks the thread between tries, as a read with a deadline does.
    pub fn reopen(
        path: &str,
        baud: u32,
        cancel: &Cancel,
        waiting: &mut dyn FnMut(&Error),
    ) -> Result<Self> {
        loop {
            if cancel.is_canceled() {
                return Err(Error::Canceled);
            }
            match Self::open_at(path, baud) {
                Ok(line) => return Ok(line),
                Err(error) => waiting(&error),
            }
            if cancel.is_canceled() {
                return Err(Error::Canceled);
            }
            std::thread::sleep(REOPEN_EVERY);
        }
    }
}

/// A serial port the operating system lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortName {
    /// Where to open it: `/dev/ttyUSB0`, `/dev/cu.usbserial-1410`, or `COM3`.
    pub path: String,
    /// Its stable name, where it has one: the `/dev/serial/by-id/` link that points
    /// at it, on Linux. A built-in UART has none, and neither has a port on macOS or
    /// Windows.
    pub by_id: Option<String>,
}

/// Every serial port the operating system lists, in order of path.
///
/// serial2 does the listing. It needs no privilege and opens nothing. On Linux it
/// reads `/sys/class/tty`, on macOS `/dev`, and on Windows the registry.
pub fn serial_ports() -> Result<Vec<PortName>> {
    let listed = SerialPort::available_ports()
        .map_err(|e| Error::Transport(format!("cannot list the serial ports: {e}")))?;
    let mut ports: Vec<PortName> = listed
        .iter()
        .map(|path| PortName {
            path: path.to_string_lossy().into_owned(),
            by_id: link_to(Path::new(BY_ID), path),
        })
        .collect();
    ports.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(ports)
}

/// The stable name of the port at `path`, where it has one.
///
/// On Linux it is the `/dev/serial/by-id/` link that points at the same device. A
/// path that is already such a link is its own stable name. `None` for a port with
/// no link, such as a built-in UART or a pseudo-terminal, and everywhere but Linux.
pub fn stable_name(path: &str) -> Option<String> {
    let path = Path::new(path);
    if path.starts_with(BY_ID) && path.exists() {
        return Some(path.to_string_lossy().into_owned());
    }
    link_to(Path::new(BY_ID), path)
}

/// The link in `dir` that resolves to the same file as `target`, if there is one.
///
/// Both sides are resolved, so `/dev/ttyUSB0` and a link to `../../ttyUSB0` meet.
/// A directory that is not there holds no link.
fn link_to(dir: &Path, target: &Path) -> Option<String> {
    let target: PathBuf = std::fs::canonicalize(target).ok()?;
    let mut links: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|link| std::fs::canonicalize(link).is_ok_and(|real| real == target))
        .collect();
    // One adapter can carry two links, one per interface name udev reads. The
    // first in order is the same one every time.
    links.sort();
    links
        .first()
        .map(|link| link.to_string_lossy().into_owned())
}

/// Take the exclusive lock on an open port, or refuse a port another program has
/// locked.
///
/// The lock is taken through a second handle on the same open port. It belongs to
/// what both handles share, so it holds until the transport closes them.
#[cfg(unix)]
fn claim(port: &SerialPort, path: &str) -> Result<std::fs::File> {
    let handle = port.try_clone().map_err(|e| open_error(e, path))?;
    let file = std::fs::File::from(std::os::fd::OwnedFd::from(handle));
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(Error::Busy(format!(
            "serial port {path} is in use: another program holds its lock. A terminal such as \
             tio or picocom holds the port for as long as it is open. Close it, then try again."
        ))),
        Err(std::fs::TryLockError::Error(e)) => Err(Error::Transport(format!(
            "cannot claim serial port {path}: {e}"
        ))),
    }
}

/// Turn a serial-port open failure into an error a person can act on.
///
/// A missing port is [`Error::InvalidRequest`] **naming the path**, not the bare
/// [`Error::DeviceNotFound`] a missing USB device returns. A serial port is a path
/// a person typed, so the mistake is in what they typed. An error that does not
/// repeat the path back gives them nothing to correct.
///
/// A refused permission is [`Error::Transport`] naming the path and the remedy. On
/// Linux it is the common failure, from a user outside the `dialout` or `uucp`
/// group, so the message names both groups. On Windows, the same refusal is what a
/// COM port's driver answers while another program has the port open, so there it
/// is [`Error::Busy`]. Everything else is [`Error::Transport`] with the system's own
/// words and the path.
fn open_error(err: io::Error, path: &str) -> Error {
    match err.kind() {
        io::ErrorKind::NotFound => Error::InvalidRequest(format!(
            "there is no serial port at {path}. On Linux, a USB-serial adapter is usually \
             /dev/ttyUSB0 or /dev/ttyACM0, and `ls /dev/ttyUSB* /dev/ttyACM*` lists them. On \
             Windows, it is a COM port."
        )),
        #[cfg(windows)]
        io::ErrorKind::PermissionDenied => Error::Busy(format!(
            "serial port {path} is in use: Windows refused to open it, which is what it does \
             while another program has the port open. Close that program, then try again."
        )),
        #[cfg(not(windows))]
        io::ErrorKind::PermissionDenied => Error::Transport(format!(
            "cannot open serial port {path}: permission denied. On Linux, access usually \
             requires membership of the 'dialout' or 'uucp' group. Add your user to that group, \
             then log in again."
        )),
        _ => Error::Transport(format!("cannot open serial port {path}: {err}")),
    }
}

/// Turn a serial read or write failure into the crate's [`Error`].
///
/// A read that waits out its deadline is [`Error::Timeout`], which is silence and
/// not a fault. The XMODEM sender reads silence after a block as a request to send
/// it again, and the drivers that wait for a prompt or a receiver count it. A port that has gone away (the USB-serial
/// adapter unplugged) is [`Error::Disconnected`]. Anything else is
/// [`Error::Transport`].
///
/// On Unix, `EIO` is a port that has gone away too. A pseudo-terminal whose other
/// side has closed answers a read with it, and a tty the kernel has hung up answers
/// a write with it.
fn io_error(err: io::Error, what: &'static str, waited: Duration) -> Error {
    #[cfg(unix)]
    if err.raw_os_error() == Some(EIO) {
        return Error::Disconnected;
    }
    match err.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Error::Timeout { what, waited },
        io::ErrorKind::BrokenPipe | io::ErrorKind::NotConnected | io::ErrorKind::UnexpectedEof => {
            Error::Disconnected
        }
        _ => Error::Transport(format!("{what}: {err}")),
    }
}

/// `EIO`, the input/output error. It is 5 on every Unix pyrographer builds for.
#[cfg(unix)]
const EIO: i32 = 5;

/// `ENOTTY`, the answer to a terminal request a device does not take. It is 25 on
/// every Unix pyrographer builds for.
#[cfg(unix)]
const ENOTTY: i32 = 25;

/// Turn a refused control-line request into an error that says what was refused.
///
/// A pseudo-terminal has no control lines, and answers with `ENOTTY`. A driver that
/// does not carry a line answers with `EINVAL`. Either is the port refusing a
/// request, and the line is still there. Anything else is read as [`io_error`]
/// reads it.
fn control_error(err: io::Error, what: &str) -> Error {
    #[cfg(unix)]
    let refused = err.raw_os_error() == Some(ENOTTY);
    #[cfg(not(unix))]
    let refused = false;
    if refused
        || matches!(
            err.kind(),
            io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
        )
    {
        return Error::InvalidRequest(format!(
            "this port cannot set {what}: {err}. A pseudo-terminal has no control lines, and \
             some adapters do not carry them"
        ));
    }
    io_error(err, "setting a control line", WRITE_TIMEOUT)
}

impl Serial for SerialTransport {
    async fn read_within(&mut self, buf: &mut [u8], deadline: Duration) -> Result<usize> {
        // A read into no room is answered as the browser transport answers it, with
        // a timeout, so that a zero below only ever means the end of the line. No
        // caller asks for one.
        if buf.is_empty() {
            return Err(Error::Timeout {
                what: "serial read",
                waited: deadline,
            });
        }
        if deadline != self.read_deadline {
            self.port
                .set_read_timeout(deadline)
                .map_err(|e| Error::Transport(format!("cannot set the read deadline: {e}")))?;
            self.read_deadline = deadline;
        }
        match self.port.read(buf) {
            // A serial read returns as soon as any bytes arrive, so a short read
            // is normal and carries no meaning of its own. A read of zero is the
            // end of the line. serial2 reports a deadline that passed as an error,
            // on Unix and Windows alike, and returns zero only at end of file: a
            // tty the kernel hung up when its adapter was unplugged. Read as
            // silence, it would be a wait spending its whole budget in a few
            // microseconds and then blaming a quiet board.
            Ok(0) => Err(Error::Disconnected),
            Ok(n) => Ok(n),
            Err(e) => Err(io_error(e, "serial read", deadline)),
        }
    }

    async fn write_all(&mut self, data: &[u8]) -> Result<()> {
        self.port
            .write_all(data)
            .map_err(|e| io_error(e, "serial write", WRITE_TIMEOUT))
    }

    fn baud(&self) -> Option<u32> {
        self.port.get_configuration().ok()?.get_baud_rate().ok()
    }

    async fn set_baud(&mut self, baud: u32) -> Result<()> {
        // What is already written goes out at the rate it was written for. On Unix
        // this waits for the kernel's buffer to drain onto the wire.
        self.port
            .flush()
            .map_err(|e| io_error(e, "serial flush", WRITE_TIMEOUT))?;
        let mut settings = self
            .port
            .get_configuration()
            .map_err(|e| Error::Transport(format!("cannot read the line's settings: {e}")))?;
        settings
            .set_baud_rate(baud)
            .map_err(|e| rate_error(e, baud))?;
        self.port
            .set_configuration(&settings)
            .map_err(|e| rate_error(e, baud))
    }

    async fn set_signal(&mut self, signal: Signal, asserted: bool) -> Result<()> {
        let set = match signal {
            Signal::Dtr => self.port.set_dtr(asserted),
            Signal::Rts => self.port.set_rts(asserted),
        };
        set.map_err(|e| control_error(e, &signal.to_string()))
    }

    /// The hold blocks the thread, as a read with a deadline does. Under `pollster`
    /// on a job's own thread, that costs nothing.
    async fn send_break(&mut self, hold: Duration) -> Result<()> {
        self.port
            .set_break(true)
            .map_err(|e| control_error(e, "a break"))?;
        std::thread::sleep(hold);
        self.port
            .set_break(false)
            .map_err(|e| io_error(e, "ending a break", WRITE_TIMEOUT))
    }
}

/// Turn a refused rate into an error that names it.
///
/// A rate the platform or the adapter cannot run is the caller's to change, so it
/// is [`Error::InvalidRequest`]. Anything else keeps the system's words.
fn rate_error(err: io::Error, baud: u32) -> Error {
    match err.kind() {
        io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported => {
            Error::InvalidRequest(format!("the serial port cannot run at {baud} baud: {err}"))
        }
        _ => Error::Transport(format!("cannot change the line to {baud} baud: {err}")),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    /// A pseudo-terminal, and the path its far side opens at. The pair's own
    /// handle on that side takes no lock, so it does not get in the way.
    fn pty() -> (SerialPort, String) {
        let (near, far) = SerialPort::pair().expect("a pseudo-terminal pair");
        let path = std::fs::read_link(format!("/proc/self/fd/{}", far.as_raw_fd()))
            .expect("the far side's path");
        (near, path.to_string_lossy().into_owned())
    }

    /// The rate changes on the open line, and the port's own settings say so to
    /// any other handle on it.
    #[test]
    fn the_rate_changes_in_place() {
        let (_near, path) = pty();
        let mut line = SerialTransport::open(&path).expect("the line opens");
        pollster::block_on(line.set_baud(921_600)).expect("the rate changes");

        let other = SerialPort::open(&path, serial2::KeepSettings).expect("another handle");
        let rate = other.get_configuration().unwrap().get_baud_rate().unwrap();
        assert_eq!(rate, 921_600);
    }

    /// A read with a short deadline gives up at that deadline and says so. What
    /// arrives after it is not lost, and a read at the seam's own deadline, made
    /// next, returns it.
    #[test]
    fn a_short_read_reports_its_own_deadline_and_loses_nothing() {
        let (near, path) = pty();
        let mut line = SerialTransport::open(&path).expect("the line opens");
        let mut buf = [0u8; 8];

        let short = Duration::from_millis(20);
        let result = pollster::block_on(line.read_within(&mut buf, short));
        let Err(Error::Timeout { waited, .. }) = result else {
            panic!("a silent line times out: {result:?}");
        };
        assert_eq!(waited, short);

        near.write_all(b"\x5f").expect("the far end answers");
        let n = pollster::block_on(line.read(&mut buf)).expect("the answer arrives");
        assert_eq!(&buf[..n], b"\x5f");
    }

    /// A line whose far side has gone is lost, not silent. A read says so at once,
    /// rather than reporting a timeout the caller would wait through, and a write
    /// says so too.
    #[test]
    fn a_line_whose_far_side_has_gone_reads_as_disconnected() {
        let (near, path) = pty();
        let mut line = SerialTransport::open(&path).expect("the line opens");
        drop(near);

        let mut buf = [0u8; 8];
        let read = pollster::block_on(line.read(&mut buf));
        assert!(
            matches!(read, Err(Error::Disconnected)),
            "a read on a lost line: {read:?}"
        );
        let write = pollster::block_on(line.write_all(b"\x03"));
        assert!(
            matches!(write, Err(Error::Disconnected)),
            "a write on a lost line: {write:?}"
        );
    }

    /// A link that points at a port is found from the port's own path, and from
    /// itself. A directory that is not there, or holds no link to the port, gives
    /// no name.
    #[test]
    fn a_ports_link_is_found_from_its_path() {
        let dir = std::env::temp_dir().join(format!("pyrographer-by-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let port = dir.join("ttyFAKE0");
        std::fs::write(&port, b"").unwrap();
        let links = dir.join("by-id");
        std::fs::create_dir(&links).unwrap();
        std::os::unix::fs::symlink("../ttyFAKE0", links.join("usb-Maker_Adapter_A1-if00-port0"))
            .unwrap();
        std::fs::write(dir.join("ttyFAKE1"), b"").unwrap();

        let found = link_to(&links, &port);
        assert_eq!(
            found.as_deref(),
            links.join("usb-Maker_Adapter_A1-if00-port0").to_str()
        );
        assert_eq!(link_to(&links, &dir.join("ttyFAKE1")), None);
        assert_eq!(link_to(&dir.join("absent"), &port), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A pseudo-terminal has no stable name, so a front-end reopens it by its path.
    #[test]
    fn a_pseudo_terminal_has_no_stable_name() {
        let (_near, path) = pty();
        assert_eq!(stable_name(&path), None);
    }

    /// A port that is there opens at the first try. A wait for one that is not
    /// says why after each try, and ends when it is canceled.
    #[test]
    fn a_reopen_opens_a_port_that_is_there_and_stops_when_canceled() {
        let (_near, path) = pty();
        let mut tries = 0;
        SerialTransport::reopen(&path, 115_200, &Cancel::new(), &mut |_| tries += 1)
            .expect("the port is there");
        assert_eq!(tries, 0);

        let cancel = Cancel::new();
        let mut why = Vec::new();
        let gone = SerialTransport::reopen("/dev/pyrographer-absent", 115_200, &cancel, &mut |e| {
            why.push(e.to_string());
            cancel.cancel();
        });
        assert!(matches!(gone, Err(Error::Canceled)), "{:?}", gone.err());
        assert_eq!(why.len(), 1);
        assert!(why[0].contains("/dev/pyrographer-absent"), "{why:?}");
    }

    /// A pseudo-terminal has no control lines, and a request for one is refused as a
    /// request, with the line still open. It does take a break.
    #[test]
    fn a_control_line_a_port_lacks_is_refused_as_a_request() {
        let (_near, path) = pty();
        let mut line = SerialTransport::open(&path).expect("the line opens");
        for signal in [Signal::Dtr, Signal::Rts] {
            let refused = pollster::block_on(line.set_signal(signal, false));
            let Err(Error::InvalidRequest(message)) = refused else {
                panic!("a pty has no {signal}: {refused:?}");
            };
            assert!(message.contains(&signal.to_string()), "{message}");
        }
        pollster::block_on(line.send_break(Duration::from_millis(1))).expect("a pty takes a break");
    }

    /// A port is claimed while it is open. A second open, here pyrographer's own,
    /// is refused as busy, and the claim ends when the first transport is dropped.
    #[test]
    fn a_port_that_is_held_is_refused_and_released_on_drop() {
        let (_near, path) = pty();

        let first = SerialTransport::open(&path).expect("the first open claims the port");
        let second = SerialTransport::open(&path);
        let Err(Error::Busy(message)) = second else {
            panic!("a held port must be refused as busy");
        };
        assert!(message.contains(&path), "{message}");
        assert!(message.contains("tio"), "{message}");

        drop(first);
        SerialTransport::open(&path).expect("the claim ended with the transport");
    }

    /// An open refused as busy leaves the line as the program holding it set it.
    /// The rate belongs to the device, so a refused open that had already set its
    /// own would have changed the other program's.
    #[test]
    fn a_refused_open_leaves_the_holders_rate_alone() {
        let (_near, path) = pty();
        let first = SerialTransport::open_at(&path, 38_400).expect("the first open claims it");
        let rate = |line: &SerialTransport| {
            line.port
                .get_configuration()
                .and_then(|settings| settings.get_baud_rate())
                .expect("the line's rate")
        };
        assert_eq!(rate(&first), 38_400);

        assert!(matches!(
            SerialTransport::open_at(&path, 115_200),
            Err(Error::Busy(_))
        ));
        assert_eq!(rate(&first), 38_400, "the holder's line is as it set it");
    }

    /// The claim is the same lock tio and picocom take, so a lock another program
    /// took, modeled here by a second open file, is refused too.
    #[test]
    fn a_port_another_program_locked_is_refused() {
        let (_near, path) = pty();
        let other = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("another program's open");
        other.try_lock().expect("another program's lock");

        assert!(matches!(SerialTransport::open(&path), Err(Error::Busy(_))));
        drop(other);
        SerialTransport::open(&path).expect("free once the other program closes it");
    }
}
