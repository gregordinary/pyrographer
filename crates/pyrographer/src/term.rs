//! `term`: a serial line handed to a person, as a terminal program hands it.
//!
//! Core's `terminal::run` is the session. This module is the keyboard and the
//! screen around it. On Unix the person's terminal is switched raw through serial2
//! on `/dev/tty`, so every key goes to the board as it is pressed, and a guard
//! switches it back on every way out, a panic included. serial2 cannot set a
//! Windows console's mode, so on Windows `term` reads a line at a time and Enter
//! sends it.
//!
//! `Ctrl-]` is the escape, as telnet's is. The key after it is a command to
//! pyrographer, not a key for the board. When the port is lost, `term` waits for it
//! to come back, under its stable name where it has one, as tio does.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pyrographer_core::Error;
use pyrographer_core::codec::screen;
use pyrographer_core::codec::wire::{self, Wire};
use pyrographer_core::progress::{Cancel, Progress};
use pyrographer_core::terminal::{self, Done, Event, Protocol, Request, Upload};
use pyrographer_core::transport::{self, DEFAULT_BAUD, SerialTransport, Signal, Wiretap};

use super::{CliError, Run, WireLog, no_more, wire_log_option};

/// The escape key, `Ctrl-]`. The key after it is a command to pyrographer.
const ESCAPE: u8 = 0x1d;

/// What the escape key's commands are, as `Ctrl-]` then `?` prints them.
const KEYS: &str = "Ctrl-] then: q leaves, b sends a break, d toggles DTR, r toggles RTS, s sends \
                    the file --send-xmodem or --send-ymodem names, Ctrl-] sends a Ctrl-], ? shows \
                    this";

/// How long the keyboard thread waits for a key before it looks at whether
/// `term` is ending.
#[cfg(unix)]
const KEY_POLL: Duration = Duration::from_millis(100);

/// What Enter sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Enter {
    Cr,
    Lf,
    CrLf,
}

impl Enter {
    fn bytes(self) -> &'static [u8] {
        match self {
            Enter::Cr => b"\r",
            Enter::Lf => b"\n",
            Enter::CrLf => b"\r\n",
        }
    }
}

/// What `term` reads off the command line.
struct TermArgs {
    port: String,
    baud: u32,
    enter: Enter,
    hex: bool,
    timestamps: bool,
    verbose: bool,
    wire_log: Option<String>,
    /// The file `Ctrl-]` then `s` sends, and how.
    send: Option<(String, Protocol)>,
}

fn parse_term(args: &mut pico_args::Arguments) -> std::result::Result<TermArgs, CliError> {
    let port: String = args
        .value_from_str("--port")
        .map_err(|e| CliError::Usage(format!("term needs --port <path>: {e}")))?;
    let baud: u32 = args
        .opt_value_from_str("--baud")
        .map_err(|e| CliError::Usage(format!("--baud takes a rate, like 115200: {e}")))?
        .unwrap_or(DEFAULT_BAUD);
    let enter = match args
        .opt_value_from_str::<_, String>("--enter")
        .map_err(|e| CliError::Usage(format!("--enter takes cr, lf or crlf: {e}")))?
        .as_deref()
    {
        None | Some("cr") => Enter::Cr,
        Some("lf") => Enter::Lf,
        Some("crlf") => Enter::CrLf,
        Some(other) => {
            return Err(CliError::Usage(format!(
                "--enter takes cr, lf or crlf, not {other}"
            )));
        }
    };
    let hex = args.contains("--hex");
    let timestamps = args.contains("--timestamps");
    let verbose = args.contains("--verbose");
    let wire_log = wire_log_option(args)?;
    let xmodem: Option<String> = args
        .opt_value_from_str("--send-xmodem")
        .map_err(|e| CliError::Usage(format!("--send-xmodem names a file: {e}")))?;
    let ymodem: Option<String> = args
        .opt_value_from_str("--send-ymodem")
        .map_err(|e| CliError::Usage(format!("--send-ymodem names a file: {e}")))?;
    let send = match (xmodem, ymodem) {
        (Some(_), Some(_)) => {
            return Err(CliError::Usage(
                "term takes one of --send-xmodem and --send-ymodem, not both".to_string(),
            ));
        }
        (Some(path), None) => Some((path, Protocol::Xmodem)),
        (None, Some(path)) => Some((path, Protocol::Ymodem)),
        (None, None) => None,
    };
    Ok(TermArgs {
        port,
        baud,
        enter,
        hex,
        timestamps,
        verbose,
        wire_log,
        send,
    })
}

