//! A terminal in the window: a serial line handed to a person.
//!
//! The session is core's [`terminal::run`], the same loop `pyrographer term` runs.
//! This module is the job around it: a [`TerminalWork`] that runs the session on a
//! task of its own, and a [`TerminalJob`] the frame loop holds to draw what the
//! board said and to hand over what the person asked for. The board's bytes go
//! through [`Screen`], so a boot menu drawn with control sequences reads as its
//! menu, and through the wire log, for the hex view.
//!
//! **It is ungated**, as `uboot --cmd` is. Whatever a person types or sends reaches
//! the board, and the pane says so.
//!
//! When the port is lost, the job opens it again if the build can. Natively it is
//! opened again by its stable name, and the pane says it is waiting. A tab cannot
//! open a port by name, so there the session ends and the person chooses the port
//! again.

use std::collections::VecDeque;
use std::ops::Range;
use std::time::Duration;

use pyrographer_core::Error;
use pyrographer_core::codec::screen::{self, Screen, Span};
use pyrographer_core::codec::wire::{self, Wire};
use pyrographer_core::progress::{Cancel, Progress};
use pyrographer_core::terminal::{self, Done, Event, Protocol, Request, Upload};
use pyrographer_core::transport::{Serial, Signal, Wiretap};

use super::job::{EndOnDrop, Failable, Stoppable};
use crate::platform::{Shared, Wake, lock, share};

/// How many lines of the wire log a terminal keeps.
pub const WIRE_LINES: usize = 20_000;

/// How many of its notes a terminal keeps: what each request came to.
const NOTES: usize = 200;

/// How many of a transfer's steps a terminal keeps.
const STEPS: usize = 200;

/// What Enter sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Enter {
    /// A carriage return, which U-Boot and StarFive's recovery agent read.
    #[default]
    Cr,
    /// A line feed.
    Lf,
    /// A carriage return and a line feed.
    CrLf,
}

impl Enter {
    /// Every choice, in the order a form offers them.
    pub const ALL: [Enter; 3] = [Enter::Cr, Enter::Lf, Enter::CrLf];

    /// The bytes it sends.
    pub fn bytes(self) -> &'static [u8] {
        match self {
            Enter::Cr => b"\r",
            Enter::Lf => b"\n",
            Enter::CrLf => b"\r\n",
        }
    }

    /// What a form calls it.
    pub fn name(self) -> &'static str {
        match self {
            Enter::Cr => "CR",
            Enter::Lf => "LF",
            Enter::CrLf => "CR LF",
        }
    }
}

/// A key a person sends with a button, because an input line cannot type it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedKey {
    /// Enter, as the form says Enter is sent.
    Enter,
    /// Ctrl-C, which stops U-Boot's countdown and closes its boot menu.
    CtrlC,
    /// Escape.
    Escape,
    /// Tab, which completes a command at U-Boot's prompt.
    Tab,
    /// The arrow keys, which move a boot menu's selection.
    Up,
    /// Down arrow.
    Down,
    /// Left arrow.
    Left,
    /// Right arrow.
    Right,
}

impl NamedKey {
    /// Every key, in the order a pane draws them.
    pub const ALL: [NamedKey; 8] = [
        NamedKey::Enter,
        NamedKey::CtrlC,
        NamedKey::Escape,
        NamedKey::Tab,
        NamedKey::Up,
        NamedKey::Down,
        NamedKey::Left,
        NamedKey::Right,
    ];

    /// The bytes it sends. An arrow is the sequence a terminal sends for it, which
    /// U-Boot's boot menu and its command line both read.
    pub fn bytes(self, enter: Enter) -> Vec<u8> {
        match self {
            NamedKey::Enter => enter.bytes().to_vec(),
            NamedKey::CtrlC => vec![0x03],
            NamedKey::Escape => vec![0x1b],
            NamedKey::Tab => vec![b'\t'],
            NamedKey::Up => b"\x1b[A".to_vec(),
            NamedKey::Down => b"\x1b[B".to_vec(),
            NamedKey::Right => b"\x1b[C".to_vec(),
            NamedKey::Left => b"\x1b[D".to_vec(),
        }
    }

