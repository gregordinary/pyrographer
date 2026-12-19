//! Sending a file over a serial line: the XMODEM and YMODEM senders.
//!
//! This module is the I/O half of [`codec::xmodem`](crate::codec::xmodem), which
//! frames the blocks. It sends them and reads the receiver's answers. Three drivers
//! call it. [`recovery`](crate::recovery) sends files to the JH7110 ROM and to
//! StarFive's recovery agent. [`bootstrap::starfive`] sends an SPL to the ROM, and
//! then U-Boot to that SPL. [`terminal`](crate::terminal) sends a file to a
//! [`Receiver::Command`], one a person started at a prompt, such as U-Boot's
//! `loadx` or `loady`.
//!
//! # Starting
//!
//! A sender here starts on the caller's word. The caller has already read the
//! receiver's request to begin, from the text the receiver printed, and consumed it
//! from the [`Console`]. A sender that started on the first `C` byte it saw would
//! start too early. That `C` can be the one in the ROM's banner, `(C)StarFive`, or
//! in the recovery agent's `CPU freq` line, while the receiver is not listening.
//!
//! The request also chose the [`Check`]: a `C` asks for the CRC, and a `NAK` for
//! the original checksum. An XMODEM send takes the one the receiver asked for. A
//! YMODEM send has the CRC only.
//!
//! # Answers
//!
//! The sender holds its position until the receiver answers:
//!
//! - `ACK` accepts the block, and the sender moves on.
//! - `NAK` asks for the block again. A burst of `NAK`s read together asks once.
//!   The JH7110 ROM is known to send `NAK`s in bursts, and a sender that resent
//!   once per `NAK` would fall out of step with it.
//! - `C` before the first block is accepted is left over from the receiver's
//!   request to begin, and means nothing. After it, `C` asks for the block again.
//!   U-Boot's receiver asks that way in CRC mode.
//! - `CAN` ends the transfer.
//! - Silence for the length of one read asks for the block again, the classic
//!   XMODEM sender timeout. An `EOT` is the exception, described below.
//!
//! The sender resends the identical block, and never advances on anything but an
//! `ACK`. It gives up after [`MAX_RESENDS`] resends of one block.
//!
//! # The end of the file
//!
//! An unanswered `EOT` waits [`EOT_QUIET_READS`] reads before it goes out again,
//! because a second `EOT` does harm a second block does not. A receiver drops a
//! block it has already taken. The receivers a Linux shell has, lrzsz's `rx` and
//! `rb`, answer an `EOT` one second after it arrives. That is the length of one
//! read. Measured against lrzsz 0.12.21 over a pseudo-terminal, on 2026-12-09:
//!
//! - An `EOT` that reaches `rx` inside that second starts the second again, and
//!   `rx` then answers `NAK`.
//! - An `EOT` that reaches `rx` after its `ACK` finds it gone. The byte stays on
//!   the terminal for the shell that ran `rx`, which reads `0x04` as Ctrl-D.
//!
//! A `NAK` still asks for the `EOT` again at once. `rx` answers that one with an
//! `ACK` a second later, and some receivers refuse the first `EOT` on purpose. A
//! receiver that answers an `EOT` at once, as U-Boot's does **\[DOC\]**, never
//! sees the longer wait.
//!
//! # Events
//!
//! A transfer reports what it does and hears as a [`ModemEvent`], through a
//! [`ModemSink`]. That is each frame sent, each answer, and why a frame went out
//! again. A
//! byte count cannot tell a clean transfer from one that resent every block, and
//! an event list can. A burst of `NAK`s read together is one event, carrying how
//! many arrived and the frame the sender holds at. It is not a list of resends,
//! because the sender resends once.
//!
//! # Anything else
//!
//! What a receiver does with bytes that are not a block depends on the receiver,
//! and [`Receiver`] says which one the caller is sending to. The ROM and an SPL
//! read nothing but blocks, and a byte that is not an answer is noise to them and
//! to the sender. StarFive's recovery agent reads a line of input whenever it is
//! not receiving a file, and **echoes it**. A block sent while the agent reads a
//! line is typing, and a typed line can reach its OTP fuse menu. Against the agent,
//! a byte that is not an answer means the agent is not receiving. The sender then
//! stops at once, before another block goes out.
//!
//! # Block sizes
//!
//! The sender sends 128-byte blocks to the ROM and to the recovery agent, the size
//! StarFive's own procedure uses. A larger block does not make a transfer much
//! faster, because the time goes on the line's 115200 baud rather than on the
//! round trips. It does raise how many bytes the agent would read as typing if a
//! block ever reached it while it was not receiving. YMODEM to an SPL uses 1 KB
//! blocks, as YMODEM conventionally does. An SPL types nothing.
//!
//! [`bootstrap::starfive`]: crate::bootstrap::starfive

use crate::codec::console::{Console, Pattern};
use crate::codec::xmodem::{self, BlockSize, Check};
use crate::console::{self, ConsoleSink};
use crate::progress::{Cancel, Progress, ProgressSink};
use crate::transport::Serial;
use crate::{Error, Result};

/// How many resends of one block (or the `EOT`) before the transfer is declared
/// failed.
///
/// The JH7110 ROM's XMODEM is known to over-`NAK`, so a low cap would abort a
/// transfer that a patient sender would complete. A cap is still required.
/// Retrying forever into a receiver that never accepts the block makes a recovery
/// hang instead of fail.
pub const MAX_RESENDS: u32 = 20;

/// How many reads that bring only noise to spend on one answer before resending.
const NOISE_READS: u32 = 32;

/// How many quiet reads an `EOT` waits for its answer before it goes out again.
///
/// A block waits one. The receivers in lrzsz take one second to answer an `EOT`,
/// which is the length of one read. An `EOT` sent again inside that second, or
/// just after it, does harm. The module's own page says what was measured. Three
/// reads leave the answer two seconds to cross the line.
pub const EOT_QUIET_READS: u32 = 3;

/// How many reads to spend waiting for a YMODEM receiver's `C` between the parts of
/// a batch. U-Boot's receiver sends it after two seconds of silence.
const BATCH_READS: u32 = 10;

/// How long the line has to stay quiet before stale answers are taken to be gone.
///
/// Answers are not numbered, so an `ACK` or a `NAK` still on its way when the
/// sender moves on is read as the answer to the next frame. The line is drained
/// before the first block, where a request to begin can still be arriving, and
/// after a frame that was sent more than once, whose earlier copy the receiver can
/// still be answering. The drain waits this long on top of one frame's time on the
/// wire. **\[WEAK\]**
const DRAIN_QUIET: std::time::Duration = std::time::Duration::from_millis(250);