/// Open a terminal on a serial port, and hand it to the person at the keyboard
/// until they leave.
///
/// It is ungated, as `uboot --cmd` is, and says so as it starts.
pub(super) fn cmd_term(mut args: pico_args::Arguments) -> Run {
    let term = parse_term(&mut args)?;
    no_more(args)?;

    if !std::io::stdin().is_terminal() {
        return Err(CliError::Usage(
            "term needs a terminal to read keys from, and its input is not one. A script drives \
             a U-Boot prompt with `pyrographer uboot --cmd <line>`"
                .to_string(),
        ));
    }
    if let Some((path, _)) = &term.send
        && let Err(e) = std::fs::metadata(path)
    {
        return Err(Error::Io(format!("cannot read {path}: {e}")).into());
    }

    let line = SerialTransport::open_at(&term.port, term.baud)?;
    // The name the port is opened again by, if it is lost: its stable name, which
    // follows the adapter, where it has one.
    let lasting = transport::stable_name(&term.port).unwrap_or_else(|| term.port.clone());
    let mut log = WireLog::create(term.wire_log.as_deref())?;

    eprintln!(
        "Connected to {} at {} baud. {}",
        term.port, term.baud, LEAVE_HINT
    );
    eprintln!(
        "What you type goes to the board as you type it, Ctrl-C included. This is ungated: \
         U-Boot runs whatever it is sent, saveenv included, with no plan and no confirmation."
    );

    let cancel = Cancel::new();
    let keyboard = Keyboard::start(&cancel)?;
    let outcome = session(&term, line, &lasting, &keyboard, &mut log, &cancel);
    // The terminal is switched back before anything more is printed.
    drop(keyboard);
    log.finish();
    outcome?;
    eprintln!("Left the terminal on {}.", term.port);
    Ok(())
}

/// What to press to leave, as the banner says it.
#[cfg(unix)]
const LEAVE_HINT: &str = "Ctrl-] then q leaves, and Ctrl-] then ? lists the other keys.";

/// What to press to leave, as the banner says it.
#[cfg(not(unix))]
const LEAVE_HINT: &str = "Type a line and press Enter to send it. A line that starts with \
                          Ctrl-] is a command: Ctrl-] q leaves, and Ctrl-] ? lists the others.";