    /// What its button says.
    pub fn label(self) -> &'static str {
        match self {
            NamedKey::Enter => "Enter",
            NamedKey::CtrlC => "Ctrl-C",
            NamedKey::Escape => "Esc",
            NamedKey::Tab => "Tab",
            NamedKey::Up => "Up",
            NamedKey::Down => "Down",
            NamedKey::Left => "Left",
            NamedKey::Right => "Right",
        }
    }
}

/// The front-end's clock, in seconds. Core reads none, so a line's time comes from
/// here.
#[cfg(not(target_arch = "wasm32"))]
pub type Clock = Box<dyn Fn() -> f64 + Send>;

/// The front-end's clock, in seconds.
#[cfg(target_arch = "wasm32")]
pub type Clock = Box<dyn Fn() -> f64>;

/// How a lost port is opened again, in a build that can.
///
/// It waits for the port, telling the closure it is given why each try failed, and
/// stops when the [`Cancel`] is set.
#[cfg(not(target_arch = "wasm32"))]
pub type Reopen<S> = Box<dyn FnMut(&Cancel, &mut dyn FnMut(&Error)) -> Result<S, Error> + Send>;

/// How a lost port is opened again, in a build that can.
#[cfg(target_arch = "wasm32")]
pub type Reopen<S> = Box<dyn FnMut(&Cancel, &mut dyn FnMut(&Error)) -> Result<S, Error>>;

/// Where a file being sent has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Behind the requests before it.
    Queued,
    /// Waiting for its receiver to ask for it.
    Waiting,
    /// Going out, and how far it has come.
    Sending(Option<Progress>),
}

/// A file being sent.
#[derive(Debug, Clone)]
pub struct Transfer {
    /// The file's name.
    pub name: String,
    /// How it goes.
    pub protocol: Protocol,
    /// Where it has got to.
    pub stage: Stage,
    cancel: Cancel,
}

/// What the line looks like now, as a pane draws it.
#[derive(Debug, Clone)]
pub struct Status {
    /// Why the port is being waited for, while it is lost.
    pub lost: Option<String>,
    /// DTR as last set, or `None` as the port opened it.
    pub dtr: Option<bool>,
    /// RTS as last set, or `None` as the port opened it.
    pub rts: Option<bool>,
    /// The line's rate.
    pub baud: u32,
    /// The file being sent, if one is.
    pub transfer: Option<Transfer>,
    /// The latest notes, oldest first.
    pub notes: Vec<String>,
    /// The latest steps of the file transfer, oldest first.
    pub steps: Vec<String>,
}

/// What a running terminal publishes and the frame loop reads, and what the frame
/// loop hands the terminal to do.
struct Published {
    screen: Screen,
    wire: VecDeque<String>,
    /// How many bytes have come off the line in all.
    seen: u64,
    requests: VecDeque<Request>,
    notes: VecDeque<String>,
    transfer: Option<Transfer>,
    steps: VecDeque<String>,
    lost: Option<String>,
    dtr: Option<bool>,
    rts: Option<bool>,
    baud: u32,
    /// The rate the terminal opened at, which a reopened port is back at.
    opened_at: u32,
    ended: Option<Result<(), Error>>,
}

impl Published {
    fn new(baud: u32) -> Self {
        Self {
            screen: Screen::new(),
            wire: VecDeque::new(),
            seen: 0,
            requests: VecDeque::new(),
            notes: VecDeque::new(),
            transfer: None,
            steps: VecDeque::new(),
            lost: None,
            dtr: None,
            rts: None,
            baud,
            opened_at: baud,
            ended: None,
        }
    }

    fn note(&mut self, said: impl Into<String>) {
        self.notes.push_back(said.into());
        if self.notes.len() > NOTES {
            self.notes.pop_front();
        }
    }

    fn wire_line(&mut self, rendered: &str) {
        for line in rendered.lines() {
            self.wire.push_back(line.to_string());
        }
        while self.wire.len() > WIRE_LINES {
            self.wire.pop_front();
        }
    }

