//! TFTP in the three directions boards use it.
//!
//! This module is the I/O half of [`codec::tftp`](crate::codec::tftp), which frames
//! the packets and decides what each end sends next. It carries them over the
//! [`Datagram`] seam, so a scripted network stands in for a board in the tests.
//!
//! | Direction | The board | This module |
//! |---|---|---|
//! | Push | is the server, and takes a write request | [`push`], or [`push_through_uboot`] at a U-Boot prompt |
//! | Pull | is the client, and asks to read | [`serve`], or [`pull_through_uboot`] at a U-Boot prompt |
//! | Upload | is the client, and asks to write | [`receive`] |
//!
//! # Sockets
//!
//! **A listener only receives.** A server binds port 69 to hear requests, and
//! every answer, a refusal included, goes out from a socket bound for that
//! transfer. A socket that never sends never hears an ICMP error, on Linux or on
//! Windows, whatever the other sockets provoke.
//!
//! **A transfer's socket is connected to its peer** as soon as the peer is known.
//! A server knows it at once, from the client's port on its request. A push knows
//! it from the first reply, because a server answers from a port of its own. A
//! connected socket hears [`Error::NotListening`] when the peer's port closes.
//! Every receive still checks the source, because a datagram that arrived before
//! the socket was connected is delivered after it.
//!
//! [`Error::NotListening`] before the first reply means the server is not up yet,
//! and a push asks again within its budget. After the first reply, it ends the
//! transfer. U-Boot never sends one, so a U-Boot that stops listening reads as
//! silence, and silence ends a transfer after [`RETRIES`] sends.
//!
//! # Integrity
//!
//! TFTP carries only UDP's checksum, which is optional on IPv4, and U-Boot checks
//! nothing it receives. Every transfer here reports the CRC-32 of the bytes it
//! carried, for a caller to compare with the board's own `crc32`.
//! [`push_through_uboot`] and [`pull_through_uboot`] do that themselves, and refuse
//! a load whose checksums disagree. A push or a serve with no console has no checksum to compare with. It
//! is not read back, and its plan says so in [`NOT_READ_BACK`].
//!
//! A file can carry checksums of its own, and [`check_uimage`] reads a U-Boot
//! legacy image's before it is sent. A board that writes what it receives checks
//! nothing, so a damaged image is refused at the host.
//!
//! # Events
//!
//! A transfer reports each step it takes and each datagram it hears as an
//! [`Event`], in the idiom of [`ModemEvent`](crate::modem::ModemEvent). A server
//! reports every request it hears, whatever the name. A board asking for a name
//! nobody expected is the most useful thing a failed recovery can say.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ops::Range;
use std::time::Duration;

use crate::codec::crc::crc32_update;
use crate::codec::tftp::{
    self, Acked, Agreed, ErrorCode, Limits, MAX_DATAGRAM, Options, Packet, Received, Receiver,
    Sender,
};
use crate::codec::uboot_reply;
use crate::codec::uimage;
use crate::console::ConsoleSink;
use crate::image::{ImageWriter, ReadAt};
use crate::progress::{Cancel, Progress, ProgressSink, settle};
use crate::transport::{Datagram, DatagramSocket, READ_DEADLINE, Serial};
use crate::uboot::UBoot;
use crate::{Error, Result};

/// The most a server here agrees to: 1468-byte blocks, and windows of 64.
///
/// 1468 bytes is the largest block whose datagram fits an Ethernet frame without
/// fragmentation. It is also the size U-Boot's `tftpboot` asks for. **\[DOC\]** The window
/// bounds what one silence costs. **\[WEAK\]**
///
/// The timeout bounds it too. A client asks for one, and the server then waits
/// that long. U-Boot asks for 5 seconds.
pub const LIMITS: Limits = Limits {
    block_size: 1468,
    window_size: 64,
    timeout: 10,
};

/// The most [`receive`] takes unless its caller names another limit: 4 GiB.
///
/// A peer decides how much a write sends, and one that does not stop would fill
/// the host's disk. A board's `tftpput` sends from its RAM, and a larger upload
/// is taken by naming a larger limit.
pub const RECEIVE_LIMIT: u64 = 4 << 30;

/// The block size a push asks for. `tftpsrv` answers with 512 whatever it is
/// asked, and a server that agrees to more is used at what it agrees to.
pub const PUSH_BLOCK_SIZE: u16 = 1468;

/// How many times a window or an answer goes again on silence before a transfer
/// ends. **\[WEAK\]**
pub const RETRIES: u32 = 5;

/// How long a silence lasts when no `timeout` option agreed another. **\[WEAK\]**
pub const TIMEOUT: Duration = Duration::from_secs(1);

/// How often a push sends its request again while no server answers.
pub const ASK_EVERY: Duration = Duration::from_secs(1);

/// How many requests a push to a running `tftpsrv` sends before it stops. The
/// server is already listening, so the first is answered. **\[WEAK\]**
pub const UBOOT_ATTEMPTS: u32 = 5;

/// How many quiet reads a pull through U-Boot listens for the board's request
/// before it stops. Each read waits one second. U-Boot asks again every five
/// seconds while nothing answers. **\[WEAK\]**
pub const PULL_WAIT_READS: u32 = 20;

/// How many transfers a pull through U-Boot lets fail before it stops. U-Boot asks
/// again from the start once a transfer times out. **\[WEAK\]**
pub const PULL_TRANSFERS: u32 = 3;

/// What a transfer with no console says about what the board received.
///
/// Both front-ends show it in the plan of a push or a serve with no console.
pub const NOT_READ_BACK: &str = "TFTP carries no checksum the board checks, and with no \
     console nothing can ask the board what it received. A completed transfer says the board \
     took every block, not what it did with them.";

/// How many datagrams that are not an answer one wait reads before it counts as
/// silence. A peer that sends nothing useful cannot hold a transfer open.
const NOISE: u32 = 32;

/// Something a transfer did or heard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A listener is bound, and waiting for a request. It sends nothing.
    Listening {
        /// Where it listens.
        on: SocketAddr,
    },
    /// A request arrived at a listener. Every one is reported, whatever its name.
    Requested {
        /// Who asked.
        from: SocketAddr,
        /// The file name it asked for.
        name: String,
        /// Whether it asked to write, rather than to read.
        write: bool,
    },
    /// A request was answered with an `ERROR`, from a socket bound for the answer.
    Refused {
        /// Who asked.
        from: SocketAddr,
        /// The file name it asked for.
        name: String,
        /// The message the `ERROR` carried.
        why: String,
    },
    /// A push sent its write request. `attempt` counts from 1.
    Asked {
        /// The server.
        to: SocketAddr,
        /// Which attempt this is.
        attempt: u32,
    },
    /// Both ends agreed how the transfer runs, and the data starts.
    Agreed {
        /// The peer, at the port it answers from.
        with: SocketAddr,
        /// What they agreed to.
        agreed: Agreed,
    },
    /// A window of blocks went out. `resend` is 0 the first time, and counts the
    /// resends after a silence.
    Sent {
        /// The window's first block, counting from 1.
        first: u64,
        /// Its last block.
        last: u64,
        /// Which resend this is.
        resend: u32,
    },
    /// The receiver acknowledged every block through `block`.
    Acknowledged {
        /// The last block acknowledged, counting from 1.
        block: u64,
    },
    /// An acknowledgment of the block acknowledged last, which sends nothing.
    Duplicate {
        /// Its number on the wire.
        number: u16,
    },
    /// A block arrived in order.
    Received {
        /// Which block of the file it is, counting from 1.
        block: u64,
        /// How many bytes it carried.
        len: usize,
        /// Whether it was acknowledged, as the last of a window or of the file.
        acked: bool,
    },
    /// A block arrived out of order: one already received, or one past a block
    /// that is missing.
    OutOfOrder {
        /// Its number on the wire.
        number: u16,
        /// Whether the receiver answered it with an acknowledgment.
        acked: bool,
    },
    /// Nothing arrived from the peer within the deadline.
    Silence {
        /// How long the wait lasted.
        waited: Duration,
    },
    /// A datagram from an address that is not the peer's, which is ignored.
    Stranger {
        /// Its source.
        from: SocketAddr,
    },
    /// A datagram that is not a TFTP packet, or not one the transfer expects at that
    /// point, which is ignored.
    Ignored {
        /// Its source.
        from: SocketAddr,
        /// What it was.
        why: String,
    },
    /// The network reported that nothing listens at the server yet, and the
    /// request goes again.
    NotListening {
        /// The server.
        at: SocketAddr,
    },
    /// A transfer a server started ended without completing, and the server listens
    /// on.
    Failed {
        /// The client.
        with: SocketAddr,
        /// Why it ended.
        why: String,
    },
    /// A datagram at a listener that is not TFTP, shown as text.
    ///
    /// A board can report a result this way. A ZTE MF286D's bootloader sends
    /// `OK:zte blank download is done` to port 69 once it has written what it
    /// fetched **\[COMMUNITY\]**. It is reported and never judged.
    Message {
        /// Its source.
        from: SocketAddr,
        /// Its bytes as [`datagram_text`] shows them.
        text: String,
        /// How many bytes it held.
        bytes: usize,
    },
    /// The file is served, and the server listens on for at most `reads` reads of
    /// [`READ_DEADLINE`] each, for a message from the board. It serves nothing
    /// more.
    Lingering {
        /// How many reads it listens for, at most.
        reads: u32,
    },
}

impl std::fmt::Display for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Event::Listening { on } => write!(f, "listening on {on}, and sending nothing from it"),
            Event::Requested { from, name, write } => write!(
                f,
                "{from} asks to {} {name:?}",
                if *write { "write" } else { "read" }
            ),
            Event::Refused { from, name, why } => {
                write!(f, "refused {from}'s request for {name:?}: {why}")
            }
            Event::Asked { to, attempt: 1 } => write!(f, "sent the write request to {to}"),
            Event::Asked { to, attempt } => {
                write!(f, "sent the write request to {to} again, attempt {attempt}")
            }
            Event::Agreed { with, agreed } => write!(
                f,
                "{with} agreed to {}-byte blocks, {}",
                agreed.block_size,
                if agreed.window_size == 1 {
                    "in lock-step".to_string()
                } else {
                    format!("in windows of {}", agreed.window_size)
                }
            ),
            Event::Sent {
                first,
                last,
                resend,
            } => {
                if first == last {
                    write!(f, "sent block {first}")?;
                } else {
                    write!(f, "sent blocks {first}-{last}")?;
                }
                if *resend > 0 {
                    write!(f, " again, resend {resend}")?;
                }
                Ok(())
            }
            Event::Acknowledged { block } => write!(f, "acknowledged through block {block}"),
            Event::Duplicate { number } => write!(
                f,
                "a second acknowledgment of block number {number}, which sends nothing"
            ),
            Event::Received { block, len, acked } => write!(
                f,
                "received block {block}, {len} bytes{}",
                if *acked { ", acknowledged" } else { "" }
            ),
            Event::OutOfOrder { number, acked } => write!(
                f,
                "block number {number} arrived out of order{}",
                if *acked {
                    ", answered with the last block in order"
                } else {
                    ", dropped"
                }
            ),
            Event::Silence { waited } => {
                write!(f, "nothing arrived within {:.1}s", waited.as_secs_f64())
            }
            Event::Stranger { from } => write!(
                f,
                "ignored a datagram from {from}, which is not part of this transfer"
            ),
            Event::Ignored { from, why } => write!(f, "ignored {why} from {from}"),
            Event::Message { from, text, bytes } => {
                write!(f, "{from} sent {bytes} bytes that are not TFTP: \"{text}\"")?;
                if *bytes > MESSAGE_TEXT {
                    write!(f, " and more")?;
                }
                Ok(())
            }
            Event::Lingering { reads } => write!(
                f,
                "the file is served. Listening for up to {reads} seconds more, for a message \
                 from the board, and serving nothing"
            ),
            Event::NotListening { at } => {
                write!(f, "the network reports nothing listening at {at} yet")
            }
            Event::Failed { with, why } => write!(
                f,
                "the transfer to {with} ended without completing, and the server listens on: \
                 {why}"
            ),
        }
    }
}

/// Where a transfer reports its [`Event`]s.
///
/// It is a plain closure, the same idiom as [`ProgressSink`]. Pass `&mut |_| {}`
/// to ignore them.
pub type EventSink<'a> = &'a mut dyn FnMut(Event);

/// What a completed transfer carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transferred {
    /// The peer, at the port it used for the transfer.
    pub peer: SocketAddr,
    /// The local end of the transfer's socket.
    pub local: SocketAddr,
    /// How many bytes of the file it carried.
    pub bytes: u64,
    /// What the two ends agreed to.
    pub agreed: Agreed,
    /// The CRC-32 of those bytes, in the order they went, as U-Boot's `crc32`
    /// computes it.
    pub crc32: u32,
    /// How many datagrams went again after a silence.
    pub resent: u64,
}

/// The local address that faces `peer`: the one a socket sends to it from.
///
/// It binds a socket to the unspecified address of `peer`'s family and connects it,
/// which sends nothing, and asks the socket where it ended up. A peer with no route
/// is [`Error::NoRoute`].
pub async fn facing<N: Datagram>(net: &mut N, peer: SocketAddr) -> Result<IpAddr> {
    let unspecified = if peer.is_ipv4() {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    };
    let mut probe = net.bind(SocketAddr::new(unspecified, 0)).await?;
    probe.connect(peer).await?;
    Ok(probe.local_addr()?.ip())
}

/// A push to a server with no console behind it: what it sends, and to whom.
///
/// Only [`plan_push`] makes one, and only [`PushPlan::confirm`] turns it into the
/// [`ConfirmedPush`] that [`push`] takes, so a push that was not confirmed does not
/// compile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushPlan {
    /// The server.
    pub to: SocketAddr,
    /// The local address that faces it.
    pub from: IpAddr,
    /// The file name the server is told.
    pub name: String,
    /// The file's length.
    pub bytes: u64,
    /// How many requests go out, [`ASK_EVERY`] apart, before the push stops.
    pub attempts: u32,
}

impl PushPlan {
    /// Agree to this push.
    pub fn confirm(self) -> ConfirmedPush {
        ConfirmedPush(self)
    }
}

/// A [`PushPlan`] a person agreed to.
#[derive(Debug)]
pub struct ConfirmedPush(PushPlan);

impl ConfirmedPush {
    /// The plan that was agreed to.
    pub fn plan(&self) -> &PushPlan {
        &self.0
    }
}

/// What a push asks the server for: the largest block that fits a frame, and the
/// file's length.
fn push_options(bytes: u64) -> Options {
    Options {
        block_size: Some(PUSH_BLOCK_SIZE),
        transfer_size: Some(bytes),
        ..Options::default()
    }
}

/// Plan a push of a `bytes`-byte file to the server at `to`, as `name`.
///
/// It checks the name, and finds the local address that faces the server. A plan
/// shows that address, so a person can see the push leaves from the port wired to
/// the board. Nothing is sent.
pub async fn plan_push<N: Datagram>(
    net: &mut N,
    to: SocketAddr,
    name: &str,
    bytes: u64,
    attempts: u32,
) -> Result<PushPlan> {
    if let Some(why) = tftp::name_refusal(name, &push_options(bytes)) {
        return Err(Error::InvalidRequest(why));
    }
    if attempts == 0 {
        return Err(Error::InvalidRequest(
            "a push sends its request at least once".to_string(),
        ));
    }
    let from = facing(net, to).await?;
    Ok(PushPlan {
        to,
        from,
        name: name.to_string(),
        bytes,
        attempts,
    })
}

/// Push `file` to the server the plan names.
///
/// It sends the write request every [`ASK_EVERY`] until the server answers or the
/// plan's attempts are spent. A push can therefore start before the board's server
/// does. Then it sends the file at whatever the server agreed to, a window at a time. A
/// server that agrees to nothing gets 512-byte blocks in lock-step. The transfer is
/// not read back, as [`NOT_READ_BACK`] says.
pub async fn push<N: Datagram>(
    net: &mut N,
    confirmed: ConfirmedPush,
    file: &mut dyn ReadAt,
    progress: ProgressSink<'_>,
    events: EventSink<'_>,
    cancel: &Cancel,
) -> Result<Transferred> {
    let plan = confirmed.0;
    let mut watch = Watch {
        progress,
        events,
        cancel,
    };
    send_file(
        net,
        &Push {
            from: plan.from,
            to: plan.to,
            name: &plan.name,
            bytes: plan.bytes,
            attempts: plan.attempts,
        },
        file,
        &mut watch,
    )
    .await
}

