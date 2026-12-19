//! TFTP: the packets, the option extension, and both ends of a transfer as state
//! machines.
//!
//! The protocol is RFC 1350, and its option extension is RFC 2347. The options this
//! codec reads are RFC 2348's block size, RFC 2349's timeout and transfer size, and
//! RFC 7440's window size. **\[DOC\]**
//!
//! It is sans-I/O. It frames and parses datagrams, and decides what a sender sends
//! next and what a receiver acknowledges, but it sends nothing.
//! [`tftp`](crate::tftp) carries the datagrams over the
//! [`Datagram`](crate::transport::Datagram) seam.
//!
//! # A transfer
//!
//! A client asks with a read request (`RRQ`) or a write request (`WRQ`). The side
//! that receives sends acknowledgments (`ACK`), and the side that sends sends
//! numbered blocks (`DATA`). Either side ends the transfer with an `ERROR`. A block
//! shorter than the agreed block size is the last one. A file that is a whole
//! number of blocks ends with an empty block.
//!
//! When the request carried options, the server answers with an option
//! acknowledgment (`OACK`) naming the ones it agrees to. A server that agrees to
//! none answers as RFC 1350 does, and the transfer runs at 512-byte blocks in
//! lock-step. U-Boot's `tftpsrv` answers that way whatever it is asked.
//!
//! # Windows
//!
//! A window of `n` lets the sender send `n` blocks before it waits. The receiver
//! acknowledges the last block of each window, and the last block of the file. A
//! block that arrives past a missing one is answered once, with an acknowledgment
//! of the last block received in order. The sender starts its next window after
//! that block. U-Boot's receiver behaves this way. **\[DOC\]**
//!
//! **The sender never answers a duplicate acknowledgment with data.** Only its own
//! timeout sends a window again. A sender that resent on every duplicate would
//! double every block from then on, the fault RFC 1123 names the Sorcerer's
//! Apprentice Syndrome. **\[DOC\]**
//!
//! # Block numbers
//!
//! A block number is 16 bits on the wire, so a transfer of more than 65535 blocks
//! wraps it. At 512-byte blocks that is a file over 32 MiB. The RFCs leave the wrap
//! unsaid. This codec wraps from 65535 to 0, as U-Boot counts it. U-Boot records a
//! wrap when block 0 follows a block that is not 0. **\[DOC\]**
//!
//! The state machines count blocks from 1 in a `u64`, and put the low 16 bits on the
//! wire.

use std::ops::RangeInclusive;

/// The port a TFTP server listens on for requests.
pub const PORT: u16 = 69;

/// The block size of a transfer that agreed to no other.
pub const DEFAULT_BLOCK_SIZE: u16 = 512;

/// The smallest block size RFC 2348 allows.
pub const MIN_BLOCK_SIZE: u16 = 8;

/// The largest block size RFC 2348 allows.
pub const MAX_BLOCK_SIZE: u16 = 65464;

/// The largest datagram a transfer carries: a `DATA` header and the largest block.
pub const MAX_DATAGRAM: usize = 4 + MAX_BLOCK_SIZE as usize;

/// The longest request RFC 2347 allows, options included. **\[DOC\]**
pub const MAX_REQUEST: usize = 512;

/// The mode every request here names: the bytes as they are.
const OCTET: &[u8] = b"octet";

const OP_RRQ: u16 = 1;
const OP_WRQ: u16 = 2;
const OP_DATA: u16 = 3;
const OP_ACK: u16 = 4;
const OP_ERROR: u16 = 5;
const OP_OACK: u16 = 6;

/// Why an `ERROR` packet ended a transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    /// 0: no code fits, and the message says why.
    Undefined,
    /// 1: the file was not found.
    FileNotFound,
    /// 2: the server refused access.
    AccessViolation,
    /// 3: the disk is full, or the allocation is exceeded.
    DiskFull,
    /// 4: the packet was not a legal TFTP operation.
    IllegalOperation,
    /// 5: the packet came from a port that is not part of this transfer.
    UnknownTransferId,
    /// 6: the file already exists.
    FileExists,
    /// 7: no such user.
    NoSuchUser,
    /// 8: the option negotiation was refused (RFC 2347).
    OptionsRefused,
    /// A code no RFC defines.
    Other(u16),
}

impl ErrorCode {
    /// The code as the packet carries it.
    pub fn value(self) -> u16 {
        match self {
            ErrorCode::Undefined => 0,
            ErrorCode::FileNotFound => 1,
            ErrorCode::AccessViolation => 2,
            ErrorCode::DiskFull => 3,
            ErrorCode::IllegalOperation => 4,
            ErrorCode::UnknownTransferId => 5,
            ErrorCode::FileExists => 6,
            ErrorCode::NoSuchUser => 7,
            ErrorCode::OptionsRefused => 8,
            ErrorCode::Other(code) => code,
        }
    }

    /// The code a packet carries, as a name.
    pub fn from_value(code: u16) -> Self {
        match code {
            0 => ErrorCode::Undefined,
            1 => ErrorCode::FileNotFound,
            2 => ErrorCode::AccessViolation,
            3 => ErrorCode::DiskFull,
            4 => ErrorCode::IllegalOperation,
            5 => ErrorCode::UnknownTransferId,
            6 => ErrorCode::FileExists,
            7 => ErrorCode::NoSuchUser,
            8 => ErrorCode::OptionsRefused,
            other => ErrorCode::Other(other),
        }
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            ErrorCode::Undefined => "undefined",
            ErrorCode::FileNotFound => "file not found",
            ErrorCode::AccessViolation => "access violation",
            ErrorCode::DiskFull => "disk full",
            ErrorCode::IllegalOperation => "illegal operation",
            ErrorCode::UnknownTransferId => "unknown transfer ID",
            ErrorCode::FileExists => "file already exists",
            ErrorCode::NoSuchUser => "no such user",
            ErrorCode::OptionsRefused => "options refused",
            ErrorCode::Other(_) => "a code no RFC defines",
        };
        write!(f, "error {}, {name}", self.value())
    }
}