/// How many reads a drain takes before it gives up on the line falling quiet.
const DRAIN_READS: u32 = 32;

/// Who a file is sent to, which decides what a byte that is not an answer means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Receiver {
    /// The JH7110 BootROM. It reads nothing but blocks, so a byte that is not an
    /// answer is noise. It also prints its banner between bursts of `C`, which can
    /// arrive while the first block is on its way.
    BootRom,
    /// StarFive's recovery agent. Anything that is not an answer means it is no
    /// longer receiving, and is reading a line, which it echoes. Its line reader can
    /// reach its OTP fuse menu.
    RecoveryAgent,
    /// A U-Boot SPL receiving by YMODEM. It reads nothing but blocks.
    Spl,
    /// A receiver a person started by typing a command at a prompt, such as U-Boot's
    /// `loadx` or `loady`. It reads nothing but blocks.
    Command,
}

impl Receiver {
    /// Whether this receiver reads stray bytes as typing.
    fn types(self) -> bool {
        self == Receiver::RecoveryAgent
    }
}

/// A frame a sender puts on the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frame {
    /// YMODEM's block 0, which carries the file's name and length.
    Header,
    /// A block of the file.
    Block {
        /// Which block of the file it is, counting from 1. The number on the wire
        /// is this one modulo 256.
        index: u64,
        /// How many bytes of the file it carries, before padding.
        len: usize,
    },
    /// The `EOT` that ends the file.
    Eot,
    /// YMODEM's empty block 0, which ends the batch.
    End,
}

impl Frame {
    /// How many quiet reads this frame waits for its answer before it is sent
    /// again.
    fn quiet_reads(self) -> u32 {
        match self {
            Frame::Eot => EOT_QUIET_READS,
            Frame::Header | Frame::Block { .. } | Frame::End => 1,
        }
    }
}

impl std::fmt::Display for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Frame::Header => write!(f, "the header block"),
            Frame::Block { index, len } => write!(f, "block {index} ({len} bytes)"),
            Frame::Eot => write!(f, "the end of the file (EOT)"),
            Frame::End => write!(f, "the block that ends the batch"),
        }
    }
}

/// Something a sender did, or heard from the receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModemEvent {
    /// A frame went out. `resend` is 0 the first time, and counts the resends
    /// after.
    Sent {
        /// The frame.
        frame: Frame,
        /// Which resend this is.
        resend: u32,
    },
    /// The receiver accepted the frame with an `ACK`.
    Accepted {
        /// The frame.
        frame: Frame,
    },
    /// The receiver asked for the frame again, with `NAK`s, or with a `C` once it
    /// has accepted a block. However many arrived together, they ask once, and
    /// the sender holds at this frame.
    Asked {
        /// The frame the sender holds at.
        frame: Frame,
        /// How many requests were read together.
        requests: usize,
    },
    /// The frame's reads passed with no answer, which asks for the frame again. A
    /// block waits one read, and an `EOT` waits [`EOT_QUIET_READS`].
    Silence {
        /// The frame that went unanswered.
        frame: Frame,
    },
    /// Reads brought only bytes that are not an answer until the sender stopped
    /// waiting, which asks for the frame again.
    Noise {
        /// The frame that went unanswered.
        frame: Frame,
    },
    /// The receiver canceled the transfer with `CAN`.
    Canceled {
        /// The frame it canceled at.
        frame: Frame,
    },
}

impl std::fmt::Display for ModemEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ModemEvent::Sent { frame, resend: 0 } => write!(f, "sent {frame}"),
            ModemEvent::Sent { frame, resend } => write!(f, "sent {frame} again, resend {resend}"),
            ModemEvent::Accepted { frame } => write!(f, "{frame} accepted"),
            ModemEvent::Asked { frame, requests: 1 } => write!(f, "{frame} asked for again"),
            ModemEvent::Asked { frame, requests } => {
                write!(
                    f,
                    "{frame} asked for again by {requests} requests read together"
                )
            }
            ModemEvent::Silence { frame } => match frame.quiet_reads() {
                1 => write!(f, "no answer to {frame} within one read"),
                reads => write!(f, "no answer to {frame} within {reads} reads"),
            },
            ModemEvent::Noise { frame } => {
                write!(f, "only bytes that are not an answer after {frame}")
            }
            ModemEvent::Canceled { frame } => write!(f, "the receiver canceled at {frame}"),
        }
    }
}

/// Where a transfer reports its [`ModemEvent`]s.
///
/// It is a plain closure, the same idiom as [`ProgressSink`]. Pass `&mut |_| {}`
/// to ignore them.
pub type ModemSink<'a> = &'a mut dyn FnMut(ModemEvent);

/// What the receiver said after a frame.
enum Reply {
    /// It accepted the frame, and the sender moves on.
    Accepted,
    /// It wants the frame again, or has gone quiet long enough to warrant a resend.
    /// Either way the *same* frame is sent again. The event says why.
    Again(ModemEvent),
}

/// One transfer's sender: the line, the transcript, and what the receiver has
/// said so far.
struct Sender<'a, S> {
    serial: &'a mut S,
    console: &'a mut Console,
    receiver: Receiver,
    /// How each data block is checked, as the receiver asked to begin.
    check: Check,
    events: ModemSink<'a>,
    /// Whether the receiver has accepted a block yet. Before it has, a `C` is left
    /// over from its request to begin. After, a `C` asks for the block again.
    accepted_any: bool,
}