/// Refuse a U-Boot legacy image that its own checksums say is damaged.
///
/// A file that does not begin with a uImage header passes. One that does is refused
/// when its header fails its CRC. It is also refused when its data is cut short, or
/// fails the CRC the header records for it. A file can
/// run on past the data, as one with a root filesystem after its kernel does, and
/// the rest is not checked. [`codec::uimage`](crate::codec::uimage) reads the
/// header.
///
/// A board that takes a file over TFTP and writes it to its flash checks neither
/// CRC. A damaged image would then be found only at the board's next boot. The CLI
/// asks this before a push and before a serve. A refusal is
/// [`Error::InvalidRequest`], and a read that fails is [`Error::Io`].
pub async fn check_uimage(file: &mut dyn ReadAt) -> Result<()> {
    const CHUNK: usize = 64 * 1024;
    let size = file.size();
    if size < uimage::HEADER_LEN as u64 {
        return Ok(());
    }
    let mut head = [0u8; uimage::HEADER_LEN];
    file.read_at(0, &mut head).await?;
    let Some(header) = uimage::Header::parse(&head) else {
        return Ok(());
    };
    let named = match header.name.text() {
        name if name.is_empty() => String::new(),
        name => format!(" named {name:?}"),
    };
    if !header.intact {
        return Err(Error::InvalidRequest(format!(
            "the file is a U-Boot legacy image{named} whose header fails its own CRC-32, so \
             the image is damaged. Check the file, or download it again"
        )));
    }
    let data = u64::from(header.data_bytes);
    let held = size - uimage::HEADER_LEN as u64;
    if held < data {
        return Err(Error::InvalidRequest(format!(
            "the file is a U-Boot legacy image{named} whose header records {data} bytes of \
             data, and the file holds {held} after its header. The file is cut short. \
             Download it again"
        )));
    }
    let mut crc = 0;
    let mut buf = vec![0u8; CHUNK];
    let mut offset = 0u64;
    while offset < data {
        let take = (data - offset).min(CHUNK as u64) as usize;
        file.read_at(uimage::HEADER_LEN as u64 + offset, &mut buf[..take])
            .await?;
        crc = crc32_update(crc, &buf[..take]);
        offset += take as u64;
    }
    if crc != header.data_crc {
        return Err(Error::InvalidRequest(format!(
            "the file is a U-Boot legacy image{named} whose data fails the CRC-32 its header \
             records: the header says {:08x}, and the data's is {crc:08x}. The image is \
             damaged. Check the file, or download it again",
            header.data_crc
        )));
    }
    Ok(())
}

/// A push to a U-Boot prompt: what is sent, and where U-Boot puts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UBootPush<'a> {
    /// The board's address. With none, the push goes to the address `tftpsrv` says
    /// it listens on, which is U-Boot's own `ipaddr`. With one, U-Boot's `ipaddr`
    /// is set to it for this session first, in RAM, and nothing is saved.
    pub board: Option<IpAddr>,
    /// Where U-Boot puts the file. With none, `tftpsrv` uses U-Boot's own
    /// `loadaddr`.
    pub address: Option<u64>,
    /// The file name U-Boot is told.
    pub name: &'a str,
    /// The file's length.
    pub bytes: u64,
}

/// What a push to a U-Boot prompt left in the board's RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Loaded {
    /// Where U-Boot put the file.
    pub address: u64,
    /// The transfer that carried it.
    pub transfer: Transferred,
}

/// Push `file` into a board's RAM through its U-Boot prompt, and check what landed.
///
/// It types `tftpsrv` at the prompt, pushes the file to the address U-Boot listens
/// on, and reads `Bytes transferred` when the prompt returns. Then it runs `crc32`
/// over the address and length the transfer reported, and compares the board's
/// checksum with the file's. A difference is [`Error::LoadMismatch`]. The board's
/// storage is not touched, so nothing here needs a confirmation.
///
/// A push that fails leaves `tftpsrv` listening, so it sends Ctrl-C to return the
/// board to its prompt before it reports the failure. The prompt is found already,
/// so the caller has interrupted autoboot first.
// It takes the prompt and the network it drives, what it sends, and the three
// things a front-end watches it through, which each go somewhere different, as the
// modem senders do.
#[allow(clippy::too_many_arguments)]
pub async fn push_through_uboot<S: Serial, N: Datagram>(
    uboot: &mut UBoot<S>,
    net: &mut N,
    request: &UBootPush<'_>,
    file: &mut dyn ReadAt,
    progress: ProgressSink<'_>,
    events: EventSink<'_>,
    console: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<Loaded> {
    if let Some(why) = tftp::name_refusal(request.name, &push_options(request.bytes)) {
        return Err(Error::InvalidRequest(why));
    }
    if request.bytes == 0 {
        return Err(Error::InvalidRequest(
            "an empty file loads nothing, and leaves crc32 nothing to check".to_string(),
        ));
    }

    if let Some(board) = request.board {
        let now = uboot.variable("ipaddr", console, cancel).await?;
        if now.as_deref() != Some(board.to_string().as_str()) {
            uboot
                .run(&format!("setenv ipaddr {board}"), console, cancel)
                .await?;
        }
    }

    let command = match request.address {
        Some(address) => format!("tftpsrv {address:#x}"),
        None => "tftpsrv".to_string(),
    };
    let started = uboot.begin(&command, b"Loading: ", console, cancel).await?;
    let said = || crate::codec::console::text(&started);
    // tftpsrv holds the console from here, so a reply this cannot read stops it
    // before the error goes back.
    let Some(listening) = uboot_reply::listening_on(&started) else {
        let _ = uboot.stop(console).await;
        return Err(Error::Protocol(format!(
            "`{command}` did not say which address it listens on. It said: {}",
            said()
        )));
    };
    let Some(address) = uboot_reply::load_address(&started) else {
        let _ = uboot.stop(console).await;
        return Err(Error::Protocol(format!(
            "`{command}` did not say where it loads to. It said: {}",
            said()
        )));
    };

    let to = SocketAddr::new(listening, tftp::PORT);
    let mut watch = Watch {
        progress,
        events,
        cancel,
    };
    let pushed = async {
        let from = facing(net, to).await?;
        send_file(
            net,
            &Push {
                from,
                to,
                name: request.name,
                bytes: request.bytes,
                attempts: UBOOT_ATTEMPTS,
            },
            file,
            &mut watch,
        )
        .await
    }
    .await;
    let transfer = match pushed {
        Ok(transfer) => transfer,
        Err(err) => {
            // tftpsrv is still listening, and Ctrl-C ends it. The push's own failure
            // is the one reported, whether or not the prompt comes back.
            let _ = uboot.stop(console).await;
            return Err(err);
        }
    };

    finish_load(
        uboot,
        &command,
        address,
        request.bytes,
        transfer,
        console,
        cancel,
    )
    .await
}

/// A pull through a U-Boot prompt: where U-Boot puts the file, and how long it is.
///
/// The name U-Boot is told is the listener's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UBootPull {
    /// The board's address. With none, U-Boot's own `ipaddr`. With one, U-Boot's
    /// `ipaddr` is set to it for this session first, in RAM, and nothing is saved.
    pub board: Option<IpAddr>,
    /// Where U-Boot puts the file. With none, U-Boot's own `loadaddr`.
    pub address: Option<u64>,
    /// The file's length.
    pub bytes: u64,
}

