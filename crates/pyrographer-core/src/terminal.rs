//! A person at a serial line: the session behind `pyrographer term` and the
//! window's terminal pane.
//!
//! [`run`] is the read loop, written once for every front-end. It reads what the
//! far end prints and hands it to a sink as it arrives. Between reads it takes the
//! person's [`Request`]s: bytes to send as typed, a control line, a break, a new
//! rate, or a file to send. Every read waits at most [`POLL`], so a keystroke waits
//! behind a quiet line for no longer than that. A line that is printing is read as
//! fast as it prints.
//!
//! # Ungated
//!
//! **Nothing here is planned or confirmed.** A terminal is the same door as
//! `uboot --cmd`, held open for as long as a person keeps it open. The far end
//! receives whatever is typed, `saveenv` included, and each front-end says so where
//! the person types.
//!
//! # How a session ends
//!
//! A person closes it by setting the [`Cancel`] it was given, and that is not an
//! error: [`run`] returns `Ok`. A session also ends when the line fails, and the
//! front-end decides whether to open the port again. A read or a write that fails
//! is the line failing. A request that fails without the line failing is reported
//! as [`Event::Refused`], and the session goes on. A receiver that cancels a
//! transfer, or a port that has no DTR to set, has not lost the line.
//!
//! # Sending a file
//!
//! U-Boot's `loadx` and `loady` are typed by hand, and the file is sent by the
//! senders in [`modem`], to a [`Receiver::Command`]. A sender starts on the
//! receiver's own request, as everywhere in [`modem`]. [`run`] waits for it before
//! the first block goes out:
//!
//! - It is a `C`, which asks for the CRC, or a `NAK`, which asks for the original
//!   checksum.
//! - It is the last byte to have arrived, and it begins a line or follows another
//!   request byte.
//! - Nothing follows it before a short read times out. A `C` that begins a line of
//!   a boot log is followed by the rest of the line.
//!
//! U-Boot's receiver sends one `C` every two seconds and waits for a block in
//! between. **\[DOC\]** The wait allows [`console::DEFAULT_READS`] quiet reads. A
//! YMODEM send to a receiver that asked with a `NAK` is refused, because YMODEM has
//! no checksum mode. While the session waits, and while the file goes out, the
//! person's other requests wait.
//!
//! [`Receiver::Command`]: crate::modem::Receiver::Command

use std::cell::RefCell;
use std::time::Duration;

use crate::codec::console::Console;
use crate::codec::xmodem::{self, Check};
use crate::console;
use crate::modem::{self, ModemEvent, Receiver};
use crate::progress::{Cancel, Progress};
use crate::transport::{Serial, Signal};
use crate::{Error, Result};

/// How long one read waits before the session looks for the person's requests.
///
/// It bounds how long a keystroke waits behind a quiet line. A line that is
/// printing returns each read as soon as bytes arrive. **\[WEAK\]**
pub const POLL: Duration = Duration::from_millis(20);

/// How long a break holds the line. It is the length `tcsendbreak` uses on Linux.
/// **\[WEAK\]**
pub const BREAK_HOLD: Duration = Duration::from_millis(250);

/// The largest file a terminal sends.
///
/// The senders hold a file whole. At 115200 baud, XMODEM takes over an hour and a
/// half to send this much. A larger file is a file picked by mistake. **\[WEAK\]**
pub const SEND_MAX: usize = 64 * 1024 * 1024;

/// How long a read waits to see whether anything follows what looks like a
/// receiver's request.
///
/// A receiver that has asked waits for a block, and U-Boot's waits two seconds.
/// Text that only began with a `C` goes on within a character's time.
const QUIET: Duration = Duration::from_millis(250);

/// The most bytes one read takes from the line.
const READ_CHUNK: usize = 4096;

/// How a file goes to its receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// XMODEM, in 128-byte blocks, as U-Boot's `loadx` receives it.
    Xmodem,
    /// YMODEM, in 1 KB blocks with the file's name and length first, as U-Boot's
    /// `loady` receives it.
    Ymodem,
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Protocol::Xmodem => "XMODEM",
            Protocol::Ymodem => "YMODEM",
        })
    }
}