impl<S: Serial> Sender<'_, S> {
    /// Send `frame`, and send it again until the receiver accepts it, or give up.
    ///
    /// `what` names what is being sent, for the error a person reads. On success,
    /// the bytes that followed the receiver's `ACK` are in the console after the
    /// cursor, and the control bytes before it are behind the cursor.
    ///
    /// `cancel` is checked before each resend and between the reads that wait for
    /// an answer. A canceled transfer stops between frames, never inside one.
    async fn send(
        &mut self,
        bytes: &[u8],
        frame: Frame,
        what: &str,
        cancel: &Cancel,
    ) -> Result<()> {
        // The time the frame takes on the wire, added to each wait for its answer.
        let on_the_wire = self.on_the_wire(bytes.len());
        for resend in 0..=MAX_RESENDS {
            if cancel.is_canceled() {
                return Err(Error::Canceled);
            }
            self.serial.write_all(bytes).await?;
            (self.events)(ModemEvent::Sent { frame, resend });
            match self.reply(frame, on_the_wire, cancel).await? {
                Reply::Accepted => {
                    (self.events)(ModemEvent::Accepted { frame });
                    self.accepted_any = true;
                    // A frame sent more than once can be answered more than once,
                    // and an answer to an earlier copy can still be on its way. Read
                    // as the answer to the next frame, it would put the sender a
                    // frame ahead of the receiver. So the line is drained first.
                    if resend > 0 {
                        self.drain(on_the_wire + DRAIN_QUIET, cancel).await?;
                    }
                    return Ok(());
                }
                // Resend the same bytes. Nothing touches the sequence number or the
                // data, which is the invariant a NAK burst must not break.
                Reply::Again(why) => (self.events)(why),
            }
        }
        // The ROM's habit, and the stake, are a recovery's. A file sent to a
        // receiver a person started has neither.
        let why = match self.receiver {
            Receiver::BootRom | Receiver::RecoveryAgent => {
                " The JH7110 ROM's XMODEM is known to send NAKs aggressively. A transfer that \
                 does not complete is reported rather than retried, because further retries risk \
                 bricking the board."
            }
            Receiver::Spl | Receiver::Command => "",
        };
        Err(Error::Protocol(format!(
            "the receiver did not accept {what} after {MAX_RESENDS} resends.{why} Recent console \
             output:\n{}",
            self.console.tail_text()
        )))
    }

    /// Read the receiver's answer to what was just sent.
    ///
    /// The first answer byte in the stream decides: an `ACK` anywhere after leftover
    /// `C`s accepts the block, and a burst of `NAK`s is one request. Every byte read
    /// goes into the console's transcript. Bytes up to the deciding one are put
    /// behind the cursor, and bytes after it are left for the caller's next wait.
    async fn reply(
        &mut self,
        frame: Frame,
        on_the_wire: std::time::Duration,
        cancel: &Cancel,
    ) -> Result<Reply> {
        let mut buf = [0u8; 64];
        let mut quiet = 0u32;
        let deadline = crate::transport::READ_DEADLINE + on_the_wire;
        for _ in 0..NOISE_READS {
            if cancel.is_canceled() {
                return Err(Error::Canceled);
            }
            let n = match self.serial.read_within(&mut buf, deadline).await {
                Ok(n) => n,
                // The receiver said nothing in a read's time. In XMODEM that is a
                // resend trigger, bounded by the caller's resend cap. An `EOT` waits
                // longer, because a receiver can take a read's time to answer one.
                Err(Error::Timeout { .. }) => {
                    quiet += 1;
                    if quiet >= frame.quiet_reads() {
                        return Ok(Reply::Again(ModemEvent::Silence { frame }));
                    }
                    continue;
                }
                Err(other) => return Err(other),
            };
            let chunk = &buf[..n];
            let accepted_any = self.accepted_any;
            // A `C` asks for a block again once one has been accepted. It never asks
            // for an `EOT` again: a receiver that has taken the file and moved on
            // prints text, and a StarFive agent's banner holds capital `C`s.
            let asks = |byte: u8| {
                byte == xmodem::NAK
                    || (byte == xmodem::CRC_REQUEST && accepted_any && frame != Frame::Eot)
            };
            for (i, &byte) in chunk.iter().enumerate() {
                let decided = match byte {
                    xmodem::ACK => Some(Reply::Accepted),
                    // A burst read together asks once. The ones after the first are
                    // counted for the event and otherwise passed over.
                    _ if asks(byte) => Some(Reply::Again(ModemEvent::Asked {
                        frame,
                        requests: chunk[i..].iter().filter(|&&b| asks(b)).count(),
                    })),
                    xmodem::CRC_REQUEST => None,
                    xmodem::CAN => {
                        (self.events)(ModemEvent::Canceled { frame });
                        self.console.push(chunk);
                        return Err(Error::Protocol(format!(
                            "the receiver canceled the transfer (CAN). Recent console output:\n{}",
                            self.console.tail_text()
                        )));
                    }
                    _ if self.receiver.types() => {
                        self.console.push(chunk);
                        return Err(typed_into_agent(self.console));
                    }
                    // Noise to a receiver that reads only blocks.
                    _ => None,
                };
                if let Some(reply) = decided {
                    self.console.push(&chunk[..=i]);
                    self.console.skip_to_end();
                    self.console.push(&chunk[i + 1..]);
                    return Ok(reply);
                }
            }
            self.console.push(chunk);
        }
        Ok(Reply::Again(ModemEvent::Noise { frame }))
    }

    /// How long `len` bytes take on the wire, at the line's rate, or no time where
    /// the transport cannot say. Ten bits a byte: a start bit, eight data bits and a
    /// stop bit.
    fn on_the_wire(&self, len: usize) -> std::time::Duration {
        match self.serial.baud() {
            Some(baud) if baud > 0 => {
                std::time::Duration::from_micros(len as u64 * 10 * 1_000_000 / u64::from(baud))
            }
            _ => std::time::Duration::ZERO,
        }
    }

    /// Read until the line has been quiet for `quiet`, putting what arrives behind
    /// the console's cursor.
    ///
    /// What it reads is stale: a request to begin, or an answer to a copy of a frame
    /// already accepted. Against a receiver that reads typing, a byte that is no
    /// answer means it is not receiving, and the sender stops, as it does after a
    /// block.
    ///
    /// `cancel` is checked before each read, so a noisy line does not hold a canceled
    /// transfer for its whole run of reads. A cancel ends the drain and not the
    /// transfer. The frame before it was accepted, and the next frame's own check
    /// stops the transfer, while a frame that was the last leaves it finished.
    async fn drain(&mut self, quiet: std::time::Duration, cancel: &Cancel) -> Result<()> {
        let mut buf = [0u8; 64];
        for _ in 0..DRAIN_READS {
            if cancel.is_canceled() {
                return Ok(());
            }
            let n = match self.serial.read_within(&mut buf, quiet).await {
                Ok(n) => n,
                Err(Error::Timeout { .. }) => return Ok(()),
                Err(other) => return Err(other),
            };
            let chunk = &buf[..n];
            self.console.push(chunk);
            self.console.skip_to_end();
            let answers = [xmodem::ACK, xmodem::NAK, xmodem::CRC_REQUEST];
            if self.receiver.types() && chunk.iter().any(|byte| !answers.contains(byte)) {
                return Err(typed_into_agent(self.console));
            }
        }
        Ok(())
    }

    /// Send `data` as numbered blocks of `size`, from block 1, and then `EOT`.
    ///
    /// [`cancel`](Cancel) is checked between blocks, so a canceled transfer stops at
    /// a block boundary and never inside a block.
    async fn blocks(
        &mut self,
        data: &[u8],
        size: BlockSize,
        progress: ProgressSink<'_>,
        cancel: &Cancel,
    ) -> Result<()> {
        let total_bytes = data.len() as u64;
        progress(Progress::Started { total_bytes });

        // A request to begin can still be arriving: the receiver repeats it until a
        // block comes, and a `NAK` left on the line would be read as a request to
        // send block 1 again.
        self.drain(DRAIN_QUIET, cancel).await?;

        let mut seq: u8 = 1;
        let mut done: u64 = 0;
        for (index, chunk) in (1u64..).zip(data.chunks(size.data_len())) {
            if cancel.is_canceled() {
                return Err(Error::Canceled);
            }
            let frame = Frame::Block {
                index,
                len: chunk.len(),
            };
            let block = xmodem::block_checked(self.check, size, seq, chunk);
            self.send(&block, frame, "a block", cancel).await?;
            seq = seq.wrapping_add(1);
            done += chunk.len() as u64;
            progress(Progress::Advanced {
                done_bytes: done,
                total_bytes,
            });
        }

        self.send(
            &[xmodem::EOT],
            Frame::Eot,
            "the end of the transfer",
            cancel,
        )
        .await?;
        progress(Progress::Finished { done_bytes: done });
        Ok(())
    }

    /// Wait for a YMODEM receiver's `C`, which asks for the next part of a batch.
    ///
    /// It can already be in the console, read with the `ACK` before it.
    async fn batch_request(&mut self, cancel: &Cancel) -> Result<()> {
        let found = console::look_for(
            &mut *self.serial,
            self.console,
            &[Pattern::anywhere(&[xmodem::CRC_REQUEST])],
            BATCH_READS,
            &mut |_| {},
            cancel,
        )
        .await?;
        match found {
            Some(found) => {
                self.console.consume(&found);
                Ok(())
            }
            None => Err(Error::Protocol(format!(
                "the YMODEM receiver stopped asking for the next part of the transfer. Recent \
                 console output:\n{}",
                self.console.tail_text()
            ))),
        }
    }
}