    /// Take one of the session's events.
    /// Take what the session knew of the old line back to what a fresh open gives.
    ///
    /// The port was opened again at the rate the terminal opened at, with both
    /// control lines raised. A file that was going out went with the old line, and
    /// its receiver will ask again only for a new one.
    fn reopened(&mut self) {
        self.lost = None;
        self.baud = self.opened_at;
        self.dtr = None;
        self.rts = None;
        if let Some(transfer) = self.transfer.take() {
            self.note(format!(
                "{} did not finish: the port was lost while it was sent.",
                transfer.name
            ));
        }
    }

    fn event(&mut self, event: Event<'_>, at: Duration) {
        match event {
            Event::Received(bytes) => {
                self.screen.push(bytes, Some(at));
                self.seen = self.seen.saturating_add(bytes.len() as u64);
            }
            Event::Done(Done::Signal(signal, asserted)) => {
                match signal {
                    Signal::Dtr => self.dtr = Some(asserted),
                    Signal::Rts => self.rts = Some(asserted),
                }
                self.note(format!(
                    "{signal} {}",
                    if asserted { "raised" } else { "dropped" }
                ));
            }
            Event::Done(Done::Break) => self.note("Sent a break."),
            Event::Done(Done::Rate(baud)) => {
                self.baud = baud;
                self.note(format!("The line runs at {baud} baud."));
            }
            Event::Done(Done::File {
                name,
                bytes,
                protocol,
            }) => {
                self.transfer = None;
                self.note(format!("Sent {name}, {bytes} bytes, by {protocol}."));
            }
            Event::Refused(error) => {
                // Requests wait while a file goes out, so a refusal that arrives
                // once the file has started is the file's own.
                if self
                    .transfer
                    .as_ref()
                    .is_some_and(|transfer| transfer.stage != Stage::Queued)
                {
                    self.transfer = None;
                }
                self.note(error.to_string());
            }
            Event::Waiting { .. } => {
                if let Some(transfer) = &mut self.transfer {
                    transfer.stage = Stage::Waiting;
                }
                self.steps.clear();
            }
            Event::Transfer(step) => {
                self.steps.push_back(step.to_string());
                if self.steps.len() > STEPS {
                    self.steps.pop_front();
                }
            }
            Event::Progress(progress) => {
                if let Some(transfer) = &mut self.transfer {
                    transfer.stage = Stage::Sending(Some(progress));
                }
            }
        }
    }
}

impl Failable for Published {
    fn fail(&mut self, why: &'static str) {
        self.ended = Some(Err(Error::Internal(why.to_string())));
    }
}

/// A terminal, from the frame loop's side.
///
/// It is kept after its session ends, so what the board said stays on screen until
/// the person closes the pane.
pub struct TerminalJob {
    /// The port, as the pane names it.
    pub port: String,
    /// When it began, on the frame clock.
    pub started_at: f64,
    cancel: Cancel,
    shared: Shared<Published>,
}

impl Stoppable for TerminalJob {
    fn cancel_flag(&self) -> &Cancel {
        &self.cancel
    }
}

impl TerminalJob {
    fn ask(&self, request: Request) {
        lock(&self.shared).requests.push_back(request);
    }

    /// Send `text`, then what Enter sends.
    pub fn send_line(&self, text: &str, enter: Enter) {
        let mut bytes = text.as_bytes().to_vec();
        bytes.extend_from_slice(enter.bytes());
        self.ask(Request::Send(bytes));
    }

    /// Send a key an input line cannot type.
    pub fn send_key(&self, key: NamedKey, enter: Enter) {
        self.ask(Request::Send(key.bytes(enter)));
    }

    /// Raise or drop a control line.
    pub fn set_signal(&self, signal: Signal, asserted: bool) {
        self.ask(Request::Signal(signal, asserted));
    }

    /// Hold the line in break.
    pub fn send_break(&self) {
        self.ask(Request::Break);
    }

    /// Change the line's rate.
    pub fn set_rate(&self, baud: u32) {
        self.ask(Request::Rate(baud));
    }