/// The options this codec reads, as a request or an `OACK` carries them.
///
/// An option that is absent is `None`. A request can carry options this codec does
/// not read, and RFC 2347 says a server ignores those, so the parser drops them. A
/// value outside its option's range is dropped the same way, as though it were not
/// asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// `blksize`: bytes per block, from [`MIN_BLOCK_SIZE`] to [`MAX_BLOCK_SIZE`].
    pub block_size: Option<u16>,
    /// `timeout`: seconds either end waits before it sends again, from 1 to 255.
    pub timeout: Option<u8>,
    /// `tsize`: the file's length in bytes. A read request carries 0 and asks the
    /// server for the length, and a write request states it.
    pub transfer_size: Option<u64>,
    /// `windowsize`: blocks per window, from 1 to 65535.
    pub window_size: Option<u16>,
}

impl Options {
    /// Whether no option is present.
    pub fn is_empty(&self) -> bool {
        *self == Options::default()
    }
}

/// A read or write request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request<'a> {
    /// The file name, as the client sent it.
    pub name: &'a [u8],
    /// The transfer mode, as the client sent it.
    pub mode: &'a [u8],
    /// The options it asked for.
    pub options: Options,
}

impl Request<'_> {
    /// The name as text, for a person to read, with each control character
    /// replaced through [`printable`](super::printable).
    pub fn name_text(&self) -> String {
        super::printable(&String::from_utf8_lossy(self.name))
    }

    /// Whether the mode is `octet`, the bytes as they are. RFC 1350 matches modes
    /// without regard to case.
    pub fn is_octet(&self) -> bool {
        self.mode.eq_ignore_ascii_case(OCTET)
    }
}

/// One TFTP packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet<'a> {
    /// `RRQ`: the client asks to read a file.
    Read(Request<'a>),
    /// `WRQ`: the client asks to write a file.
    Write(Request<'a>),
    /// `DATA`: one block of the file.
    Data {
        /// The block's number on the wire.
        block: u16,
        /// The block's bytes.
        data: &'a [u8],
    },
    /// `ACK`: the receiver acknowledges a block.
    Ack {
        /// The number of the block acknowledged. 0 answers a write request.
        block: u16,
    },
    /// `ERROR`: the transfer ends, and the packet says why.
    Error {
        /// The code.
        code: ErrorCode,
        /// The sender's message, as text.
        message: String,
    },
    /// `OACK`: the server agrees to the options it names.
    OptionAck(Options),
}

/// Why a datagram is not a TFTP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Malformed(pub &'static str);

impl std::fmt::Display for Malformed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// Read one datagram as a TFTP packet.
///
/// A datagram shorter than four bytes is malformed, a zero-length one included.
/// Every packet has at least a two-byte opcode and two bytes after it.
pub fn parse(datagram: &[u8]) -> Result<Packet<'_>, Malformed> {
    if datagram.len() < 4 {
        return Err(Malformed("shorter than any TFTP packet"));
    }
    let opcode = u16::from_be_bytes([datagram[0], datagram[1]]);
    let body = &datagram[2..];
    let number = u16::from_be_bytes([body[0], body[1]]);
    match opcode {
        OP_RRQ => Ok(Packet::Read(request(body)?)),
        OP_WRQ => Ok(Packet::Write(request(body)?)),
        OP_DATA => Ok(Packet::Data {
            block: number,
            data: &body[2..],
        }),
        OP_ACK => Ok(Packet::Ack { block: number }),
        OP_ERROR => {
            // The message ends at its NUL. A sender that leaves the NUL off still
            // said something, so the message runs to the end of the datagram.
            let text = &body[2..];
            let end = text.iter().position(|&b| b == 0).unwrap_or(text.len());
            Ok(Packet::Error {
                code: ErrorCode::from_value(number),
                message: String::from_utf8_lossy(&text[..end]).into_owned(),
            })
        }
        OP_OACK => Ok(Packet::OptionAck(options(body))),
        _ => Err(Malformed("an opcode TFTP does not define")),
    }
}

/// A request's body: the name and the mode, each ending in a NUL, then options.
fn request(body: &[u8]) -> Result<Request<'_>, Malformed> {
    let mut fields = body.split(|&b| b == 0);
    let name = fields.next().unwrap_or_default();
    let name_end = name.len();
    if name.is_empty() || name_end >= body.len() {
        return Err(Malformed("a request with no file name"));
    }
    let mode = fields.next().unwrap_or_default();
    let mode_end = name_end + 1 + mode.len();
    if mode.is_empty() || mode_end >= body.len() {
        return Err(Malformed("a request with no mode"));
    }
    Ok(Request {
        name,
        mode,
        options: options(&body[mode_end + 1..]),
    })
}