/// Run sessions over the line until the person leaves, opening the port again
/// whenever it is lost.
fn session(
    term: &TermArgs,
    first: SerialTransport,
    lasting: &str,
    keyboard: &Keyboard,
    log: &mut WireLog<std::io::BufWriter<std::fs::File>>,
    cancel: &Cancel,
) -> Run {
    let started = Instant::now();
    let dtr = Cell::new(true);
    let rts = Cell::new(true);
    // Shared with the wait for a lost port, which reads the keyboard too.
    let keys = RefCell::new(Keys::new(term.enter, term.send.clone()));
    let mut queue: VecDeque<Request> = VecDeque::new();
    let mut output = Output::new(term.timestamps);
    let mut progress = Shown::default();

    let mut requests = || {
        if let Some(request) = queue.pop_front() {
            return Some(request);
        }
        while let Ok(key) = keyboard.keys.try_recv() {
            let acts = match key {
                Key::Bytes(bytes) => keys.borrow_mut().bytes(&bytes, dtr.get(), rts.get()),
                Key::Line(line) => keys.borrow_mut().line(&line, dtr.get(), rts.get()),
                Key::End => vec![Act::Quit],
            };
            for act in acts {
                match act {
                    Act::Request(request) => queue.push_back(request),
                    Act::Quit => cancel.cancel(),
                    Act::Say(said) => note(&said),
                }
            }
        }
        queue.pop_front()
    };

    let mut sink = |event: Event<'_>| match event {
        Event::Received(bytes) => {
            if !term.hex {
                let shown = output.text(bytes, started.elapsed());
                write_out(&shown);
            }
        }
        Event::Done(Done::Signal(signal, asserted)) => {
            match signal {
                Signal::Dtr => dtr.set(asserted),
                Signal::Rts => rts.set(asserted),
            }
            note(&format!(
                "{signal} {}",
                if asserted { "raised" } else { "dropped" }
            ));
        }
        Event::Done(Done::Break) => note("sent a break"),
        Event::Done(Done::Rate(baud)) => note(&format!("the line runs at {baud} baud")),
        Event::Done(Done::File {
            name,
            bytes,
            protocol,
        }) => {
            progress.end();
            note(&format!("sent {name}, {bytes} bytes, by {protocol}"));
        }
        Event::Refused(error) => {
            progress.end();
            note(&error.to_string());
        }
        Event::Waiting { name, protocol } => note(&format!(
            "waiting for the receiver to ask for {name} by {protocol}. U-Boot's {} at the prompt \
             starts one",
            match protocol {
                Protocol::Xmodem => "loadx",
                Protocol::Ymodem => "loady",
            }
        )),
        Event::Transfer(step) => {
            if term.verbose {
                progress.end();
                note(&step.to_string());
            }
        }
        Event::Progress(event) => progress.show(event),
    };

    let mut tap = |event: Wire<'_>| {
        log.record(event);
        if term.hex {
            let at = term.timestamps.then(|| started.elapsed());
            write_out(&crlf(wire::render(at, &event).as_bytes()));
        }
    };

    let mut line = first;
    loop {
        let outcome = {
            let mut serial = Wiretap::new(line, &mut tap);
            pollster::block_on(terminal::run(&mut serial, &mut requests, &mut sink, cancel))
        };
        match outcome {
            Ok(()) => return Ok(()),
            Err(error) if terminal::is_lost(&error) => {
                let why = match error {
                    Error::Disconnected => String::new(),
                    other => format!(": {other}"),
                };
                note(&format!(
                    "the port is gone{why}. Waiting for {lasting} to come back. Ctrl-] then q \
                     leaves"
                ));
                let mut last_why = String::new();
                let reopened = SerialTransport::reopen(lasting, term.baud, cancel, &mut |why| {
                    // Keys pressed while the port is gone have nowhere to go. They
                    // are still read in order, because an escape key pressed now
                    // changes what the next one means: left half read, the first
                    // key after the port came back would run a command.
                    while let Ok(key) = keyboard.keys.try_recv() {
                        let leaves = match key {
                            Key::Bytes(bytes) => keys
                                .borrow_mut()
                                .bytes(&bytes, true, true)
                                .iter()
                                .any(|act| matches!(act, Act::Quit)),
                            Key::Line(_) => false,
                            Key::End => true,
                        };
                        if leaves {
                            cancel.cancel();
                        }
                    }
                    // A port that is not there yet is what waiting means. Anything
                    // else, such as a port another program took, is worth saying.
                    if matches!(why, Error::InvalidRequest(_)) {
                        return;
                    }
                    let why = why.to_string();
                    if why != last_why {
                        note(&format!("still waiting: {why}"));
                        last_why = why;
                    }
                });
                match reopened {
                    Ok(back) => {
                        // Opening the port raised both lines, whatever they were.
                        dtr.set(true);
                        rts.set(true);
                        note(&format!("{lasting} is back"));
                        line = back;
                    }
                    Err(Error::Canceled) => return Ok(()),
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Write bytes to the terminal, as they are.
fn write_out(bytes: &[u8]) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(bytes);
    let _ = out.flush();
}

/// Say something to the person, on a line of its own.
///
/// It goes to the standard error, so a standard output kept in a file holds only
/// what the board sent. A raw terminal does not return the carriage at a line feed,
/// so the line ends are written whole.
fn note(said: &str) {
    let mut err = std::io::stderr().lock();
    let _ = write!(err, "\r\n[pyrographer: {said}]\r\n");
    let _ = err.flush();
}

/// Every line feed in `text` written as a carriage return and a line feed.
fn crlf(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 8);
    for &byte in text {
        if byte == b'\n' {
            out.push(b'\r');
        }
        out.push(byte);
    }
    out
}

/// A transfer's progress, shown on one line it rewrites.
#[derive(Default)]
struct Shown {
    /// The last whole percent shown, so the line is rewritten only when it moves.
    percent: Option<u64>,
}

impl Shown {
    fn show(&mut self, event: Progress) {
        let (done, total) = match event {
            Progress::Started { total_bytes } => (0, total_bytes),
            Progress::Advanced {
                done_bytes,
                total_bytes,
            } => (done_bytes, total_bytes),
            Progress::Finished { .. } => return,
        };
        let percent = (done * 100).checked_div(total).unwrap_or(100);
        if self.percent == Some(percent) {
            return;
        }
        self.percent = Some(percent);
        let mut err = std::io::stderr().lock();
        let _ = write!(
            err,
            "\r[pyrographer: sent {done} of {total} bytes, {percent}%]"
        );
        let _ = err.flush();
    }

    /// End the progress line, if one is showing.
    fn end(&mut self) {
        if self.percent.take().is_some() {
            let mut err = std::io::stderr().lock();
            let _ = write!(err, "\r\n");
            let _ = err.flush();
        }
    }
}

/// What the board sent, as it goes to the person's terminal.
///
/// Raw mode turns the terminal's output processing off, so a line feed from the
/// board would move down without returning the carriage. A line feed is written as
/// a carriage return and a line feed, the terminal's own usual output mode. With
/// timestamps on, each line starts with the time its first byte arrived.
struct Output {
    timestamps: bool,
    /// Whether the next byte begins a line.
    line_start: bool,
    /// Whether the byte before was a carriage return.
    after_cr: bool,
}

impl Output {
    fn new(timestamps: bool) -> Self {
        Self {
            timestamps,
            line_start: true,
            after_cr: false,
        }
    }

    /// `bytes` as they go to the terminal. `now` is when they arrived.
    fn text(&mut self, bytes: &[u8], now: Duration) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len() + 16);
        for &byte in bytes {
            if self.timestamps && self.line_start {
                out.extend_from_slice(screen::stamp(Some(now)).as_bytes());
                self.line_start = false;
            }
            if byte == b'\n' && !self.after_cr {
                out.push(b'\r');
            }
            out.push(byte);
            self.after_cr = byte == b'\r';
            self.line_start = byte == b'\n';
        }
        out
    }
}

