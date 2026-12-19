//! The transport seam: async byte movement to a device.
//!
//! The trait is async because the browser transports, WebUSB and Web Serial, are
//! async-only. The native transports are async as well. Backends are generic over
//! it, so a scripted mock stands in for hardware in tests, and the verbs are
//! written once.
//!
//! The seams are portable, and their implementations are not. There are five, one
//! per seam per platform where the platform has the seam:
//!
//! | Seam | Native | Browser |
//! |---|---|---|
//! | [`Transport`] | `UsbTransport`, over nusb | `WebUsbTransport`, over WebUSB |
//! | [`Serial`] | `SerialTransport`, over serial2 | `WebSerialTransport`, over Web Serial |
//! | [`Datagram`] | `UdpTransport`, over std's `UdpSocket` | [`NoNetwork`], which has no value |
//!
//! nusb, serial2 and std's sockets call the operating system's own stacks, so they
//! build on native targets only, not on `wasm32`. The module exports exactly the
//! implementations that run where it is built. The names in the table are not links,
//! because some of them are absent from any one build's documentation.
//!
//! A browser has no UDP. WebSocket and WebRTC each need the far end's consent, a
//! handshake or ICE and DTLS, and a board's TFTP gives neither.
//!
//! # Two seams
//!
//! [`Transport`] is USB-shaped: control transfers, and a bulk pipe pair with packet
//! boundaries. StarFive's JH7110 recovers over a serial line, which has no packets
//! and no endpoints, only a byte stream. [`Transport`]'s type cannot describe that
//! line accurately. [`Serial`] is therefore a second seam, and a backend names the
//! seam it uses. The browser implementation of [`Serial`] needs the same
//! `--cfg=web_sys_unstable_apis` that gates WebUSB.
//!
//! [`Datagram`] is the third seam, for TFTP. A datagram has boundaries a byte
//! stream lacks, and a peer that can change. A TFTP server answers from a port it
//! opens for each transfer. So this seam binds sockets as well as using them.

#[cfg(not(target_arch = "wasm32"))]
mod usb;

#[cfg(not(target_arch = "wasm32"))]
pub use usb::UsbTransport;

#[cfg(not(target_arch = "wasm32"))]
mod serial;

#[cfg(not(target_arch = "wasm32"))]
pub use serial::{PortName, REOPEN_EVERY, SerialTransport, serial_ports, stable_name};

#[cfg(not(target_arch = "wasm32"))]
mod udp;

#[cfg(not(target_arch = "wasm32"))]
pub use udp::{UdpEndpoint, UdpTransport};

// The chunk buffer is Web Serial's, but it is portable and it is tested, so it is
// compiled under `test` on every target as well as in the build that uses it. See
// the module's own docs for why that is worth the `cfg`.
#[cfg(any(target_arch = "wasm32", test))]
mod chunk;

#[cfg(target_arch = "wasm32")]
mod web;

#[cfg(target_arch = "wasm32")]
mod webusb;

#[cfg(target_arch = "wasm32")]
pub use webusb::{WebUsbTransport, list_permitted, request_device};

#[cfg(target_arch = "wasm32")]
mod webserial;

#[cfg(target_arch = "wasm32")]
pub use webserial::{WebSerialTransport, list_permitted_ports, request_port};

mod wiretap;

pub use wiretap::{WireSink, Wiretap};

use std::net::SocketAddr;
use std::time::Duration;

use crate::Result;

/// How long a [`Serial::read`] waits for bytes before it reports a timeout.
///
/// It is one second on every implementation of [`Serial`], because this is the one
/// place it is defined. The drivers that consume the seam count their waits in
/// reads rather than seconds, because `Instant::now()` panics on `wasm32`. The
/// wall-clock length of every wait in [`console`](crate::console) and
/// [`recovery`](crate::recovery) is therefore this value multiplied by a count. That
/// holds on the native build and in the browser alike.
///
/// On a live line a read returns as soon as bytes arrive. The deadline is reached
/// only on a silent line, such as a board not yet powered, or one that has stopped.
/// The value is not measured against a board. **\[WEAK\]**
pub const READ_DEADLINE: Duration = Duration::from_secs(1);

/// How long a bulk transfer waits before the host gives up on it, unless the
/// caller names another deadline.
///
/// It bounds a single transfer, not an operation. A dump is thousands of
/// transfers, and each gets the whole deadline. A 16 KiB chunk crosses a USB-2
/// gadget in milliseconds, but the CSW that ends a rockusb write waits for the
/// flash to finish programming.
///
/// The deadline is therefore generous on purpose. It is high enough that no healthy
/// device reaches it on an ordinary transfer, and low enough that a wedged device
/// fails within seconds. Both USB transports read this one constant. It is not
/// measured against hardware. **\[WEAK\]**
///
/// A reply that a device sends only once slow work is done waits longer, through
/// [`Transport::read_bulk_within`]. A fastboot `flash:` answers once the partition
/// is written.
pub const BULK_DEADLINE: Duration = Duration::from_secs(10);

/// How long a control transfer waits, unless its caller names a deadline of its
/// own through [`Transport::control_within`].
///
/// Each maskrom download-boot transfer writes a 4 KiB chunk into the chip's SRAM.
/// The first such chunk to a real RK3576 took longer than a second. The deadline is
/// ten seconds for that reason. Both USB transports read this one constant. It
/// costs time only on a device that has already stopped answering, so it errs long.
pub const CONTROL_DEADLINE: Duration = Duration::from_secs(10);

/// The default baud rate for a serial line.
///
/// It is the JH7110 recovery UART's rate. A board's console runs at whatever rate
/// its build sets, and an RK3576's console runs at 1500000. Both implementations
/// of [`Serial`] take a rate, and the console flow asks for one.
///
/// Both implementations read this one constant, so the browser and the native
/// build open a line at the same default rate.
pub const DEFAULT_BAUD: u32 = 115_200;

/// A USB control transfer: the SETUP packet, and the data that goes with it.
///
/// `request_type` is the raw `bmRequestType` byte, which keeps the seam
/// vendor-neutral. The caller passes the byte a vendor's protocol reference gives,
/// and the transport decodes it.
#[derive(Debug, Clone)]
pub enum Control<'a> {
    /// A device-to-host transfer, reading up to `length` bytes.
    In {
        /// The `bmRequestType` field.
        request_type: u8,
        /// The `bRequest` field.
        request: u8,
        /// The `wValue` field.
        value: u16,
        /// The `wIndex` field.
        index: u16,
        /// The `wLength` field: how many bytes to read.
        length: u16,
    },
    /// A host-to-device transfer, sending `data`.
    Out {
        /// The `bmRequestType` field.
        request_type: u8,
        /// The `bRequest` field.
        request: u8,
        /// The `wValue` field.
        value: u16,
        /// The `wIndex` field.
        index: u16,
        /// The bytes to send.
        data: &'a [u8],
    },
}

/// An async link to a device in a boot or recovery state.
///
/// A device in a boot state exposes exactly one bulk pipe pair. So the transport
/// owns its bulk endpoints, finding them as it opens the device, rather than taking
/// an endpoint address on every call. That matches the shape of every backend in
/// the set: rockusb and Ingenic stage2 each use one pair, and DFU uses control
/// transfers alone.
pub trait Transport {
    /// The serial line on the same platform as this transport.
    ///
    /// A [`FlashAgent`](crate::agent::FlashAgent) is generic over its transport,
    /// and the transport type names the platform it runs on. Most backends speak
    /// USB, and one types at a bootloader prompt over a serial line. That backend's
    /// line is `T::Line`. The native serial transport goes with the native USB one,
    /// Web Serial with WebUSB, and the scripted serial with the scripted transport.
    type Line: Serial;

    /// The network on the same platform as this transport.
    ///
    /// A board with a network port can take a window into its RAM over the network.
    /// The backend that types at a bootloader prompt uses that, and its network is
    /// `T::Net`. The native one is UDP over std's sockets. A browser has none, so a
    /// tab's is [`NoNetwork`], which has no value: a tab's agent uses its console by
    /// its type.
    type Net: Datagram;