/// Options as NUL-terminated name and value pairs. A name is matched without
/// regard to case (RFC 2347), and a pair with no NUL after its value is dropped.
fn options(bytes: &[u8]) -> Options {
    let mut found = Options::default();
    let mut fields: Vec<&[u8]> = bytes.split(|&b| b == 0).collect();
    // A well-formed list ends in a NUL, which leaves one empty field after it. A
    // list cut short leaves a partial field in its place, dropped here too.
    fields.pop();
    for &[name, value] in fields.as_chunks::<2>().0 {
        let Some(value) = decimal(value) else {
            continue;
        };
        if name.eq_ignore_ascii_case(b"blksize") {
            if found.block_size.is_none()
                && (u64::from(MIN_BLOCK_SIZE)..=u64::from(MAX_BLOCK_SIZE)).contains(&value)
            {
                found.block_size = Some(value as u16);
            }
        } else if name.eq_ignore_ascii_case(b"timeout") {
            if found.timeout.is_none() && (1..=255).contains(&value) {
                found.timeout = Some(value as u8);
            }
        } else if name.eq_ignore_ascii_case(b"tsize") {
            if found.transfer_size.is_none() {
                found.transfer_size = Some(value);
            }
        } else if name.eq_ignore_ascii_case(b"windowsize")
            && found.window_size.is_none()
            && (1..=65535).contains(&value)
        {
            found.window_size = Some(value as u16);
        }
    }
    found
}

/// An option's value: ASCII decimal digits, and nothing else.
fn decimal(text: &[u8]) -> Option<u64> {
    if text.is_empty() || !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(text).ok()?.parse().ok()
}

/// A read request for `name`, in octet mode, asking for `options`.
pub fn read_request(name: &str, options: &Options) -> Vec<u8> {
    encode_request(OP_RRQ, name, options)
}

/// A write request for `name`, in octet mode, asking for `options`.
pub fn write_request(name: &str, options: &Options) -> Vec<u8> {
    encode_request(OP_WRQ, name, options)
}

fn encode_request(opcode: u16, name: &str, options: &Options) -> Vec<u8> {
    let mut out = opcode.to_be_bytes().to_vec();
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    out.extend_from_slice(OCTET);
    out.push(0);
    encode_options(&mut out, options);
    out
}

/// A `DATA` packet: block `block`, carrying `bytes`.
pub fn data(block: u16, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + bytes.len());
    out.extend_from_slice(&OP_DATA.to_be_bytes());
    out.extend_from_slice(&block.to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

/// An `ACK` of block `block`.
pub fn ack(block: u16) -> Vec<u8> {
    let mut out = OP_ACK.to_be_bytes().to_vec();
    out.extend_from_slice(&block.to_be_bytes());
    out
}

/// An `ERROR` packet with `code` and `message`.
pub fn error(code: ErrorCode, message: &str) -> Vec<u8> {
    let mut out = OP_ERROR.to_be_bytes().to_vec();
    out.extend_from_slice(&code.value().to_be_bytes());
    out.extend_from_slice(message.as_bytes());
    out.push(0);
    out
}

/// An `OACK` naming `options`.
pub fn option_ack(options: &Options) -> Vec<u8> {
    let mut out = OP_OACK.to_be_bytes().to_vec();
    encode_options(&mut out, options);
    out
}

/// Each present option as a name and a value, in one fixed order. RFC 2347 gives
/// the order no meaning.
fn encode_options(out: &mut Vec<u8>, options: &Options) {
    let mut put = |name: &str, value: u64| {
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        out.extend_from_slice(value.to_string().as_bytes());
        out.push(0);
    };
    if let Some(size) = options.block_size {
        put("blksize", u64::from(size));
    }
    if let Some(seconds) = options.timeout {
        put("timeout", u64::from(seconds));
    }
    if let Some(size) = options.transfer_size {
        put("tsize", size);
    }
    if let Some(blocks) = options.window_size {
        put("windowsize", u64::from(blocks));
    }
}

/// Why a file name cannot go in a request, or `None`.
///
/// A name is not empty and holds no NUL, because the NUL ends it on the wire. The
/// whole request, options included, fits in [`MAX_REQUEST`] bytes, the limit RFC
/// 2347 sets. `options` are the ones the request asks for.
pub fn name_refusal(name: &str, options: &Options) -> Option<String> {
    if name.is_empty() {
        return Some("a TFTP file name cannot be empty".to_string());
    }
    if name.contains('\0') {
        return Some("a TFTP file name cannot hold a NUL byte".to_string());
    }
    let len = write_request(name, options).len();
    if len > MAX_REQUEST {
        return Some(format!(
            "the name {name:?} makes a {len}-byte request, and a TFTP request is at most \
             {MAX_REQUEST} bytes"
        ));
    }
    None
}

/// What both ends of a transfer agreed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Agreed {
    /// Bytes per block.
    pub block_size: u16,
    /// Blocks per window. 1 is lock-step.
    pub window_size: u16,
    /// Seconds either end waits before it sends again, where an option agreed it.
    pub timeout: Option<u8>,
    /// The file's length in bytes, where an option carried it.
    pub transfer_size: Option<u64>,
}

impl Agreed {
    /// A transfer that agreed to no option: 512-byte blocks, in lock-step.
    pub const PLAIN: Agreed = Agreed {
        block_size: DEFAULT_BLOCK_SIZE,
        window_size: 1,
        timeout: None,
        transfer_size: None,
    };
}

/// The most a server agrees to, whatever a client asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The largest block size the server agrees to.
    pub block_size: u16,
    /// The largest window the server agrees to.
    pub window_size: u16,
    /// The longest timeout the server agrees to, in seconds.
    pub timeout: u8,
}