/// A file to send to a receiver a person started at a prompt.
#[derive(Debug, Clone)]
pub struct Upload {
    /// The file's name. YMODEM carries it to the receiver.
    pub name: String,
    /// The file.
    pub bytes: Vec<u8>,
    /// How it goes.
    pub protocol: Protocol,
    /// Stops this transfer, and leaves the terminal open.
    pub cancel: Cancel,
}

impl Upload {
    /// A file to send, refused when it is larger than [`SEND_MAX`].
    pub fn new(name: impl Into<String>, bytes: Vec<u8>, protocol: Protocol) -> Result<Self> {
        let name = name.into();
        if bytes.len() > SEND_MAX {
            return Err(Error::InvalidRequest(format!(
                "{name} is {} bytes, and a terminal sends at most {} MiB. At 115200 baud, \
                 XMODEM takes over an hour and a half to send that much",
                bytes.len(),
                SEND_MAX / (1024 * 1024)
            )));
        }
        Ok(Self {
            name,
            bytes,
            protocol,
            cancel: Cancel::new(),
        })
    }
}

/// What a person asks a terminal to do.
#[derive(Debug, Clone)]
pub enum Request {
    /// Send these bytes as they are.
    Send(Vec<u8>),
    /// Raise a control line, or drop it.
    Signal(Signal, bool),
    /// Hold the line in break for [`BREAK_HOLD`].
    Break,
    /// Change the line's rate.
    Rate(u32),
    /// Send a file, once its receiver asks for it.
    SendFile(Upload),
}

/// A request that was carried out, as [`Event::Done`] reports it.
///
/// Bytes sent as typed are not reported. The far end's echo says they arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Done {
    /// A control line was set.
    Signal(Signal, bool),
    /// The line was held in break.
    Break,
    /// The line runs at this rate now.
    Rate(u32),
    /// A file was sent, and its receiver accepted the end of it.
    File {
        /// The file's name.
        name: String,
        /// How long it is.
        bytes: u64,
        /// How it went.
        protocol: Protocol,
    },
}

/// What a session reports, as it happens.
#[derive(Debug)]
pub enum Event<'a> {
    /// Bytes the far end sent.
    Received(&'a [u8]),
    /// A request was carried out.
    Done(Done),
    /// A request could not be carried out. The session goes on.
    Refused(Error),
    /// A file waits for its receiver to ask for it.
    Waiting {
        /// The file's name.
        name: &'a str,
        /// How it will go.
        protocol: Protocol,
    },
    /// A step of a file transfer, as the sender reports it.
    Transfer(ModemEvent),
    /// How far a file transfer has come.
    Progress(Progress),
}