/// Refuse a file name that cannot be typed into `tftpboot` as one argument.
///
/// The name goes onto U-Boot's command line, and U-Boot's shell reads it as a
/// shell would. A `;` ends the command and starts another, so a file named
/// `fw.bin;saveenv` would run `saveenv`. A space splits it into two arguments, a
/// `:` makes the part before it a server address, and a `$` expands a variable.
/// So the name is letters, digits, `.`, `_`, `-` and `/`, and nothing else. A
/// name outside that set is served with `tftp serve` and loaded by typing the
/// command by hand.
fn typable_name(name: &str) -> Result<()> {
    if let Some(bad) = name
        .chars()
        .find(|&c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/')))
    {
        return Err(Error::InvalidRequest(format!(
            "the file is named {name:?}, and {bad:?} cannot be typed into U-Boot's tftpboot as \
             part of one name: U-Boot's shell would read it as more than a name. Serve it under \
             a name of letters, digits, '.', '_', '-' and '/'"
        )));
    }
    Ok(())
}

/// Load `file` into a board's RAM by its own `tftpboot`, served from `listener`,
/// and check what landed.
///
/// U-Boot is the client here, and asks this machine for the file:
///
/// 1. U-Boot's `ipaddr` is the board's address, set for the session where
///    `request` names one. A board with none is refused, because U-Boot sends
///    nothing without it.
/// 2. Its `serverip` is set for the session to the listener's address, or, for a
///    listener bound to every address, to the one that faces the board. `setenv`
///    changes RAM only, and nothing is saved.
/// 3. It types `tftpboot <address> <name>`, and serves the listener's name to the
///    request that follows. Any other request is refused and reported. A transfer
///    that fails is served again when U-Boot asks again, [`PULL_TRANSFERS`] times
///    at most.
/// 4. When the prompt returns, `Bytes transferred` must be the file's length, and
///    the board's `crc32` of the range must be the file's. A difference is
///    [`Error::LoadMismatch`].
///
/// The board's storage is not touched, so nothing here needs a confirmation. A
/// board that never asks is [`Error::NoRequest`] after [`PULL_WAIT_READS`] quiet
/// reads. A pull that fails sends Ctrl-C, which ends U-Boot's transfer, and finds
/// the prompt before it reports the failure. The prompt is found already, so the
/// caller has interrupted autoboot first.
///
/// U-Boot asks port 69, so the listener must be bound there.
// It takes the prompt and the network it drives, the listener it serves from, what
// it loads, and the three things a front-end watches it through, as the push does.
#[allow(clippy::too_many_arguments)]
pub async fn pull_through_uboot<S: Serial, N: Datagram>(
    uboot: &mut UBoot<S>,
    net: &mut N,
    listener: &mut Listener<N::Socket>,
    request: &UBootPull,
    file: &mut dyn ReadAt,
    progress: ProgressSink<'_>,
    events: EventSink<'_>,
    console: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<Loaded> {
    if request.bytes == 0 {
        return Err(Error::InvalidRequest(
            "an empty file loads nothing, and leaves crc32 nothing to check".to_string(),
        ));
    }
    if listener.local.port() != tftp::PORT {
        return Err(Error::InvalidRequest(format!(
            "U-Boot's tftpboot asks port {}, and the listener is on port {}",
            tftp::PORT,
            listener.local.port()
        )));
    }
    typable_name(&listener.name)?;

    let board = match request.board {
        Some(board) => {
            set_for_session(uboot, "ipaddr", &board.to_string(), console, cancel).await?;
            board
        }
        None => {
            let said = uboot.variable("ipaddr", console, cancel).await?;
            let Some(said) = said else {
                return Err(Error::InvalidRequest(
                    "U-Boot has no ipaddr, so its tftpboot sends nothing. Name the board's \
                     address, on this machine's subnet"
                        .to_string(),
                ));
            };
            said.trim().parse::<IpAddr>().map_err(|_| {
                Error::Protocol(format!(
                    "U-Boot's ipaddr is {said:?}, which is not an address"
                ))
            })?
        }
    };
    let server = if listener.local.ip().is_unspecified() {
        facing(net, SocketAddr::new(board, tftp::PORT)).await?
    } else {
        listener.local.ip()
    };
    set_for_session(uboot, "serverip", &server.to_string(), console, cancel).await?;

    let address = match request.address {
        Some(address) => address,
        None => {
            let said = uboot.variable("loadaddr", console, cancel).await?;
            said.as_deref()
                .and_then(|value| {
                    let value = value.trim();
                    crate::codec::hex_u64(value.strip_prefix("0x").unwrap_or(value))
                })
                .ok_or_else(|| {
                    Error::InvalidRequest(format!(
                        "U-Boot's loadaddr is {}, which is not an address to load into. Name \
                         one",
                        said.as_deref().unwrap_or("not set")
                    ))
                })?
        }
    };

    let command = format!("tftpboot {address:#x} {}", listener.name);
    let started = uboot.begin(&command, b"Loading: ", console, cancel).await?;
    if let Some(said) = uboot_reply::load_address(&started)
        && said != address
    {
        let _ = uboot.stop(console).await;
        return Err(Error::Protocol(format!(
            "`{command}` said it loads to {said:#x}, which is not the address it was given"
        )));
    }

    let mut watch = Watch {
        progress,
        events,
        cancel,
    };
    let transfer = match serve_pull(net, listener, board, request.bytes, file, &mut watch).await {
        Ok(transfer) => transfer,
        Err(err) => {
            // tftpboot is still asking, and Ctrl-C ends it. The pull's own failure
            // is the one reported, whether or not the prompt comes back.
            let _ = uboot.stop(console).await;
            return Err(err);
        }
    };

    finish_load(
        uboot,
        &command,
        address,
        request.bytes,
        transfer,
        console,
        cancel,
    )
    .await
}

/// Read U-Boot's account of a load that has ended, and check the bytes in its RAM
/// with its own `crc32`.
///
/// `command` is the load still holding the console. The size it reports must be the
/// file's, and the checksum must cover the range and match, or the load is refused.
async fn finish_load<S: Serial>(
    uboot: &mut UBoot<S>,
    command: &str,
    address: u64,
    bytes: u64,
    transfer: Transferred,
    console: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<Loaded> {
    let ended = uboot.conclude(console, cancel).await?;
    let Some(transferred) = uboot_reply::bytes_transferred(&ended) else {
        return Err(Error::Protocol(format!(
            "`{command}` returned without saying how many bytes it took. It said: {}",
            crate::codec::console::text(&ended)
        )));
    };
    if transferred != bytes {
        return Err(Error::Protocol(format!(
            "U-Boot took {transferred} bytes, and the file is {} bytes",
            bytes
        )));
    }

    let check = format!("crc32 {address:x} {:x}", bytes);
    let printed = uboot.run(&check, console, cancel).await?;
    let Some(sum) = uboot_reply::crc32(&printed).filter(|sum| sum.covers(address, bytes)) else {
        return Err(Error::Protocol(format!(
            "`{check}` did not print the checksum of that range. It said: {}",
            crate::codec::console::text(&printed)
        )));
    };
    if sum.value != transfer.crc32 {
        return Err(Error::LoadMismatch {
            address,
            bytes,
            board: sum.value,
            file: transfer.crc32,
        });
    }
    Ok(Loaded { address, transfer })
}

/// Set U-Boot's `name` to `value` for this session, where it differs. `setenv`
/// changes RAM only.
async fn set_for_session<S: Serial>(
    uboot: &mut UBoot<S>,
    name: &str,
    value: &str,
    console: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    let now = uboot.variable(name, console, cancel).await?;
    if now.as_deref().map(str::trim) != Some(value) {
        uboot
            .run(&format!("setenv {name} {value}"), console, cancel)
            .await?;
    }
    Ok(())
}

/// Serve the listener's name to `board` when it asks for it, within the patience of
/// a pull through U-Boot. Another host that asks is refused: it is not the board
/// whose console started the load, and serving it would leave the board unserved.
async fn serve_pull<N: Datagram>(
    net: &mut N,
    listener: &mut Listener<N::Socket>,
    board: IpAddr,
    bytes: u64,
    file: &mut dyn ReadAt,
    watch: &mut Watch<'_, '_>,
) -> Result<Transferred> {
    let local = listener.local;
    (watch.events)(Event::Listening { on: local });
    let mut buf = vec![0u8; MAX_DATAGRAM];
    let mut quiet = 0;
    let mut failed = 0;
    let mut last_failure = None;
    loop {
        if quiet >= PULL_WAIT_READS {
            return Err(last_failure.unwrap_or_else(|| Error::NoRequest {
                name: listener.name.clone(),
                listening: local,
                waited: READ_DEADLINE * PULL_WAIT_READS,
            }));
        }
        let Some((from, request)) = next_request(&mut listener.socket, &mut buf, watch).await?
        else {
            quiet += 1;
            continue;
        };
        if from.ip() != board {
            let why = format!("this server serves one load, for the board at {board}");
            refuse(
                net,
                local.ip(),
                from,
                ErrorCode::AccessViolation,
                &why,
                &request,
                watch,
            )
            .await;
            // Not the board, so the wait for the board goes on where it was.
            continue;
        }
        quiet = 0;
        if let Some((code, why)) = read_refusal(&request, Some(&listener.name)) {
            refuse(net, local.ip(), from, code, &why, &request, watch).await;
            continue;
        }
        match serve_one(net, local.ip(), from, &request, bytes, file, watch).await {
            Ok(transfer) => return Ok(transfer),
            Err(err) if ends_one_transfer(&err) => {
                (watch.events)(Event::Failed {
                    with: from,
                    why: err.to_string(),
                });
                failed += 1;
                if failed >= PULL_TRANSFERS {
                    return Err(err);
                }
                last_failure = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
}

/// Why a server that serves `name` refuses `request`, or [`None`] when it serves
/// it. A server that answers any name is given no name.
fn read_refusal(request: &Heard, name: Option<&str>) -> Option<(ErrorCode, String)> {
    if request.write {
        Some((
            ErrorCode::AccessViolation,
            match name {
                Some(name) => {
                    format!("this server takes no writes. It serves {name:?} and nothing else")
                }
                None => "this server takes no writes. It serves one file".to_string(),
            },
        ))
    } else if let Some(name) = name
        && request.name != name.as_bytes()
    {
        Some((
            ErrorCode::FileNotFound,
            format!("this server serves {name:?} and nothing else"),
        ))
    } else if !request.octet {
        Some((
            ErrorCode::IllegalOperation,
            "this server sends octet mode only".to_string(),
        ))
    } else {
        None
    }
}

/// A server's or a receiver's bound listener, and the one name it answers for.
///
/// [`listen`] makes one. It is bound before anything is planned or confirmed, so a
/// port this program cannot bind is refused before a person agrees to anything.
#[derive(Debug)]
pub struct Listener<S> {
    socket: S,
    local: SocketAddr,
    name: String,
}

impl<S> Listener<S> {
    /// Where it listens.
    pub fn local(&self) -> SocketAddr {
        self.local
    }

    /// The one file name it answers for.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Answer for `name` from now on, in place of the name it was bound for.
    ///
    /// A listener held across several pulls names each one, so a request left over
    /// from one pull is refused by the next. A name TFTP cannot carry is
    /// [`Error::InvalidRequest`], and the listener keeps its name.
    pub fn serve_as(&mut self, name: &str) -> Result<()> {
        if let Some(why) = tftp::name_refusal(name, &Options::default()) {
            return Err(Error::InvalidRequest(why));
        }
        self.name = name.to_string();
        Ok(())
    }
}

/// Bind a listener at `bind` for requests that name `name`.
///
/// A TFTP server listens on port 69, which needs privilege on Linux, and the
/// refusal is [`Error::PrivilegedPort`] with the remedy in its hint. Binding the
/// address a board's recovery mode expects is the check that this machine has it,
/// and the refusal is [`Error::AddressMissing`].
pub async fn listen<N: Datagram>(
    net: &mut N,
    bind: SocketAddr,
    name: &str,
) -> Result<Listener<N::Socket>> {
    if let Some(why) = tftp::name_refusal(name, &Options::default()) {
        return Err(Error::InvalidRequest(why));
    }
    let socket = net.bind(bind).await?;
    let local = socket.local_addr()?;
    Ok(Listener {
        socket,
        local,
        name: name.to_string(),
    })
}

/// A server for a board to pull a file from: the listener, and the file's length.
///
/// Only [`plan_serve`] makes one, and only [`ServePlan::confirm`] turns it into the
/// [`ConfirmedServe`] that [`serve`] takes. A board in a recovery mode writes what
/// it fetches, so serving is confirmed.
#[derive(Debug)]
pub struct ServePlan<S> {
    listener: Listener<S>,
    bytes: u64,
    any_name: bool,
    linger: u32,
}

impl<S> ServePlan<S> {
    /// The listener it serves from.
    pub fn listener(&self) -> &Listener<S> {
        &self.listener
    }

    /// The file's length.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Serve the file under whatever name a board reads, in place of the listener's
    /// one name.
    ///
    /// Some boards ask for a name made from their own address, and a ZTE MF286D asks
    /// for a different name on each boot **\[COMMUNITY\]**. Every name is still
    /// reported as it is asked for. A write is still refused, and so is a mode other
    /// than octet. Any client that reads from the listener gets this file, so the
    /// plan says so.
    pub fn answering_any_name(mut self) -> Self {
        self.any_name = true;
        self
    }

    /// Whether the file is served under any name.
    pub fn any_name(&self) -> bool {
        self.any_name
    }

    /// Listen on after the transfer, for at most `reads` reads of [`READ_DEADLINE`]
    /// each, and report every datagram that arrives.
    ///
    /// A board can report its result in a datagram of its own, as
    /// [`Event::Message`] describes. A request in that time is refused, because one
    /// complete transfer still ends the serve. Each datagram ends its read early, so
    /// the wait is at most `reads` seconds.
    pub fn lingering(mut self, reads: u32) -> Self {
        self.linger = reads;
        self
    }

    /// How many reads the server listens on for after the transfer.
    pub fn linger(&self) -> u32 {
        self.linger
    }

    /// Agree to this serve.
    pub fn confirm(self) -> ConfirmedServe<S> {
        ConfirmedServe(self)
    }
}

/// A [`ServePlan`] a person agreed to.
#[derive(Debug)]
pub struct ConfirmedServe<S>(ServePlan<S>);

/// Plan to serve a `bytes`-byte file from `listener`, under its one name, ending
/// with the transfer.
pub fn plan_serve<S>(listener: Listener<S>, bytes: u64) -> ServePlan<S> {
    ServePlan {
        listener,
        bytes,
        any_name: false,
        linger: 0,
    }
}

/// Serve `file` to the first board that completes a read of the listener's name.
///
/// Three rules hold:
///
/// - **Only that name is served**, unless the plan answers any name. A read of any
///   other name is answered with [`ErrorCode::FileNotFound`], and a write with
///   [`ErrorCode::AccessViolation`], each from a socket bound for the answer.
/// - **Every request is reported**, as [`Event::Requested`], whatever it names.
/// - **One complete transfer ends the serve.** A transfer that fails partway is
///   reported as [`Event::Failed`], and the server listens on, because a board in
///   a recovery loop asks again.
///
/// A plan that lingers listens on after the transfer, as
/// [`ServePlan::lingering`] says, and returns once that ends. A cancel then ends
/// the linger, and the transfer is still returned.
///
/// It agrees to what a client asks within [`LIMITS`]. It ends early only when
/// canceled, or when the file cannot be read. The transfer is not read back, as
/// [`NOT_READ_BACK`] says.
pub async fn serve<N: Datagram>(
    net: &mut N,
    confirmed: ConfirmedServe<N::Socket>,
    file: &mut dyn ReadAt,
    progress: ProgressSink<'_>,
    events: EventSink<'_>,
    cancel: &Cancel,
) -> Result<Transferred> {
    let ServePlan {
        listener,
        bytes,
        any_name,
        linger,
    } = confirmed.0;
    let Listener {
        socket: mut listening,
        local,
        name,
    } = listener;
    let mut watch = Watch {
        progress,
        events,
        cancel,
    };
    (watch.events)(Event::Listening { on: local });

    let mut buf = vec![0u8; MAX_DATAGRAM];
    loop {
        let Some((from, request)) = next_request(&mut listening, &mut buf, &mut watch).await?
        else {
            continue;
        };
        let named = (!any_name).then_some(name.as_str());
        if let Some((code, why)) = read_refusal(&request, named) {
            refuse(net, local.ip(), from, code, &why, &request, &mut watch).await;
            continue;
        }

        match serve_one(net, local.ip(), from, &request, bytes, file, &mut watch).await {
            Ok(transfer) => {
                // The client has the whole file, so nothing the linger meets can take
                // that back: a listener that fails ends the linger, and is reported.
                if linger > 0
                    && let Err(err) =
                        linger_on(net, &mut listening, local, &mut buf, linger, &mut watch).await
                {
                    (watch.events)(Event::Ignored {
                        from: local,
                        why: format!("the listener failed after the transfer: {err}"),
                    });
                }
                return Ok(transfer);
            }
            Err(err) if ends_one_transfer(&err) => {
                (watch.events)(Event::Failed {
                    with: from,
                    why: err.to_string(),
                });
            }
            Err(err) => return Err(err),
        }
    }
}

/// Receive the first write of the listener's name into `out`.
///
/// A read of any name is answered with [`ErrorCode::FileNotFound`], and a write of
/// another name with [`ErrorCode::AccessViolation`], and every request is reported
/// as [`Event::Requested`]. The first write of the right name that sends a block is
/// received, and its outcome is this call's. `out` is written forward and cannot
/// start again. A write that sends none is [`Event::Failed`], and the wait goes on.
///
/// Once the last block is in, it waits one more timeout before it returns. If the
/// sender sends the last block again in that time, it is acknowledged again. A
/// sender that did not hear the last acknowledgment would otherwise report the
/// upload failed.
/// A `tsize` the sender stated that disagrees with what it sent is
/// [`Error::Protocol`].
///
/// No more than `limit` bytes are written to `out`. A write whose `tsize` states
/// more is refused with [`ErrorCode::DiskFull`] before its first block, and the
/// wait goes on. One that states nothing and sends more is stopped with the same
/// error before the block that would pass the limit is written. [`RECEIVE_LIMIT`]
/// is the limit a caller names when it has no other.
pub async fn receive<N: Datagram>(
    net: &mut N,
    listener: Listener<N::Socket>,
    limit: u64,
    out: &mut dyn ImageWriter,
    progress: ProgressSink<'_>,
    events: EventSink<'_>,
    cancel: &Cancel,
) -> Result<Transferred> {
    let Listener {
        socket: mut listening,
        local,
        name,
    } = listener;
    let mut watch = Watch {
        progress,
        events,
        cancel,
    };
    (watch.events)(Event::Listening { on: local });

    let mut buf = vec![0u8; MAX_DATAGRAM];
    loop {
        let Some((from, request)) = next_request(&mut listening, &mut buf, &mut watch).await?
        else {
            continue;
        };
        let refusal = if !request.write {
            Some((
                ErrorCode::FileNotFound,
                format!("this server serves nothing. It takes a write of {name:?}"),
            ))
        } else if request.name != name.as_bytes() {
            Some((
                ErrorCode::AccessViolation,
                format!("this server takes a write of {name:?} and nothing else"),
            ))
        } else if !request.octet {
            Some((
                ErrorCode::IllegalOperation,
                "this server takes octet mode only".to_string(),
            ))
        } else {
            None
        };
        if let Some((code, why)) = refusal {
            refuse(net, local.ip(), from, code, &why, &request, &mut watch).await;
            continue;
        }
        // Until a block is written out, `out` is as it was, so a sender that asked
        // and sent nothing leaves the next one free to.
        let mut written = false;
        match receive_one(
            net,
            local.ip(),
            from,
            &request,
            limit,
            out,
            &mut written,
            &mut watch,
        )
        .await
        {
            Err(err) if !written && ends_one_transfer(&err) => {
                (watch.events)(Event::Failed {
                    with: from,
                    why: err.to_string(),
                });
            }
            outcome => return outcome,
        }
    }
}

/// A transfer's two sinks and its cancellation token, carried together.
struct Watch<'s, 'a> {
    progress: ProgressSink<'a>,
    events: EventSink<'a>,
    cancel: &'s Cancel,
}

/// A push, as [`send_file`] carries it out.
struct Push<'a> {
    from: IpAddr,
    to: SocketAddr,
    name: &'a str,
    bytes: u64,
    attempts: u32,
}

/// A request a listener heard, held as values so the buffer it arrived in can be
/// read into again.
struct Heard {
    write: bool,
    name: Vec<u8>,
    octet: bool,
    options: Options,
}

impl Heard {
    /// The name as text safe to show, cut to [`MESSAGE_TEXT`] bytes. The name a
    /// request is matched by is the bytes themselves.
    fn name_text(&self) -> String {
        datagram_text(&self.name)
    }
}

/// What a peer sent, held as values. A block's bytes stay in the receive buffer,
/// at `at`.
enum Reply {
    Ack(u16),
    Data { block: u16, at: Range<usize> },
    Error { code: ErrorCode, message: String },
    OptionAck(Options),
    Request,
}

impl Reply {
    fn read(packet: Packet<'_>) -> Self {
        match packet {
            Packet::Ack { block } => Reply::Ack(block),
            Packet::Data { block, data } => Reply::Data {
                block,
                at: 4..4 + data.len(),
            },
            Packet::Error { code, message } => Reply::Error { code, message },
            Packet::OptionAck(options) => Reply::OptionAck(options),
            Packet::Read(_) | Packet::Write(_) => Reply::Request,
        }
    }

    fn what(&self) -> &'static str {
        match self {
            Reply::Ack(_) => "an acknowledgment",
            Reply::Data { .. } => "a block",
            Reply::Error { .. } => "an error",
            Reply::OptionAck(_) => "an option acknowledgment",
            Reply::Request => "a request",
        }
    }
}

/// Who a wait accepts a datagram from.
#[derive(Debug, Clone, Copy)]
enum Source {
    /// The peer, at its port.
    Exactly(SocketAddr),
    /// Any port of this host: the first reply to a request comes from a port the
    /// server opened for the transfer.
    Host(IpAddr),
}

impl Source {
    fn accepts(self, source: SocketAddr) -> bool {
        match self {
            Source::Exactly(peer) => source == peer,
            Source::Host(ip) => source.ip() == ip,
        }
    }
}

/// The next packet from `from`, or `None` once `deadline` passes with nothing from
/// it.
///
/// A datagram from anyone else, or one that is not a TFTP packet, is reported and
/// skipped. [`NOISE`] of them in a row count as silence.
async fn hear<S: DatagramSocket>(
    socket: &mut S,
    from: Source,
    buf: &mut [u8],
    deadline: Duration,
    events: &mut EventSink<'_>,
) -> Result<Option<(Reply, SocketAddr)>> {
    for _ in 0..NOISE {
        let (n, source) = match socket.recv_from_within(buf, deadline).await {
            Ok(received) => received,
            Err(Error::Timeout { .. }) => return Ok(None),
            Err(err) => return Err(err),
        };
        if !from.accepts(source) {
            events(Event::Stranger { from: source });
            continue;
        }
        match tftp::parse(&buf[..n]) {
            Ok(packet) => return Ok(Some((Reply::read(packet), source))),
            Err(why) => events(Event::Ignored {
                from: source,
                why: format!("a datagram that is not a TFTP packet ({why})"),
            }),
        }
    }
    Ok(None)
}

/// The next request at a listener, or `None` when the read brought nothing to act
/// on. Anything that is not a request is reported and dropped.
async fn next_request<S: DatagramSocket>(
    listening: &mut S,
    buf: &mut [u8],
    watch: &mut Watch<'_, '_>,
) -> Result<Option<(SocketAddr, Heard)>> {
    if watch.cancel.is_canceled() {
        return Err(Error::Canceled);
    }
    Ok(match listen_once(listening, buf, watch).await? {
        Listened::Request(from, heard) => Some((from, heard)),
        Listened::Quiet | Listened::Other => None,
    })
}

/// What one read of a listener heard.
enum Listened {
    /// Nothing, before the deadline.
    Quiet,
    /// A request, already reported.
    Request(SocketAddr, Heard),
    /// A datagram that is not a request, already reported.
    Other,
}

/// Read a listener once, and report what it heard.
///
/// A request is reported as [`Event::Requested`]. A TFTP packet that is not a
/// request is [`Event::Ignored`], and a datagram that is not TFTP is
/// [`Event::Message`], with its text.
async fn listen_once<S: DatagramSocket>(
    listening: &mut S,
    buf: &mut [u8],
    watch: &mut Watch<'_, '_>,
) -> Result<Listened> {
    let (n, from) = match listening.recv_from_within(buf, READ_DEADLINE).await {
        Ok(received) => received,
        // A listener sends nothing, so it hears no ICMP error. One that arrives
        // anyway is about nobody this server is talking to.
        Err(Error::Timeout { .. } | Error::NotListening(_)) => return Ok(Listened::Quiet),
        Err(err) => return Err(err),
    };
    if from.port() == 0 {
        (watch.events)(Event::Ignored {
            from,
            why: "a datagram from port 0, where no answer can go".to_string(),
        });
        return Ok(Listened::Other);
    }
    let heard = match tftp::parse(&buf[..n]) {
        Ok(Packet::Read(request)) => (false, request),
        Ok(Packet::Write(request)) => (true, request),
        Ok(_) => {
            (watch.events)(Event::Ignored {
                from,
                why: "a packet that is not a request, at the listener".to_string(),
            });
            return Ok(Listened::Other);
        }
        Err(_) => {
            (watch.events)(Event::Message {
                from,
                text: datagram_text(&buf[..n]),
                bytes: n,
            });
            return Ok(Listened::Other);
        }
    };
    let (write, request) = heard;
    let heard = Heard {
        write,
        name: request.name.to_vec(),
        octet: request.is_octet(),
        options: request.options,
    };
    (watch.events)(Event::Requested {
        from,
        name: heard.name_text(),
        write,
    });
    Ok(Listened::Request(from, heard))
}

/// How many bytes of a datagram that is not TFTP [`datagram_text`] shows.
pub const MESSAGE_TEXT: usize = 256;

/// The bytes of a datagram that is not TFTP, as text a terminal shows safely.
///
/// Printable ASCII stays as it is, apart from a quote and a backslash, which are
/// escaped. A line end and a tab are written `\n`, `\r` and `\t`, and any other
/// byte `\xNN`. At most [`MESSAGE_TEXT`] bytes are shown. The bytes come from the
/// network, and a control character printed to a terminal can move its cursor.
pub fn datagram_text(bytes: &[u8]) -> String {
    let mut text = String::new();
    for &byte in bytes.iter().take(MESSAGE_TEXT) {
        match byte {
            b'"' => text.push_str("\\\""),
            b'\\' => text.push_str("\\\\"),
            b'\n' => text.push_str("\\n"),
            b'\r' => text.push_str("\\r"),
            b'\t' => text.push_str("\\t"),
            0x20..=0x7e => text.push(char::from(byte)),
            other => text.push_str(&format!("\\x{other:02x}")),
        }
    }
    text
}

/// Listen on after a serve's transfer, for at most `reads` reads, reporting
/// everything that arrives.
///
/// A request is refused, because one complete transfer ends the serve. A cancel
/// ends the linger, and is not an error: the transfer already completed.
async fn linger_on<N: Datagram>(
    net: &mut N,
    listening: &mut N::Socket,
    local: SocketAddr,
    buf: &mut [u8],
    reads: u32,
    watch: &mut Watch<'_, '_>,
) -> Result<()> {
    (watch.events)(Event::Lingering { reads });
    for _ in 0..reads {
        if watch.cancel.is_canceled() {
            return Ok(());
        }
        if let Listened::Request(from, request) = listen_once(listening, buf, watch).await? {
            let (code, why) = if request.write {
                (
                    ErrorCode::AccessViolation,
                    "this server takes no writes".to_string(),
                )
            } else {
                (
                    ErrorCode::FileNotFound,
                    "this server has served its file once, and serves nothing more".to_string(),
                )
            };
            refuse(net, local.ip(), from, code, &why, &request, watch).await;
        }
    }
    Ok(())
}

/// Answer a request with an `ERROR`, from a socket bound for the answer.
///
/// An answer that cannot be sent is reported and goes no further. The address a
/// request claims to come from is the sender's word, so one that takes no answer
/// must not end a server.
async fn refuse<N: Datagram>(
    net: &mut N,
    ip: IpAddr,
    to: SocketAddr,
    code: ErrorCode,
    why: &str,
    request: &Heard,
    watch: &mut Watch<'_, '_>,
) {
    let answered = async {
        let mut socket = net.bind(SocketAddr::new(ip, 0)).await?;
        socket.send_to(&tftp::error(code, why), to).await
    }
    .await;
    (watch.events)(Event::Refused {
        from: to,
        name: request.name_text(),
        why: match answered {
            // A client that has gone already is refused all the same.
            Ok(()) | Err(Error::NotListening(_)) => why.to_string(),
            Err(err) => format!("{why}. The answer could not be sent: {err}"),
        },
    });
}

/// Whether an error ends one transfer a server started, and leaves the server to
/// listen on. A socket that cannot reach the address a request came from is one:
/// that address is the sender's word. A file that cannot be read and a
/// cancellation end the server.
fn ends_one_transfer(err: &Error) -> bool {
    matches!(
        err,
        Error::Unanswered { .. }
            | Error::NotListening(_)
            | Error::NoRoute(_)
            | Error::DeviceRefused { .. }
            | Error::Protocol(_)
            | Error::Network(_)
    )
}

/// How long a silence lasts in a transfer that agreed to `agreed`.
fn timeout_of(agreed: &Agreed) -> Duration {
    agreed
        .timeout
        .map_or(TIMEOUT, |seconds| Duration::from_secs(u64::from(seconds)))
}

/// The error a peer's `ERROR` packet ends a transfer with. Its message is whatever
/// the peer sent, so it is shown as [`datagram_text`] shows any datagram.
fn refused_by_peer(name: &str, code: ErrorCode, message: &str) -> Error {
    let message = datagram_text(message.as_bytes());
    Error::DeviceRefused {
        command: format!("TFTP transfer of {name}"),
        reason: if message.is_empty() {
            code.to_string()
        } else {
            format!("{message} ({code})")
        },
    }
}

/// Send a write request until a server answers, then send the file.
async fn send_file<N: Datagram>(
    net: &mut N,
    push: &Push<'_>,
    file: &mut dyn ReadAt,
    watch: &mut Watch<'_, '_>,
) -> Result<Transferred> {
    let mut socket = net.bind(SocketAddr::new(push.from, 0)).await?;
    let asked = push_options(push.bytes);
    let request = tftp::write_request(push.name, &asked);
    let mut buf = vec![0u8; MAX_DATAGRAM];

    let (peer, agreed) = 'asking: {
        for attempt in 1..=push.attempts {
            if watch.cancel.is_canceled() {
                return Err(Error::Canceled);
            }
            (watch.events)(Event::Asked {
                to: push.to,
                attempt,
            });
            let answer = match socket.send_to(&request, push.to).await {
                Ok(()) => {
                    hear(
                        &mut socket,
                        Source::Host(push.to.ip()),
                        &mut buf,
                        ASK_EVERY,
                        &mut watch.events,
                    )
                    .await
                }
                Err(err) => Err(err),
            };
            match answer {
                Ok(None) => (watch.events)(Event::Silence { waited: ASK_EVERY }),
                Err(Error::NotListening(_)) => {
                    // Windows reports a closed port at once, so the wait a silence
                    // would have spent is spent here, and the budget stays in time.
                    (watch.events)(Event::NotListening { at: push.to });
                    settle(ASK_EVERY.as_millis() as u32).await;
                }
                Err(err) => return Err(err),
                Ok(Some((Reply::Ack(0), from))) => break 'asking (from, Agreed::PLAIN),
                Ok(Some((Reply::OptionAck(answered), from))) => {
                    match tftp::accept(&asked, &answered) {
                        Ok(agreed) => break 'asking (from, agreed),
                        Err(why) => {
                            let _ = socket
                                .send_to(&tftp::error(ErrorCode::OptionsRefused, &why), from)
                                .await;
                            return Err(Error::Protocol(format!(
                                "the server at {from} answered the write request with options \
                                 it was not asked for: {why}"
                            )));
                        }
                    }
                }
                Ok(Some((Reply::Error { code, message }, _))) => {
                    return Err(refused_by_peer(push.name, code, &message));
                }
                Ok(Some((other, from))) => (watch.events)(Event::Ignored {
                    from,
                    why: format!(
                        "{} where an answer to the write request belongs",
                        other.what()
                    ),
                }),
            }
        }
        return Err(Error::Unanswered {
            peer: push.to,
            waited: ASK_EVERY * push.attempts,
        });
    };

    socket.connect(peer).await?;
    (watch.events)(Event::Agreed { with: peer, agreed });
    let local = socket.local_addr()?;
    let (crc32, resent) = send_blocks(
        &mut socket,
        peer,
        push.name,
        &agreed,
        file,
        push.bytes,
        watch,
    )
    .await?;
    Ok(Transferred {
        peer,
        local,
        bytes: push.bytes,
        agreed,
        crc32,
        resent,
    })
}

/// Answer a read request for the served file, and send it.
async fn serve_one<N: Datagram>(
    net: &mut N,
    ip: IpAddr,
    peer: SocketAddr,
    request: &Heard,
    bytes: u64,
    file: &mut dyn ReadAt,
    watch: &mut Watch<'_, '_>,
) -> Result<Transferred> {
    let mut socket = net.bind(SocketAddr::new(ip, 0)).await?;
    socket.connect(peer).await?;
    let (agreed, oack) = tftp::answer(&request.options, LIMITS, Some(bytes));
    let name = &request.name_text();

    if !oack.is_empty() {
        // The client acknowledges the OACK with ACK 0 before the first block.
        let offer = tftp::option_ack(&oack);
        let timeout = timeout_of(&agreed);
        let mut buf = vec![0u8; MAX_DATAGRAM];
        let mut silences = 0;
        let mut idle = 0;
        socket.send(&offer).await?;
        loop {
            if watch.cancel.is_canceled() {
                return Err(Error::Canceled);
            }
            let heard = hear(
                &mut socket,
                Source::Exactly(peer),
                &mut buf,
                timeout,
                &mut watch.events,
            )
            .await?;
            match heard {
                Some((Reply::Ack(0), _)) => break,
                Some((Reply::Error { code, message }, _)) => {
                    return Err(refused_by_peer(name, code, &message));
                }
                // A peer that answers with nothing useful is silent, as far as the
                // offer is concerned.
                Some((other, from)) => {
                    (watch.events)(Event::Ignored {
                        from,
                        why: format!("{} where the answer to the options belongs", other.what()),
                    });
                    idle += 1;
                    if idle >= NOISE {
                        return Err(Error::Unanswered {
                            peer,
                            waited: timeout,
                        });
                    }
                }
                None => {
                    (watch.events)(Event::Silence { waited: timeout });
                    silences += 1;
                    if silences > RETRIES {
                        return Err(Error::Unanswered {
                            peer,
                            waited: timeout * (RETRIES + 1),
                        });
                    }
                    socket.send(&offer).await?;
                }
            }
        }
    }

    (watch.events)(Event::Agreed { with: peer, agreed });
    let local = socket.local_addr()?;
    let (crc32, resent) = send_blocks(&mut socket, peer, name, &agreed, file, bytes, watch).await?;
    Ok(Transferred {
        peer,
        local,
        bytes,
        agreed,
        crc32,
        resent,
    })
}

/// Send `len` bytes of `file` to `peer`, a window at a time, until the last block is
/// acknowledged. Returns the CRC-32 of what went, and how many blocks went again.
async fn send_blocks<S: DatagramSocket>(
    socket: &mut S,
    peer: SocketAddr,
    name: &str,
    agreed: &Agreed,
    file: &mut dyn ReadAt,
    len: u64,
    watch: &mut Watch<'_, '_>,
) -> Result<(u32, u64)> {
    let mut sender = Sender::new(len, agreed);
    let timeout = timeout_of(agreed);
    let mut block = vec![0u8; usize::from(agreed.block_size)];
    let mut buf = vec![0u8; MAX_DATAGRAM];
    let mut crc = 0u32;
    let mut summed = 0u64;
    let mut resend = 0u32;
    let mut resent = 0u64;

    (watch.progress)(Progress::Started { total_bytes: len });
    while !sender.is_done() {
        if watch.cancel.is_canceled() {
            let _ = socket
                .send(&tftp::error(
                    ErrorCode::Undefined,
                    "the transfer was canceled",
                ))
                .await;
            return Err(Error::Canceled);
        }

        let window = sender.window();
        for index in window.clone() {
            let at = sender.block(index);
            let bytes = &mut block[..at.len];
            file.read_at(at.offset, bytes).await?;
            // Each block is checksummed the first time it goes, and windows start
            // where the last acknowledgment left off, so the blocks are summed once
            // each, in order.
            if index > summed {
                crc = crc32_update(crc, bytes);
                summed = index;
            }
            socket.send(&tftp::data(at.number, bytes)).await?;
        }
        if resend > 0 {
            resent += window.end() - window.start() + 1;
        }
        (watch.events)(Event::Sent {
            first: *window.start(),
            last: *window.end(),
            resend,
        });

        // Wait for an acknowledgment that moves the sender. A duplicate sends
        // nothing, and only silence sends the window again.
        let mut idle = 0;
        loop {
            let heard = hear(
                socket,
                Source::Exactly(peer),
                &mut buf,
                timeout,
                &mut watch.events,
            )
            .await?;
            let Some((reply, from)) = heard else {
                (watch.events)(Event::Silence { waited: timeout });
                resend += 1;
                if resend > RETRIES {
                    return Err(Error::Unanswered {
                        peer,
                        waited: timeout * (RETRIES + 1),
                    });
                }
                break;
            };
            match reply {
                Reply::Ack(number) => match sender.on_ack(number) {
                    Acked::Moved { through } => {
                        resend = 0;
                        (watch.events)(Event::Acknowledged { block: through });
                        (watch.progress)(Progress::Advanced {
                            done_bytes: sender.bytes_acknowledged(),
                            total_bytes: len,
                        });
                        break;
                    }
                    Acked::Duplicate => (watch.events)(Event::Duplicate { number }),
                    Acked::Stray => (watch.events)(Event::Ignored {
                        from,
                        why: format!("an acknowledgment of block number {number}, not waiting"),
                    }),
                },
                Reply::Error { code, message } => {
                    return Err(refused_by_peer(name, code, &message));
                }
                other => (watch.events)(Event::Ignored {
                    from,
                    why: format!("{} where an acknowledgment belongs", other.what()),
                }),
            }
            // A peer that answers with nothing useful is silent, as far as the
            // window is concerned.
            idle += 1;
            if idle >= NOISE {
                resend += 1;
                if resend > RETRIES {
                    return Err(Error::Unanswered {
                        peer,
                        waited: timeout * (RETRIES + 1),
                    });
                }
                break;
            }
        }
    }
    (watch.progress)(Progress::Finished { done_bytes: len });
    Ok((crc, resent))
}

/// Answer a write request for the expected name, and receive the file.
#[allow(clippy::too_many_arguments)]
async fn receive_one<N: Datagram>(
    net: &mut N,
    ip: IpAddr,
    peer: SocketAddr,
    request: &Heard,
    limit: u64,
    out: &mut dyn ImageWriter,
    written: &mut bool,
    watch: &mut Watch<'_, '_>,
) -> Result<Transferred> {
    let mut socket = net.bind(SocketAddr::new(ip, 0)).await?;
    socket.connect(peer).await?;
    let (agreed, oack) = tftp::answer(&request.options, LIMITS, None);
    let name = &request.name_text();
    if let Some(stated) = agreed.transfer_size
        && stated > limit
    {
        let why = format!("the file is {stated} bytes, more than the {limit} this server takes");
        let _ = socket.send(&tftp::error(ErrorCode::DiskFull, &why)).await;
        return Err(Error::Protocol(format!(
            "{peer} asked to write {stated} bytes, more than the {limit} this receive takes. \
             Nothing was written"
        )));
    }
    // An OACK answers a write request as ACK 0 does, and either goes again while
    // the sender is silent before its first block.
    let mut answer = if oack.is_empty() {
        tftp::ack(0)
    } else {
        tftp::option_ack(&oack)
    };
    socket.send(&answer).await?;
    (watch.events)(Event::Agreed { with: peer, agreed });

    let local = socket.local_addr()?;
    let mut receiver = Receiver::new(&agreed);
    let timeout = timeout_of(&agreed);
    let stated = agreed.transfer_size;
    let mut buf = vec![0u8; MAX_DATAGRAM];
    let mut crc = 0u32;
    let mut silences = 0;
    let mut idle = 0;
    let mut done = 0u64;
    let mut resent = 0u64;

    (watch.progress)(Progress::Started {
        total_bytes: stated.unwrap_or(0),
    });
    while !receiver.is_finished() {
        if watch.cancel.is_canceled() {
            let _ = socket
                .send(&tftp::error(
                    ErrorCode::Undefined,
                    "the transfer was canceled",
                ))
                .await;
            return Err(Error::Canceled);
        }
        let heard = hear(
            &mut socket,
            Source::Exactly(peer),
            &mut buf,
            timeout,
            &mut watch.events,
        )
        .await?;
        let Some((reply, from)) = heard else {
            (watch.events)(Event::Silence { waited: timeout });
            silences += 1;
            if silences > RETRIES {
                return Err(Error::Unanswered {
                    peer,
                    waited: timeout * (RETRIES + 1),
                });
            }
            // The last block received in order, which can be past the last one the
            // window had reached an acknowledgment for. The sender goes on from it.
            if receiver.blocks() > 0 {
                answer = tftp::ack(receiver.ack());
            }
            socket.send(&answer).await?;
            resent += 1;
            continue;
        };
        // Only a block that moves the transfer on starts the patience over. A peer
        // that sends nothing else for long enough has stopped.
        idle += 1;
        if idle > NOISE * RETRIES {
            return Err(Error::Unanswered {
                peer,
                waited: timeout,
            });
        }
        match reply {
            Reply::Data { block, at } => {
                let taken = match receiver.on_data(block, &buf[at]) {
                    Ok(taken) => taken,
                    Err(why) => {
                        let _ = socket
                            .send(&tftp::error(ErrorCode::IllegalOperation, &why))
                            .await;
                        return Err(Error::Protocol(format!("{peer} sent {why}")));
                    }
                };
                match taken {
                    Received::Next { data, ack, .. } => {
                        silences = 0;
                        idle = 0;
                        // A sender that goes on past the length it stated is not
                        // sending that file, and would fill the disk with it. One
                        // that stated none is held to the limit.
                        done += data.len() as u64;
                        if let Some(stated) = stated
                            && done > stated
                        {
                            let why =
                                format!("sent more than the {stated} bytes it said the file holds");
                            let _ = socket.send(&tftp::error(ErrorCode::DiskFull, &why)).await;
                            return Err(Error::Protocol(format!("{peer} {why}")));
                        }
                        if done > limit {
                            let why = format!(
                                "sent more than the {limit} bytes this server takes, so the \
                                 transfer was stopped there"
                            );
                            let _ = socket.send(&tftp::error(ErrorCode::DiskFull, &why)).await;
                            return Err(Error::Protocol(format!("{peer} {why}")));
                        }
                        *written = true;
                        if let Err(err) = out.write_all(data).await {
                            let _ = socket
                                .send(&tftp::error(
                                    ErrorCode::DiskFull,
                                    "the file could not be written",
                                ))
                                .await;
                            return Err(err);
                        }
                        crc = crc32_update(crc, data);
                        (watch.events)(Event::Received {
                            block: receiver.blocks(),
                            len: data.len(),
                            acked: ack.is_some(),
                        });
                        if let Some(number) = ack {
                            answer = tftp::ack(number);
                            socket.send(&answer).await?;
                        }
                        (watch.progress)(Progress::Advanced {
                            done_bytes: receiver.bytes(),
                            total_bytes: stated.unwrap_or(0).max(receiver.bytes()),
                        });
                    }
                    Received::Again { ack } | Received::Ahead { ack } => {
                        (watch.events)(Event::OutOfOrder {
                            number: block,
                            acked: ack.is_some(),
                        });
                        if let Some(number) = ack {
                            socket.send(&tftp::ack(number)).await?;
                        }
                    }
                }
            }
            Reply::Error { code, message } => {
                return Err(refused_by_peer(name, code, &message));
            }
            other => (watch.events)(Event::Ignored {
                from,
                why: format!("{} where a block belongs", other.what()),
            }),
        }
    }
    out.flush().await?;

    // Dally: a sender that did not hear the last acknowledgment sends the last block
    // again, and is answered again. One silence ends the wait.
    let last = receiver.ack();
    for _ in 0..=RETRIES {
        match hear(
            &mut socket,
            Source::Exactly(peer),
            &mut buf,
            timeout,
            &mut watch.events,
        )
        .await
        {
            Ok(Some((Reply::Data { block, .. }, _))) if block == last => {
                socket.send(&tftp::ack(last)).await?;
                resent += 1;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }

    let bytes = receiver.bytes();
    if let Some(stated) = stated
        && stated != bytes
    {
        return Err(Error::Protocol(format!(
            "{peer} said it would send {stated} bytes, and sent {bytes}"
        )));
    }
    (watch.progress)(Progress::Finished { done_bytes: bytes });
    Ok(Transferred {
        peer,
        local,
        bytes,
        agreed,
        crc32: crc,
        resent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::crc::crc32;
    use crate::image::SyncWriter;
    use crate::transport::testing::{
        NetStep, ScriptedNetwork, ScriptedSerial, ScriptedSocket, SerialStep, typed_line,
    };
    use crate::uboot::{DEFAULT_PROMPT, INTERRUPT};
    use std::io;

    const BOARD: [u8; 4] = [192, 168, 1, 1];
    const HOST: [u8; 4] = [192, 168, 1, 254];

    fn at(ip: [u8; 4], port: u16) -> SocketAddr {
        SocketAddr::from((ip, port))
    }

    fn bind(local: SocketAddr, bound: SocketAddr) -> NetStep {
        NetStep::Bind { local, bound }
    }

    fn send(socket: usize, to: SocketAddr, data: Vec<u8>) -> NetStep {
        NetStep::Send { socket, to, data }
    }

    fn arrive(socket: usize, from: SocketAddr, data: Vec<u8>) -> NetStep {
        NetStep::Arrive { socket, from, data }
    }

    fn connect(socket: usize, peer: SocketAddr, local: SocketAddr) -> NetStep {
        NetStep::Connect {
            socket,
            peer,
            local,
        }
    }

    /// A file that is not a whole number of any block size, so every transfer
    /// ends on a short block.
    fn payload(len: usize) -> Vec<u8> {
        (0..len as u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect()
    }

    /// The blocks and acknowledgments of a lock-step transfer of `file` from socket
    /// `socket` to `peer`, the acknowledgments arriving from `peer`.
    fn lock_step(socket: usize, peer: SocketAddr, file: &[u8], block_size: usize) -> Vec<NetStep> {
        let mut steps = Vec::new();
        let blocks = file.len() / block_size + 1;
        for index in 1..=blocks {
            let from = (index - 1) * block_size;
            let to = (from + block_size).min(file.len());
            steps.push(send(
                socket,
                peer,
                tftp::data(index as u16, &file[from..to]),
            ));
            steps.push(arrive(socket, peer, tftp::ack(index as u16)));
        }
        steps
    }

    /// The probe [`facing`] binds and connects, as socket `socket`.
    fn probe(socket: usize, peer: SocketAddr) -> Vec<NetStep> {
        vec![
            bind(at([0, 0, 0, 0], 0), at([0, 0, 0, 0], 40_000)),
            connect(socket, peer, at(HOST, 40_000)),
        ]
    }

    fn quiet() -> (impl FnMut(Progress), impl FnMut(Event)) {
        (|_| {}, |_| {})
    }

    /// Plan a push to the board's port 69 and run it, collecting events.
    fn run_push(
        net: &mut ScriptedNetwork,
        file: &[u8],
        attempts: u32,
    ) -> (Result<Transferred>, Vec<Event>) {
        let mut events = Vec::new();
        let result = pollster::block_on(async {
            let plan = plan_push(
                net,
                at(BOARD, 69),
                "openwrt.bin",
                file.len() as u64,
                attempts,
            )
            .await?;
            assert_eq!(
                plan.from,
                IpAddr::from(HOST),
                "the plan names the facing address"
            );
            let mut image = file.to_vec();
            push(
                net,
                plan.confirm(),
                &mut image,
                &mut |_| {},
                &mut |event| events.push(event),
                &Cancel::new(),
            )
            .await
        });
        (result, events)
    }

    /// The write request a push sends for `file`.
    fn push_request(file: &[u8]) -> Vec<u8> {
        tftp::write_request("openwrt.bin", &push_options(file.len() as u64))
    }

    /// The first half of a push: the probe, the transfer's socket, and the request.
    fn push_start(file: &[u8]) -> Vec<NetStep> {
        let mut steps = probe(0, at(BOARD, 69));
        steps.push(bind(at(HOST, 0), at(HOST, 50_000)));
        steps.push(send(1, at(BOARD, 69), push_request(file)));
        steps
    }

    /// `tftpsrv` answers from a port of its own with a plain `ACK 0`, whatever it
    /// was asked, so the push runs at 512-byte blocks in lock-step, as the bench
    /// measured. The socket connects to that port, and the checksum is the file's.
    #[test]
    fn a_push_to_tftpsrv_runs_in_512_byte_lock_step() {
        let file = payload(1300);
        let server = at(BOARD, 2305);
        let mut steps = push_start(&file);
        steps.push(arrive(1, server, tftp::ack(0)));
        steps.push(connect(1, server, at(HOST, 50_000)));
        steps.extend(lock_step(1, server, &file, 512));
        let mut net = ScriptedNetwork::new(steps);

        let (result, events) = run_push(&mut net, &file, 3);
        let sent = result.expect("the push completes");
        assert_eq!(sent.agreed, Agreed::PLAIN);
        assert_eq!(sent.peer, server);
        assert_eq!(sent.crc32, crc32(&file));
        assert_eq!(sent.bytes, 1300);
        assert!(events.contains(&Event::Agreed {
            with: server,
            agreed: Agreed::PLAIN
        }));
        net.assert_drained();
    }

    /// A push started before the board's server asks again every second, and the
    /// silences are reported. The bench measured this against `tftpsrv` typed five
    /// seconds after the push began.
    #[test]
    fn a_push_asks_again_until_the_server_answers() {
        let file = payload(100);
        let server = at(BOARD, 1394);
        let mut steps = push_start(&file);
        steps.push(NetStep::Silence { socket: 1 });
        steps.push(send(1, at(BOARD, 69), push_request(&file)));
        steps.push(arrive(1, server, tftp::ack(0)));
        steps.push(connect(1, server, at(HOST, 50_000)));
        steps.extend(lock_step(1, server, &file, 512));
        let mut net = ScriptedNetwork::new(steps);

        let (result, events) = run_push(&mut net, &file, 3);
        result.expect("the second request is answered");
        assert!(events.contains(&Event::Asked {
            to: at(BOARD, 69),
            attempt: 2
        }));
        net.assert_drained();
    }

    /// Windows reports a closed port on the next call of any socket that sent to
    /// it. Before the first reply, that means the server is not up yet, and the
    /// request goes again.
    #[test]
    fn a_closed_port_before_the_first_reply_is_asked_again() {
        let file = payload(10);
        let server = at(BOARD, 2000);
        let mut steps = push_start(&file);
        steps.push(NetStep::Refused { socket: 1 });
        steps.push(send(1, at(BOARD, 69), push_request(&file)));
        steps.push(arrive(1, server, tftp::ack(0)));
        steps.push(connect(1, server, at(HOST, 50_000)));
        steps.extend(lock_step(1, server, &file, 512));
        let mut net = ScriptedNetwork::new(steps);

        let (result, events) = run_push(&mut net, &file, 2);
        result.expect("the push completes once the server is up");
        assert!(events.contains(&Event::NotListening { at: at(BOARD, 69) }));
        net.assert_drained();
    }

    /// A push nobody answers ends with the server's address and the time spent.
    #[test]
    fn a_push_nobody_answers_is_unanswered() {
        let file = payload(10);
        let mut steps = push_start(&file);
        steps.push(NetStep::Silence { socket: 1 });
        steps.push(send(1, at(BOARD, 69), push_request(&file)));
        steps.push(NetStep::Silence { socket: 1 });
        let mut net = ScriptedNetwork::new(steps);

        let (result, _) = run_push(&mut net, &file, 2);
        let Err(Error::Unanswered { peer, waited }) = result else {
            panic!("an unanswered push says so: {result:?}");
        };
        assert_eq!((peer, waited), (at(BOARD, 69), Duration::from_secs(2)));
        net.assert_drained();
    }

    /// A server that agrees to a smaller block than asked is used at that size.
    #[test]
    fn a_server_that_agrees_to_options_is_used_at_them() {
        let file = payload(2500);
        let server = at(BOARD, 3000);
        let answered = Options {
            block_size: Some(1024),
            transfer_size: Some(2500),
            ..Options::default()
        };
        let mut steps = push_start(&file);
        steps.push(arrive(1, server, tftp::option_ack(&answered)));
        steps.push(connect(1, server, at(HOST, 50_000)));
        steps.extend(lock_step(1, server, &file, 1024));
        let mut net = ScriptedNetwork::new(steps);

        let (result, _) = run_push(&mut net, &file, 1);
        let sent = result.expect("the push completes");
        assert_eq!(sent.agreed.block_size, 1024);
        assert_eq!(sent.agreed.transfer_size, Some(2500));
        net.assert_drained();
    }

    /// An `OACK` naming an option the push did not ask for is refused with
    /// `ERROR 8`, and nothing is sent.
    #[test]
    fn an_oack_the_push_did_not_ask_for_is_refused() {
        let file = payload(10);
        let server = at(BOARD, 3001);
        let answered = Options {
            window_size: Some(8),
            ..Options::default()
        };
        let mut steps = push_start(&file);
        steps.push(arrive(1, server, tftp::option_ack(&answered)));
        steps.push(send(
            1,
            server,
            tftp::error(
                ErrorCode::OptionsRefused,
                "the server agreed to a window nobody asked for",
            ),
        ));
        let mut net = ScriptedNetwork::new(steps);

        let (result, _) = run_push(&mut net, &file, 1);
        assert!(matches!(result, Err(Error::Protocol(_))), "{result:?}");
        net.assert_drained();
    }

    /// An `ERROR` partway through ends the push, carrying the server's own words.
    #[test]
    fn an_error_mid_transfer_ends_the_push() {
        let file = payload(1000);
        let server = at(BOARD, 3002);
        let mut steps = push_start(&file);
        steps.push(arrive(1, server, tftp::ack(0)));
        steps.push(connect(1, server, at(HOST, 50_000)));
        steps.push(send(1, server, tftp::data(1, &file[..512])));
        steps.push(arrive(
            1,
            server,
            tftp::error(ErrorCode::DiskFull, "no room"),
        ));
        let mut net = ScriptedNetwork::new(steps);

        let (result, _) = run_push(&mut net, &file, 1);
        let Err(Error::DeviceRefused { reason, .. }) = result else {
            panic!("the server's error ends the push: {result:?}");
        };
        assert!(reason.contains("no room"), "{reason}");
        net.assert_drained();
    }

    /// No Sorcerer's Apprentice: a duplicate acknowledgment sends nothing. The
    /// script has no send between the duplicate and the acknowledgment after it,
    /// so a block sent there would fail the test.
    #[test]
    fn a_duplicate_acknowledgment_sends_nothing() {
        let file = payload(1100);
        let server = at(BOARD, 3003);
        let mut steps = push_start(&file);
        steps.push(arrive(1, server, tftp::ack(0)));
        steps.push(connect(1, server, at(HOST, 50_000)));
        steps.push(send(1, server, tftp::data(1, &file[..512])));
        steps.push(arrive(1, server, tftp::ack(1)));
        steps.push(send(1, server, tftp::data(2, &file[512..1024])));
        steps.push(arrive(1, server, tftp::ack(1)));
        steps.push(arrive(1, server, tftp::ack(2)));
        steps.push(send(1, server, tftp::data(3, &file[1024..])));
        steps.push(arrive(1, server, tftp::ack(3)));
        let mut net = ScriptedNetwork::new(steps);

        let (result, events) = run_push(&mut net, &file, 1);
        result.expect("the push completes");
        assert!(events.contains(&Event::Duplicate { number: 1 }));
        net.assert_drained();
    }

    /// A silence sends the window again. Too many end the transfer.
    #[test]
    fn silence_sends_the_window_again_until_the_retries_run_out() {
        let file = payload(100);
        let server = at(BOARD, 3004);
        let mut steps = push_start(&file);
        steps.push(arrive(1, server, tftp::ack(0)));
        steps.push(connect(1, server, at(HOST, 50_000)));
        for _ in 0..=RETRIES {
            steps.push(send(1, server, tftp::data(1, &file)));
            steps.push(NetStep::Silence { socket: 1 });
        }
        let mut net = ScriptedNetwork::new(steps);

        let (result, events) = run_push(&mut net, &file, 1);
        assert!(
            matches!(result, Err(Error::Unanswered { peer, .. }) if peer == server),
            "{result:?}"
        );
        assert!(events.contains(&Event::Sent {
            first: 1,
            last: 1,
            resend: RETRIES
        }));
        net.assert_drained();
    }

    /// A datagram from another address is ignored, a stranger that arrived before
    /// the socket was connected included. So is a zero-length datagram, which is no
    /// packet at all.
    #[test]
    fn strangers_and_empty_datagrams_are_ignored() {
        let file = payload(10);
        let server = at(BOARD, 3005);
        let stranger = at([192, 168, 1, 77], 3005);
        let mut steps = push_start(&file);
        steps.push(arrive(1, server, tftp::ack(0)));
        steps.push(connect(1, server, at(HOST, 50_000)));
        steps.push(send(1, server, tftp::data(1, &file)));
        steps.push(arrive(1, stranger, tftp::ack(1)));
        steps.push(arrive(1, at(BOARD, 4444), tftp::ack(1)));
        steps.push(arrive(1, server, Vec::new()));
        steps.push(arrive(1, server, tftp::ack(1)));
        let mut net = ScriptedNetwork::new(steps);

        let (result, events) = run_push(&mut net, &file, 1);
        result.expect("the push completes");
        assert!(events.contains(&Event::Stranger { from: stranger }));
        assert!(events.contains(&Event::Stranger {
            from: at(BOARD, 4444)
        }));
        net.assert_drained();
    }

    /// After the first reply, a closed port ends the push with the peer's address.
    #[test]
    fn a_closed_port_after_the_first_reply_ends_the_push() {
        let file = payload(10);
        let server = at(BOARD, 3006);
        let mut steps = push_start(&file);
        steps.push(arrive(1, server, tftp::ack(0)));
        steps.push(connect(1, server, at(HOST, 50_000)));
        steps.push(send(1, server, tftp::data(1, &file)));
        steps.push(NetStep::Refused { socket: 1 });
        let mut net = ScriptedNetwork::new(steps);

        let (result, _) = run_push(&mut net, &file, 1);
        assert!(
            matches!(result, Err(Error::NotListening(peer)) if peer == server),
            "{result:?}"
        );
        net.assert_drained();
    }

    /// The listener for every serve and receive test.
    fn listening() -> Vec<NetStep> {
        vec![bind(at([0, 0, 0, 0], 69), at([0, 0, 0, 0], 69))]
    }

    /// The read request U-Boot 2026.10's `tftpboot` sends, as the bench measured.
    fn uboot_read(name: &str, window: Option<u16>) -> Vec<u8> {
        let mut out = b"\0\x01".to_vec();
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b"\0octet\0timeout\x005\0tsize\x000\0blksize\x001468\0");
        if let Some(window) = window {
            out.extend_from_slice(format!("windowsize\0{window}\0").as_bytes());
        }
        out
    }

    fn run_serve(
        net: &mut ScriptedNetwork,
        file: &[u8],
        cancel: &Cancel,
    ) -> (Result<Transferred>, Vec<Event>) {
        run_serve_planned(net, file, cancel, |plan| plan)
    }

    /// [`run_serve`], with the plan changed by `shape` before it is confirmed.
    fn run_serve_planned(
        net: &mut ScriptedNetwork,
        file: &[u8],
        cancel: &Cancel,
        shape: impl FnOnce(ServePlan<ScriptedSocket>) -> ServePlan<ScriptedSocket>,
    ) -> (Result<Transferred>, Vec<Event>) {
        let mut events = Vec::new();
        let result = pollster::block_on(async {
            let listener = listen(net, at([0, 0, 0, 0], 69), "recovery.itb").await?;
            let plan = shape(plan_serve(listener, file.len() as u64));
            let mut image = file.to_vec();
            serve(
                net,
                plan.confirm(),
                &mut image,
                &mut |_| {},
                &mut |event| events.push(event),
                cancel,
            )
            .await
        });
        (result, events)
    }

    /// A transfer socket for a client at `client`, numbered `socket`.
    fn transfer_socket(socket: usize, client: SocketAddr) -> Vec<NetStep> {
        vec![
            bind(at([0, 0, 0, 0], 0), at([0, 0, 0, 0], 51_000)),
            connect(socket, client, at(HOST, 51_000)),
        ]
    }

    /// U-Boot's `tftpboot` asks for a timeout, the size and 1468-byte blocks, and
    /// gets them, in an `OACK` from a socket bound for the transfer. The listener
    /// sends nothing: the script holds no send from socket 0.
    #[test]
    fn a_pull_from_uboot_gets_what_it_asked_for() {
        let file = payload(3000);
        let client = at(BOARD, 1600);
        let mut steps = listening();
        steps.push(arrive(0, client, uboot_read("recovery.itb", None)));
        steps.extend(transfer_socket(1, client));
        let oack = Options {
            block_size: Some(1468),
            timeout: Some(5),
            transfer_size: Some(3000),
            window_size: None,
        };
        steps.push(send(1, client, tftp::option_ack(&oack)));
        steps.push(arrive(1, client, tftp::ack(0)));
        steps.extend(lock_step(1, client, &file, 1468));
        let mut net = ScriptedNetwork::new(steps);

        let (result, events) = run_serve(&mut net, &file, &Cancel::new());
        let served = result.expect("the pull completes");
        assert_eq!(served.agreed.block_size, 1468);
        assert_eq!(served.agreed.timeout, Some(5));
        assert_eq!(served.crc32, crc32(&file));
        assert_eq!(
            events.first(),
            Some(&Event::Listening {
                on: at([0, 0, 0, 0], 69)
            })
        );
        net.assert_drained();
    }

    /// With `tftpwindowsize` set, `tftpboot` asks for a window, and the server sends
    /// it whole before it waits. A partial acknowledgment starts the next window
    /// after the block it names.
    #[test]
    fn a_windowed_pull_sends_a_window_before_it_waits() {
        let file = payload(6 * 1468 + 10);
        let client = at(BOARD, 2052);
        let block = |n: usize| {
            let from = (n - 1) * 1468;
            tftp::data(n as u16, &file[from..(from + 1468).min(file.len())])
        };
        let mut steps = listening();
        steps.push(arrive(0, client, uboot_read("recovery.itb", Some(4))));
        steps.extend(transfer_socket(1, client));
        let oack = Options {
            block_size: Some(1468),
            timeout: Some(5),
            transfer_size: Some(file.len() as u64),
            window_size: Some(4),
        };
        steps.push(send(1, client, tftp::option_ack(&oack)));
        steps.push(arrive(1, client, tftp::ack(0)));
        for n in 1..=4 {
            steps.push(send(1, client, block(n)));
        }
        // Block 3 was lost: the client answers the gap with the last block in order.
        steps.push(arrive(1, client, tftp::ack(2)));
        for n in 3..=6 {
            steps.push(send(1, client, block(n)));
        }
        steps.push(arrive(1, client, tftp::ack(6)));
        steps.push(send(1, client, block(7)));
        steps.push(arrive(1, client, tftp::ack(7)));
        let mut net = ScriptedNetwork::new(steps);

        let (result, events) = run_serve(&mut net, &file, &Cancel::new());
        result.expect("the windowed pull completes");
        assert!(events.contains(&Event::Sent {
            first: 3,
            last: 6,
            resend: 0
        }));
        net.assert_drained();
    }

    /// Only the expected name is served. Another name is refused with `ERROR 1` and
    /// a write with `ERROR 2`, each from a socket bound for the answer, and both are
    /// reported. Then the right request is served, here with no options, so the
    /// first block goes at once.
    #[test]
    fn only_the_expected_name_is_served_and_every_request_is_reported() {
        let file = payload(100);
        let client = at(BOARD, 1700);
        let mut steps = listening();
        steps.push(arrive(
            0,
            client,
            tftp::read_request("wrong.bin", &Options::default()),
        ));
        steps.push(bind(at([0, 0, 0, 0], 0), at([0, 0, 0, 0], 52_000)));
        steps.push(send(
            1,
            client,
            tftp::error(
                ErrorCode::FileNotFound,
                "this server serves \"recovery.itb\" and nothing else",
            ),
        ));
        steps.push(arrive(
            0,
            client,
            tftp::write_request("recovery.itb", &Options::default()),
        ));
        steps.push(bind(at([0, 0, 0, 0], 0), at([0, 0, 0, 0], 52_001)));
        steps.push(send(
            2,
            client,
            tftp::error(
                ErrorCode::AccessViolation,
                "this server takes no writes. It serves \"recovery.itb\" and nothing else",
            ),
        ));
        steps.push(arrive(
            0,
            client,
            tftp::read_request("recovery.itb", &Options::default()),
        ));
        steps.extend(transfer_socket(3, client));
        steps.extend(lock_step(3, client, &file, 512));
        let mut net = ScriptedNetwork::new(steps);

        let (result, events) = run_serve(&mut net, &file, &Cancel::new());
        result.expect("the right request is served");
        let asked: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                Event::Requested { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(asked, ["wrong.bin", "recovery.itb", "recovery.itb"]);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Refused { .. }))
                .count(),
            2
        );
        net.assert_drained();
    }

    /// A plan that answers any name serves the file under the name a board asks
    /// for, and reports it. A write is still refused.
    #[test]
    fn a_serve_that_answers_any_name_serves_the_name_asked_for() {
        let file = payload(100);
        let client = at(BOARD, 1710);
        let mut steps = listening();
        steps.push(arrive(
            0,
            client,
            tftp::write_request("C0A80101.img", &Options::default()),
        ));
        steps.push(bind(at([0, 0, 0, 0], 0), at([0, 0, 0, 0], 52_000)));
        steps.push(send(
            1,
            client,
            tftp::error(
                ErrorCode::AccessViolation,
                "this server takes no writes. It serves one file",
            ),
        ));
        steps.push(arrive(
            0,
            client,
            tftp::read_request("C0A80101.img", &Options::default()),
        ));
        steps.extend(transfer_socket(2, client));
        steps.extend(lock_step(2, client, &file, 512));
        let mut net = ScriptedNetwork::new(steps);

        let (result, events) = run_serve_planned(
            &mut net,
            &file,
            &Cancel::new(),
            ServePlan::answering_any_name,
        );
        result.expect("the name asked for is served");
        assert!(events.contains(&Event::Requested {
            from: client,
            name: "C0A80101.img".to_string(),
            write: false,
        }));
        net.assert_drained();
    }

    /// A plan that lingers listens on after the transfer. A board's message is
    /// reported with its text, and a request is refused, because one complete
    /// transfer ends the serve. The linger ends after its reads.
    #[test]
    fn a_lingering_serve_reports_a_message_and_serves_nothing_more() {
        let file = payload(100);
        let client = at(BOARD, 1720);
        let mut steps = listening();
        steps.push(arrive(
            0,
            client,
            tftp::read_request("recovery.itb", &Options::default()),
        ));
        steps.extend(transfer_socket(1, client));
        steps.extend(lock_step(1, client, &file, 512));
        steps.push(arrive(
            0,
            at(BOARD, 1721),
            b"OK:zte blank download is done".to_vec(),
        ));
        let again = at(BOARD, 1722);
        steps.push(arrive(
            0,
            again,
            tftp::read_request("recovery.itb", &Options::default()),
        ));
        steps.push(bind(at([0, 0, 0, 0], 0), at([0, 0, 0, 0], 52_000)));
        steps.push(send(
            2,
            again,
            tftp::error(
                ErrorCode::FileNotFound,
                "this server has served its file once, and serves nothing more",
            ),
        ));
        steps.push(NetStep::Silence { socket: 0 });
        let mut net = ScriptedNetwork::new(steps);

        let (result, events) =
            run_serve_planned(&mut net, &file, &Cancel::new(), |plan| plan.lingering(3));
        let served = result.expect("the transfer completed before the linger");
        assert_eq!(served.peer, client);
        assert!(events.contains(&Event::Lingering { reads: 3 }));
        let message = events
            .iter()
            .find(|event| matches!(event, Event::Message { .. }))
            .expect("the message was reported");
        assert_eq!(
            message.to_string(),
            "192.168.1.1:1721 sent 29 bytes that are not TFTP: \"OK:zte blank download is \
             done\""
        );
        net.assert_drained();
    }

    /// A datagram's text is shown with its control bytes escaped, and cut short.
    #[test]
    fn a_datagram_is_shown_as_text_a_terminal_cannot_act_on() {
        assert_eq!(
            datagram_text(b"OK\x00\x1b[2J\"q\"\\ \r\n\t"),
            "OK\\x00\\x1b[2J\\\"q\\\"\\\\ \\r\\n\\t"
        );
        assert_eq!(datagram_text(&[b'a'; 300]).len(), MESSAGE_TEXT);
    }

    /// A transfer that fails partway leaves the server listening, because a board
    /// in a recovery loop asks again. The next complete transfer ends the serve.
    #[test]
    fn a_failed_transfer_leaves_the_server_listening() {
        let file = payload(100);
        let client = at(BOARD, 1800);
        let mut steps = listening();
        steps.push(arrive(
            0,
            client,
            tftp::read_request("recovery.itb", &Options::default()),
        ));
        steps.extend(transfer_socket(1, client));
        steps.push(send(1, client, tftp::data(1, &file)));
        steps.push(arrive(
            1,
            client,
            tftp::error(ErrorCode::Undefined, "rebooting"),
        ));
        let again = at(BOARD, 1801);
        steps.push(NetStep::Silence { socket: 0 });
        steps.push(arrive(
            0,
            again,
            tftp::read_request("recovery.itb", &Options::default()),
        ));
        steps.extend(transfer_socket(2, again));
        steps.extend(lock_step(2, again, &file, 512));
        let mut net = ScriptedNetwork::new(steps);

        let (result, events) = run_serve(&mut net, &file, &Cancel::new());
        let served = result.expect("the second transfer completes");
        assert_eq!(served.peer, again);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Failed { with, .. } if *with == client))
        );
        net.assert_drained();
    }

    /// A serve listens until it is canceled, and checks between reads of the
    /// listener.
    #[test]
    fn a_serve_ends_when_canceled() {
        let mut net = ScriptedNetwork::new(listening());
        let cancel = Cancel::new();
        let stop = cancel.clone();
        let result = pollster::block_on(async {
            let listener = listen(&mut net, at([0, 0, 0, 0], 69), "recovery.itb").await?;
            let mut image = payload(10);
            serve(
                &mut net,
                plan_serve(listener, 10).confirm(),
                &mut image,
                &mut |_| {},
                &mut |event| {
                    if matches!(event, Event::Listening { .. }) {
                        stop.cancel();
                    }
                },
                &cancel,
            )
            .await
        });
        assert!(matches!(result, Err(Error::Canceled)), "{result:?}");
        net.assert_drained();
    }

    /// Port 69 refused for privilege is the privileged port, carrying the remedy,
    /// and an address this machine lacks is named. Both before anything is planned.
    #[test]
    fn a_listener_that_cannot_bind_says_why() {
        let mut net = ScriptedNetwork::new(vec![
            NetStep::BindRefused {
                local: at(HOST, 69),
                kind: io::ErrorKind::PermissionDenied,
            },
            NetStep::BindRefused {
                local: at([192, 168, 0, 66], 69),
                kind: io::ErrorKind::AddrNotAvailable,
            },
        ]);
        let refused = pollster::block_on(listen(&mut net, at(HOST, 69), "x.bin"));
        let Err(err @ Error::PrivilegedPort(_)) = refused else {
            panic!("port 69 refused for privilege: {refused:?}");
        };
        if cfg!(target_os = "linux") {
            let hint = err.hint().expect("a remedy");
            assert!(hint.contains("setcap cap_net_bind_service=+ep"), "{hint}");
            assert!(hint.contains("ip_unprivileged_port_start=69"), "{hint}");
        }
        let missing = pollster::block_on(listen(&mut net, at([192, 168, 0, 66], 69), "x.bin"));
        let Err(err @ Error::AddressMissing(_)) = missing else {
            panic!("an address this machine lacks: {missing:?}");
        };
        assert!(err.hint().unwrap().contains("192.168.0.66"));
        net.assert_drained();
    }

    fn run_receive(net: &mut ScriptedNetwork, name: &str) -> (Result<Transferred>, Vec<u8>) {
        run_receive_within(net, name, RECEIVE_LIMIT)
    }

    /// [`run_receive`], taking no more than `limit` bytes.
    fn run_receive_within(
        net: &mut ScriptedNetwork,
        name: &str,
        limit: u64,
    ) -> (Result<Transferred>, Vec<u8>) {
        let mut out = SyncWriter::new(Vec::new());
        let result = pollster::block_on(async {
            let listener = listen(net, at([0, 0, 0, 0], 69), name).await?;
            let (mut progress, mut events) = quiet();
            receive(
                net,
                listener,
                limit,
                &mut out,
                &mut progress,
                &mut events,
                &Cancel::new(),
            )
            .await
        });
        (result, out.into_inner())
    }

    /// The write request U-Boot's `tftpput` sends, as the bench measured.
    fn uboot_write(name: &str, size: usize) -> Vec<u8> {
        let mut out = b"\0\x02".to_vec();
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(
            format!("\0octet\0timeout\x005\0tsize\0{size}\0blksize\x001468\0").as_bytes(),
        );
        out
    }

    /// An upload from `tftpput` is answered with an `OACK`, every block is
    /// acknowledged in lock-step, and the receiver dallies one silence after the
    /// last block before it returns.
    #[test]
    fn an_upload_from_uboot_is_received_whole() {
        let file = payload(3000);
        let client = at(BOARD, 1896);
        let mut steps = listening();
        steps.push(arrive(0, client, uboot_write("up.bin", file.len())));
        steps.extend(transfer_socket(1, client));
        let oack = Options {
            block_size: Some(1468),
            timeout: Some(5),
            transfer_size: Some(3000),
            window_size: None,
        };
        steps.push(send(1, client, tftp::option_ack(&oack)));
        for (n, chunk) in file.chunks(1468).enumerate() {
            let n = n as u16 + 1;
            steps.push(arrive(1, client, tftp::data(n, chunk)));
            steps.push(send(1, client, tftp::ack(n)));
        }
        steps.push(NetStep::Silence { socket: 1 });
        let mut net = ScriptedNetwork::new(steps);

        let (result, got) = run_receive(&mut net, "up.bin");
        let received = result.expect("the upload completes");
        assert_eq!(got, file);
        assert_eq!(received.crc32, crc32(&file));
        net.assert_drained();
    }

    /// A block sent again because its acknowledgment was lost is acknowledged
    /// again and stored once. The last block sent again after the end is answered
    /// too, while the receiver dallies.
    #[test]
    fn a_block_heard_twice_is_acknowledged_again() {
        let file = payload(600);
        let client = at(BOARD, 1900);
        let mut steps = listening();
        steps.push(arrive(
            0,
            client,
            tftp::write_request("up.bin", &Options::default()),
        ));
        steps.extend(transfer_socket(1, client));
        steps.push(send(1, client, tftp::ack(0)));
        steps.push(arrive(1, client, tftp::data(1, &file[..512])));
        steps.push(send(1, client, tftp::ack(1)));
        steps.push(arrive(1, client, tftp::data(1, &file[..512])));
        steps.push(send(1, client, tftp::ack(1)));
        steps.push(arrive(1, client, tftp::data(2, &file[512..])));
        steps.push(send(1, client, tftp::ack(2)));
        steps.push(arrive(1, client, tftp::data(2, &file[512..])));
        steps.push(send(1, client, tftp::ack(2)));
        steps.push(NetStep::Silence { socket: 1 });
        let mut net = ScriptedNetwork::new(steps);

        let (result, got) = run_receive(&mut net, "up.bin");
        result.expect("the upload completes");
        assert_eq!(got, file);
        net.assert_drained();
    }

    /// Silence before the first block sends the answer to the request again.
    #[test]
    fn silence_before_the_first_block_answers_the_request_again() {
        let file = payload(10);
        let client = at(BOARD, 1901);
        let mut steps = listening();
        steps.push(arrive(
            0,
            client,
            tftp::write_request("up.bin", &Options::default()),
        ));
        steps.extend(transfer_socket(1, client));
        steps.push(send(1, client, tftp::ack(0)));
        steps.push(NetStep::Silence { socket: 1 });
        steps.push(send(1, client, tftp::ack(0)));
        steps.push(arrive(1, client, tftp::data(1, &file)));
        steps.push(send(1, client, tftp::ack(1)));
        steps.push(NetStep::Silence { socket: 1 });
        let mut net = ScriptedNetwork::new(steps);

        let (result, got) = run_receive(&mut net, "up.bin");
        result.expect("the upload completes");
        assert_eq!(got, file);
        net.assert_drained();
    }

    /// A sender that states one size and sends another is refused.
    #[test]
    fn a_stated_size_that_disagrees_is_refused() {
        let file = payload(10);
        let client = at(BOARD, 1902);
        let stated = Options {
            transfer_size: Some(20),
            ..Options::default()
        };
        let mut steps = listening();
        steps.push(arrive(0, client, tftp::write_request("up.bin", &stated)));
        steps.extend(transfer_socket(1, client));
        steps.push(send(1, client, tftp::option_ack(&stated)));
        steps.push(arrive(1, client, tftp::data(1, &file)));
        steps.push(send(1, client, tftp::ack(1)));
        steps.push(NetStep::Silence { socket: 1 });
        let mut net = ScriptedNetwork::new(steps);

        let (result, _) = run_receive(&mut net, "up.bin");
        assert!(matches!(result, Err(Error::Protocol(_))), "{result:?}");
        net.assert_drained();
    }

    /// A sender that goes on past the size it stated is stopped with an `ERROR`,
    /// before the excess is written out.
    #[test]
    fn a_sender_past_its_stated_size_is_stopped() {
        let file = payload(1024);
        let client = at(BOARD, 1904);
        let stated = Options {
            transfer_size: Some(512),
            ..Options::default()
        };
        let mut steps = listening();
        steps.push(arrive(0, client, tftp::write_request("up.bin", &stated)));
        steps.extend(transfer_socket(1, client));
        steps.push(send(1, client, tftp::option_ack(&stated)));
        steps.push(arrive(1, client, tftp::data(1, &file[..512])));
        steps.push(send(1, client, tftp::ack(1)));
        steps.push(arrive(1, client, tftp::data(2, &file[512..])));
        steps.push(send(
            1,
            client,
            tftp::error(
                ErrorCode::DiskFull,
                "sent more than the 512 bytes it said the file holds",
            ),
        ));
        let mut net = ScriptedNetwork::new(steps);

        let (result, got) = run_receive(&mut net, "up.bin");
        let error = result.expect_err("the sender overran its size");
        assert!(error.to_string().contains("sent more than"), "{error}");
        assert_eq!(got, &file[..512], "the excess was not written");
        net.assert_drained();
    }

    /// A datagram claiming port 0, and a write whose source takes no answer, end
    /// nothing: no block came, so the next sender is received.
    #[test]
    fn a_forged_source_does_not_end_a_receive() {
        let file = payload(10);
        let forged = at([192, 168, 1, 200], 0);
        let gone = at([192, 168, 1, 201], 2000);
        let client = at(BOARD, 1905);
        let write = tftp::write_request("up.bin", &Options::default());
        let mut steps = listening();
        steps.push(arrive(0, forged, write.clone()));
        steps.push(arrive(0, gone, write.clone()));
        steps.extend(transfer_socket(1, gone));
        steps.push(NetStep::Refused { socket: 1 });
        steps.push(arrive(0, client, write));
        steps.extend(transfer_socket(2, client));
        steps.push(send(2, client, tftp::ack(0)));
        steps.push(arrive(2, client, tftp::data(1, &file)));
        steps.push(send(2, client, tftp::ack(1)));
        steps.push(NetStep::Silence { socket: 2 });
        let mut net = ScriptedNetwork::new(steps);

        let (result, got) = run_receive(&mut net, "up.bin");
        result.expect("the real sender is received");
        assert_eq!(got, file);
        net.assert_drained();
    }

    /// A write whose `tsize` states more than the limit is refused before its first
    /// block, with nothing written, and the receiver goes on to the next sender.
    #[test]
    fn a_write_stating_more_than_the_limit_is_refused_before_it_starts() {
        let file = payload(10);
        let big = at(BOARD, 1906);
        let client = at(BOARD, 1907);
        let mut steps = listening();
        steps.push(arrive(0, big, uboot_write("up.bin", 3000)));
        steps.extend(transfer_socket(1, big));
        steps.push(send(
            1,
            big,
            tftp::error(
                ErrorCode::DiskFull,
                "the file is 3000 bytes, more than the 1000 this server takes",
            ),
        ));
        steps.push(arrive(
            0,
            client,
            tftp::write_request("up.bin", &Options::default()),
        ));
        steps.extend(transfer_socket(2, client));
        steps.push(send(2, client, tftp::ack(0)));
        steps.push(arrive(2, client, tftp::data(1, &file)));
        steps.push(send(2, client, tftp::ack(1)));
        steps.push(NetStep::Silence { socket: 2 });
        let mut net = ScriptedNetwork::new(steps);

        let (result, got) = run_receive_within(&mut net, "up.bin", 1000);
        result.expect("the sender within the limit is received");
        assert_eq!(got, file);
        net.assert_drained();
    }

    /// A write that states no length is stopped before the block that would take
    /// it past the limit is written, and the receive ends with what came before.
    #[test]
    fn a_write_past_the_limit_is_stopped_before_the_block_that_passes_it() {
        let file = payload(1200);
        let client = at(BOARD, 1908);
        let mut steps = listening();
        steps.push(arrive(
            0,
            client,
            tftp::write_request("up.bin", &Options::default()),
        ));
        steps.extend(transfer_socket(1, client));
        steps.push(send(1, client, tftp::ack(0)));
        steps.push(arrive(1, client, tftp::data(1, &file[..512])));
        steps.push(send(1, client, tftp::ack(1)));
        steps.push(arrive(1, client, tftp::data(2, &file[512..1024])));
        steps.push(send(
            1,
            client,
            tftp::error(
                ErrorCode::DiskFull,
                "sent more than the 1000 bytes this server takes, so the transfer was stopped \
                 there",
            ),
        ));
        let mut net = ScriptedNetwork::new(steps);

        let (result, got) = run_receive_within(&mut net, "up.bin", 1000);
        let error = result.expect_err("the limit stops it");
        assert!(error.to_string().contains("1000 bytes"), "{error}");
        assert_eq!(got, &file[..512]);
        net.assert_drained();
    }

    /// A peer's own words are shown with their control bytes escaped, wherever they
    /// reach a person.
    #[test]
    fn a_peers_words_reach_no_terminal_raw() {
        let error = refused_by_peer("fw.bin", ErrorCode::Undefined, "no\x1b[2J\x07");
        let text = error.to_string();
        assert!(
            !text.contains('\u{1b}') && !text.contains('\u{7}'),
            "{text:?}"
        );
        assert!(text.contains("\\x1b[2J"), "{text}");
        let heard = Heard {
            write: false,
            name: b"a\x1b]0;x\x07".to_vec(),
            octet: true,
            options: Options::default(),
        };
        assert_eq!(heard.name_text(), "a\\x1b]0;x\\x07");
    }

    /// A receiver serves nothing, and takes a write of its own name alone.
    #[test]
    fn a_receiver_refuses_reads_and_other_names() {
        let file = payload(10);
        let client = at(BOARD, 1903);
        let mut steps = listening();
        steps.push(arrive(
            0,
            client,
            tftp::read_request("up.bin", &Options::default()),
        ));
        steps.push(bind(at([0, 0, 0, 0], 0), at([0, 0, 0, 0], 53_000)));
        steps.push(send(
            1,
            client,
            tftp::error(
                ErrorCode::FileNotFound,
                "this server serves nothing. It takes a write of \"up.bin\"",
            ),
        ));
        steps.push(arrive(
            0,
            client,
            tftp::write_request("other.bin", &Options::default()),
        ));
        steps.push(bind(at([0, 0, 0, 0], 0), at([0, 0, 0, 0], 53_001)));
        steps.push(send(
            2,
            client,
            tftp::error(
                ErrorCode::AccessViolation,
                "this server takes a write of \"up.bin\" and nothing else",
            ),
        ));
        steps.push(arrive(
            0,
            client,
            tftp::write_request("up.bin", &Options::default()),
        ));
        steps.extend(transfer_socket(3, client));
        steps.push(send(3, client, tftp::ack(0)));
        steps.push(arrive(3, client, tftp::data(1, &file)));
        steps.push(send(3, client, tftp::ack(1)));
        steps.push(NetStep::Silence { socket: 3 });
        let mut net = ScriptedNetwork::new(steps);

        let (result, got) = run_receive(&mut net, "up.bin");
        result.expect("the right write is received");
        assert_eq!(got, file);
        net.assert_drained();
    }

    /// What `tftpsrv` prints as it starts, once Enter follows the echo of the
    /// command.
    fn tftpsrv_started() -> SerialStep {
        SerialStep::Rx(
            b"\r\nUsing virtio-net#32 device\r\n\
              Listening for TFTP transfer on 192.168.1.1\r\n\
              Load address: 0x40400000\r\nLoading: *\x08"
                .to_vec(),
        )
    }

    /// What a line typed at the prompt answers, echo first.
    fn answered(command: &str, output: &str) -> Vec<SerialStep> {
        let mut steps = typed_line(command);
        steps.push(SerialStep::Rx(
            format!("\r\n{output}{DEFAULT_PROMPT}").into_bytes(),
        ));
        steps
    }

    /// The network half of a push to the U-Boot the serial half describes.
    fn uboot_network(file: &[u8], name: &str) -> Vec<NetStep> {
        let server = at(BOARD, 2305);
        let mut steps = probe(0, at(BOARD, 69));
        steps.push(bind(at(HOST, 0), at(HOST, 50_000)));
        steps.push(send(
            1,
            at(BOARD, 69),
            tftp::write_request(name, &push_options(file.len() as u64)),
        ));
        steps.push(arrive(1, server, tftp::ack(0)));
        steps.push(connect(1, server, at(HOST, 50_000)));
        steps.extend(lock_step(1, server, file, 512));
        steps
    }

    fn run_uboot_push(
        line: ScriptedSerial,
        net: &mut ScriptedNetwork,
        file: &[u8],
        board: Option<IpAddr>,
    ) -> (Result<Loaded>, ScriptedSerial) {
        let mut uboot = UBoot::new(line);
        let result = pollster::block_on(async {
            let mut image = file.to_vec();
            let (mut progress, mut events) = quiet();
            push_through_uboot(
                &mut uboot,
                net,
                &UBootPush {
                    board,
                    address: None,
                    name: "payload.bin",
                    bytes: file.len() as u64,
                },
                &mut image,
                &mut progress,
                &mut events,
                &mut |_| {},
                &Cancel::new(),
            )
            .await
        });
        (result, uboot.into_serial())
    }

    /// The push through U-Boot: `tftpsrv` at the prompt, the file pushed to the
    /// address it says it listens on, its size read back, and `crc32` over the
    /// load address and length compared with the file's.
    #[test]
    fn a_push_through_uboot_is_checked_with_its_crc32() {
        let file = payload(1300);
        let sum = crc32(&file);
        let mut serial = answered("printenv ipaddr", "ipaddr=192.168.1.1\r\n");
        serial.extend(typed_line("tftpsrv"));
        serial.push(tftpsrv_started());
        serial.push(SerialStep::Rx(
            format!(
                "#\r\n\t 2.2 MiB/s\r\ndone\r\nBytes transferred = 1300 (514 hex)\r\n\
                 {DEFAULT_PROMPT}"
            )
            .into_bytes(),
        ));
        serial.extend(answered(
            "crc32 40400000 514",
            &format!("crc32 for 40400000 ... 40400513 ==> {sum:08x}\r\n"),
        ));
        let mut net = ScriptedNetwork::new(uboot_network(&file, "payload.bin"));

        let (result, line) = run_uboot_push(
            ScriptedSerial::new(serial),
            &mut net,
            &file,
            Some(IpAddr::from(BOARD)),
        );
        let loaded = result.expect("the load is checked and agrees");
        assert_eq!(loaded.address, 0x4040_0000);
        assert_eq!(loaded.transfer.crc32, sum);
        line.assert_drained();
        net.assert_drained();
    }

    /// A board whose own address differs is given the named one for this session,
    /// with `setenv`, and nothing is saved.
    #[test]
    fn a_board_at_another_address_is_given_this_one_for_the_session() {
        let file = payload(10);
        let sum = crc32(&file);
        let mut serial = answered("printenv ipaddr", "ipaddr=10.0.0.1\r\n");
        serial.extend(answered("setenv ipaddr 192.168.1.1", ""));
        serial.extend(typed_line("tftpsrv"));
        serial.push(tftpsrv_started());
        serial.push(SerialStep::Rx(
            format!("done\r\nBytes transferred = 10 (a hex)\r\n{DEFAULT_PROMPT}").into_bytes(),
        ));
        serial.extend(answered(
            "crc32 40400000 a",
            &format!("crc32 for 40400000 ... 40400009 ==> {sum:08x}\r\n"),
        ));
        let mut net = ScriptedNetwork::new(uboot_network(&file, "payload.bin"));

        let (result, line) = run_uboot_push(
            ScriptedSerial::new(serial),
            &mut net,
            &file,
            Some(IpAddr::from(BOARD)),
        );
        result.expect("the load completes");
        line.assert_drained();
        net.assert_drained();
    }

    /// A board whose checksum differs from the file's is a load mismatch, carrying
    /// both checksums.
    #[test]
    fn a_load_whose_checksum_disagrees_is_a_mismatch() {
        let file = payload(10);
        let mut serial = typed_line("tftpsrv");
        serial.push(tftpsrv_started());
        serial.push(SerialStep::Rx(
            format!("done\r\nBytes transferred = 10 (a hex)\r\n{DEFAULT_PROMPT}").into_bytes(),
        ));
        serial.extend(answered(
            "crc32 40400000 a",
            "crc32 for 40400000 ... 40400009 ==> deadbeef\r\n",
        ));
        let mut net = ScriptedNetwork::new(uboot_network(&file, "payload.bin"));

        let (result, line) = run_uboot_push(ScriptedSerial::new(serial), &mut net, &file, None);
        let Err(Error::LoadMismatch {
            board, file: ours, ..
        }) = result
        else {
            panic!("a checksum that disagrees is a mismatch: {result:?}");
        };
        assert_eq!(board, 0xdead_beef);
        assert_eq!(ours, crc32(&file));
        line.assert_drained();
        net.assert_drained();
    }

    /// A push that fails leaves `tftpsrv` listening, so Ctrl-C returns the board to
    /// its prompt, and the push's own failure is what is reported.
    #[test]
    fn a_failed_push_returns_the_board_to_its_prompt() {
        let file = payload(10);
        let mut serial = typed_line("tftpsrv");
        serial.push(tftpsrv_started());
        serial.push(SerialStep::ExpectTx(INTERRUPT.to_vec()));
        serial.push(SerialStep::Rx(
            format!("\r\nAbort\r\n{DEFAULT_PROMPT}").into_bytes(),
        ));
        let mut steps = probe(0, at(BOARD, 69));
        steps.push(bind(at(HOST, 0), at(HOST, 50_000)));
        let request = tftp::write_request("payload.bin", &push_options(10));
        for _ in 0..UBOOT_ATTEMPTS {
            steps.push(send(1, at(BOARD, 69), request.clone()));
            steps.push(NetStep::Silence { socket: 1 });
        }
        let mut net = ScriptedNetwork::new(steps);

        let (result, line) = run_uboot_push(ScriptedSerial::new(serial), &mut net, &file, None);
        assert!(
            matches!(result, Err(Error::Unanswered { .. })),
            "{result:?}"
        );
        line.assert_drained();
        net.assert_drained();
    }

    /// What `tftpboot` prints as it starts, once Enter follows the echo of the
    /// command.
    fn tftpboot_started(name: &str) -> SerialStep {
        SerialStep::Rx(
            format!(
                "\r\nUsing virtio-net#32 device\r\n\
                 TFTP from server 192.168.1.254; our IP address is 192.168.1.1\r\n\
                 Filename '{name}'.\r\nLoad address: 0x40400000\r\nLoading: *\x08"
            )
            .into_bytes(),
        )
    }

    fn run_uboot_pull(
        line: ScriptedSerial,
        net: &mut ScriptedNetwork,
        bind: SocketAddr,
        file: &[u8],
    ) -> (Result<Loaded>, Vec<Event>, ScriptedSerial) {
        let mut uboot = UBoot::new(line);
        let mut events = Vec::new();
        let result = pollster::block_on(async {
            let mut listener = listen(net, bind, "payload.bin").await?;
            let mut image = file.to_vec();
            pull_through_uboot(
                &mut uboot,
                net,
                &mut listener,
                &UBootPull {
                    board: None,
                    address: Some(0x4040_0000),
                    bytes: file.len() as u64,
                },
                &mut image,
                &mut |_| {},
                &mut |event| events.push(event),
                &mut |_| {},
                &Cancel::new(),
            )
            .await
        });
        (result, events, uboot.into_serial())
    }

    /// The pull through U-Boot: `serverip` set for the session to the address that
    /// faces the board, `tftpboot` typed, the request served, its size read back,
    /// and `crc32` over the range compared with the file's.
    #[test]
    fn a_pull_through_uboot_is_checked_with_its_crc32() {
        let file = payload(3000);
        let sum = crc32(&file);
        let mut serial = answered("printenv ipaddr", "ipaddr=192.168.1.1\r\n");
        serial.extend(answered(
            "printenv serverip",
            "## Error: \"serverip\" not defined\r\n",
        ));
        serial.extend(answered("setenv serverip 192.168.1.254", ""));
        serial.extend(typed_line("tftpboot 0x40400000 payload.bin"));
        serial.push(tftpboot_started("payload.bin"));
        serial.push(SerialStep::Rx(
            format!(
                "#\r\n\t 2.2 MiB/s\r\ndone\r\nBytes transferred = 3000 (bb8 hex)\r\n\
                 {DEFAULT_PROMPT}"
            )
            .into_bytes(),
        ));
        serial.extend(answered(
            "crc32 40400000 bb8",
            &format!("crc32 for 40400000 ... 40400bb7 ==> {sum:08x}\r\n"),
        ));

        let client = at(BOARD, 1600);
        let mut steps = listening();
        steps.extend(probe(1, at(BOARD, 69)));
        steps.push(arrive(0, client, uboot_read("payload.bin", None)));
        steps.extend(transfer_socket(2, client));
        let oack = Options {
            block_size: Some(1468),
            timeout: Some(5),
            transfer_size: Some(3000),
            window_size: None,
        };
        steps.push(send(2, client, tftp::option_ack(&oack)));
        steps.push(arrive(2, client, tftp::ack(0)));
        steps.extend(lock_step(2, client, &file, 1468));
        let mut net = ScriptedNetwork::new(steps);

        let (result, events, line) = run_uboot_pull(
            ScriptedSerial::new(serial),
            &mut net,
            at([0, 0, 0, 0], 69),
            &file,
        );
        let loaded = result.expect("the load is checked and agrees");
        assert_eq!(loaded.address, 0x4040_0000);
        assert_eq!(loaded.transfer.crc32, sum);
        assert!(events.contains(&Event::Requested {
            from: client,
            name: "payload.bin".to_string(),
            write: false,
        }));
        line.assert_drained();
        net.assert_drained();
    }

    /// A name U-Boot's shell would read as more than a name is refused before a
    /// byte goes to the board: a `;` would run a second command, a space split the
    /// name, a `:` name a server, and a `$` expand a variable.
    #[test]
    fn a_name_the_shell_would_split_is_never_typed() {
        for name in [
            "fw.bin;saveenv",
            "two words.bin",
            "host:fw.bin",
            "$file",
            "a\\b",
        ] {
            let error = typable_name(name).expect_err(name);
            assert!(error.to_string().contains("tftpboot"), "{error}");
        }
        for name in [
            "payload.bin",
            "openwrt/sysupgrade-v25.12_6.bin",
            "a-b_c.img",
        ] {
            typable_name(name).expect(name);
        }
    }

    /// Another host on the network that asks first is refused, and the board's own
    /// request is served.
    #[test]
    fn a_pull_through_uboot_serves_its_board_and_no_other_host() {
        let file = payload(100);
        let sum = crc32(&file);
        let mut serial = answered("printenv ipaddr", "ipaddr=192.168.1.1\r\n");
        serial.extend(answered("printenv serverip", "serverip=192.168.1.254\r\n"));
        serial.extend(typed_line("tftpboot 0x40400000 payload.bin"));
        serial.push(tftpboot_started("payload.bin"));
        serial.push(SerialStep::Rx(
            format!("#\r\ndone\r\nBytes transferred = 100 (64 hex)\r\n{DEFAULT_PROMPT}")
                .into_bytes(),
        ));
        serial.extend(answered(
            "crc32 40400000 64",
            &format!("crc32 for 40400000 ... 40400063 ==> {sum:08x}\r\n"),
        ));

        let stranger = at([192, 168, 1, 77], 5000);
        let client = at(BOARD, 1600);
        let mut steps = listening();
        steps.extend(probe(1, at(BOARD, 69)));
        steps.push(arrive(0, stranger, uboot_read("payload.bin", None)));
        steps.push(bind(at([0, 0, 0, 0], 0), at([0, 0, 0, 0], 52_001)));
        steps.push(send(
            2,
            stranger,
            tftp::error(
                ErrorCode::AccessViolation,
                "this server serves one load, for the board at 192.168.1.1",
            ),
        ));
        steps.push(arrive(0, client, uboot_read("payload.bin", None)));
        steps.extend(transfer_socket(3, client));
        let oack = Options {
            block_size: Some(1468),
            timeout: Some(5),
            transfer_size: Some(100),
            window_size: None,
        };
        steps.push(send(3, client, tftp::option_ack(&oack)));
        steps.push(arrive(3, client, tftp::ack(0)));
        steps.extend(lock_step(3, client, &file, 1468));
        let mut net = ScriptedNetwork::new(steps);

        let (result, _, line) = run_uboot_pull(
            ScriptedSerial::new(serial),
            &mut net,
            at([0, 0, 0, 0], 69),
            &file,
        );
        let loaded = result.expect("the board's own request is served");
        assert_eq!(loaded.transfer.peer, client);
        line.assert_drained();
        net.assert_drained();
    }

    /// A request for another name is refused from a socket bound for the answer, and
    /// the right name that follows is served.
    #[test]
    fn a_pull_through_uboot_refuses_a_name_it_was_not_told() {
        let file = payload(100);
        let sum = crc32(&file);
        let mut serial = answered("printenv ipaddr", "ipaddr=192.168.1.1\r\n");
        serial.extend(answered("printenv serverip", "serverip=192.168.1.254\r\n"));
        serial.extend(typed_line("tftpboot 0x40400000 payload.bin"));
        serial.push(tftpboot_started("payload.bin"));
        serial.push(SerialStep::Rx(
            format!("done\r\nBytes transferred = 100 (64 hex)\r\n{DEFAULT_PROMPT}").into_bytes(),
        ));
        serial.extend(answered(
            "crc32 40400000 64",
            &format!("crc32 for 40400000 ... 40400063 ==> {sum:08x}\r\n"),
        ));

        let stale = at(BOARD, 1500);
        let client = at(BOARD, 1600);
        let mut steps = vec![bind(at(HOST, 69), at(HOST, 69))];
        steps.push(arrive(0, stale, uboot_read("block7.bin", None)));
        steps.push(bind(at(HOST, 0), at(HOST, 52_000)));
        steps.push(send(
            1,
            stale,
            tftp::error(
                ErrorCode::FileNotFound,
                "this server serves \"payload.bin\" and nothing else",
            ),
        ));
        steps.push(arrive(0, client, b"\0\x01payload.bin\0octet\0".to_vec()));
        steps.push(bind(at(HOST, 0), at(HOST, 51_000)));
        steps.push(connect(2, client, at(HOST, 51_000)));
        steps.extend(lock_step(2, client, &file, 512));
        let mut net = ScriptedNetwork::new(steps);

        let (result, events, line) =
            run_uboot_pull(ScriptedSerial::new(serial), &mut net, at(HOST, 69), &file);
        result.expect("the right name is served after the wrong one is refused");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Refused { name, .. } if name == "block7.bin"))
        );
        line.assert_drained();
        net.assert_drained();
    }

    /// A board that never asks is stopped with Ctrl-C, which ends its `tftpboot`,
    /// and the error says nobody asked and where the host listened.
    #[test]
    fn a_pull_nobody_asks_for_returns_the_board_to_its_prompt() {
        let file = payload(10);
        let mut serial = answered("printenv ipaddr", "ipaddr=192.168.1.1\r\n");
        serial.extend(answered("printenv serverip", "serverip=192.168.1.254\r\n"));
        serial.extend(typed_line("tftpboot 0x40400000 payload.bin"));
        serial.push(tftpboot_started("payload.bin"));
        serial.push(SerialStep::ExpectTx(INTERRUPT.to_vec()));
        serial.push(SerialStep::Rx(
            format!("T T T \r\nAbort\r\n{DEFAULT_PROMPT}").into_bytes(),
        ));
        let mut steps = vec![bind(at(HOST, 69), at(HOST, 69))];
        for _ in 0..PULL_WAIT_READS {
            steps.push(NetStep::Silence { socket: 0 });
        }
        let mut net = ScriptedNetwork::new(steps);

        let (result, _, line) =
            run_uboot_pull(ScriptedSerial::new(serial), &mut net, at(HOST, 69), &file);
        let Err(Error::NoRequest {
            name, listening, ..
        }) = result
        else {
            panic!("a board that never asks is no request: {result:?}");
        };
        assert_eq!(name, "payload.bin");
        assert_eq!(listening, at(HOST, 69));
        line.assert_drained();
        net.assert_drained();
    }

    /// U-Boot asks port 69, so a listener anywhere else is refused before anything
    /// is typed.
    #[test]
    fn a_pull_through_uboot_needs_a_listener_on_port_69() {
        let mut net = ScriptedNetwork::new(vec![bind(at(HOST, 6969), at(HOST, 6969))]);
        let (result, _, line) = run_uboot_pull(
            ScriptedSerial::new(vec![]),
            &mut net,
            at(HOST, 6969),
            &[1, 2],
        );
        assert!(
            matches!(&result, Err(Error::InvalidRequest(why)) if why.contains("port 6969")),
            "{result:?}"
        );
        line.assert_drained();
        net.assert_drained();
    }

    /// A uImage passes when both its CRCs hold, whatever follows its data, and a
    /// file that is not one passes unread past its first bytes.
    #[test]
    fn check_uimage_passes_an_intact_image_and_any_other_file() {
        let kernel: Vec<u8> = (0..200_000u32).map(|i| (i % 253) as u8).collect();
        let mut image = crate::testing::uimage("OpenWrt kernel", &kernel);
        assert!(pollster::block_on(check_uimage(&mut image)).is_ok());

        image.extend_from_slice(&[0xff; 4096]); // a root filesystem after the kernel
        assert!(pollster::block_on(check_uimage(&mut image)).is_ok());

        let mut other = vec![0x11u8; 4096];
        assert!(pollster::block_on(check_uimage(&mut other)).is_ok());
        let mut short = vec![0x27, 0x05, 0x19, 0x56];
        assert!(pollster::block_on(check_uimage(&mut short)).is_ok());
    }

    /// A damaged header, a file cut short and damaged data are each refused, and
    /// each refusal names the image and what failed.
    #[test]
    fn check_uimage_refuses_an_image_its_checksums_say_is_damaged() {
        let kernel: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let image = crate::testing::uimage("OpenWrt kernel", &kernel);
        let refusal = |mut file: Vec<u8>| match pollster::block_on(check_uimage(&mut file)) {
            Err(Error::InvalidRequest(why)) => why,
            other => panic!("{other:?}"),
        };

        let mut header = image.clone();
        header[8] ^= 0x01;
        let why = refusal(header);
        assert!(
            why.contains("named \"OpenWrt kernel\" whose header fails its own CRC-32"),
            "{why}"
        );

        let why = refusal(image[..image.len() - 1].to_vec());
        assert!(
            why.contains("records 100000 bytes of data, and the file holds 99999"),
            "{why}"
        );

        let mut data = image.clone();
        data[70_000] ^= 0x01;
        let why = refusal(data);
        assert!(
            why.contains(&format!("the header says {:08x}", crc32(&kernel))),
            "{why}"
        );
    }
}