/// What a server agrees to from a request's options, and the `OACK` that says so.
///
/// A block size or a window larger than `limits` is agreed at the limit, as RFC
/// 2348 and RFC 7440 let a server do. A timeout is agreed as asked or not at all,
/// because RFC 2349 gives a server no other value to answer. One longer than the
/// limit is left out of the answer, and the server keeps its own. A client
/// cannot then make each of the server's waits minutes long. `transfer_size` is the file's
/// length for a read request, which a client asks for with a `tsize` of 0. For a
/// write request it is `None`, and the client's own `tsize` is agreed as stated.
///
/// When nothing is agreed, the `OACK` is empty and is not sent: the server answers
/// as RFC 1350 does.
pub fn answer(asked: &Options, limits: Limits, transfer_size: Option<u64>) -> (Agreed, Options) {
    let mut oack = Options::default();
    let mut agreed = Agreed::PLAIN;
    if let Some(size) = asked.block_size {
        let size = size.min(limits.block_size).max(MIN_BLOCK_SIZE);
        agreed.block_size = size;
        oack.block_size = Some(size);
    }
    if let Some(blocks) = asked.window_size {
        let blocks = blocks.min(limits.window_size).max(1);
        agreed.window_size = blocks;
        oack.window_size = Some(blocks);
    }
    if let Some(seconds) = asked.timeout.filter(|&seconds| seconds <= limits.timeout) {
        agreed.timeout = Some(seconds);
        oack.timeout = Some(seconds);
    }
    if let Some(stated) = asked.transfer_size {
        let size = transfer_size.unwrap_or(stated);
        agreed.transfer_size = Some(size);
        oack.transfer_size = Some(size);
    }
    (agreed, oack)
}

/// What a client takes from a server's `OACK`, or why it refuses it.
///
/// RFC 2347 lets a server agree only to what was asked:
///
/// - A block size or a window comes back no larger than asked, and no smaller than
///   its minimum.
/// - A timeout comes back as asked.
/// - An option that was not asked for does not come back.
///
/// An `OACK` that breaks one of these is refused, and the client ends the transfer
/// with [`ErrorCode::OptionsRefused`].
pub fn accept(asked: &Options, answered: &Options) -> Result<Agreed, String> {
    let mut agreed = Agreed::PLAIN;
    if let Some(size) = answered.block_size {
        match asked.block_size {
            Some(wanted) if (MIN_BLOCK_SIZE..=wanted).contains(&size) => agreed.block_size = size,
            Some(wanted) => {
                return Err(format!(
                    "the server answered a {wanted}-byte block size with {size}"
                ));
            }
            None => return Err("the server agreed to a block size nobody asked for".to_string()),
        }
    }
    if let Some(blocks) = answered.window_size {
        match asked.window_size {
            Some(wanted) if (1..=wanted).contains(&blocks) => agreed.window_size = blocks,
            Some(wanted) => {
                return Err(format!(
                    "the server answered a window of {wanted} with {blocks}"
                ));
            }
            None => return Err("the server agreed to a window nobody asked for".to_string()),
        }
    }
    if let Some(seconds) = answered.timeout {
        match asked.timeout {
            Some(wanted) if wanted == seconds => agreed.timeout = Some(seconds),
            Some(wanted) => {
                return Err(format!(
                    "the server answered a {wanted}-second timeout with {seconds}"
                ));
            }
            None => return Err("the server agreed to a timeout nobody asked for".to_string()),
        }
    }
    if let Some(size) = answered.transfer_size {
        if asked.transfer_size.is_none() {
            return Err("the server agreed to a transfer size nobody asked for".to_string());
        }
        agreed.transfer_size = Some(size);
    }
    Ok(agreed)
}

/// One block of a file, as a sender sends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    /// Which block of the file it is, counting from 1.
    pub index: u64,
    /// Its number on the wire: `index` modulo 65536.
    pub number: u16,
    /// Where it starts in the file, in bytes.
    pub offset: u64,
    /// How many bytes it carries. Only the last block carries fewer than the
    /// block size, and it can carry none.
    pub len: usize,
}

/// What an acknowledgment did to a [`Sender`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acked {
    /// It acknowledged blocks that were waiting, through `through`. The next window
    /// starts after it.
    Moved {
        /// The last block it acknowledged, counting from 1.
        through: u64,
    },
    /// It acknowledged the block already acknowledged last. It sends nothing.
    Duplicate,
    /// It names no block that is waiting, and is ignored.
    Stray,
}

/// The sending end of a transfer: which blocks go out next, and what each
/// acknowledgment means.
///
/// It holds no bytes. The caller reads each [`Block`] from the file at its offset,
/// so a window sent again is read again rather than held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sender {
    len: u64,
    block_size: u64,
    window: u64,
    blocks: u64,
    acked: u64,
}

impl Sender {
    /// A sender for a `len`-byte file, at the block size and window `agreed`.
    pub fn new(len: u64, agreed: &Agreed) -> Self {
        let block_size = u64::from(agreed.block_size.max(MIN_BLOCK_SIZE));
        Self {
            len,
            block_size,
            window: u64::from(agreed.window_size.max(1)),
            // The last block is the short one, and a file of whole blocks ends
            // with an empty block after them.
            blocks: len / block_size + 1,
            acked: 0,
        }
    }

    /// How many blocks the file is sent in, the empty last block included.
    pub fn blocks(&self) -> u64 {
        self.blocks
    }

    /// How many blocks the receiver has acknowledged.
    pub fn acknowledged(&self) -> u64 {
        self.acked
    }

    /// How many bytes of the file the receiver has acknowledged.
    pub fn bytes_acknowledged(&self) -> u64 {
        self.acked.saturating_mul(self.block_size).min(self.len)
    }

    /// Whether the receiver has acknowledged the last block.
    pub fn is_done(&self) -> bool {
        self.acked == self.blocks
    }