/// Send `data` to an XMODEM receiver that has asked to begin.
///
/// The caller has read the receiver's request and consumed it from `console`.
/// `check` is what the request asked for: [`Check::Crc16`] after a `C`, and
/// [`Check::Sum`] after a `NAK`. The transfer sends 128-byte blocks from block 1
/// and ends with `EOT`. Whatever the receiver printed after accepting the `EOT`
/// goes to `sink` and stays in `console` for the caller's next wait.
// A transfer takes the line and transcript it runs over, what it sends and to
// whom, and the three things a front-end watches it through, which each go
// somewhere different. Bundling the sinks would be a type that exists to satisfy a
// count rather than to name anything.
#[allow(clippy::too_many_arguments)]
pub async fn send_xmodem<S: Serial>(
    serial: &mut S,
    console: &mut Console,
    data: &[u8],
    receiver: Receiver,
    check: Check,
    progress: ProgressSink<'_>,
    events: ModemSink<'_>,
    sink: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    let mut sender = Sender {
        serial,
        console,
        receiver,
        check,
        events,
        accepted_any: false,
    };
    sender
        .blocks(data, BlockSize::Small, progress, cancel)
        .await?;
    sink(sender.console.unread());
    Ok(())
}

/// Send `data` as a one-file YMODEM batch to a receiver that has asked to begin.
///
/// The caller has read the receiver's request and consumed it from `console`. The
/// batch opens with block 0, which carries `name` and the file's length. U-Boot's
/// receiver reads the length and skips the name. The name is cut to fit block 0
/// by [`xmodem::ymodem_name`]. The file follows in 1 KB blocks and an `EOT`, and
/// the empty block 0 ends the batch. Before the file and before the empty block,
/// the receiver asks again with a `C`.
#[allow(clippy::too_many_arguments)]
pub async fn send_ymodem<S: Serial>(
    serial: &mut S,
    console: &mut Console,
    name: &str,
    data: &[u8],
    receiver: Receiver,
    progress: ProgressSink<'_>,
    events: ModemSink<'_>,
    sink: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    let mut sender = Sender {
        serial,
        console,
        receiver,
        check: Check::Crc16,
        events,
        accepted_any: false,
    };

    let header = xmodem::ymodem_header(&xmodem::ymodem_name(name), data.len() as u64);
    sender.drain(DRAIN_QUIET, cancel).await?;
    sender
        .send(&header, Frame::Header, "the file's header block", cancel)
        .await?;
    sender.batch_request(cancel).await?;

    sender
        .blocks(data, BlockSize::Large, progress, cancel)
        .await?;

    sender.batch_request(cancel).await?;
    sender
        .send(
            &xmodem::ymodem_end(),
            Frame::End,
            "the block that ends the batch",
            cancel,
        )
        .await?;
    sink(sender.console.unread());
    Ok(())
}