/// What a person's keys ask for.
#[derive(Debug)]
enum Act {
    /// Something for the session to do.
    Request(Request),
    /// Leave the terminal.
    Quit,
    /// Something to tell the person.
    Say(String),
}

/// The keyboard's side of the escape key: what the keys a person pressed ask for.
struct Keys {
    enter: Enter,
    /// Whether the last key was the escape key.
    escaped: bool,
    /// The file `s` sends, and how.
    send: Option<(String, Protocol)>,
}

impl Keys {
    fn new(enter: Enter, send: Option<(String, Protocol)>) -> Self {
        Self {
            enter,
            escaped: false,
            send,
        }
    }

    /// Keys pressed in a raw terminal. Enter, which a raw terminal reads as a
    /// carriage return, sends what `--enter` names. Keys that go to the board in a
    /// row go as one write.
    fn bytes(&mut self, bytes: &[u8], dtr: bool, rts: bool) -> Vec<Act> {
        let mut acts = Vec::new();
        let mut typed = Vec::new();
        for &byte in bytes {
            if self.escaped {
                self.escaped = false;
                if !typed.is_empty() {
                    acts.push(Act::Request(Request::Send(std::mem::take(&mut typed))));
                }
                acts.push(self.command(byte, dtr, rts));
            } else if byte == ESCAPE {
                self.escaped = true;
            } else if byte == b'\r' {
                typed.extend_from_slice(self.enter.bytes());
            } else {
                typed.push(byte);
            }
        }
        if !typed.is_empty() {
            acts.push(Act::Request(Request::Send(typed)));
        }
        acts
    }