    /// The blocks to send now, counting from 1. It is empty once the sender is done.
    ///
    /// The window always starts after the last block acknowledged. Sent again after
    /// a timeout, it is the same window.
    pub fn window(&self) -> RangeInclusive<u64> {
        self.acked + 1..=(self.acked + self.window).min(self.blocks)
    }

    /// Block `index`, counting from 1: its wire number, offset and length.
    pub fn block(&self, index: u64) -> Block {
        let offset = index.saturating_sub(1).saturating_mul(self.block_size);
        Block {
            index,
            number: index as u16,
            offset,
            len: self.block_size.min(self.len.saturating_sub(offset)) as usize,
        }
    }

    /// Take an acknowledgment of the block numbered `number` on the wire.
    ///
    /// A number that names a block in the current window acknowledges every block
    /// through it. One that names the block acknowledged last is a duplicate, and
    /// sends nothing. Anything else is stray.
    pub fn on_ack(&mut self, number: u16) -> Acked {
        let ahead = u64::from(number.wrapping_sub(self.acked as u16));
        let waiting = self.window.min(self.blocks - self.acked);
        if ahead == 0 {
            Acked::Duplicate
        } else if ahead <= waiting {
            self.acked += ahead;
            Acked::Moved {
                through: self.acked,
            }
        } else {
            Acked::Stray
        }
    }
}

/// What a block did to a [`Receiver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Received<'a> {
    /// The next block in order. The caller stores `data`, sends `ack` where there is
    /// one, and ends the transfer when `last` is set.
    Next {
        /// The block's bytes.
        data: &'a [u8],
        /// The acknowledgment to send, at the end of a window or of the file.
        ack: Option<u16>,
        /// Whether this was the last block.
        last: bool,
    },
    /// A block already received. When it is the last block received, the receiver
    /// acknowledges it again. A sender that sends it again did not hear the first
    /// acknowledgment.
    Again {
        /// The acknowledgment to send again, if any.
        ack: Option<u16>,
    },
    /// A block past one that is missing. The first such block since the last block
    /// in order is answered with an acknowledgment of that block, and the rest are
    /// dropped.
    Ahead {
        /// The acknowledgment that names the last block in order, if any.
        ack: Option<u16>,
    },
}

/// The receiving end of a transfer: which block is next, and when to acknowledge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receiver {
    block_size: usize,
    window: u16,
    received: u64,
    bytes: u64,
    since_ack: u16,
    gap_answered: Option<u64>,
    finished: bool,
}

impl Receiver {
    /// A receiver at the block size and window `agreed`.
    pub fn new(agreed: &Agreed) -> Self {
        Self {
            block_size: usize::from(agreed.block_size.max(MIN_BLOCK_SIZE)),
            window: agreed.window_size.max(1),
            received: 0,
            bytes: 0,
            since_ack: 0,
            gap_answered: None,
            finished: false,
        }
    }

    /// How many blocks have arrived in order.
    pub fn blocks(&self) -> u64 {
        self.received
    }

    /// How many bytes have arrived in order.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Whether the last block has arrived.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// The acknowledgment that names the last block received in order. A receiver
    /// sends it again when the sender falls silent.
    pub fn ack(&self) -> u16 {
        self.received as u16
    }