    /// Send a file once its receiver asks for it.
    ///
    /// One file at a time: a second is refused while the first is under way.
    pub fn send_file(&self, name: String, bytes: Vec<u8>, protocol: Protocol) -> Result<(), Error> {
        let mut published = lock(&self.shared);
        if let Some(transfer) = &published.transfer {
            return Err(Error::InvalidRequest(format!(
                "{} is still being sent. Stop it first, or wait for it to finish",
                transfer.name
            )));
        }
        let upload = Upload::new(name.clone(), bytes, protocol)?;
        published.transfer = Some(Transfer {
            name,
            protocol,
            stage: Stage::Queued,
            cancel: upload.cancel.clone(),
        });
        published.requests.push_back(Request::SendFile(upload));
        Ok(())
    }

    /// Stop the file being sent, at its next block. The terminal stays open.
    pub fn stop_file(&self) {
        if let Some(transfer) = &lock(&self.shared).transfer {
            transfer.cancel.cancel();
        }
    }

    /// Choose whether a lone carriage return starts a new line, from what arrives
    /// next.
    pub fn set_cr_new_line(&self, on: bool) {
        lock(&self.shared).screen.set_cr_new_line(on);
    }

    /// Forget what the screen and the wire log hold.
    pub fn clear(&self) {
        let mut published = lock(&self.shared);
        published.screen.clear();
        published.wire.clear();
    }

    /// Whether the session is still running.
    pub fn is_running(&self) -> bool {
        lock(&self.shared).ended.is_none()
    }

    /// How the session ended, if it has: `Ok` for a terminal that was closed.
    pub fn ending(&self) -> Option<Result<(), String>> {
        lock(&self.shared)
            .ended
            .as_ref()
            .map(|ended| ended.as_ref().map(|_| ()).map_err(Error::to_string))
    }

    /// How many bytes have come off the line in all, which says whether anything
    /// has changed since the last frame.
    pub fn bytes_seen(&self) -> u64 {
        lock(&self.shared).seen
    }

    /// How many lines the screen holds.
    pub fn line_count(&self) -> usize {
        lock(&self.shared).screen.line_count()
    }

    /// The screen's lines in `rows`, each as its time column and its runs. The time
    /// column is empty unless `stamps` asks for it.
    pub fn lines(&self, rows: Range<usize>, stamps: bool) -> Vec<(String, Vec<Span>)> {
        let published = lock(&self.shared);
        rows.filter_map(|row| published.screen.line(row))
            .map(|line| {
                let stamp = if stamps {
                    screen::stamp(line.at())
                } else {
                    String::new()
                };
                (stamp, line.spans())
            })
            .collect()
    }

    /// How many lines the wire log holds.
    pub fn wire_count(&self) -> usize {
        lock(&self.shared).wire.len()
    }

    /// The wire log's lines in `rows`.
    pub fn wire_lines(&self, rows: Range<usize>) -> Vec<String> {
        let published = lock(&self.shared);
        rows.filter_map(|row| published.wire.get(row).cloned())
            .collect()
    }

    /// The screen as text, for a file. See [`Screen::text`].
    pub fn transcript(&self, stamps: bool) -> String {
        lock(&self.shared).screen.text(stamps)
    }