    /// A line typed in a terminal that is not raw. It goes with what `--enter`
    /// names, and a line that starts with the escape key is a command.
    fn line(&mut self, line: &str, dtr: bool, rts: bool) -> Vec<Act> {
        match line.as_bytes() {
            [ESCAPE] => vec![Act::Say(KEYS.to_string())],
            [ESCAPE, key, ..] => vec![self.command(*key, dtr, rts)],
            typed => {
                let mut bytes = typed.to_vec();
                bytes.extend_from_slice(self.enter.bytes());
                vec![Act::Request(Request::Send(bytes))]
            }
        }
    }

    /// The command the key after the escape key names.
    fn command(&self, key: u8, dtr: bool, rts: bool) -> Act {
        match key {
            b'q' | b'Q' | b'.' => Act::Quit,
            b'b' => Act::Request(Request::Break),
            b'd' => Act::Request(Request::Signal(Signal::Dtr, !dtr)),
            b'r' => Act::Request(Request::Signal(Signal::Rts, !rts)),
            b's' => self.upload(),
            ESCAPE => Act::Request(Request::Send(vec![ESCAPE])),
            b'?' | b'h' => Act::Say(KEYS.to_string()),
            _ => Act::Say("Ctrl-] then ? lists the keys".to_string()),
        }
    }

    /// The armed file, read now, so a file rebuilt since `term` started goes as it
    /// is now.
    fn upload(&self) -> Act {
        let Some((path, protocol)) = &self.send else {
            return Act::Say(
                "no file to send. Start term with --send-xmodem <file> or --send-ymodem <file>"
                    .to_string(),
            );
        };
        let name = std::path::Path::new(path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone());
        match std::fs::read(path)
            .map_err(|e| Error::Io(format!("cannot read {path}: {e}")))
            .and_then(|bytes| Upload::new(name, bytes, *protocol))
        {
            Ok(upload) => Act::Request(Request::SendFile(upload)),
            Err(error) => Act::Say(error.to_string()),
        }
    }
}

/// Whether `byte`, after the bytes before it, finishes the keys that leave.
///
/// The keyboard thread watches for them itself, so a person can leave while the
/// session is busy: waiting for a receiver, sending a file, or waiting for a lost
/// port. It reads the escape key the way [`Keys`] does. A Windows terminal sends
/// whole lines, so nothing watches for a key there.
#[cfg(any(unix, test))]
fn leaves(escaped: &mut bool, byte: u8) -> bool {
    if *escaped {
        *escaped = false;
        matches!(byte, b'q' | b'Q' | b'.')
    } else {
        *escaped = byte == ESCAPE;
        false
    }
}

/// What the keyboard thread hands over.
enum Key {
    /// Keys pressed in a raw terminal.
    #[cfg_attr(not(unix), allow(dead_code))]
    Bytes(Vec<u8>),
    /// A line typed in a terminal that is not raw.
    #[cfg_attr(unix, allow(dead_code))]
    Line(String),
    /// The keyboard is gone.
    End,
}

/// The person's keyboard, read on a thread of its own.
///
/// On Unix it switches the terminal raw and back. Dropping it stops the thread
/// and restores the terminal.
struct Keyboard {
    keys: mpsc::Receiver<Key>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    #[cfg(unix)]
    _raw: RawTerminal,
}