    /// Take a block numbered `number` on the wire, carrying `data`.
    ///
    /// A block larger than the agreed size is refused, because no sender that
    /// agreed to the size sends one.
    pub fn on_data<'a>(&mut self, number: u16, data: &'a [u8]) -> Result<Received<'a>, String> {
        if data.len() > self.block_size {
            return Err(format!(
                "block {number} carries {} bytes, more than the {}-byte blocks agreed",
                data.len(),
                self.block_size
            ));
        }
        // Signed, so a block from before the last one reads as behind it.
        let step = number.wrapping_sub(self.received as u16) as i16;
        if self.finished {
            let ack = (step == 0).then(|| self.ack());
            return Ok(Received::Again { ack });
        }
        match step {
            1 => {
                self.received += 1;
                self.bytes += data.len() as u64;
                self.gap_answered = None;
                self.since_ack += 1;
                let last = data.len() < self.block_size;
                let ack = if last || self.since_ack >= self.window {
                    self.since_ack = 0;
                    Some(self.ack())
                } else {
                    None
                };
                self.finished = last;
                Ok(Received::Next { data, ack, last })
            }
            0 => {
                self.since_ack = 0;
                Ok(Received::Again {
                    ack: Some(self.ack()),
                })
            }
            behind if behind < 0 => Ok(Received::Again { ack: None }),
            _ => {
                let ack = if self.gap_answered == Some(self.received) {
                    None
                } else {
                    self.gap_answered = Some(self.received);
                    self.since_ack = 0;
                    Some(self.ack())
                };
                Ok(Received::Ahead { ack })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The read request U-Boot 2026.10's `tftpboot` sends, as the bench measured
    /// it: `timeout 5`, `tsize 0` and `blksize 1468`, in that order.
    fn uboot_read_request() -> Vec<u8> {
        let mut out = vec![0, 1];
        out.extend_from_slice(b"test.bin\0octet\0timeout\x005\0tsize\x000\0blksize\x001468\0");
        out
    }

    #[test]
    fn a_read_request_from_uboot_parses_with_every_option() {
        let bytes = uboot_read_request();
        let Packet::Read(request) = parse(&bytes).expect("a request") else {
            panic!("not a read request");
        };
        assert_eq!(request.name, b"test.bin");
        assert!(request.is_octet());
        assert_eq!(
            request.options,
            Options {
                block_size: Some(1468),
                timeout: Some(5),
                transfer_size: Some(0),
                window_size: None,
            }
        );
    }

    #[test]
    fn a_request_round_trips_through_its_encoder() {
        let asked = Options {
            block_size: Some(1468),
            transfer_size: Some(3_150_049),
            ..Options::default()
        };
        let bytes = write_request("openwrt.bin", &asked);
        assert_eq!(
            bytes,
            b"\0\x02openwrt.bin\0octet\0blksize\x001468\0tsize\x003150049\0"
        );
        let Packet::Write(request) = parse(&bytes).expect("a request") else {
            panic!("not a write request");
        };
        assert_eq!(request.name_text(), "openwrt.bin");
        assert_eq!(request.options, asked);
    }

    /// Option names match without regard to case, and a mode does too.
    #[test]
    fn names_and_modes_match_without_regard_to_case() {
        let bytes = b"\0\x01f\0OCTET\0BlkSize\x00512\0WINDOWSIZE\x0016\0";
        let Packet::Read(request) = parse(bytes).expect("a request") else {
            panic!("not a read request");
        };
        assert!(request.is_octet());
        assert_eq!(request.options.block_size, Some(512));
        assert_eq!(request.options.window_size, Some(16));
    }

    /// An option this codec does not read, a value out of range, a value that is
    /// not a number, and a pair cut short are each dropped, as RFC 2347 has a
    /// server ignore what it does not understand.
    #[test]
    fn options_it_cannot_honor_are_dropped() {
        let bytes = b"\0\x01f\0octet\0multicast\0\0blksize\x004\0timeout\x00x\0windowsize\x00";
        let Packet::Read(request) = parse(bytes).expect("a request") else {
            panic!("not a read request");
        };
        assert!(request.options.is_empty());
    }

    #[test]
    fn a_request_with_no_name_or_mode_is_malformed() {
        assert!(parse(b"\0\x01\0octet\0").is_err());
        assert!(parse(b"\0\x01file\0").is_err());
        assert!(parse(b"\0\x01file\0octet").is_err());
    }

    /// A zero-length datagram, and anything shorter than four bytes, is not a
    /// packet. Linux reports a zero-length datagram as a read of zero bytes.
    #[test]
    fn a_datagram_shorter_than_four_bytes_is_malformed() {
        for short in [&b""[..], b"\0", b"\0\x04", b"\0\x04\0"] {
            assert!(parse(short).is_err(), "{short:?}");
        }
        assert!(
            parse(b"\0\x09\0\0").is_err(),
            "an opcode TFTP does not define"
        );
    }

    #[test]
    fn data_ack_and_error_round_trip() {
        assert_eq!(
            parse(&data(7, b"abc")),
            Ok(Packet::Data {
                block: 7,
                data: b"abc"
            })
        );
        assert_eq!(
            parse(&data(9, b"")),
            Ok(Packet::Data {
                block: 9,
                data: b""
            })
        );
        assert_eq!(parse(&ack(65535)), Ok(Packet::Ack { block: 65535 }));
        assert_eq!(
            parse(&error(ErrorCode::FileNotFound, "no such file")),
            Ok(Packet::Error {
                code: ErrorCode::FileNotFound,
                message: "no such file".to_string()
            })
        );
        // A sender that leaves the message's NUL off still said something.
        assert_eq!(
            parse(b"\0\x05\0\x04bad"),
            Ok(Packet::Error {
                code: ErrorCode::IllegalOperation,
                message: "bad".to_string()
            })
        );
    }

    /// U-Boot's request, answered with this module's limits, gets the `OACK` the
    /// probe measured: the timeout as asked, the file's length, and 1468.
    #[test]
    fn a_server_answers_what_it_was_asked_within_its_limits() {
        let bytes = uboot_read_request();
        let Packet::Read(request) = parse(&bytes).unwrap() else {
            panic!("not a read request");
        };
        let limits = Limits {
            block_size: 1468,
            window_size: 64,
            timeout: 10,
        };
        let (agreed, oack) = answer(&request.options, limits, Some(3_150_049));
        assert_eq!(agreed.block_size, 1468);
        assert_eq!(agreed.window_size, 1);
        assert_eq!(agreed.timeout, Some(5));
        assert_eq!(oack.transfer_size, Some(3_150_049));
        assert_eq!(
            oack.window_size, None,
            "a window nobody asked for is not offered"
        );

        // Asked for more than the limit, the server agrees to the limit.
        let greedy = Options {
            block_size: Some(8192),
            window_size: Some(512),
            ..Options::default()
        };
        let (agreed, oack) = answer(&greedy, limits, None);
        assert_eq!((agreed.block_size, agreed.window_size), (1468, 64));
        assert_eq!(oack.block_size, Some(1468));

        // A timeout past the limit is left out, and the server keeps its own.
        let patient = Options {
            timeout: Some(255),
            ..Options::default()
        };
        let (agreed, oack) = answer(&patient, limits, None);
        assert_eq!(agreed.timeout, None);
        assert_eq!(oack.timeout, None);

        // Asked for nothing, it answers as RFC 1350 does.
        let (agreed, oack) = answer(&Options::default(), limits, Some(10));
        assert_eq!(agreed, Agreed::PLAIN);
        assert!(oack.is_empty());
    }

    /// A write request states its own size, and a server echoes it.
    #[test]
    fn a_write_requests_size_is_echoed() {
        let asked = Options {
            transfer_size: Some(4096),
            ..Options::default()
        };
        let limits = Limits {
            block_size: 1468,
            window_size: 1,
            timeout: 10,
        };
        let (agreed, oack) = answer(&asked, limits, None);
        assert_eq!(agreed.transfer_size, Some(4096));
        assert_eq!(oack.transfer_size, Some(4096));
    }

    #[test]
    fn a_client_accepts_only_what_it_asked_for() {
        let asked = Options {
            block_size: Some(1468),
            transfer_size: Some(100),
            ..Options::default()
        };
        let smaller = Options {
            block_size: Some(1024),
            ..Options::default()
        };
        assert_eq!(accept(&asked, &smaller).unwrap().block_size, 1024);

        let larger = Options {
            block_size: Some(2048),
            ..Options::default()
        };
        assert!(accept(&asked, &larger).is_err());

        let unasked = Options {
            window_size: Some(4),
            ..Options::default()
        };
        assert!(accept(&asked, &unasked).is_err());

        let timeout = Options {
            timeout: Some(3),
            ..Options::default()
        };
        assert!(accept(&asked, &timeout).is_err());
    }

    /// An option asked for and refused: the server answers with a plain `ACK 0`,
    /// as `tftpsrv` does. Nothing was agreed, so the transfer runs at 512-byte
    /// blocks in lock-step.
    #[test]
    fn a_refused_option_leaves_512_byte_lock_step() {
        assert_eq!(parse(&ack(0)), Ok(Packet::Ack { block: 0 }));
        let sender = Sender::new(1300, &Agreed::PLAIN);
        assert_eq!(sender.blocks(), 3);
        assert_eq!(sender.window(), 1..=1);
        assert_eq!(sender.block(3).len, 1300 - 1024);
    }

    #[test]
    fn a_name_that_cannot_go_on_the_wire_is_refused() {
        let none = Options::default();
        assert!(name_refusal("", &none).is_some());
        assert!(name_refusal("a\0b", &none).is_some());
        assert!(name_refusal(&"x".repeat(600), &none).is_some());
        assert!(name_refusal("openwrt.itb", &none).is_none());
    }

    fn lock_step() -> Agreed {
        Agreed::PLAIN
    }

    fn windowed(block_size: u16, window_size: u16) -> Agreed {
        Agreed {
            block_size,
            window_size,
            ..Agreed::PLAIN
        }
    }

    /// The last block is the short one. A file of whole blocks ends with an empty
    /// block, and an empty file is one empty block.
    #[test]
    fn a_file_ends_with_a_short_block_or_an_empty_one() {
        let short = Sender::new(1000, &lock_step());
        assert_eq!(short.blocks(), 2);
        assert_eq!(short.block(2).len, 488);

        let whole = Sender::new(1024, &lock_step());
        assert_eq!(whole.blocks(), 3);
        assert_eq!(
            whole.block(3),
            Block {
                index: 3,
                number: 3,
                offset: 1024,
                len: 0
            }
        );

        let empty = Sender::new(0, &lock_step());
        assert_eq!(empty.blocks(), 1);
        assert_eq!(empty.block(1).len, 0);
    }

    #[test]
    fn a_lock_step_sender_moves_one_block_per_acknowledgment() {
        let mut sender = Sender::new(1000, &lock_step());
        assert_eq!(sender.window(), 1..=1);
        assert_eq!(sender.on_ack(1), Acked::Moved { through: 1 });
        assert_eq!(sender.window(), 2..=2);
        assert_eq!(sender.bytes_acknowledged(), 512);
        assert_eq!(sender.on_ack(2), Acked::Moved { through: 2 });
        assert!(sender.is_done());
        assert!(sender.window().is_empty());
        assert_eq!(sender.bytes_acknowledged(), 1000);
    }

    /// No Sorcerer's Apprentice: an acknowledgment heard twice moves the sender
    /// once, and the second sends nothing.
    #[test]
    fn a_duplicate_acknowledgment_sends_nothing() {
        let mut sender = Sender::new(2000, &lock_step());
        assert_eq!(sender.on_ack(1), Acked::Moved { through: 1 });
        assert_eq!(sender.on_ack(1), Acked::Duplicate);
        assert_eq!(sender.window(), 2..=2, "the duplicate did not move it");
        assert_eq!(sender.on_ack(0), Acked::Stray);
        assert_eq!(sender.on_ack(7), Acked::Stray, "a block not yet sent");
    }

    /// A partial window acknowledged: the next window starts after the block the
    /// receiver named, not after the window sent.
    #[test]
    fn a_partial_window_restarts_after_the_block_acknowledged() {
        let mut sender = Sender::new(16 * 512, &windowed(512, 4));
        assert_eq!(sender.window(), 1..=4);
        assert_eq!(sender.on_ack(2), Acked::Moved { through: 2 });
        assert_eq!(sender.window(), 3..=6);
        assert_eq!(sender.on_ack(6), Acked::Moved { through: 6 });
        assert_eq!(sender.window(), 7..=10);
    }

    /// The last window is cut at the last block.
    #[test]
    fn the_last_window_ends_at_the_last_block() {
        let mut sender = Sender::new(5 * 512 + 1, &windowed(512, 4));
        assert_eq!(sender.blocks(), 6);
        assert_eq!(sender.on_ack(4), Acked::Moved { through: 4 });
        assert_eq!(sender.window(), 5..=6);
        assert_eq!(sender.on_ack(6), Acked::Moved { through: 6 });
        assert!(sender.is_done());
    }

    /// Block numbers wrap from 65535 to 0, as U-Boot counts them, and an
    /// acknowledgment across the wrap moves the sender as any other does.
    #[test]
    fn block_numbers_wrap_from_65535_to_0() {
        let len = 70_000 * 512;
        let mut sender = Sender::new(len, &windowed(512, 4));
        assert_eq!(sender.block(65_535).number, 65_535);
        assert_eq!(sender.block(65_536).number, 0);
        assert_eq!(sender.block(65_537).number, 1);
        assert_eq!(sender.block(65_536).offset, 65_535 * 512);

        for through in (4..=65_532).step_by(4) {
            assert_eq!(
                sender.on_ack(through as u16),
                Acked::Moved {
                    through: through as u64
                }
            );
        }
        assert_eq!(sender.window(), 65_533..=65_536);
        assert_eq!(sender.on_ack(0), Acked::Moved { through: 65_536 });
        assert_eq!(sender.on_ack(0), Acked::Duplicate);
        assert_eq!(sender.window(), 65_537..=65_540);
    }

    #[test]
    fn a_receiver_acknowledges_every_block_in_lock_step() {
        let mut receiver = Receiver::new(&lock_step());
        let block = [0xaa; 512];
        assert_eq!(
            receiver.on_data(1, &block),
            Ok(Received::Next {
                data: &block,
                ack: Some(1),
                last: false
            })
        );
        assert_eq!(
            receiver.on_data(2, &block[..10]),
            Ok(Received::Next {
                data: &block[..10],
                ack: Some(2),
                last: true
            })
        );
        assert!(receiver.is_finished());
        assert_eq!(receiver.bytes(), 522);
    }

    /// An empty last block ends a file of whole blocks.
    #[test]
    fn an_empty_block_ends_the_transfer() {
        let mut receiver = Receiver::new(&lock_step());
        let block = [1u8; 512];
        receiver.on_data(1, &block).unwrap();
        assert_eq!(
            receiver.on_data(2, &[]),
            Ok(Received::Next {
                data: &[],
                ack: Some(2),
                last: true
            })
        );
        assert_eq!(receiver.bytes(), 512);
    }

    /// A block sent again because its acknowledgment was lost is acknowledged again,
    /// and stored once.
    #[test]
    fn a_block_heard_twice_is_acknowledged_again_and_stored_once() {
        let mut receiver = Receiver::new(&lock_step());
        let block = [2u8; 512];
        receiver.on_data(1, &block).unwrap();
        assert_eq!(
            receiver.on_data(1, &block),
            Ok(Received::Again { ack: Some(1) })
        );
        assert_eq!(receiver.bytes(), 512);
        // A block from before that is dropped with no answer.
        receiver.on_data(2, &block).unwrap();
        assert_eq!(
            receiver.on_data(1, &block),
            Ok(Received::Again { ack: None })
        );
    }

    /// In a window, only the last block is acknowledged. A gap is answered once,
    /// with the last block in order, and the blocks after it are dropped.
    #[test]
    fn a_windowed_receiver_answers_a_gap_once() {
        let mut receiver = Receiver::new(&windowed(512, 4));
        let block = [3u8; 512];
        for n in 1..=3 {
            let Ok(Received::Next { ack: None, .. }) = receiver.on_data(n, &block) else {
                panic!("block {n} mid-window is not acknowledged");
            };
        }
        let Ok(Received::Next { ack: Some(4), .. }) = receiver.on_data(4, &block) else {
            panic!("the window's last block is acknowledged");
        };
        // Block 5 is lost.
        assert_eq!(
            receiver.on_data(6, &block),
            Ok(Received::Ahead { ack: Some(4) })
        );
        assert_eq!(
            receiver.on_data(7, &block),
            Ok(Received::Ahead { ack: None })
        );
        assert_eq!(
            receiver.on_data(8, &block),
            Ok(Received::Ahead { ack: None })
        );
        // The sender starts again after 4, and the window counts from there.
        for n in 5..=7 {
            let Ok(Received::Next { ack: None, .. }) = receiver.on_data(n, &block) else {
                panic!("block {n} is mid-window");
            };
        }
        let Ok(Received::Next { ack: Some(8), .. }) = receiver.on_data(8, &block) else {
            panic!("block 8 closes the window");
        };
    }

    /// The receiver wraps block numbers as the sender does.
    #[test]
    fn a_receiver_follows_the_wrap() {
        let mut receiver = Receiver::new(&windowed(8, 1));
        let block = [4u8; 8];
        for n in 1..=65_535u32 {
            receiver.on_data(n as u16, &block).unwrap();
        }
        assert_eq!(
            receiver.on_data(0, &block),
            Ok(Received::Next {
                data: &block,
                ack: Some(0),
                last: false
            })
        );
        assert_eq!(receiver.blocks(), 65_536);
    }

    #[test]
    fn a_block_larger_than_agreed_is_refused() {
        let mut receiver = Receiver::new(&lock_step());
        assert!(receiver.on_data(1, &[0u8; 513]).is_err());
    }

    /// Once the last block is in, only that block is acknowledged again. The
    /// receiver keeps answering it while it waits, in case its acknowledgment was
    /// lost.
    #[test]
    fn after_the_last_block_only_it_is_answered() {
        let mut receiver = Receiver::new(&lock_step());
        receiver.on_data(1, b"end").unwrap();
        assert_eq!(
            receiver.on_data(1, b"end"),
            Ok(Received::Again { ack: Some(1) })
        );
        assert_eq!(receiver.on_data(2, b"x"), Ok(Received::Again { ack: None }));
    }

    #[test]
    fn an_error_code_names_itself() {
        assert_eq!(ErrorCode::from_value(8), ErrorCode::OptionsRefused);
        assert_eq!(ErrorCode::from_value(42), ErrorCode::Other(42));
        assert_eq!(
            ErrorCode::FileNotFound.to_string(),
            "error 1, file not found"
        );
    }
}