    /// Issue a control transfer, waiting up to [`CONTROL_DEADLINE`].
    ///
    /// Returns the data-phase bytes for an [`In`](Control::In) transfer, and no
    /// bytes for an [`Out`](Control::Out).
    ///
    /// It is [`control_within`](Self::control_within) at the seam's one control
    /// deadline.
    async fn control(&mut self, req: Control<'_>) -> Result<Vec<u8>> {
        self.control_within(req, CONTROL_DEADLINE).await
    }

    /// Issue a control transfer, waiting up to `deadline`.
    ///
    /// It is [`control`](Self::control) with a deadline the caller names. It exists
    /// for a request a device answers only once slow work is done. A DFU loader
    /// with a full buffer writes it to flash before it takes the next block. It
    /// holds the request off while it does.
    ///
    /// The wait is one transfer, for the reason
    /// [`read_bulk_within`](Self::read_bulk_within) gives.
    async fn control_within(&mut self, req: Control<'_>, deadline: Duration) -> Result<Vec<u8>>;

    /// Write `data` to the bulk OUT endpoint.
    async fn write_bulk(&mut self, data: &[u8]) -> Result<()>;

    /// Read up to `len` bytes from the bulk IN endpoint, waiting up to
    /// [`BULK_DEADLINE`].
    ///
    /// The device ends a transfer early by sending a short packet. A reply shorter
    /// than `len` is therefore normal, and the caller checks the length it got. A
    /// reply longer than `len` means the device and the host are desynchronized.
    /// An implementation reports it as an error rather than trimming the surplus.
    ///
    /// It is [`read_bulk_within`](Self::read_bulk_within) at the seam's one
    /// deadline.
    async fn read_bulk(&mut self, len: usize) -> Result<Vec<u8>> {
        self.read_bulk_within(len, BULK_DEADLINE).await
    }

    /// Read up to `len` bytes from the bulk IN endpoint, waiting up to `deadline`.
    ///
    /// It is [`read_bulk`](Self::read_bulk) with a deadline the caller names. It
    /// exists for a reply a device sends only once slow work is done. A fastboot
    /// `flash:` answers once the partition is written, and an unlock answers once
    /// a person has confirmed it on the phone. Both can take minutes.
    ///
    /// The wait is one transfer, not a retry of a shorter one. A browser cannot
    /// take back a transfer it has stopped waiting for. In a tab, a reply that
    /// arrives after a timed-out read is lost to the abandoned transfer. A longer
    /// wait has to be asked for up front.
    async fn read_bulk_within(&mut self, len: usize, deadline: Duration) -> Result<Vec<u8>>;

    /// The serial-number string of the device this transport is open on, where
    /// it presents one, as [`DeviceInfo::serial`](crate::discovery::DeviceInfo::serial)
    /// holds it.
    ///
    /// It is how a driver names the device it is talking to when the protocol
    /// itself carries no name. ADB is one: adbd leaves its banner's serial field
    /// empty, and a phone's serial number reaches the host in this string. Every
    /// implementation answers for itself, and a wrapper answers for the device it
    /// wraps.
    fn serial_number(&self) -> Option<&str>;

    /// Select an alt-setting on an interface, so the next transfer addresses
    /// what that alt-setting names.
    ///
    /// The request is a standard `SET_INTERFACE`, and the default body sends
    /// exactly that request. A transport that owns its wire, such as the native
    /// one, implements nothing here.
    ///
    /// WebUSB overrides it, because a browser does not let a host issue that
    /// request directly. The browser tracks which alt-setting an interface is on,
    /// and offers `selectAlternateInterface()` for changing it. A raw request sent
    /// without the browser's knowledge would leave the browser's record of the
    /// device disagreeing with the device.
    ///
    /// The only caller is the DFU agent, whose alt-settings are its partitions.
    /// DFU addresses a region by selecting its alt-setting, so this call aims each
    /// read and write. It is a [`Transport`] method rather than part of that agent,
    /// because the transport decides which request reaches the device.
    async fn select_alt_setting(&mut self, interface: u16, alt: u8) -> Result<()> {
        self.control(Control::Out {
            request_type: SET_INTERFACE_REQUEST_TYPE,
            request: SET_INTERFACE_REQUEST,
            value: u16::from(alt),
            index: interface,
            data: &[],
        })
        .await?;
        Ok(())
    }
}

/// A borrowed device is a device.
///
/// A driver that owns its transport by value, such as
/// [`Fastboot`](crate::fastboot::Fastboot), can then run over a transport another
/// layer holds and keeps. A front-end's wire log holds the tapped transport this
/// way, and hands the driver a borrow of it.
impl<T: Transport + ?Sized> Transport for &mut T {
    type Line = T::Line;
    type Net = T::Net;

    async fn control(&mut self, req: Control<'_>) -> Result<Vec<u8>> {
        (**self).control(req).await
    }

    async fn control_within(&mut self, req: Control<'_>, deadline: Duration) -> Result<Vec<u8>> {
        (**self).control_within(req, deadline).await
    }

    async fn write_bulk(&mut self, data: &[u8]) -> Result<()> {
        (**self).write_bulk(data).await
    }

    async fn read_bulk(&mut self, len: usize) -> Result<Vec<u8>> {
        (**self).read_bulk(len).await
    }

    async fn read_bulk_within(&mut self, len: usize, deadline: Duration) -> Result<Vec<u8>> {
        (**self).read_bulk_within(len, deadline).await
    }

    fn serial_number(&self) -> Option<&str> {
        (**self).serial_number()
    }

    async fn select_alt_setting(&mut self, interface: u16, alt: u8) -> Result<()> {
        (**self).select_alt_setting(interface, alt).await
    }
}

/// The `bmRequestType` of a standard `SET_INTERFACE`: host-to-device, standard
/// type, interface recipient.
const SET_INTERFACE_REQUEST_TYPE: u8 = 0x01;

/// The `bRequest` of a standard `SET_INTERFACE`.
const SET_INTERFACE_REQUEST: u8 = 0x0b;

/// Whether a bulk write of `len` bytes needs a zero-length packet after it, so the
/// device can see where the write ends.
///
/// A USB device knows a transfer has ended when a packet arrives shorter than the
/// endpoint's maximum packet size. A write whose length is a whole multiple of that
/// size ends on a full packet, and only a zero-length packet after it marks the
/// end. ADB needs the mark **\[DOC\]**: AOSP's Linux host adds one (`zero_mask` in
/// `client/usb_linux.cpp`), and so does Tango in a browser **\[COMMUNITY\]**. The
/// transports add it on an interface opened for ADB. Fastboot's data phase carries
/// its own length, and its devices ignore a zero-length packet **\[DOC\]**, so a
/// fastboot interface is opened without one.
pub(crate) fn needs_zero_length_packet(len: usize, max_packet_size: usize) -> bool {
    len != 0 && max_packet_size != 0 && len.is_multiple_of(max_packet_size)
}

/// A DFU gadget opened for the flash path: the claimed transport, and what only
/// the descriptors carry.
///
/// A DFU [`FlashAgent`](crate::agent::FlashAgent) needs more than a transport,
/// because DFU addresses named alt-settings rather than a device-wide LBA. It has
/// to know three things:
///
/// - The DFU [`interface`](DfuOpen::interface) it drives
/// - The [`functional`](DfuOpen::functional) descriptor's transfer size, which
///   caps a block
/// - The [`alts`](DfuOpen::alts), which are the board's partitions
///
/// Each build's `open_dfu` reads all three and returns them together, so the
/// caller has everything a [`DfuAgent`](crate::agent::DfuAgent) needs.
///
/// The type is generic over the transport, and both builds return it. The two
/// builds reach the same three facts by different routes. Natively, nusb parses
/// the configuration, and every descriptor is available. In a browser tab, the
/// interface and its alt-settings are browser objects. The browser does not expose
/// the functional descriptor, so it is read as bytes with a standard
/// `GET_DESCRIPTOR`. The three facts are the same either way.
pub struct DfuOpen<T> {
    /// The claimed transport, driving DFU control transfers on endpoint 0.
    pub transport: T,
    /// The DFU interface number, carried as `wIndex` on every DFU request.
    pub interface: u16,
    /// The device's DFU functional descriptor: the transfer size that caps a
    /// block, and the capability bits that decide what a write can promise.
    ///
    /// It is carried whole, because [`DfuAgent`](crate::agent::DfuAgent) needs
    /// `bitCanDnload` and `bitManifestTolerant` as well as the transfer size.
    pub functional: crate::codec::dfu::Functional,
    /// The alt-settings the DFU interface exposes, which are the board's partitions.
    pub alts: Vec<crate::codec::dfu_alt::AltSetting>,
}

/// One of the two control lines a host drives on a serial port.
///
/// A port has two output lines beside its data. A terminal program raises and drops
/// them by hand, and some boards are wired to them. Most ESP32 and Arduino-style
/// boards reset when DTR and RTS move. **\[COMMUNITY\]**
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Data Terminal Ready.
    Dtr,
    /// Request To Send.
    Rts,
}