#[cfg(unix)]
impl Keyboard {
    fn start(cancel: &Cancel) -> std::result::Result<Self, CliError> {
        let raw = RawTerminal::enter()?;
        let mut tty = raw
            .tty
            .try_clone()
            .map_err(|e| Error::Io(format!("cannot read the terminal: {e}")))?;
        tty.set_read_timeout(KEY_POLL)
            .map_err(|e| Error::Io(format!("cannot read the terminal: {e}")))?;

        let (send, keys) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let cancel = cancel.clone();
        let thread = std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            let mut escaped = false;
            while !stopping.load(Ordering::Relaxed) {
                match tty.read(&mut buf) {
                    Ok(0) => {
                        let _ = send.send(Key::End);
                        break;
                    }
                    Ok(n) => {
                        let bytes = &buf[..n];
                        if bytes.iter().any(|&byte| leaves(&mut escaped, byte)) {
                            cancel.cancel();
                        }
                        if send.send(Key::Bytes(bytes.to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                    Err(_) => {
                        let _ = send.send(Key::End);
                        break;
                    }
                }
            }
        });
        Ok(Self {
            keys,
            stop,
            thread: Some(thread),
            _raw: raw,
        })
    }
}

#[cfg(not(unix))]
impl Keyboard {
    fn start(cancel: &Cancel) -> std::result::Result<Self, CliError> {
        let (send, keys) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = cancel.clone();
        // The thread waits in a read of the console, which nothing can interrupt,
        // so it is left to end with the process rather than joined.
        std::thread::spawn(move || {
            let mut typed = String::new();
            loop {
                typed.clear();
                match std::io::stdin().read_line(&mut typed) {
                    Ok(0) | Err(_) => {
                        let _ = send.send(Key::End);
                        break;
                    }
                    Ok(_) => {
                        let line = typed.trim_end_matches(['\r', '\n']).to_string();
                        // A line is a command only when it starts with the escape
                        // key, which is how `Keys::line` reads it. An escape inside
                        // a line is text for the board.
                        if let [ESCAPE, key, ..] = line.as_bytes()
                            && matches!(key, b'q' | b'Q' | b'.')
                        {
                            cancel.cancel();
                        }
                        if send.send(Key::Line(line)).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok(Self {
            keys,
            stop,
            thread: None,
        })
    }
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The person's terminal, switched raw for as long as this is held.
///
/// Dropping it switches the terminal back to the settings it had. The drop runs
/// on every way out of `term`, a panic included, because the workspace unwinds on
/// a panic. A signal that kills the process is beyond its reach, and `stty sane`
/// restores the terminal then.
#[cfg(unix)]
struct RawTerminal {
    tty: serial2::SerialPort,
    saved: serial2::Settings,
}

#[cfg(unix)]
impl RawTerminal {
    fn enter() -> std::result::Result<Self, CliError> {
        let fail = |e: std::io::Error| Error::Io(format!("cannot switch the terminal raw: {e}"));
        let mut tty = serial2::SerialPort::open("/dev/tty", serial2::KeepSettings).map_err(fail)?;
        let saved = tty.get_configuration().map_err(fail)?;
        let mut raw = saved.clone();
        raw.set_raw();
        tty.set_configuration(&raw).map_err(fail)?;
        Ok(Self { tty, saved })
    }
}

#[cfg(unix)]
impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = self.tty.set_configuration(&self.saved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(acts: &[Act]) -> Vec<Vec<u8>> {
        acts.iter()
            .filter_map(|act| match act {
                Act::Request(Request::Send(bytes)) => Some(bytes.clone()),
                _ => None,
            })
            .collect()
    }

    /// Keys go to the board as typed, in one write, with Enter sent as `--enter`
    /// names it.
    #[test]
    fn keys_go_as_typed_and_enter_as_named() {
        let mut keys = Keys::new(Enter::Cr, None);
        assert_eq!(
            sent(&keys.bytes(b"version\r", true, true)),
            [b"version\r".to_vec()]
        );
        let mut keys = Keys::new(Enter::CrLf, None);
        assert_eq!(sent(&keys.bytes(b"ls\r", true, true)), [b"ls\r\n".to_vec()]);
        let mut keys = Keys::new(Enter::Lf, None);
        assert_eq!(
            sent(&keys.bytes(b"\x03\r", true, true)),
            [b"\x03\n".to_vec()]
        );
    }

    /// The key after the escape key is a command, even when the two arrive in
    /// different reads, and two escape keys send one.
    #[test]
    fn the_key_after_the_escape_key_is_a_command() {
        let mut keys = Keys::new(Enter::Cr, None);
        let acts = keys.bytes(b"ab\x1d", true, true);
        assert_eq!(sent(&acts), [b"ab".to_vec()]);
        let acts = keys.bytes(b"bcd", true, true);
        assert!(matches!(acts[0], Act::Request(Request::Break)));
        assert_eq!(sent(&acts), [b"cd".to_vec()]);

        let acts = keys.bytes(b"\x1d\x1d", true, true);
        assert_eq!(sent(&acts), [vec![ESCAPE]]);
        assert!(matches!(keys.bytes(b"\x1dq", true, true)[0], Act::Quit));
    }

    /// DTR and RTS toggle from what was last set.
    #[test]
    fn the_control_lines_toggle() {
        let mut keys = Keys::new(Enter::Cr, None);
        assert!(matches!(
            keys.bytes(b"\x1dd", true, true)[0],
            Act::Request(Request::Signal(Signal::Dtr, false))
        ));
        assert!(matches!(
            keys.bytes(b"\x1dr", true, false)[0],
            Act::Request(Request::Signal(Signal::Rts, true))
        ));
    }

    /// With no file armed, the send key says how to arm one. With one armed, it
    /// reads the file as it is now.
    #[test]
    fn the_send_key_sends_the_armed_file() {
        let mut keys = Keys::new(Enter::Cr, None);
        let Act::Say(said) = &keys.bytes(b"\x1ds", true, true)[0] else {
            panic!("no file is armed");
        };
        assert!(said.contains("--send-ymodem"));

        let path = std::env::temp_dir().join(format!("pyrographer-term-{}", std::process::id()));
        std::fs::write(&path, b"payload").unwrap();
        let mut keys = Keys::new(
            Enter::Cr,
            Some((path.to_string_lossy().into_owned(), Protocol::Ymodem)),
        );
        let acts = keys.bytes(b"\x1ds", true, true);
        let Act::Request(Request::SendFile(upload)) = &acts[0] else {
            panic!("the file goes: {acts:?}");
        };
        assert_eq!(upload.bytes, b"payload");
        assert_eq!(upload.protocol, Protocol::Ymodem);
        std::fs::remove_file(&path).unwrap();
    }

    /// A typed line goes with the line ending, and a line that starts with the
    /// escape key is a command.
    #[test]
    fn a_typed_line_goes_whole_and_an_escaped_one_is_a_command() {
        let mut keys = Keys::new(Enter::Cr, None);
        assert_eq!(
            sent(&keys.line("printenv", true, true)),
            [b"printenv\r".to_vec()]
        );
        assert!(matches!(keys.line("\x1dq", true, true)[0], Act::Quit));
        assert!(matches!(keys.line("\x1d", true, true)[0], Act::Say(_)));
    }

    /// The keyboard thread sees the keys that leave across reads, and nothing else
    /// leaves.
    #[test]
    fn the_keys_that_leave_are_seen_across_reads() {
        let mut escaped = false;
        assert!(!leaves(&mut escaped, ESCAPE));
        assert!(leaves(&mut escaped, b'q'));
        assert!(!leaves(&mut escaped, b'q'));
        assert!(!leaves(&mut escaped, ESCAPE));
        assert!(
            !leaves(&mut escaped, ESCAPE),
            "a second escape key sends one"
        );
        assert!(!leaves(&mut escaped, b'q'));
    }

    /// A line feed from the board returns the carriage, and a stamp begins each
    /// line when asked for.
    #[test]
    fn a_line_feed_returns_the_carriage_and_stamps_begin_lines() {
        let mut plain = Output::new(false);
        assert_eq!(plain.text(b"a\nb\r\nc", Duration::ZERO), b"a\r\nb\r\nc");

        let mut stamped = Output::new(true);
        let first = stamped.text(b"one\r\ntw", Duration::from_secs(1));
        assert_eq!(first, b"[     1.000] one\r\n[     1.000] tw".to_vec());
        let second = stamped.text(b"o\r\n", Duration::from_secs(2));
        assert_eq!(second, b"o\r\n".to_vec());
        let third = stamped.text(b"three", Duration::from_secs(3));
        assert_eq!(third, b"[     3.000] three".to_vec());
    }
}