/// Where a session reports what happens.
///
/// It is a plain closure, the same idiom as
/// [`ConsoleSink`](crate::console::ConsoleSink).
pub type TerminalSink<'a> = &'a mut dyn FnMut(Event<'_>);

/// Where a session takes the person's requests from.
///
/// It is asked between reads, until it answers `None`. The CLI answers from the
/// keys a person pressed, a window from the buttons, and a test from a list.
pub type Requests<'a> = &'a mut dyn FnMut() -> Option<Request>;

/// Run a terminal session over `serial` until `cancel` is set or the line fails.
///
/// Every byte the far end sends goes to `sink` as it arrives, and every request
/// `requests` hands over is carried out in order. A canceled session returns `Ok`.
/// A failed line returns its error, which is [`Error::Disconnected`] for a port
/// that has gone. Any other failure is a request's, reported to `sink` as
/// [`Event::Refused`], and the session goes on.
pub async fn run<S: Serial>(
    serial: &mut S,
    requests: Requests<'_>,
    sink: TerminalSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    let mut buf = vec![0u8; READ_CHUNK];
    // The last byte the far end sent, which says whether a request byte begins a
    // line.
    let mut last: Option<u8> = None;

    loop {
        while let Some(request) = requests() {
            if cancel.is_canceled() {
                return Ok(());
            }
            carry_out(serial, request, &mut last, sink, cancel).await?;
        }
        if cancel.is_canceled() {
            return Ok(());
        }
        match serial.read_within(&mut buf, POLL).await {
            Ok(n) => {
                last = buf[..n].last().copied().or(last);
                sink(Event::Received(&buf[..n]));
            }
            Err(Error::Timeout { .. }) => {}
            Err(error) => return Err(error),
        }
    }
}

/// Whether an error is the line's own, which ends a session.
///
/// A front-end answers it by opening the port again, as [`run`] leaves to it.
pub fn is_lost(error: &Error) -> bool {
    matches!(error, Error::Disconnected | Error::Transport(_))
}

/// Carry out one request, reporting what came of it.
///
/// It returns an error only for a line that failed. A request that writes to the
/// line fails with the line. A control line, a break or a rate the port refuses
/// is the request's failure, unless the port has gone.
async fn carry_out<S: Serial>(
    serial: &mut S,
    request: Request,
    last: &mut Option<u8>,
    sink: TerminalSink<'_>,
    cancel: &Cancel,
) -> Result<()> {
    let writes = matches!(request, Request::Send(_) | Request::SendFile(_));
    let outcome = match request {
        Request::Send(bytes) if bytes.is_empty() => Ok(None),
        Request::Send(bytes) => serial.write_all(&bytes).await.map(|()| None),
        Request::Signal(signal, asserted) => serial
            .set_signal(signal, asserted)
            .await
            .map(|()| Some(Done::Signal(signal, asserted))),
        Request::Break => serial
            .send_break(BREAK_HOLD)
            .await
            .map(|()| Some(Done::Break)),
        Request::Rate(baud) => serial.set_baud(baud).await.map(|()| Some(Done::Rate(baud))),
        Request::SendFile(upload) => send_file(serial, upload, last, &mut *sink, cancel)
            .await
            .map(Some),
    };
    match outcome {
        Ok(Some(done)) => {
            sink(Event::Done(done));
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(error) if matches!(error, Error::Disconnected) || (writes && is_lost(&error)) => {
            Err(error)
        }
        Err(error) => {
            sink(Event::Refused(error));
            Ok(())
        }
    }
}

/// Wait for the receiver to ask for `upload`, then send it.
async fn send_file<S: Serial>(
    serial: &mut S,
    upload: Upload,
    last: &mut Option<u8>,
    sink: TerminalSink<'_>,
    cancel: &Cancel,
) -> Result<Done> {
    sink(Event::Waiting {
        name: &upload.name,
        protocol: upload.protocol,
    });
    let check = wait_for_request(serial, &upload, last, &mut *sink, cancel).await?;
    if upload.protocol == Protocol::Ymodem && check == Check::Sum {
        return Err(Error::InvalidRequest(
            "the receiver asked with a NAK, for XMODEM's original checksum, and YMODEM has no \
             checksum mode. Send the file by XMODEM, or start a YMODEM receiver, such as U-Boot's \
             loady, and send it again"
                .to_string(),
        ));
    }

    // The three sinks a sender takes all report through the one this session was
    // given. The sender calls them one at a time, so the borrows never overlap.
    let sink = RefCell::new(sink);
    let mut progress = |event: Progress| {
        // Closing the terminal stops a transfer at its next block, as stopping the
        // transfer does.
        if cancel.is_canceled() {
            upload.cancel.cancel();
        }
        (*sink.borrow_mut())(Event::Progress(event));
    };
    let mut events = |event: ModemEvent| (*sink.borrow_mut())(Event::Transfer(event));
    let mut said = |bytes: &[u8]| {
        if let Some(&byte) = bytes.last() {
            *last = Some(byte);
        }
        (*sink.borrow_mut())(Event::Received(bytes));
    };

    let mut console = Console::new();
    match upload.protocol {
        Protocol::Xmodem => {
            modem::send_xmodem(
                serial,
                &mut console,
                &upload.bytes,
                Receiver::Command,
                check,
                &mut progress,
                &mut events,
                &mut said,
                &upload.cancel,
            )
            .await?
        }
        Protocol::Ymodem => {
            modem::send_ymodem(
                serial,
                &mut console,
                &upload.name,
                &upload.bytes,
                Receiver::Command,
                &mut progress,
                &mut events,
                &mut said,
                &upload.cancel,
            )
            .await?
        }
    }

    Ok(Done::File {
        name: xmodem::ymodem_name(&upload.name),
        bytes: upload.bytes.len() as u64,
        protocol: upload.protocol,
    })
}

/// Read until the receiver asks for a file, and say which check it asked for.
///
/// What arrives meanwhile goes to `sink`, as it does between requests.
async fn wait_for_request<S: Serial>(
    serial: &mut S,
    upload: &Upload,
    last: &mut Option<u8>,
    sink: TerminalSink<'_>,
    cancel: &Cancel,
) -> Result<Check> {
    let patience = console::Patience::quiet_for(console::DEFAULT_READS);
    let mut buf = vec![0u8; READ_CHUNK];
    let mut quiet = 0u32;
    let mut received = 0u64;
    let mut asked: Option<Check> = None;

    loop {
        if cancel.is_canceled() || upload.cancel.is_canceled() {
            return Err(Error::Canceled);
        }
        // A request is confirmed by a short read that brings nothing.
        let read = match asked {
            Some(_) => serial.read_within(&mut buf, QUIET).await,
            None => serial.read(&mut buf).await,
        };
        match read {
            Ok(n) => {
                let chunk = &buf[..n];
                asked = request_at_end(*last, chunk);
                if let Some(&byte) = chunk.last() {
                    *last = Some(byte);
                }
                sink(Event::Received(chunk));
                quiet = 0;
                received += n as u64;
            }
            Err(Error::Timeout { .. }) => {
                if let Some(check) = asked {
                    return Ok(check);
                }
                quiet += 1;
            }
            Err(error) => return Err(error),
        }
        if quiet >= patience.silent_reads || received >= patience.max_bytes {
            return Err(Error::Protocol(format!(
                "no receiver asked for {} {}. Type U-Boot's {} at the prompt first, and send the \
                 file once it says it is ready",
                upload.name,
                patience.why_it_ended(received),
                match upload.protocol {
                    Protocol::Xmodem => "loadx",
                    Protocol::Ymodem => "loady",
                },
            )));
        }
    }
}

/// The check a receiver asked for, if `chunk` ends in its request.
///
/// The request is the last byte, and it begins a line or follows another request
/// byte. `before` is the byte that came before `chunk`.
fn request_at_end(before: Option<u8>, chunk: &[u8]) -> Option<Check> {
    let (&end, rest) = chunk.split_last()?;
    let check = Check::requested_by(end)?;
    let previous = rest.last().copied().or(before);
    match previous {
        None => Some(check),
        Some(b'\n' | b'\r') => Some(check),
        Some(byte) if Check::requested_by(byte).is_some() => Some(check),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::xmodem::{ACK, BlockSize, CAN, NAK};
    use crate::transport::testing::{ScriptedSerial, SerialStep};
    use std::collections::VecDeque;

    /// What a session reported, as owned values.
    #[derive(Debug, PartialEq, Eq)]
    enum Seen {
        Received(Vec<u8>),
        Done(Done),
        Refused(String),
        Waiting(String, Protocol),
        Transfer,
        Progress,
    }

    /// Run a session over `steps`. Its requests come in batches, one batch each
    /// time the session asks, and the session reads once after each batch. It is
    /// closed as the last batch is handed over, so there is one batch more than
    /// there are reads between requests.
    fn session(steps: Vec<SerialStep>, batches: Vec<Vec<Request>>) -> (Result<()>, Vec<Seen>) {
        let mut serial = ScriptedSerial::new(steps);
        let cancel = Cancel::new();
        let mut batches: VecDeque<VecDeque<Request>> =
            batches.into_iter().map(VecDeque::from).collect();
        let mut requests = || {
            let batch = batches.front_mut()?;
            if let Some(request) = batch.pop_front() {
                return Some(request);
            }
            batches.pop_front();
            if batches.is_empty() {
                cancel.cancel();
            }
            None
        };
        let mut seen = Vec::new();
        let mut sink = |event: Event<'_>| {
            seen.push(match event {
                Event::Received(bytes) => Seen::Received(bytes.to_vec()),
                Event::Done(done) => Seen::Done(done),
                Event::Refused(error) => Seen::Refused(error.to_string()),
                Event::Waiting { name, protocol } => Seen::Waiting(name.to_string(), protocol),
                Event::Transfer(_) => Seen::Transfer,
                Event::Progress(_) => Seen::Progress,
            })
        };
        let result = pollster::block_on(run(&mut serial, &mut requests, &mut sink, &cancel));
        if result.is_ok() {
            serial.assert_drained();
        }
        (result, seen)
    }

    /// What the far end sent, in order, and nothing else.
    fn received(seen: &[Seen]) -> Vec<u8> {
        seen.iter()
            .filter_map(|seen| match seen {
                Seen::Received(bytes) => Some(bytes.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// The far end's bytes reach the sink as they arrive. Requests are carried out
    /// in order between reads, and closing the session ends it without an error.
    #[test]
    fn bytes_arrive_and_requests_go_out_in_order() {
        let steps = vec![
            SerialStep::Rx(b"=> ".to_vec()),
            SerialStep::ExpectTx(b"version\r".to_vec()),
            SerialStep::Signal(Signal::Dtr, false),
            SerialStep::Break(BREAK_HOLD),
            SerialStep::SetBaud(921_600),
            SerialStep::Timeout,
            SerialStep::Rx(b"version\r\nU-Boot 2026.10\r\n=> ".to_vec()),
        ];
        let batches = vec![
            vec![],
            vec![
                Request::Send(b"version\r".to_vec()),
                Request::Signal(Signal::Dtr, false),
                Request::Break,
                Request::Rate(921_600),
            ],
            vec![],
            vec![],
        ];
        let (result, seen) = session(steps, batches);
        result.expect("a closed session is not an error");
        assert_eq!(received(&seen), b"=> version\r\nU-Boot 2026.10\r\n=> ");
        let done: Vec<&Seen> = seen.iter().filter(|s| matches!(s, Seen::Done(_))).collect();
        assert_eq!(
            done,
            [
                &Seen::Done(Done::Signal(Signal::Dtr, false)),
                &Seen::Done(Done::Break),
                &Seen::Done(Done::Rate(921_600)),
            ]
        );
    }

    /// A line whose port refuses its control lines and its rate, as a
    /// pseudo-terminal does. Everything else goes to the script.
    struct NoLines(ScriptedSerial);

    impl Serial for NoLines {
        async fn read_within(&mut self, buf: &mut [u8], deadline: Duration) -> Result<usize> {
            self.0.read_within(buf, deadline).await
        }
        async fn write_all(&mut self, data: &[u8]) -> Result<()> {
            self.0.write_all(data).await
        }
        async fn set_baud(&mut self, _baud: u32) -> Result<()> {
            Err(Error::Transport(
                "cannot change the line's rate".to_string(),
            ))
        }
        async fn set_signal(&mut self, _signal: Signal, _asserted: bool) -> Result<()> {
            Err(Error::Transport(
                "setting a control line: Inappropriate ioctl for device".to_string(),
            ))
        }
        async fn send_break(&mut self, _hold: Duration) -> Result<()> {
            Err(Error::InvalidRequest(
                "this port cannot set a break".to_string(),
            ))
        }
    }

    /// A port that refuses a control line, a break or a rate has not lost the line.
    /// Each refusal is reported, and the session reads on.
    #[test]
    fn a_refused_control_line_leaves_the_session_open() {
        let mut serial = NoLines(ScriptedSerial::new(vec![SerialStep::Rx(b"=> ".to_vec())]));
        let cancel = Cancel::new();
        let mut batches = VecDeque::from([
            VecDeque::from([
                Request::Signal(Signal::Dtr, false),
                Request::Break,
                Request::Rate(921_600),
            ]),
            VecDeque::new(),
        ]);
        let mut requests = || {
            let batch = batches.front_mut()?;
            if let Some(request) = batch.pop_front() {
                return Some(request);
            }
            batches.pop_front();
            if batches.is_empty() {
                cancel.cancel();
            }
            None
        };
        let mut refused = 0;
        let mut received = Vec::new();
        let mut sink = |event: Event<'_>| match event {
            Event::Refused(_) => refused += 1,
            Event::Received(bytes) => received.extend_from_slice(bytes),
            _ => {}
        };
        pollster::block_on(run(&mut serial, &mut requests, &mut sink, &cancel))
            .expect("the line was never lost");
        assert_eq!(refused, 3);
        assert_eq!(received, b"=> ");
        serial.0.assert_drained();
    }

    /// A line that is lost ends the session with the error, for the front-end to
    /// answer.
    #[test]
    fn a_lost_line_ends_the_session() {
        let (result, seen) = session(
            vec![SerialStep::Rx(b"=> ".to_vec()), SerialStep::Disconnect],
            vec![vec![], vec![], vec![]],
        );
        assert!(matches!(result, Err(Error::Disconnected)), "{result:?}");
        assert_eq!(received(&seen), b"=> ");
    }

    /// An XMODEM receiver started by hand: the session waits for its `C`, sends
    /// the blocks, and shows what it printed after.
    #[test]
    fn a_file_goes_once_its_receiver_asks() {
        let data: Vec<u8> = (0..200u32).map(|i| i as u8).collect();
        let small = BlockSize::Small;
        let mut after = vec![ACK];
        after.extend_from_slice(b"## Total Size      = 0x000000c8 = 200 Bytes\r\n=> ");
        let steps = vec![
            SerialStep::Rx(
                b"## Ready for binary (xmodem) download to 0x40200000 at 115200 bps...\r\nC"
                    .to_vec(),
            ),
            SerialStep::Timeout,
            SerialStep::ExpectTx(xmodem::block(small, 1, &data[..128])),
            SerialStep::Rx(vec![ACK]),
            SerialStep::ExpectTx(xmodem::block(small, 2, &data[128..])),
            SerialStep::Rx(vec![ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(after),
        ];
        let upload = Upload::new("kernel.bin", data, Protocol::Xmodem).unwrap();
        let (result, seen) = session(steps, vec![vec![Request::SendFile(upload)]]);
        result.expect("the session ran");

        assert_eq!(
            seen[0],
            Seen::Waiting("kernel.bin".to_string(), Protocol::Xmodem)
        );
        assert!(seen.contains(&Seen::Done(Done::File {
            name: "kernel.bin".to_string(),
            bytes: 200,
            protocol: Protocol::Xmodem,
        })));
        assert!(seen.contains(&Seen::Transfer));
        assert!(seen.contains(&Seen::Progress));
        assert!(received(&seen).ends_with(b"= 200 Bytes\r\n=> "));
    }

    /// A `C` that begins a line of text is followed by the rest of the line, so it
    /// is not taken for a request. The request that follows is.
    #[test]
    fn a_c_that_begins_text_is_not_a_request() {
        let data = vec![0x55u8; 10];
        let steps = vec![
            SerialStep::Rx(b"\r\nC".to_vec()),
            SerialStep::Rx(b"ore: 51 devices\r\n".to_vec()),
            SerialStep::Rx(b"C".to_vec()),
            SerialStep::Timeout,
            SerialStep::ExpectTx(xmodem::block(BlockSize::Small, 1, &data)),
            SerialStep::Rx(vec![ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(vec![ACK]),
        ];
        let upload = Upload::new("tiny", data, Protocol::Xmodem).unwrap();
        let (result, seen) = session(steps, vec![vec![Request::SendFile(upload)]]);
        result.expect("the session ran");
        assert!(
            seen.iter()
                .any(|s| matches!(s, Seen::Done(Done::File { .. })))
        );
    }

    /// A receiver that asks with a `NAK` is sent the original checksum by XMODEM,
    /// and refused by YMODEM, which has none. The session goes on either way.
    #[test]
    fn a_nak_asks_for_the_checksum_which_ymodem_refuses() {
        let data = vec![0x01u8; 3];
        let steps = vec![
            SerialStep::Rx(vec![NAK]),
            SerialStep::Timeout,
            SerialStep::ExpectTx(xmodem::block_checked(
                Check::Sum,
                BlockSize::Small,
                1,
                &data,
            )),
            SerialStep::Rx(vec![ACK]),
            SerialStep::ExpectTx(vec![xmodem::EOT]),
            SerialStep::Rx(vec![ACK]),
        ];
        let upload = Upload::new("old", data.clone(), Protocol::Xmodem).unwrap();
        let (result, seen) = session(steps, vec![vec![Request::SendFile(upload)]]);
        result.expect("the session ran");
        assert!(
            seen.iter()
                .any(|s| matches!(s, Seen::Done(Done::File { .. })))
        );

        let steps = vec![SerialStep::Rx(vec![NAK]), SerialStep::Timeout];
        let upload = Upload::new("old", data, Protocol::Ymodem).unwrap();
        let (result, seen) = session(steps, vec![vec![Request::SendFile(upload)]]);
        result.expect("a refused send leaves the session open");
        let refused = seen.iter().find_map(|s| match s {
            Seen::Refused(why) => Some(why.clone()),
            _ => None,
        });
        assert!(refused.unwrap().contains("YMODEM has no checksum"));
    }

    /// With no receiver asking, the send is refused once the line has been quiet
    /// for the wait's allowance, and the refusal says what to type.
    #[test]
    fn a_send_with_no_receiver_is_refused_and_says_what_to_type() {
        let steps = vec![SerialStep::Timeout; console::DEFAULT_READS as usize];
        let upload = Upload::new("u-boot.itb", vec![1, 2, 3], Protocol::Ymodem).unwrap();
        let (result, seen) = session(steps, vec![vec![Request::SendFile(upload)]]);
        result.expect("a refused send leaves the session open");
        let refused = seen.iter().find_map(|s| match s {
            Seen::Refused(why) => Some(why.clone()),
            _ => None,
        });
        assert!(refused.unwrap().contains("loady"));
    }

    /// A receiver that cancels the transfer refuses the send, and the session
    /// goes on.
    #[test]
    fn a_receiver_that_cancels_leaves_the_session_open() {
        let data = vec![7u8; 4];
        let steps = vec![
            SerialStep::Rx(b"C".to_vec()),
            SerialStep::Timeout,
            SerialStep::ExpectTx(xmodem::block(BlockSize::Small, 1, &data)),
            SerialStep::Rx(vec![CAN, CAN]),
            SerialStep::Rx(b"=> ".to_vec()),
        ];
        let upload = Upload::new("x", data, Protocol::Xmodem).unwrap();
        let (result, seen) = session(steps, vec![vec![Request::SendFile(upload)], vec![]]);
        result.expect("the session ran");
        assert!(seen.iter().any(|s| matches!(s, Seen::Refused(_))));
        assert!(received(&seen).ends_with(b"=> "));
    }

    /// A request byte counts at the end of what has arrived, at a line start or
    /// after another, and nowhere else.
    #[test]
    fn a_request_is_the_last_byte_at_a_line_start_or_after_another() {
        assert_eq!(request_at_end(None, b"C"), Some(Check::Crc16));
        assert_eq!(request_at_end(Some(b'\n'), b"C"), Some(Check::Crc16));
        assert_eq!(request_at_end(Some(b'C'), b"C"), Some(Check::Crc16));
        assert_eq!(request_at_end(None, b"...bps...\r\nC"), Some(Check::Crc16));
        assert_eq!(request_at_end(None, &[b'\n', NAK]), Some(Check::Sum));
        assert_eq!(request_at_end(Some(b'B'), b"C"), None);
        assert_eq!(request_at_end(None, b"ABC"), None);
        assert_eq!(request_at_end(None, b"C\r\n"), None);
        assert_eq!(request_at_end(None, b""), None);
    }

    /// A file larger than a terminal sends is refused before anything is sent.
    #[test]
    fn a_file_too_large_to_send_is_refused() {
        let refused = Upload::new("disk.img", vec![0; SEND_MAX + 1], Protocol::Xmodem);
        assert!(matches!(refused, Err(Error::InvalidRequest(_))));
    }
}