impl std::fmt::Display for Signal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Signal::Dtr => "DTR",
            Signal::Rts => "RTS",
        })
    }
}

/// A raw byte stream to a device over a serial line.
///
/// This is the second transport seam, alongside [`Transport`]. It is async for
/// the same reason [`Transport`] is: the browser's Web Serial is async-only.
///
/// A serial line is not framed. It has no packets and no endpoints, only bytes in
/// order. This seam therefore moves bytes two ways: read some bytes, and write all
/// of some bytes. It also changes the line's rate, because some far ends change
/// theirs partway through a session. The framing an XMODEM transfer needs is
/// implemented by the [`codec::xmodem`](crate::codec::xmodem) block layout and the
/// [`recovery`](crate::recovery) sender that drives it over this seam.
///
/// It also drives the line's two control lines and its break, which a person at a
/// terminal reaches for. No driver in core sends either on its own.
pub trait Serial {
    /// Read up to `buf.len()` bytes, returning how many arrived within
    /// [`READ_DEADLINE`].
    ///
    /// A serial read is not framed, so a short read is normal and carries no
    /// meaning of its own. The caller reads again for more. A read that receives
    /// nothing before the deadline returns [`Timeout`](crate::Error::Timeout), not
    /// zero bytes. A wait on a wedged device therefore ends rather than hanging,
    /// and a caller in a read loop does not spin on empty reads. A line that has
    /// gone, such as an adapter that was unplugged, returns
    /// [`Disconnected`](crate::Error::Disconnected) at once in either
    /// implementation. A write to it does too.
    ///
    /// It is [`read_within`](Self::read_within) at the seam's one deadline.
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.read_within(buf, READ_DEADLINE).await
    }

    /// Read up to `buf.len()` bytes, returning how many arrived within `deadline`.
    ///
    /// It is [`read`](Self::read) with a deadline the caller names. It exists for a
    /// far end that answers at once or not at all, and that listens only briefly. A
    /// MediaTek BootROM listens for its handshake for a fraction of a second after
    /// power-on. The host probes it every few tens of milliseconds, and a one-second
    /// read would miss the window. Every other wait uses [`read`](Self::read).
    ///
    /// A read that receives nothing before `deadline` returns
    /// [`Timeout`](crate::Error::Timeout), as [`read`](Self::read) does. Bytes that
    /// arrive after it are not lost: the next read returns them.
    async fn read_within(&mut self, buf: &mut [u8], deadline: Duration) -> Result<usize>;

    /// Write all of `data` to the line.
    async fn write_all(&mut self, data: &[u8]) -> Result<()>;

    /// Change the line's baud rate, keeping the line open.
    ///
    /// Everything already written goes out at the old rate first. The far end
    /// changes its own rate by agreement, so a caller switches at the point its
    /// protocol names. That point comes after the far end has acknowledged the
    /// command that switches it, and before anything is sent at the new rate. A
    /// MediaTek BootROM loads its second stage at one rate, and that stage loads
    /// the next at another. U-Boot's `loady` switches partway through a session
    /// the same way.
    ///
    /// Bytes the far end sends while the rate changes are not promised to arrive,
    /// so a caller switches while the line is quiet.
    async fn set_baud(&mut self, baud: u32) -> Result<()>;

    /// Raise or drop one of the line's control lines.
    ///
    /// Neither line can be read back, so the caller keeps what it last set. Opening
    /// a port on Linux and macOS raises both. **\[COMMUNITY\]**
    async fn set_signal(&mut self, signal: Signal, asserted: bool) -> Result<()>;

    /// Hold the line in break for `hold`, then release it.
    ///
    /// A break is the data line held low for longer than a character takes. Some
    /// consoles read it as a request: a Linux console takes it as the start of a
    /// SysRq key. The hold is the transport's to time, because a browser's timer is
    /// a promise.
    async fn send_break(&mut self, hold: Duration) -> Result<()>;

    /// The line's rate in baud, where the transport knows it.
    ///
    /// A sender times its waits from it. `write_all` returns once the bytes are
    /// handed to the operating system, not once they are on the wire. A 1 KB block
    /// takes over a second to cross a 9600-baud line. A wait for its answer that
    /// started at the return would end before the block arrived. A transport that
    /// cannot say answers `None`, and no time is added.
    fn baud(&self) -> Option<u32> {
        None
    }
}

/// A borrowed line is a line.
///
/// A driver that owns its line by value, such as [`UBoot`](crate::uboot::UBoot),
/// can then run over a line another driver holds and keeps. The StarFive RAM boot
/// hands its line to the U-Boot driver this way, to stop the autoboot of the U-Boot
/// it has just sent.
impl<S: Serial + ?Sized> Serial for &mut S {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        (**self).read(buf).await
    }

    async fn read_within(&mut self, buf: &mut [u8], deadline: Duration) -> Result<usize> {
        (**self).read_within(buf, deadline).await
    }

    async fn write_all(&mut self, data: &[u8]) -> Result<()> {
        (**self).write_all(data).await
    }

    async fn set_baud(&mut self, baud: u32) -> Result<()> {
        (**self).set_baud(baud).await
    }

    async fn set_signal(&mut self, signal: Signal, asserted: bool) -> Result<()> {
        (**self).set_signal(signal, asserted).await
    }

    async fn send_break(&mut self, hold: Duration) -> Result<()> {
        (**self).send_break(hold).await
    }

    fn baud(&self) -> Option<u32> {
        (**self).baud()
    }
}

/// A network that binds datagram sockets: the seam TFTP crosses.
///
/// It is async, as every seam is, though the native implementation blocks the
/// thread it is driven on, as the native serial transport does. TFTP opens a socket for each
/// transfer, so the seam binds as well as sends. A server's listener only
/// receives, and every reply goes out from a socket of its own.
///
/// It binds at the address the caller names. Port 0 lets the system choose one,
/// and [`DatagramSocket::local_addr`] reports which.
pub trait Datagram {
    /// A socket this network binds.
    type Socket: DatagramSocket;

    /// Bind a socket to `local`.
    ///
    /// The refusals are values a caller can act on:
    ///
    /// - [`Error::PrivilegedPort`](crate::Error::PrivilegedPort) for a port this
    ///   program lacks the privilege to bind
    /// - [`Error::AddressMissing`](crate::Error::AddressMissing) for an address this
    ///   machine does not carry
    /// - [`Error::PortInUse`](crate::Error::PortInUse) for a port another program holds
    async fn bind(&mut self, local: SocketAddr) -> Result<Self::Socket>;
}

/// One bound datagram socket.
///
/// A send takes a whole datagram, and a receive returns one, with its source.
/// **Every receive reports the source**, and a caller compares it. A connected
/// socket drops datagrams from other addresses from then on. One that arrived
/// before [`connect`](Self::connect) is still delivered after it, as measured on
/// Linux.
///
/// [`Error::NotListening`](crate::Error::NotListening) says the far end's host reported
/// the port closed. On Linux, only a connected socket reports one, once, on its next
/// call. A send that reports it did not transmit, so a caller that retries sends again.
/// The socket stays usable. When the next call is a receive and a datagram is already
/// waiting, the error comes first and the datagram after it.
pub trait DatagramSocket {
    /// Send `datagram` to `peer`.
    async fn send_to(&mut self, datagram: &[u8], peer: SocketAddr) -> Result<()>;