    /// The wire log as text, for a file.
    pub fn wire_log(&self) -> String {
        let published = lock(&self.shared);
        let mut out = String::new();
        for line in &published.wire {
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    /// Put bytes on the screen as though the board had sent them, for a test that
    /// draws the pane with no session running.
    #[cfg(test)]
    pub(crate) fn received_for_test(&self, bytes: &[u8]) {
        let mut published = lock(&self.shared);
        published.event(Event::Received(bytes), Duration::from_millis(1_500));
    }

    /// What the line looks like now.
    pub fn status(&self) -> Status {
        let published = lock(&self.shared);
        Status {
            lost: published.lost.clone(),
            dtr: published.dtr,
            rts: published.rts,
            baud: published.baud,
            transfer: published.transfer.clone(),
            notes: published.notes.iter().cloned().collect(),
            steps: published.steps.iter().cloned().collect(),
        }
    }
}

/// A terminal made but not yet started.
///
/// It is generic over the seam, as [`ConsoleWork`](super::ConsoleWork) is. The app
/// runs it over the build's own serial line, and a test over a scripted one.
pub struct TerminalWork<S: Serial> {
    serial: S,
    reopen: Option<Reopen<S>>,
    clock: Clock,
    shared: Shared<Published>,
    cancel: Cancel,
    wake: Wake,
}

impl<S: Serial> TerminalWork<S> {
    /// Make a terminal over `serial`, and the handle the frame loop watches it
    /// through. `port` is what the pane calls the port, and `baud` the rate it was
    /// opened at.
    pub(crate) fn new(
        serial: S,
        port: String,
        baud: u32,
        reopen: Option<Reopen<S>>,
        clock: Clock,
        started_at: f64,
        wake: Wake,
    ) -> (Self, TerminalJob) {
        let shared = share(Published::new(baud));
        let cancel = Cancel::new();
        let job = TerminalJob {
            port,
            started_at,
            cancel: cancel.clone(),
            shared: shared.clone(),
        };
        let work = Self {
            serial,
            reopen,
            clock,
            shared,
            cancel,
            wake,
        };
        (work, job)
    }

    /// Run the terminal until it is closed, or its line is lost for good.
    ///
    /// A lost port is opened again where the build can, and the session goes on
    /// over the new line, with the screen it had.
    pub async fn run(self) {
        let TerminalWork {
            serial,
            mut reopen,
            clock,
            shared,
            cancel,
            wake,
        } = self;
        let guard = EndOnDrop::armed(
            shared.clone(),
            wake,
            "the terminal's thread stopped before it finished",
        );
        let started = clock();
        let at = || Duration::from_secs_f64((clock() - started).max(0.0));

        let mut line = Some(serial);
        let outcome = loop {
            let Some(current) = line.as_mut() else {
                break Ok(());
            };
            let ended = {
                let mut tap = |event: Wire<'_>| {
                    let rendered = wire::render(Some(at()), &event);
                    lock(&shared).wire_line(&rendered);
                };
                let mut tapped = Wiretap::new(current, &mut tap);
                let mut requests = || lock(&shared).requests.pop_front();
                let mut sink = |event: Event<'_>| {
                    lock(&shared).event(event, at());
                    guard.wake();
                };
                terminal::run(&mut tapped, &mut requests, &mut sink, &cancel).await
            };
            match ended {
                Ok(()) => break Ok(()),
                Err(error) if terminal::is_lost(&error) => {
                    let Some(reopen) = reopen.as_mut() else {
                        break Err(error);
                    };
                    // The old line is closed before the port is opened again, or
                    // its claim on the port would refuse the new one.
                    drop(line.take());
                    lock(&shared).lost = Some(error.to_string());
                    guard.wake();
                    let back = reopen(&cancel, &mut |why| {
                        lock(&shared).lost = Some(why.to_string());
                        guard.wake();
                    });
                    match back {
                        Ok(back) => {
                            let mut published = lock(&shared);
                            published.reopened();
                            published.note("The port is back.");
                            drop(published);
                            guard.wake();
                            line = Some(back);
                        }
                        Err(Error::Canceled) => break Ok(()),
                        Err(error) => break Err(error),
                    }
                }
                Err(error) => break Err(error),
            }
        };

        guard.finish(move |published| {
            published.lost = None;
            published.ended = Some(outcome);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyrographer_core::codec::xmodem::{self, ACK, BlockSize};
    use pyrographer_core::transport::testing::{ScriptedSerial, SerialStep};

    fn no_wake() -> Wake {
        Box::new(|| {})
    }

    fn still() -> Clock {
        Box::new(|| 0.0)
    }

    fn terminal(
        steps: Vec<SerialStep>,
        reopen: Option<Reopen<ScriptedSerial>>,
    ) -> (TerminalWork<ScriptedSerial>, TerminalJob) {
        TerminalWork::new(
            ScriptedSerial::new(steps),
            "/dev/ttyUSB0".to_string(),
            115_200,
            reopen,
            still(),
            0.0,
            no_wake(),
        )
    }

    fn texts(job: &TerminalJob) -> Vec<String> {
        job.lines(0..job.line_count(), false)
            .into_iter()
            .map(|(_, spans)| spans.into_iter().map(|span| span.text).collect())
            .collect()
    }

    /// What a person asks for goes out, what the board says reaches the screen and
    /// the wire log, and a line lost where the build cannot reopen it ends the job
    /// with the screen kept.
    #[test]
    fn a_terminal_carries_both_ways_and_keeps_its_screen_when_the_line_goes() {
        let (work, job) = terminal(
            vec![
                SerialStep::ExpectTx(b"version\r".to_vec()),
                SerialStep::ExpectTx(b"\x1b[B".to_vec()),
                SerialStep::Rx(b"version\r\nU-Boot 2026.10\r\n=> ".to_vec()),
                SerialStep::Disconnect,
            ],
            None,
        );
        job.send_line("version", Enter::Cr);
        job.send_key(NamedKey::Down, Enter::Cr);
        pollster::block_on(work.run());

        assert_eq!(texts(&job), ["version", "U-Boot 2026.10", "=> "]);
        assert!(!job.is_running());
        assert!(matches!(job.ending(), Some(Err(_))), "{:?}", job.ending());
        let wire = job.wire_log();
        assert!(wire.contains("> 76 65 72 73"), "{wire}");
        assert!(wire.contains("< 76 65 72 73"), "{wire}");
    }

    /// A lost line is opened again where the build can, the screen carries on, and
    /// closing the terminal while it waits ends it cleanly.
    #[test]
    fn a_lost_line_is_opened_again_and_the_screen_carries_on() {
        let mut opened = 0;
        let reopen: Reopen<ScriptedSerial> = Box::new(move |cancel, waiting| {
            opened += 1;
            if opened == 1 {
                waiting(&Error::InvalidRequest("not back yet".to_string()));
                return Ok(ScriptedSerial::new(vec![
                    SerialStep::Rx(b"back\r\n".to_vec()),
                    SerialStep::Disconnect,
                ]));
            }
            cancel.cancel();
            Err(Error::Canceled)
        });
        let (work, job) = terminal(
            vec![
                SerialStep::Rx(b"before\r\n".to_vec()),
                SerialStep::Disconnect,
            ],
            Some(reopen),
        );
        pollster::block_on(work.run());

        assert_eq!(texts(&job), ["before", "back", ""]);
        assert_eq!(job.ending(), Some(Ok(())));
        let status = job.status();
        assert!(status.lost.is_none(), "an ended terminal waits for nothing");
        assert!(status.notes.iter().any(|note| note.contains("back")));
    }

    /// A file goes once its receiver asks, the transfer is shown while it is under
    /// way, and it is gone from the status once it is sent.
    #[test]
    fn a_file_is_sent_and_reported() {
        let data = vec![0x5au8; 100];
        let (work, job) = terminal(
            vec![
                SerialStep::Rx(b"C".to_vec()),
                SerialStep::Timeout,
                SerialStep::ExpectTx(xmodem::block(BlockSize::Small, 1, &data)),
                SerialStep::Rx(vec![ACK]),
                SerialStep::ExpectTx(vec![xmodem::EOT]),
                SerialStep::Rx(vec![ACK]),
                SerialStep::Disconnect,
            ],
            None,
        );
        job.send_file("kernel".to_string(), data.clone(), Protocol::Xmodem)
            .expect("nothing else is being sent");
        let second = job.send_file("again".to_string(), data, Protocol::Xmodem);
        assert!(matches!(second, Err(Error::InvalidRequest(_))));
        assert_eq!(job.status().transfer.unwrap().stage, Stage::Queued);

        pollster::block_on(work.run());
        let status = job.status();
        assert!(status.transfer.is_none());
        assert!(
            status.notes.iter().any(|note| note.contains("Sent kernel")),
            "{:?}",
            status.notes
        );
        assert!(!status.steps.is_empty());
    }

    /// The keys an input line cannot type send what a terminal sends for them.
    #[test]
    fn a_named_key_sends_what_a_terminal_sends() {
        assert_eq!(NamedKey::CtrlC.bytes(Enter::Cr), [0x03]);
        assert_eq!(NamedKey::Up.bytes(Enter::Cr), b"\x1b[A");
        assert_eq!(NamedKey::Enter.bytes(Enter::CrLf), b"\r\n");
    }
}