/// The error for a receiver that answered with text: it is reading a line, not a
/// file, and what was sent last reached it as typing.
fn typed_into_agent(console: &Console) -> Error {
    Error::TypedIntoAgent {
        transcript: console.tail_text(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::testing::{ScriptedSerial, SerialStep};

    const SMALL: BlockSize = BlockSize::Small;

    /// The receiver's side of a clean XMODEM send of `data`: an `ACK` for each block
    /// and for the `EOT`. Each block's sequence number comes from its index by
    /// modular arithmetic, not from the sender's own `wrapping_add`, so the wrap at
    /// 256 is pinned by an independent formula.
    fn acked_blocks(data: &[u8], size: BlockSize) -> Vec<SerialStep> {
        let mut steps = Vec::new();
        for (i, chunk) in data.chunks(size.data_len()).enumerate() {
            let seq = ((i + 1) % 256) as u8;
            steps.push(SerialStep::ExpectTx(xmodem::block(size, seq, chunk)));
            steps.push(SerialStep::Rx(vec![xmodem::ACK]));
        }
        steps.push(SerialStep::ExpectTx(vec![xmodem::EOT]));
        steps.push(SerialStep::Rx(vec![xmodem::ACK]));
        steps
    }

    /// Drive `send_xmodem` alone against `steps`.
    fn run_xmodem(data: &[u8], receiver: Receiver, steps: Vec<SerialStep>) -> Result<Console> {
        let mut serial = ScriptedSerial::new(steps);
        let mut console = Console::new();
        pollster::block_on(send_xmodem(
            &mut serial,
            &mut console,
            data,
            receiver,
            Check::Crc16,
            &mut |_| {},
            &mut |_| {},
            &mut |_| {},
            &Cancel::new(),
        ))?;
        serial.assert_drained();
        Ok(console)
    }

    /// A multi-block send, on the wire: a block per 128 bytes numbered from 1, then
    /// `EOT`. The scripted serial asserts every byte, so a block built wrong fails
    /// here.
    #[test]
    fn a_send_frames_the_blocks_and_the_eot() {
        let data: Vec<u8> = (0..300u32).map(|i| (i * 5 + 1) as u8).collect();
        run_xmodem(&data, Receiver::RecoveryAgent, acked_blocks(&data, SMALL))
            .expect("a clean send follows the script");
    }

    /// An end-to-end send that crosses the block-255 wrap. It sends 257 blocks, so
    /// the sender's own counter produces 1..255, 0, 1, checked against an
    /// expectation that numbers blocks by index.
    #[test]
    fn a_send_crosses_the_block_255_wrap() {
        let data = vec![0xa9u8; 257 * 128];
        run_xmodem(&data, Receiver::BootRom, acked_blocks(&data, SMALL))
            .expect("the wrap was crossed cleanly");
    }

    /// The NAK tolerance. The receiver answers block 1 with a burst of NAKs in one
    /// read. The sender resends the identical block 1 exactly once, as the single
    /// second `ExpectTx(block 1)` asserts, and moves on only on the ACK.
    #[test]
    fn a_nak_burst_resends_the_same_block_once_and_does_not_advance() {
        let data: Vec<u8> = (0..200u32).map(|i| i as u8).collect();
        let steps = vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data[..128])),
            SerialStep::Rx(vec![xmodem::NAK, xmodem::NAK, xmodem::NAK]),
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data[..128])),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(xmodem::block(SMALL, 2, &data[128..])),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(vec![xmodem::ACK]),
        ];
        run_xmodem(&data, Receiver::BootRom, steps)
            .expect("a NAK burst is tolerated, not doubled or advanced past");
    }

    /// Drive `send_xmodem` alone against `steps`, and return the events it
    /// reported.
    fn events_of(data: &[u8], steps: Vec<SerialStep>) -> (Result<()>, Vec<ModemEvent>) {
        let mut serial = ScriptedSerial::new(steps);
        let mut console = Console::new();
        let mut events = Vec::new();
        let result = pollster::block_on(send_xmodem(
            &mut serial,
            &mut console,
            data,
            Receiver::BootRom,
            Check::Crc16,
            &mut |_| {},
            &mut |event| events.push(event),
            &mut |_| {},
            &Cancel::new(),
        ));
        (result, events)
    }

    fn block(index: u64, len: usize) -> Frame {
        Frame::Block { index, len }
    }

    /// A clean send reports each frame going out and being accepted, in order,
    /// and nothing else.
    #[test]
    fn a_clean_send_reports_each_frame_sent_and_accepted() {
        let data = vec![0x11u8; 200];
        let (result, events) = events_of(&data, acked_blocks(&data, SMALL));
        result.expect("a clean send");
        assert_eq!(
            events,
            vec![
                ModemEvent::Sent {
                    frame: block(1, 128),
                    resend: 0
                },
                ModemEvent::Accepted {
                    frame: block(1, 128)
                },
                ModemEvent::Sent {
                    frame: block(2, 72),
                    resend: 0
                },
                ModemEvent::Accepted {
                    frame: block(2, 72)
                },
                ModemEvent::Sent {
                    frame: Frame::Eot,
                    resend: 0
                },
                ModemEvent::Accepted { frame: Frame::Eot },
            ]
        );
    }

    /// **A NAK burst is one event, not a run of resends.** Three NAKs read
    /// together ask once: one event carries the count and the block the sender
    /// holds at, and one resend follows it.
    #[test]
    fn a_nak_burst_is_one_held_event_and_one_resend() {
        let data = vec![0x22u8; 128];
        let steps = vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data)),
            SerialStep::Rx(vec![xmodem::NAK, xmodem::NAK, xmodem::NAK]),
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data)),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(vec![xmodem::ACK]),
        ];
        let (result, events) = events_of(&data, steps);
        result.expect("the burst is tolerated");
        assert_eq!(
            &events[..4],
            &[
                ModemEvent::Sent {
                    frame: block(1, 128),
                    resend: 0
                },
                ModemEvent::Asked {
                    frame: block(1, 128),
                    requests: 3
                },
                ModemEvent::Sent {
                    frame: block(1, 128),
                    resend: 1
                },
                ModemEvent::Accepted {
                    frame: block(1, 128)
                },
            ]
        );
        assert_eq!(
            events[1].to_string(),
            "block 1 (128 bytes) asked for again by 3 requests read together"
        );
    }

    /// Silence and a `CAN` each say what they are.
    #[test]
    fn silence_and_a_cancel_are_reported_as_themselves() {
        let data = vec![0x33u8; 10];
        let steps = vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data)),
            SerialStep::Timeout,
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data)),
            SerialStep::Rx(vec![xmodem::CAN]),
        ];
        let (result, events) = events_of(&data, steps);
        assert!(result.is_err(), "a CAN ends the transfer");
        assert_eq!(
            events,
            vec![
                ModemEvent::Sent {
                    frame: block(1, 10),
                    resend: 0
                },
                ModemEvent::Silence {
                    frame: block(1, 10)
                },
                ModemEvent::Sent {
                    frame: block(1, 10),
                    resend: 1
                },
                ModemEvent::Canceled {
                    frame: block(1, 10)
                },
            ]
        );
    }

    /// **An `EOT` is not sent twice to a receiver that is slow to answer it.**
    /// lrzsz's `rx` answers an `EOT` a second after it arrives, which is one read.
    /// The script holds one `EOT`, so a sender that sent another after the first
    /// quiet read would fail it.
    #[test]
    fn an_eot_waits_for_a_receiver_that_takes_a_read_to_answer() {
        let data = vec![0x44u8; 10];
        let steps = vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data)),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Rx(vec![xmodem::ACK]),
        ];
        let (result, events) = events_of(&data, steps);
        result.expect("the answer came inside the wait");
        assert_eq!(
            &events[2..],
            &[
                ModemEvent::Sent {
                    frame: Frame::Eot,
                    resend: 0
                },
                ModemEvent::Accepted { frame: Frame::Eot },
            ]
        );
    }

    /// An `EOT` nothing answers does go out again, once its reads have passed, and
    /// the event says how long it waited.
    #[test]
    fn an_unanswered_eot_goes_again_after_its_quiet_reads() {
        let data = vec![0x45u8; 10];
        let mut steps = vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data)),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
        ];
        steps.extend((0..EOT_QUIET_READS).map(|_| SerialStep::Timeout));
        steps.push(SerialStep::ExpectTx(vec![xmodem::EOT]));
        steps.push(SerialStep::Rx(vec![xmodem::ACK]));
        let (result, events) = events_of(&data, steps);
        result.expect("the second EOT was answered");
        assert_eq!(
            &events[2..],
            &[
                ModemEvent::Sent {
                    frame: Frame::Eot,
                    resend: 0
                },
                ModemEvent::Silence { frame: Frame::Eot },
                ModemEvent::Sent {
                    frame: Frame::Eot,
                    resend: 1
                },
                ModemEvent::Accepted { frame: Frame::Eot },
            ]
        );
        assert_eq!(
            events[3].to_string(),
            "no answer to the end of the file (EOT) within 3 reads"
        );
    }

    /// A `NAK` asks for the `EOT` again at once, with no wait. lrzsz's `rx` answers
    /// that way after two `EOT`s inside a second, and accepts the next.
    #[test]
    fn a_nak_asks_for_the_eot_again_at_once() {
        let data = vec![0x46u8; 10];
        let steps = vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data)),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(vec![xmodem::NAK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Timeout,
            SerialStep::Rx(vec![xmodem::ACK]),
        ];
        run_xmodem(&data, Receiver::Command, steps).expect("the second EOT was accepted");
    }

    /// A cancel after the last frame was accepted finds the file sent. The drain
    /// that follows an `EOT` sent twice stops reading, and the transfer is done
    /// rather than reported canceled.
    #[test]
    fn a_cancel_after_the_eot_is_accepted_leaves_the_transfer_finished() {
        let data = vec![0x46u8; 10];
        let cancel = Cancel::new();
        let mut serial = ScriptedSerial::new(vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data)),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(vec![xmodem::NAK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Timeout,
            SerialStep::Rx(vec![xmodem::ACK]),
        ]);
        let mut console = Console::new();
        pollster::block_on(send_xmodem(
            &mut serial,
            &mut console,
            &data,
            Receiver::Command,
            Check::Crc16,
            &mut |_| {},
            &mut |event| {
                if matches!(event, ModemEvent::Accepted { frame: Frame::Eot }) {
                    cancel.cancel();
                }
            },
            &mut |_| {},
            &cancel,
        ))
        .expect("the receiver has the whole file");
        serial.assert_drained();
    }

    /// Leftover `C`s from the request to begin arrive while the sender waits for
    /// the first block's ACK. They mean nothing, and the ACK in the same read
    /// accepts the block. This holds for the strict agent too: a `C` is an answer.
    #[test]
    fn leftover_cs_before_the_first_ack_are_ignored() {
        let data = vec![0x7eu8; 64];
        let steps = vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data)),
            SerialStep::Rx(vec![xmodem::CRC_REQUEST, xmodem::CRC_REQUEST, xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(vec![xmodem::ACK]),
        ];
        run_xmodem(&data, Receiver::RecoveryAgent, steps)
            .expect("leftover Cs do not derail the send");
    }

    /// After a block has been accepted, a `C` asks for the next block again. U-Boot's
    /// receiver answers a damaged block that way in CRC mode, and a sender that took
    /// the `C` for noise would wait out a read's time before resending.
    #[test]
    fn a_c_after_the_first_accepted_block_asks_for_the_block_again() {
        let data = vec![0x42u8; 200];
        let steps = vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data[..128])),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(xmodem::block(SMALL, 2, &data[128..])),
            SerialStep::Rx(vec![xmodem::CRC_REQUEST]),
            SerialStep::ExpectTx(xmodem::block(SMALL, 2, &data[128..])),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(vec![xmodem::ACK]),
        ];
        run_xmodem(&data, Receiver::BootRom, steps).expect("the block was sent again");
    }

    /// The ROM prints its banner between bursts of `C`, and the banner can arrive
    /// while the first block is on its way. To a tolerant receiver it is noise.
    #[test]
    fn a_tolerant_receiver_can_print_before_it_answers() {
        let data = vec![0x11u8; 20];
        let steps = vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data)),
            SerialStep::Rx(b"(C)StarFive\r\n".to_vec()),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(vec![xmodem::ACK]),
        ];
        run_xmodem(&data, Receiver::BootRom, steps).expect("the banner is noise here");
    }

    /// **The echo guard.** The recovery agent answers a block with text: its own
    /// menu, or the echo of the block it read as typing. The sender stops at once
    /// and sends nothing more. The script holds no step after the text, so a sender
    /// that sent another block would run off its end and panic.
    #[test]
    fn a_strict_receiver_that_answers_with_text_stops_the_send_at_once() {
        let data = vec![0x34u8; 300];
        let echo = xmodem::block(SMALL, 1, &data[..128]);
        let steps = vec![
            SerialStep::ExpectTx(echo.clone()),
            // The agent echoes the block back, byte for byte. It begins with SOH.
            SerialStep::Rx(echo[..64].to_vec()),
        ];
        let error =
            run_xmodem(&data, Receiver::RecoveryAgent, steps).expect_err("the agent is typing");
        assert!(matches!(&error, Error::TypedIntoAgent { .. }), "{error:?}");
        assert!(error.to_string().contains("reading input"), "{error}");
        assert!(
            error
                .hint()
                .is_some_and(|hint| hint.contains("power the board off now")),
            "what the last block typed can reach the fuse menu"
        );
    }

    /// A late `ACK` for a block's first copy is not taken as the answer to the next
    /// block. Block 1 goes out, the line stays quiet past its deadline, block 1 goes
    /// out again, and the receiver answers the first copy. It then answers the
    /// second copy as well, and the sender drains that answer before block 2 goes
    /// out. Without the drain, block 2 would be taken as accepted before it was
    /// sent, and the file would end a block short.
    #[test]
    fn a_late_answer_to_an_earlier_copy_is_drained_before_the_next_block() {
        let data = vec![0x5au8; 256];
        let steps = vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data[..128])),
            SerialStep::Timeout,
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data[..128])),
            SerialStep::Rx(vec![xmodem::ACK]),
            // The receiver answers the second copy too.
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(xmodem::block(SMALL, 2, &data[128..])),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(vec![xmodem::ACK]),
        ];
        run_xmodem(&data, Receiver::BootRom, steps).expect("no block is skipped");
    }

    /// A `C` after the `EOT` is not a request for it again. A ROM that took the file
    /// and lost its `ACK` has gone on to the agent, whose banner holds capital
    /// `C`s, and an `EOT` sent in answer to each would be typed into the agent.
    #[test]
    fn a_c_after_the_eot_does_not_ask_for_it_again() {
        let data = vec![0x11u8; 100];
        let mut steps = vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data)),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(b"(C)StarFive CCC".to_vec()),
            SerialStep::Rx(vec![xmodem::ACK]),
        ];
        steps.truncate(5);
        run_xmodem(&data, Receiver::BootRom, steps)
            .expect("the banner is noise, and the late ACK ends the transfer");
    }

    /// A canceled transfer stops before the next resend, however many a silent
    /// receiver would still be owed.
    #[test]
    fn a_cancel_stops_a_send_that_is_resending() {
        let data = vec![0x77u8; 64];
        let cancel = Cancel::new();
        let mut serial = ScriptedSerial::new(vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data)),
            SerialStep::Timeout,
        ]);
        let mut console = Console::new();
        let error = pollster::block_on(send_xmodem(
            &mut serial,
            &mut console,
            &data,
            Receiver::BootRom,
            Check::Crc16,
            &mut |_| {},
            &mut |event| {
                if matches!(event, ModemEvent::Silence { .. }) {
                    cancel.cancel();
                }
            },
            &mut |_| {},
            &cancel,
        ))
        .expect_err("canceled");
        assert!(matches!(error, Error::Canceled), "{error:?}");
        serial.assert_drained();
    }

    /// A cancel reaches a drain of a noisy line at its next read, rather than after
    /// every read the drain allows, and the check before the first block stops the
    /// transfer.
    #[test]
    fn a_cancel_stops_a_drain_of_a_noisy_line() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};

        /// A receiver that asks to begin forever, and is canceled on its second.
        struct Noisy {
            reads: Arc<AtomicU32>,
            cancel: Cancel,
        }
        impl crate::transport::testing::FarEnd for Noisy {
            fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
                if self.reads.fetch_add(1, Ordering::SeqCst) == 1 {
                    self.cancel.cancel();
                }
                buf[0] = xmodem::NAK;
                Ok(1)
            }
            fn write(&mut self, _: &[u8]) {}
        }

        let cancel = Cancel::new();
        let reads = Arc::new(AtomicU32::new(0));
        let mut serial = ScriptedSerial::far_end(Noisy {
            reads: Arc::clone(&reads),
            cancel: cancel.clone(),
        });
        let mut console = Console::new();
        let error = pollster::block_on(send_xmodem(
            &mut serial,
            &mut console,
            &[0x77u8; 64],
            Receiver::BootRom,
            Check::Crc16,
            &mut |_| {},
            &mut |_| {},
            &mut |_| {},
            &cancel,
        ))
        .expect_err("canceled");
        assert!(matches!(error, Error::Canceled), "{error:?}");
        assert_eq!(reads.load(Ordering::SeqCst), 2, "no read after the cancel");
    }

    /// The text the agent prints after accepting the `EOT` is the start of its
    /// write. It follows the ACK in the same read, it is not an answer, and it stays
    /// in the console for the next wait rather than stopping the send.
    #[test]
    fn text_after_the_eot_ack_is_left_for_the_next_wait() {
        let data = vec![0x55u8; 10];
        let mut tail = vec![xmodem::ACK];
        tail.extend_from_slice(b"updata first section\r\n");
        let steps = vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data)),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(tail),
        ];
        let console = run_xmodem(&data, Receiver::RecoveryAgent, steps).expect("a clean send");
        assert!(
            console
                .find(&[Pattern::anywhere(b"updata first section")])
                .is_some(),
            "the agent's text is after the cursor"
        );
        assert!(
            console.find(&[Pattern::anywhere(&[xmodem::ACK])]).is_none(),
            "and the answers are behind it"
        );
    }

    /// A receiver that never accepts a block is given up on after the resend cap,
    /// rather than retried forever.
    #[test]
    fn a_receiver_that_never_accepts_is_given_up_on() {
        let data = vec![0u8; 16];
        let frame = xmodem::block(SMALL, 1, &data);
        let mut steps = Vec::new();
        for _ in 0..=MAX_RESENDS {
            steps.push(SerialStep::ExpectTx(frame.clone()));
            steps.push(SerialStep::Rx(vec![xmodem::NAK]));
        }
        let error = run_xmodem(&data, Receiver::BootRom, steps).expect_err("never accepted");
        assert!(matches!(error, Error::Protocol(_)), "{error:?}");
    }

    /// The error for a file nobody accepted speaks of the JH7110 ROM and of a
    /// bricked board only to a recovery. A file sent to a receiver a person
    /// started is told what happened, and no more.
    #[test]
    fn the_resend_cap_names_the_rom_only_to_a_recovery() {
        let data = vec![0u8; 16];
        let frame = xmodem::block(SMALL, 1, &data);
        let refused = |receiver| {
            let mut steps = Vec::new();
            for _ in 0..=MAX_RESENDS {
                steps.push(SerialStep::ExpectTx(frame.clone()));
                steps.push(SerialStep::Rx(vec![xmodem::NAK]));
            }
            run_xmodem(&data, receiver, steps)
                .expect_err("never accepted")
                .to_string()
        };
        let rom = refused(Receiver::BootRom);
        assert!(rom.contains("JH7110") && rom.contains("bricking"), "{rom}");
        let typed = refused(Receiver::Command);
        assert!(
            typed.contains("after 20 resends. Recent console"),
            "{typed}"
        );
        assert!(!typed.contains("JH7110"), "{typed}");
    }

    /// A `CAN` ends the transfer at once.
    #[test]
    fn a_can_ends_the_transfer() {
        let data = vec![0u8; 16];
        let steps = vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data)),
            SerialStep::Rx(vec![xmodem::CAN, xmodem::CAN]),
        ];
        let error = run_xmodem(&data, Receiver::BootRom, steps).expect_err("canceled");
        assert!(
            matches!(&error, Error::Protocol(m) if m.contains("CAN")),
            "{error:?}"
        );
    }

    /// Cancellation stops the send at a block boundary. The token is set as the
    /// first block's progress is reported. A send that ignored it would try a second
    /// block and run off the end of the script.
    #[test]
    fn a_canceled_send_stops_at_the_next_block_boundary() {
        let data = vec![0x11u8; 300];
        let mut serial = ScriptedSerial::new(vec![
            SerialStep::ExpectTx(xmodem::block(SMALL, 1, &data[..128])),
            SerialStep::Rx(vec![xmodem::ACK]),
        ]);
        let cancel = Cancel::new();
        let mut console = Console::new();
        let error = pollster::block_on(send_xmodem(
            &mut serial,
            &mut console,
            &data,
            Receiver::BootRom,
            Check::Crc16,
            &mut |event| {
                if let Progress::Advanced { .. } = event {
                    cancel.cancel();
                }
            },
            &mut |_| {},
            &mut |_| {},
            &cancel,
        ))
        .expect_err("the send was canceled after the first block");
        assert!(matches!(error, Error::Canceled), "{error:?}");
    }

    /// A whole YMODEM batch against U-Boot's receiver, as its code runs it:
    ///
    /// - The header block 0 is answered with an `ACK` and, two seconds later, a `C`.
    /// - The file goes in 1 KB blocks, the last one padded.
    /// - The `EOT` is answered `ACK`, `ACK`, `C`: U-Boot acknowledges it twice and
    ///   asks for the next header.
    /// - The empty block 0 ends the batch, and is answered with an `ACK`.
    ///
    /// The SPL's own text after the last `ACK` goes to the sink.
    #[test]
    fn a_ymodem_batch_follows_u_boots_receiver() {
        let data: Vec<u8> = (0..1500u32).map(|i| (i * 11) as u8).collect();
        let large = BlockSize::Large;
        let mut last = vec![xmodem::ACK];
        last.extend_from_slice(b"Loaded 1500 bytes\r\n");
        let steps = vec![
            SerialStep::ExpectTx(xmodem::ymodem_header("u-boot.itb", 1500)),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Rx(vec![xmodem::CRC_REQUEST]),
            SerialStep::ExpectTx(xmodem::block(large, 1, &data[..1024])),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(xmodem::block(large, 2, &data[1024..])),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(vec![xmodem::ACK, xmodem::ACK, xmodem::CRC_REQUEST]),
            SerialStep::ExpectTx(xmodem::ymodem_end()),
            SerialStep::Rx(last),
        ];
        let mut serial = ScriptedSerial::new(steps);
        let mut console = Console::new();
        let mut said = Vec::new();
        pollster::block_on(send_ymodem(
            &mut serial,
            &mut console,
            "u-boot.itb",
            &data,
            Receiver::Spl,
            &mut |_| {},
            &mut |_| {},
            &mut |bytes| said.extend_from_slice(bytes),
            &Cancel::new(),
        ))
        .expect("the batch follows the script");
        serial.assert_drained();
        assert_eq!(said, b"Loaded 1500 bytes\r\n");
    }

    /// Drive `send_ymodem` of `data` as `name` against `steps`.
    fn run_ymodem(name: &str, data: &[u8], steps: Vec<SerialStep>) -> Result<()> {
        let mut serial = ScriptedSerial::new(steps);
        let mut console = Console::new();
        pollster::block_on(send_ymodem(
            &mut serial,
            &mut console,
            name,
            data,
            Receiver::Command,
            &mut |_| {},
            &mut |_| {},
            &mut |_| {},
            &Cancel::new(),
        ))?;
        serial.assert_drained();
        Ok(())
    }

    /// **A `C` before the header's `ACK` is not the request for the file.** An old
    /// U-Boot answers block 0 with `C` and then `ACK`. **\[COMMUNITY\]** The `C`
    /// comes before anything is accepted, so it is passed over, and the file waits
    /// for the `C` the receiver sends next. A sender that took the first for the
    /// request would send block 1 with no wait, which the script's reads forbid.
    #[test]
    fn a_c_before_the_headers_ack_is_not_the_request_for_the_file() {
        let data = vec![0x5au8; 100];
        let large = BlockSize::Large;
        let steps = vec![
            SerialStep::ExpectTx(xmodem::ymodem_header("env.bin", 100)),
            SerialStep::Rx(vec![xmodem::CRC_REQUEST, xmodem::ACK]),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Rx(vec![xmodem::CRC_REQUEST]),
            SerialStep::ExpectTx(xmodem::block(large, 1, &data)),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(vec![xmodem::ACK, xmodem::CRC_REQUEST]),
            SerialStep::ExpectTx(xmodem::ymodem_end()),
            SerialStep::Rx(vec![xmodem::ACK]),
        ];
        run_ymodem("env.bin", &data, steps).expect("the file waited for its own request");
    }

    /// A YMODEM batch against lrzsz's `rb`, as it was measured: the `EOT` is
    /// answered a second later with `ACK` and `C` together, and one `EOT` is all
    /// that goes out.
    #[test]
    fn a_ymodem_batch_follows_lrzsz() {
        let data = vec![0x6bu8; 100];
        let large = BlockSize::Large;
        let steps = vec![
            SerialStep::ExpectTx(xmodem::ymodem_header("payload.bin", 100)),
            SerialStep::Rx(vec![xmodem::ACK, xmodem::CRC_REQUEST]),
            SerialStep::ExpectTx(xmodem::block(large, 1, &data)),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Timeout,
            SerialStep::Rx(vec![xmodem::ACK, xmodem::CRC_REQUEST]),
            SerialStep::ExpectTx(xmodem::ymodem_end()),
            SerialStep::Rx(vec![xmodem::ACK]),
        ];
        run_ymodem("payload.bin", &data, steps).expect("the batch follows the script");
    }

    /// A receiver that asked to begin with a `NAK` is sent blocks checked by the
    /// original checksum, and a `NAK` after a block asks for it again.
    #[test]
    fn a_receiver_that_asked_with_a_nak_is_sent_summed_blocks() {
        let data = vec![0x42u8; 200];
        let first = xmodem::block_checked(Check::Sum, SMALL, 1, &data[..128]);
        let second = xmodem::block_checked(Check::Sum, SMALL, 2, &data[128..]);
        assert_eq!(first.len(), 132, "one check byte, not two");
        let steps = vec![
            SerialStep::ExpectTx(first),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(second.clone()),
            SerialStep::Rx(vec![xmodem::NAK]),
            SerialStep::ExpectTx(second),
            SerialStep::Rx(vec![xmodem::ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(vec![xmodem::ACK]),
        ];
        let mut serial = ScriptedSerial::new(steps);
        let mut console = Console::new();
        pollster::block_on(send_xmodem(
            &mut serial,
            &mut console,
            &data,
            Receiver::Command,
            Check::Sum,
            &mut |_| {},
            &mut |_| {},
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect("the send follows the script");
        serial.assert_drained();
    }

    /// A YMODEM header carries the name the caller gives it, cut to fit block 0.
    #[test]
    fn a_ymodem_header_carries_the_name_it_was_given() {
        let data = vec![0u8; 10];
        let long = "k".repeat(xmodem::YMODEM_NAME_MAX + 40);
        let steps = vec![
            SerialStep::ExpectTx(xmodem::ymodem_header(
                &"k".repeat(xmodem::YMODEM_NAME_MAX),
                10,
            )),
            SerialStep::Rx(vec![xmodem::CAN]),
        ];
        let mut serial = ScriptedSerial::new(steps);
        let mut console = Console::new();
        let error = pollster::block_on(send_ymodem(
            &mut serial,
            &mut console,
            &long,
            &data,
            Receiver::Command,
            &mut |_| {},
            &mut |_| {},
            &mut |_| {},
            &Cancel::new(),
        ))
        .expect_err("the receiver canceled after the header");
        assert!(matches!(error, Error::Protocol(_)), "{error:?}");
        serial.assert_drained();
    }
}