    /// Send `datagram` to the peer [`connect`](Self::connect) named.
    ///
    /// A socket that is not connected returns
    /// [`Error::InvalidRequest`](crate::Error::InvalidRequest).
    async fn send(&mut self, datagram: &[u8]) -> Result<()>;

    /// Receive one datagram into `buf` within `deadline`, and return its length and
    /// its source.
    ///
    /// A datagram larger than `buf` is cut short. A receive that gets nothing before
    /// the deadline returns [`Error::Timeout`](crate::Error::Timeout). A zero-length
    /// datagram is a datagram, and returns a length of 0.
    async fn recv_from_within(
        &mut self,
        buf: &mut [u8],
        deadline: Duration,
    ) -> Result<(usize, SocketAddr)>;

    /// Send to and hear from `peer` alone, from now on.
    ///
    /// It sends nothing. On a socket bound to an unspecified address, the system
    /// picks the local address that faces `peer`, and
    /// [`local_addr`](Self::local_addr) reports it afterward. A peer the system has
    /// no route to is [`Error::NoRoute`](crate::Error::NoRoute).
    async fn connect(&mut self, peer: SocketAddr) -> Result<()>;

    /// The address this socket is bound to.
    fn local_addr(&self) -> Result<SocketAddr>;
}

/// The network of a platform that has none.
///
/// A browser has no UDP, so a tab's [`Transport::Net`] is this. It has no value,
/// so nothing holding one can be made. Code that would use a network is
/// unreachable by its type, rather than refused at run time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoNetwork {}

impl Datagram for NoNetwork {
    type Socket = NoNetwork;

    async fn bind(&mut self, _local: SocketAddr) -> Result<NoNetwork> {
        match *self {}
    }
}

impl DatagramSocket for NoNetwork {
    async fn send_to(&mut self, _datagram: &[u8], _peer: SocketAddr) -> Result<()> {
        match *self {}
    }

    async fn send(&mut self, _datagram: &[u8]) -> Result<()> {
        match *self {}
    }

    async fn recv_from_within(
        &mut self,
        _buf: &mut [u8],
        _deadline: Duration,
    ) -> Result<(usize, SocketAddr)> {
        match *self {}
    }

    async fn connect(&mut self, _peer: SocketAddr) -> Result<()> {
        match *self {}
    }

    fn local_addr(&self) -> Result<SocketAddr> {
        match *self {}
    }
}

/// The error a refused bind is, by what the system said.
///
/// The native seam and the scripted one both read a refusal here, so a test that
/// scripts a refusal sees what the system's refusal raises.
#[cfg(any(not(target_arch = "wasm32"), test, feature = "testing"))]
fn bind_refusal(kind: std::io::ErrorKind, detail: &str, local: SocketAddr) -> crate::Error {
    match kind {
        std::io::ErrorKind::PermissionDenied => crate::Error::PrivilegedPort(local),
        std::io::ErrorKind::AddrNotAvailable => crate::Error::AddressMissing(local.ip()),
        std::io::ErrorKind::AddrInUse => crate::Error::PortInUse(local),
        _ => crate::Error::Transport(format!("cannot bind a UDP socket to {local}: {detail}")),
    }
}

/// The error a failed send or receive is, by what the system said. `peer` is the
/// socket's peer, or where its last datagram went.
#[cfg(not(target_arch = "wasm32"))]
fn datagram_error(
    kind: std::io::ErrorKind,
    detail: &str,
    peer: Option<SocketAddr>,
) -> crate::Error {
    let peer = peer.unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0)));
    match kind {
        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::ConnectionReset => {
            crate::Error::NotListening(peer)
        }
        std::io::ErrorKind::HostUnreachable | std::io::ErrorKind::NetworkUnreachable => {
            crate::Error::NoRoute(peer.ip())
        }
        _ => crate::Error::Transport(format!("a UDP datagram to or from {peer} failed: {detail}")),
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod testing {
    //! A transport that replays a scripted conversation, so the backends and verbs
    //! that consume it are tested with no hardware attached.
    //!
    //! It is public behind the `testing` feature, which is off in every shipped
    //! build. The GUI enables it to pin its job lifecycle: a job that runs to
    //! completion, one canceled mid-window, and an agent that becomes
    //! desynchronized. The GUI is another crate, so a `cfg(test)` module is not
    //! visible to it.

    use super::{Control, Datagram, DatagramSocket, Serial, Signal, Transport, bind_refusal};
    use crate::{Error, Result};
    use std::collections::VecDeque;
    use std::io;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::Duration;

    /// One turn of a scripted conversation.
    #[derive(Debug, Clone)]
    pub enum Step {
        /// The host is expected to write exactly these bytes.
        ExpectWrite(Vec<u8>),
        /// The host is expected to issue a control-OUT transfer with exactly
        /// this SETUP and data.
        ///
        /// The maskrom download-boot uploads a loader this way. Pinning the SETUP
        /// fields pins the wire format of that upload, as
        /// [`ExpectWrite`](Step::ExpectWrite) does for the bulk path.
        ExpectControlOut {
            /// The `bmRequestType` field.
            request_type: u8,
            /// The `bRequest` field.
            request: u8,
            /// The `wValue` field.
            value: u16,
            /// The `wIndex` field.
            index: u16,
            /// The data the host is expected to send.
            data: Vec<u8>,
        },
        /// The host is expected to issue a control-IN transfer with exactly this
        /// SETUP, and the device answers it with `reply`.
        ///
        /// It is the counterpart of [`ExpectControlOut`](Step::ExpectControlOut)
        /// for the IN direction. It models the reads a backend makes through a
        /// control transfer rather than a bulk pipe. They are the Ingenic boot
        /// ROM's `VR_GET_CPU_INFO`, and DFU's `GETSTATUS` and `UPLOAD`. Pinning the
        /// SETUP fields pins the wire format of each read in the same way, and
        /// `reply` stands in for the bytes the device returns.
        ExpectControlIn {
            /// The `bmRequestType` field.
            request_type: u8,
            /// The `bRequest` field.
            request: u8,
            /// The `wValue` field.
            value: u16,
            /// The `wIndex` field.
            index: u16,
            /// The `wLength` field: how many bytes the host asked to read.
            length: u16,
            /// The bytes the device answers with.
            ///
            /// A control-IN cannot return more than `length` bytes. A script that
            /// offers more is malformed, and the transport panics rather than
            /// model a device that cannot exist.
            reply: Vec<u8>,
        },
        /// The device answers a read with these bytes.
        Reply(Vec<u8>),
        /// The device stalls the next control-OUT, as a BootROM that refuses a
        /// download chunk outright does.
        ///
        /// It models the failure the maskrom download meets on a section the ROM
        /// does not accept. A test can then pin the upload driver's report of
        /// where it stopped, without a board.
        StallControlOut,
        /// The device stalls the next control-IN, as a DFU loader does when it is
        /// asked for a block its counter does not expect.
        StallControlIn,
        /// The device stalls the next bulk read, as a mass-storage device does to
        /// refuse a data phase it will not send.
        ///
        /// The real transports clear the halt and report
        /// [`Error::Stalled`](crate::Error::Stalled). Bulk-only transport then
        /// sends the command's status all the same, which the script supplies as
        /// the next step.
        StallBulkIn,
        /// The device stalls the next bulk write, refusing a data phase it will not
        /// take. The bytes the host offered are not checked.
        StallBulkOut,
        /// The next transfer waits out its deadline and receives nothing, as on a
        /// wedged device.
        ///
        /// It applies to a control transfer or a bulk transfer, in either direction.
        /// It is the counterpart of [`SerialStep::Timeout`](SerialStep::Timeout) for
        /// the USB path. Real transports report this as
        /// [`Error::Timeout`](crate::Error::Timeout), which leaves an agent
        /// desynchronized. A layer that consumes the transport can then be tested
        /// against that state without a board.
        Timeout,
        /// The device fails the next control transfer or bulk read, as a device
        /// that has dropped off the bus does.
        ///
        /// The transport reports it as
        /// [`Error::Disconnected`](crate::Error::Disconnected). A bulk write that
        /// meets this step panics, as it does at any step but
        /// [`ExpectWrite`](Step::ExpectWrite) or [`Timeout`](Step::Timeout).
        Disconnect,
    }

    /// A [`Transport`] that asserts what is written to it and replays scripted
    /// device answers.
    ///
    /// It asserts the exact bytes of every CBW, so a test written against it pins
    /// the wire format as well as the control flow.
    ///
    /// **A script has to be played to its end.** Dropping one with steps left panics,
    /// so a test whose code stopped early, or sent nothing at all, fails whether or
    /// not it calls [`assert_drained`](Self::assert_drained). A test of code that is
    /// meant to stop early says so with [`may_stop_early`](Self::may_stop_early).
    pub struct ScriptedTransport {
        steps: VecDeque<Step>,
        control_deadlines: Vec<Duration>,
        may_stop_early: bool,
        serial: Option<String>,
    }

    impl Drop for ScriptedTransport {
        fn drop(&mut self) {
            // A test already failing says why itself, and a second panic aborts.
            if !self.may_stop_early && !std::thread::panicking() {
                self.assert_drained();
            }
        }
    }

    impl ScriptedTransport {
        /// Create a transport that plays out `steps` in order.
        pub fn new(steps: Vec<Step>) -> Self {
            Self {
                steps: steps.into(),
                control_deadlines: Vec::new(),
                may_stop_early: false,
                serial: None,
            }
        }

        /// Let this script be dropped with steps left, for a test of code that stops
        /// partway through what a device would go on to say.
        pub fn may_stop_early(mut self) -> Self {
            self.may_stop_early = true;
            self
        }

        /// Present `serial` as the device's serial-number string, which
        /// [`Transport::serial_number`] reports. A script presents none until
        /// given one.
        pub fn with_serial(mut self, serial: &str) -> Self {
            self.serial = Some(serial.to_string());
            self
        }

        /// The deadline each control transfer was given, in the order they were
        /// issued, so a test can pin how long a driver chose to wait.
        pub fn control_deadlines(&self) -> &[Duration] {
            &self.control_deadlines
        }

        /// Panics unless every scripted step was used.
        pub fn assert_drained(&self) {
            assert!(
                self.steps.is_empty(),
                "{} scripted steps were never reached: {:?}",
                self.steps.len(),
                self.steps
            );
        }

        fn next_step(&mut self) -> Step {
            self.steps
                .pop_front()
                .expect("the code under test ran more transfers than the script has steps")
        }
    }

    impl Transport for ScriptedTransport {
        type Line = ScriptedSerial;
        type Net = ScriptedNetwork;

        fn serial_number(&self) -> Option<&str> {
            self.serial.as_deref()
        }

        async fn control_within(
            &mut self,
            req: Control<'_>,
            deadline: Duration,
        ) -> Result<Vec<u8>> {
            self.control_deadlines.push(deadline);
            match req {
                Control::Out {
                    request_type,
                    request,
                    value,
                    index,
                    data,
                } => match self.next_step() {
                    Step::ExpectControlOut {
                        request_type: er,
                        request: erq,
                        value: ev,
                        index: ei,
                        data: ed,
                    } => {
                        assert_eq!(
                            (request_type, request, value, index),
                            (er, erq, ev, ei),
                            "the host issued a control-OUT with a SETUP the script did not expect"
                        );
                        assert_eq!(
                            data,
                            &ed[..],
                            "the host sent control-OUT bytes the script did not expect"
                        );
                        Ok(Vec::new())
                    }
                    // A stall the same shape the real transports raise it, so a
                    // test sees what hardware would send.
                    Step::StallControlOut => Err(Error::Stalled {
                        what: "control OUT",
                    }),
                    // A device that leaves the bus as it acknowledges the
                    // command, which is what an Ingenic board does on the
                    // `VR_PROGRAM_START2` jump into U-Boot -- the same shape the
                    // rockusb reset raises, so the bootstrap driver's tolerance
                    // of it can be pinned without a board.
                    Step::Disconnect => Err(Error::Disconnected),
                    // A control OUT that waits out its deadline with no answer,
                    // the counterpart of the bulk-path timeout for the DFU write,
                    // whose blocks go out as control transfers.
                    Step::Timeout => Err(Error::Timeout {
                        what: "control OUT",
                        waited: deadline,
                    }),
                    other => {
                        panic!("the host issued a control-OUT when the script expected {other:?}")
                    }
                },
                Control::In {
                    request_type,
                    request,
                    value,
                    index,
                    length,
                } => match self.next_step() {
                    Step::ExpectControlIn {
                        request_type: er,
                        request: erq,
                        value: ev,
                        index: ei,
                        length: el,
                        reply,
                    } => {
                        assert_eq!(
                            (request_type, request, value, index, length),
                            (er, erq, ev, ei, el),
                            "the host issued a control-IN with a SETUP the script did not expect"
                        );
                        assert!(
                            reply.len() <= length as usize,
                            "a control-IN reply cannot exceed the {length} bytes it asked for; the \
                             script offered {}",
                            reply.len()
                        );
                        Ok(reply)
                    }
                    // A control IN that waits out its deadline, or a device that
                    // drops off the bus mid-read: the DFU status poll reads through
                    // control IN, so both are how that poll can tear -- and both
                    // leave a DFU agent desynchronized, which is what lets that be
                    // pinned without a board.
                    Step::Timeout => Err(Error::Timeout {
                        what: "control IN",
                        waited: deadline,
                    }),
                    Step::StallControlIn => Err(Error::Stalled { what: "control IN" }),
                    Step::Disconnect => Err(Error::Disconnected),
                    other => {
                        panic!("the host issued a control-IN when the script expected {other:?}")
                    }
                },
            }
        }

        async fn write_bulk(&mut self, data: &[u8]) -> Result<()> {
            match self.next_step() {
                Step::ExpectWrite(expected) => {
                    assert_eq!(
                        data, expected,
                        "the host wrote bytes the script did not expect"
                    );
                    Ok(())
                }
                Step::Timeout => Err(Error::Timeout {
                    what: "bulk OUT",
                    waited: std::time::Duration::from_secs(10),
                }),
                Step::StallBulkOut => Err(Error::Stalled { what: "bulk OUT" }),
                other => panic!("the host wrote when the script expected {other:?}"),
            }
        }

        async fn read_bulk_within(&mut self, len: usize, deadline: Duration) -> Result<Vec<u8>> {
            match self.next_step() {
                Step::Reply(bytes) => {
                    // The real transport reports a device that answers with more
                    // than was asked for rather than trimming the surplus away,
                    // so the mock holds itself to the same contract. A script that
                    // over-answers is modeling a desynchronized device, and the
                    // code under test must see it as one.
                    if bytes.len() > len {
                        return Err(Error::Protocol(format!(
                            "bulk IN answered a {len}-byte request with {} bytes. The device and \
                             the host are no longer synchronized",
                            bytes.len()
                        )));
                    }
                    Ok(bytes)
                }
                // The deadline the read was given, so a test can pin how long a
                // driver chose to wait for a slow reply.
                Step::Timeout => Err(Error::Timeout {
                    what: "bulk IN",
                    waited: deadline,
                }),
                Step::StallBulkIn => Err(Error::Stalled { what: "bulk IN" }),
                Step::Disconnect => Err(Error::Disconnected),
                other => panic!("the host read when the script expected {other:?}"),
            }
        }
    }

    /// One turn of a scripted serial conversation.
    ///
    /// It is the serial counterpart of [`Step`]. A serial line has no framing, so
    /// the device's turns are bytes made available to read, not framed replies. An
    /// [`Rx`](SerialStep::Rx) is drained across as many reads as the code under
    /// test makes. This models the `C` storm (many bytes read a bufferful at a
    /// time) and a short read (fewer bytes than were asked for).
    #[derive(Debug, Clone)]
    pub enum SerialStep {
        /// Bytes the device puts on the line, such as the `C` storm, a `NAK`
        /// burst, or the recovery agent's menu text.
        ///
        /// They are consumed across reads. A `read` takes up to the buffer's
        /// length and leaves the rest for the next one.
        Rx(Vec<u8>),
        /// The host is expected to write exactly these bytes in one `write_all`.
        ///
        /// The step asserts the exact bytes, so a test pins the wire format, as
        /// [`ExpectWrite`](Step::ExpectWrite) pins a CBW. Here the format is a
        /// whole XMODEM block, header and CRC included.
        ExpectTx(Vec<u8>),
        /// The next read waits out its deadline and receives nothing.
        ///
        /// This models a board that is strapped but not yet streaming, with the
        /// line quiet for a moment before the `C` storm begins. A sender must wait
        /// through that, rather than treat it as a failure.
        Timeout,
        /// The device drops off the line, and the next read fails with
        /// [`Error::Disconnected`](crate::Error::Disconnected).
        Disconnect,
        /// The host is expected to change the line's rate to exactly this.
        ///
        /// The step sits in the script where the switch belongs. That place is after
        /// the far end's answer at the old rate, and before the first byte at the
        /// new one. A switch made early, late, or to another rate fails the test.
        SetBaud(u32),
        /// The host is expected to set this control line to this state.
        Signal(Signal, bool),
        /// The host is expected to hold the line in break for this long.
        Break(Duration),
    }

    /// A [`Serial`] that asserts what is written to it and replays scripted bytes
    /// for the host to read.
    ///
    /// It is the serial counterpart of [`ScriptedTransport`]. It pins the whole
    /// StarFive recovery sequence against a modeled ROM with no board, as
    /// [`ScriptedTransport`] models a rockusb device. The sequence covers the `C`
    /// handshake and per-block `ACK`, a scripted `NAK` burst, and the agent's menu
    /// prompts.
    ///
    /// It can also drive a [`FarEnd`] in place of a script. A far end answers what
    /// it is sent, where a script of every byte would be too long to write.
    ///
    /// A script has to be played to its end, as [`ScriptedTransport`]'s does. One
    /// dropped with steps left panics, unless it
    /// [`may_stop_early`](Self::may_stop_early).
    pub struct ScriptedSerial {
        steps: VecDeque<SerialStep>,
        far_end: Option<Box<dyn FarEnd>>,
        may_stop_early: bool,
    }

    impl Drop for ScriptedSerial {
        fn drop(&mut self) {
            if !self.may_stop_early && !std::thread::panicking() {
                self.assert_drained();
            }
        }
    }

    /// A far end that answers what it is sent, in place of a script.
    ///
    /// A [`ScriptedSerial`] made with [`ScriptedSerial::far_end`] hands it every
    /// read and write, and asserts nothing itself. A simulated board is one:
    /// [`EcntBoard`](crate::uboot::agent::testing::EcntBoard) is the stock loader of
    /// a Gemtek W1700K, which answers commands, holds RAM and flash, and receives
    /// YMODEM.
    pub trait FarEnd: Send {
        /// Fill `buf` with what the far end has said since the last read. A far end
        /// with nothing to say returns [`Timeout`](crate::Error::Timeout), as a
        /// quiet line does.
        fn read(&mut self, buf: &mut [u8]) -> Result<usize>;

        /// Take what the host wrote.
        fn write(&mut self, data: &[u8]);
    }

    /// A line typed at a prompt that echoes it: the text, its echo, and the carriage
    /// return that follows only once the echo matched.
    ///
    /// It is the exchange [`UBoot`](crate::uboot::UBoot) makes for every command,
    /// so a script that presses Enter before the echo fails against it. What the
    /// far end prints once Enter is pressed follows, as the script's next step.
    pub fn typed_line(command: &str) -> Vec<SerialStep> {
        vec![
            SerialStep::ExpectTx(command.as_bytes().to_vec()),
            SerialStep::Rx(command.as_bytes().to_vec()),
            SerialStep::ExpectTx(b"\r".to_vec()),
        ]
    }

    impl ScriptedSerial {
        /// Create a serial that plays out `steps` in order.
        pub fn new(steps: Vec<SerialStep>) -> Self {
            Self {
                steps: steps.into(),
                far_end: None,
                may_stop_early: false,
            }
        }

        /// Let this script be dropped with steps left. It is for a test of code that
        /// stops before the far end has said everything.
        pub fn may_stop_early(mut self) -> Self {
            self.may_stop_early = true;
            self
        }

        /// Create a serial whose far end answers for itself.
        ///
        /// Rate changes, control lines and breaks are accepted and change nothing.
        pub fn far_end(far_end: impl FarEnd + 'static) -> Self {
            Self {
                steps: VecDeque::new(),
                far_end: Some(Box::new(far_end)),
                may_stop_early: false,
            }
        }

        /// Panics unless every scripted step was used.
        ///
        /// A leftover [`Rx`](SerialStep::Rx) with bytes still in it counts as
        /// unreached: the code under test stopped reading before it consumed what
        /// the device offered.
        pub fn assert_drained(&self) {
            assert!(
                self.steps.is_empty(),
                "{} scripted serial steps were never reached: {:?}",
                self.steps.len(),
                self.steps
            );
        }
    }

    impl Serial for ScriptedSerial {
        /// A [`Timeout`](SerialStep::Timeout) step stands for whatever deadline the
        /// read was given, and reports that one. The script says what the far end
        /// does, and the deadline is the host's.
        ///
        /// A read shorter than [`READ_DEADLINE`] while the script waits for the host
        /// to act, or after its end, finds the line quiet: a far end waiting for the
        /// host's bytes sends none. That is a sender making sure the line is quiet
        /// before it goes on. A full read there is a host waiting for something the
        /// script says it must send first, and fails the test.
        async fn read_within(&mut self, buf: &mut [u8], deadline: Duration) -> Result<usize> {
            if let Some(far_end) = &mut self.far_end {
                return far_end.read(buf);
            }
            let host_is_due = !matches!(
                self.steps.front(),
                Some(SerialStep::Rx(_) | SerialStep::Timeout | SerialStep::Disconnect)
            );
            if host_is_due && deadline < super::READ_DEADLINE {
                return Err(Error::Timeout {
                    what: "serial read",
                    waited: deadline,
                });
            }
            match self.steps.front_mut() {
                Some(SerialStep::Rx(bytes)) => {
                    // A serial read takes up to the buffer's length. Draining the
                    // Rx across reads is what models the C storm and a short read:
                    // the front step shrinks until it is empty, then it is popped.
                    let n = buf.len().min(bytes.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    bytes.drain(..n);
                    if bytes.is_empty() {
                        self.steps.pop_front();
                    }
                    Ok(n)
                }
                Some(SerialStep::Timeout) => {
                    self.steps.pop_front();
                    Err(Error::Timeout {
                        what: "serial read",
                        waited: deadline,
                    })
                }
                Some(SerialStep::Disconnect) => {
                    self.steps.pop_front();
                    Err(Error::Disconnected)
                }
                Some(other) => {
                    panic!("the host read when the script expected {other:?}")
                }
                None => panic!("the code under test read past the end of the serial script"),
            }
        }

        async fn write_all(&mut self, data: &[u8]) -> Result<()> {
            if let Some(far_end) = &mut self.far_end {
                far_end.write(data);
                return Ok(());
            }
            match self.steps.pop_front() {
                Some(SerialStep::ExpectTx(expected)) => {
                    assert_eq!(
                        data,
                        &expected[..],
                        "the host wrote serial bytes the script did not expect"
                    );
                    Ok(())
                }
                Some(other) => panic!("the host wrote when the script expected {other:?}"),
                None => panic!("the code under test wrote past the end of the serial script"),
            }
        }

        async fn set_baud(&mut self, baud: u32) -> Result<()> {
            if self.far_end.is_some() {
                return Ok(());
            }
            match self.steps.pop_front() {
                Some(SerialStep::SetBaud(expected)) => {
                    assert_eq!(
                        baud, expected,
                        "the host changed the line to a rate the script did not expect"
                    );
                    Ok(())
                }
                Some(other) => {
                    panic!("the host changed the baud rate when the script expected {other:?}")
                }
                None => panic!(
                    "the code under test changed the baud rate past the end of the serial script"
                ),
            }
        }

        async fn set_signal(&mut self, signal: Signal, asserted: bool) -> Result<()> {
            if self.far_end.is_some() {
                return Ok(());
            }
            match self.steps.pop_front() {
                Some(SerialStep::Signal(expected, state)) => {
                    assert_eq!(
                        (signal, asserted),
                        (expected, state),
                        "the host set a control line the script did not expect"
                    );
                    Ok(())
                }
                Some(other) => panic!("the host set {signal} when the script expected {other:?}"),
                None => {
                    panic!("the code under test set {signal} past the end of the serial script")
                }
            }
        }

        async fn send_break(&mut self, hold: Duration) -> Result<()> {
            if self.far_end.is_some() {
                return Ok(());
            }
            match self.steps.pop_front() {
                Some(SerialStep::Break(expected)) => {
                    assert_eq!(
                        hold, expected,
                        "the host held a break the script did not expect"
                    );
                    Ok(())
                }
                Some(other) => panic!("the host sent a break when the script expected {other:?}"),
                None => {
                    panic!("the code under test sent a break past the end of the serial script")
                }
            }
        }
    }

    /// One turn of a scripted network.
    ///
    /// It is the datagram counterpart of [`SerialStep`]. Sockets are numbered in the
    /// order the code under test binds them, from 0. Each step names the socket it
    /// belongs to, and the steps run in one order across every socket. The code
    /// under test runs one task, so its calls come in one order too.
    #[derive(Debug, Clone)]
    pub enum NetStep {
        /// The host binds a socket at exactly `local`, and the socket reports
        /// `bound`, which carries the port the system would choose for port 0.
        Bind {
            /// The address the host asks for.
            local: SocketAddr,
            /// The address the socket reports.
            bound: SocketAddr,
        },
        /// The host's bind at `local` is refused, as the system refuses with `kind`.
        BindRefused {
            /// The address the host asks for.
            local: SocketAddr,
            /// What the system says, read as the native seam reads it.
            kind: io::ErrorKind,
        },
        /// The host connects socket `socket` to `peer`, and the socket reports
        /// `local` as its address from then on.
        Connect {
            /// The socket.
            socket: usize,
            /// The peer it names.
            peer: SocketAddr,
            /// The address the socket reports afterward.
            local: SocketAddr,
        },
        /// The host sends exactly `data` from socket `socket` to `to`.
        Send {
            /// The socket.
            socket: usize,
            /// Where the datagram goes.
            to: SocketAddr,
            /// The datagram, whole.
            data: Vec<u8>,
        },
        /// A datagram from `from` reaches socket `socket`, and its next receive
        /// returns it.
        Arrive {
            /// The socket.
            socket: usize,
            /// Its source.
            from: SocketAddr,
            /// The datagram, whole.
            data: Vec<u8>,
        },
        /// The next receive on socket `socket` waits out its deadline.
        Silence {
            /// The socket.
            socket: usize,
        },
        /// The next call on socket `socket`, a send or a receive, reports that
        /// nothing listens at its peer. A send that meets it transmits nothing.
        Refused {
            /// The socket.
            socket: usize,
        },
    }

    /// The script a [`ScriptedNetwork`] and its sockets share.
    struct NetScript {
        steps: VecDeque<NetStep>,
        bound: usize,
    }

    impl Drop for NetScript {
        /// The last of the network and its sockets is gone, so nothing can play the
        /// rest.
        fn drop(&mut self) {
            if !std::thread::panicking() {
                assert!(
                    self.steps.is_empty(),
                    "{} scripted network steps were never reached: {:?}",
                    self.steps.len(),
                    self.steps
                );
            }
        }
    }

    /// A network that answers for itself, in place of a script.
    ///
    /// A [`ScriptedNetwork`] made with [`ScriptedNetwork::far_end`] hands it every
    /// bind, connect, send and receive, and asserts nothing itself. A simulated
    /// board's network port is one. It takes the host's datagrams as they are sent.
    /// It answers by queuing its own for the host's sockets to receive.
    pub trait NetFarEnd: Send {
        /// The host binds a socket at `local`. Returns the address the socket
        /// reports, which names a port where `local` asked for port 0.
        fn bind(&mut self, local: SocketAddr) -> Result<SocketAddr>;

        /// The host connects the socket at `local` to `peer`. Returns the address the
        /// socket reports from then on, which names an address where `local` was
        /// unspecified.
        fn connect(&mut self, local: SocketAddr, peer: SocketAddr) -> Result<SocketAddr>;

        /// The host's socket at `from` sends `datagram` to `to`.
        fn send(&mut self, from: SocketAddr, to: SocketAddr, datagram: &[u8]) -> Result<()>;

        /// The next datagram waiting for the host's socket at `local`, and its
        /// source, or [`None`] when nothing waits. [`delivers_to`] says which
        /// datagrams a socket receives.
        fn receive(&mut self, local: SocketAddr) -> Option<(Vec<u8>, SocketAddr)>;
    }

    /// Whether a datagram sent to `to` reaches a socket bound at `local`. It does at
    /// the same address, and at the same port on a socket bound to every address.
    pub fn delivers_to(to: SocketAddr, local: SocketAddr) -> bool {
        to == local || (local.ip().is_unspecified() && to.port() == local.port())
    }

    /// What a [`ScriptedNetwork`] and its sockets play out: a script, or a far end.
    #[derive(Clone)]
    enum Played {
        Script(Arc<Mutex<NetScript>>),
        FarEnd(Arc<Mutex<Box<dyn NetFarEnd>>>),
    }

    /// A [`Datagram`] network that asserts what the code under test binds and sends,
    /// and replays scripted datagrams for it to receive.
    ///
    /// It pins a TFTP transfer against a scripted peer with no network, as
    /// [`ScriptedSerial`] pins a serial transfer. Its sockets share its script.
    ///
    /// It can also drive a [`NetFarEnd`] in place of a script, as
    /// [`ScriptedSerial::far_end`] drives a [`FarEnd`].
    pub struct ScriptedNetwork {
        played: Played,
    }

    impl std::fmt::Debug for ScriptedNetwork {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(match self.played {
                Played::Script(_) => "ScriptedNetwork(script)",
                Played::FarEnd(_) => "ScriptedNetwork(far end)",
            })
        }
    }

    impl ScriptedNetwork {
        /// Create a network that plays out `steps` in order.
        pub fn new(steps: Vec<NetStep>) -> Self {
            Self {
                played: Played::Script(Arc::new(Mutex::new(NetScript {
                    steps: steps.into(),
                    bound: 0,
                }))),
            }
        }

        /// Create a network whose far end answers for itself.
        pub fn far_end(far_end: impl NetFarEnd + 'static) -> Self {
            Self {
                played: Played::FarEnd(Arc::new(Mutex::new(Box::new(far_end)))),
            }
        }

        /// Panics unless every scripted step was used. A far end has no script, and
        /// passes.
        pub fn assert_drained(&self) {
            let Played::Script(script) = &self.played else {
                return;
            };
            let script = script.lock().expect("the network script's lock");
            assert!(
                script.steps.is_empty(),
                "{} scripted network steps were never reached: {:?}",
                script.steps.len(),
                script.steps
            );
        }
    }

    impl Datagram for ScriptedNetwork {
        type Socket = ScriptedSocket;

        async fn bind(&mut self, local: SocketAddr) -> Result<ScriptedSocket> {
            let script = match &self.played {
                Played::Script(script) => script,
                Played::FarEnd(far_end) => {
                    let bound = far_end.lock().expect("the far end's lock").bind(local)?;
                    return Ok(ScriptedSocket {
                        played: self.played.clone(),
                        id: 0,
                        local: bound,
                        connected: None,
                        last_sent: None,
                    });
                }
            };
            let mut script = script.lock().expect("the network script's lock");
            match script.steps.pop_front() {
                Some(NetStep::Bind {
                    local: expected,
                    bound,
                }) => {
                    assert_eq!(
                        local, expected,
                        "the host bound an address the script did not expect"
                    );
                    let id = script.bound;
                    script.bound += 1;
                    Ok(ScriptedSocket {
                        played: self.played.clone(),
                        id,
                        local: bound,
                        connected: None,
                        last_sent: None,
                    })
                }
                Some(NetStep::BindRefused {
                    local: expected,
                    kind,
                }) => {
                    assert_eq!(
                        local, expected,
                        "the host bound an address the script did not expect"
                    );
                    Err(bind_refusal(kind, "scripted refusal", local))
                }
                Some(other) => panic!("the host bound {local} when the script expected {other:?}"),
                None => panic!("the code under test bound {local} past the end of the script"),
            }
        }
    }

    /// A socket a [`ScriptedNetwork`] bound.
    pub struct ScriptedSocket {
        played: Played,
        id: usize,
        local: SocketAddr,
        connected: Option<SocketAddr>,
        last_sent: Option<SocketAddr>,
    }

    impl std::fmt::Debug for ScriptedSocket {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ScriptedSocket")
                .field("id", &self.id)
                .field("local", &self.local)
                .field("connected", &self.connected)
                .finish()
        }
    }

    impl ScriptedSocket {
        /// The far end this socket's network drives, where it drives one.
        fn far_end(&self) -> Option<MutexGuard<'_, Box<dyn NetFarEnd>>> {
            match &self.played {
                Played::FarEnd(far_end) => Some(far_end.lock().expect("the far end's lock")),
                Played::Script(_) => None,
            }
        }

        /// The next step, which must belong to this socket.
        fn next(&self, doing: &str) -> NetStep {
            let Played::Script(script) = &self.played else {
                unreachable!("a far end's socket has no script");
            };
            let step = script
                .lock()
                .expect("the network script's lock")
                .steps
                .pop_front()
                .unwrap_or_else(|| {
                    panic!(
                        "socket {} {doing} past the end of the network script",
                        self.id
                    )
                });
            let owner = match &step {
                NetStep::Connect { socket, .. }
                | NetStep::Send { socket, .. }
                | NetStep::Arrive { socket, .. }
                | NetStep::Silence { socket }
                | NetStep::Refused { socket } => Some(*socket),
                NetStep::Bind { .. } | NetStep::BindRefused { .. } => None,
            };
            assert_eq!(
                owner,
                Some(self.id),
                "socket {} {doing} when the script expected {step:?}",
                self.id
            );
            step
        }

        fn refused(&self) -> Error {
            Error::NotListening(
                self.connected
                    .or(self.last_sent)
                    .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0))),
            )
        }

        fn sent(&mut self, data: &[u8], to: SocketAddr) -> Result<()> {
            let local = self.local;
            if let Some(mut far_end) = self.far_end() {
                return far_end.send(local, to, data);
            }
            match self.next("sent") {
                NetStep::Send {
                    to: expected,
                    data: bytes,
                    ..
                } => {
                    assert_eq!(
                        to, expected,
                        "socket {} sent to an address the script did not expect",
                        self.id
                    );
                    assert_eq!(
                        data,
                        &bytes[..],
                        "socket {} sent a datagram the script did not expect",
                        self.id
                    );
                    Ok(())
                }
                NetStep::Refused { .. } => Err(self.refused()),
                other => panic!("socket {} sent when the script expected {other:?}", self.id),
            }
        }
    }

    impl DatagramSocket for ScriptedSocket {
        async fn send_to(&mut self, datagram: &[u8], peer: SocketAddr) -> Result<()> {
            self.last_sent = Some(peer);
            self.sent(datagram, peer)
        }

        async fn send(&mut self, datagram: &[u8]) -> Result<()> {
            let Some(peer) = self.connected else {
                return Err(Error::InvalidRequest(
                    "a send with no address needs a socket connected to its peer".to_string(),
                ));
            };
            self.sent(datagram, peer)
        }

        async fn recv_from_within(
            &mut self,
            buf: &mut [u8],
            deadline: Duration,
        ) -> Result<(usize, SocketAddr)> {
            let (local, connected) = (self.local, self.connected);
            if let Some(mut far_end) = self.far_end() {
                // A connected socket drops what comes from anyone but its peer.
                while let Some((data, from)) = far_end.receive(local) {
                    if connected.is_some_and(|peer| peer != from) {
                        continue;
                    }
                    let n = data.len().min(buf.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    return Ok((n, from));
                }
                return Err(Error::Timeout {
                    what: "a UDP datagram",
                    waited: deadline,
                });
            }
            match self.next("received") {
                NetStep::Arrive { from, data, .. } => {
                    let n = data.len().min(buf.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    Ok((n, from))
                }
                NetStep::Silence { .. } => Err(Error::Timeout {
                    what: "a UDP datagram",
                    waited: deadline,
                }),
                NetStep::Refused { .. } => Err(self.refused()),
                other => panic!(
                    "socket {} received when the script expected {other:?}",
                    self.id
                ),
            }
        }

        async fn connect(&mut self, peer: SocketAddr) -> Result<()> {
            let local = self.local;
            let far_answer = self
                .far_end()
                .map(|mut far_end| far_end.connect(local, peer));
            if let Some(answer) = far_answer {
                self.local = answer?;
                self.connected = Some(peer);
                return Ok(());
            }
            match self.next("connected") {
                NetStep::Connect {
                    peer: expected,
                    local,
                    ..
                } => {
                    assert_eq!(
                        peer, expected,
                        "socket {} connected to a peer the script did not expect",
                        self.id
                    );
                    self.connected = Some(peer);
                    self.local = local;
                    Ok(())
                }
                other => panic!(
                    "socket {} connected when the script expected {other:?}",
                    self.id
                ),
            }
        }

        fn local_addr(&self) -> Result<SocketAddr> {
            Ok(self.local)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Serial;
    use super::testing::{ScriptedSerial, SerialStep};

    /// A far end that is told to change rate, answers at the old rate, and then
    /// talks at the new one.
    fn a_rate_change() -> ScriptedSerial {
        ScriptedSerial::new(vec![
            SerialStep::ExpectTx(b"rate 921600".to_vec()),
            SerialStep::Rx(b"ok".to_vec()),
            SerialStep::SetBaud(921_600),
            SerialStep::ExpectTx(b"hello".to_vec()),
        ])
    }

    /// The switch lands where the script puts it: after the far end's answer at the
    /// old rate, and before the first byte at the new one.
    #[test]
    fn a_scripted_line_pins_where_the_rate_changes() {
        let mut line = a_rate_change();
        pollster::block_on(async {
            line.write_all(b"rate 921600").await?;
            let mut buf = [0u8; 8];
            let n = line.read(&mut buf).await?;
            assert_eq!(&buf[..n], b"ok");
            line.set_baud(921_600).await?;
            line.write_all(b"hello").await
        })
        .expect("the conversation follows the script");
        line.assert_drained();
    }

    /// A switch made before the far end has answered is a switch in the wrong
    /// place, and the scripted line fails the test there.
    #[test]
    #[should_panic(expected = "changed the baud rate when the script expected")]
    fn a_switch_made_too_early_fails() {
        let mut line = a_rate_change();
        let _ = pollster::block_on(async {
            line.write_all(b"rate 921600").await?;
            line.set_baud(921_600).await
        });
    }

    /// A switch to a rate the far end was not told about fails too.
    #[test]
    #[should_panic(expected = "a rate the script did not expect")]
    fn a_switch_to_another_rate_fails() {
        let mut line = a_rate_change();
        let _ = pollster::block_on(async {
            line.write_all(b"rate 921600").await?;
            let mut buf = [0u8; 8];
            line.read(&mut buf).await?;
            line.set_baud(460_800).await
        });
    }

    /// A write that ends on a full packet needs the zero-length packet that marks
    /// its end, and a write that ends on a short packet has its mark already.
    #[test]
    fn only_a_write_ending_on_a_full_packet_needs_a_zero_length_packet() {
        use super::needs_zero_length_packet;
        // A 64 KiB sideload block on a high-speed endpoint ends on a full packet.
        assert!(needs_zero_length_packet(65_536, 512));
        assert!(needs_zero_length_packet(512, 512));
        assert!(needs_zero_length_packet(1024, 1024));
        // An ADB header, 24 bytes, ends short.
        assert!(!needs_zero_length_packet(24, 512));
        assert!(!needs_zero_length_packet(513, 512));
        // Nothing written needs no mark, and an endpoint that reports no packet
        // size is asked for none rather than divided by zero.
        assert!(!needs_zero_length_packet(0, 512));
        assert!(!needs_zero_length_packet(512, 0));
    }
}
