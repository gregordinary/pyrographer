//! A bench pass of the XMODEM and YMODEM senders against lrzsz's receivers.
//!
//! U-Boot's receiver is what the senders were written against, and the U-Boot bench
//! covers it. lrzsz's `rx` and `rb` are the receivers a Linux shell has, and they
//! differ where it matters: they answer the `EOT` that ends a file one second after
//! it arrives. A sender that sent the `EOT` again within that second, or just after
//! it, either started `rx`'s second again or left a `0x04` for the shell that ran
//! it. This pass sends a file to each receiver and checks that one `EOT` went out.
//!
//! # The line
//!
//! The near end of each transfer is [`terminal::run`], the session `term` and the
//! window's terminal run, over the native serial transport. Its port is one of a
//! pair of pseudo-terminals from `socat`.
//!
//! The far end is the real `rx` or `rb`, on pipes. This harness carries the bytes
//! between the other pseudo-terminal and those pipes, holding each read for
//! `--latency-ms` first. A USB serial adapter holds a received byte for up to its
//! latency timer, 16 ms on an FTDI adapter by default. **\[WEAK\]** The latency
//! is what makes the pass able to fail. With none, the receiver's answer and a
//! one-second deadline meet within a millisecond of each other, and either can
//! win.
//!
//! The receiver is on pipes because of how it leaves. `rx` drains its terminal and
//! then flushes it. A UART has sent the last `ACK` by the time the drain returns. A
//! pseudo-terminal drains at once, and the flush discards an `ACK` the other side
//! has not read yet, which lost the last answer in most runs. `rx` times an `EOT`
//! the same way on a pipe as on a terminal. Both were measured against lrzsz
//! 0.12.21.
//!
//! # Running
//!
//! `bench/run-modem-bench.sh` finds lrzsz and runs this. By hand:
//!
//! ```text
//! cargo build --release -p pyrographer-core --example modembench
//! ./target/release/examples/modembench --rx /usr/bin/rx --rb /usr/bin/rb
//! ```
//!
//! It needs `socat`, and no privilege.

#![forbid(unsafe_code)]

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use pyrographer_core::modem::{Frame, ModemEvent};
use pyrographer_core::progress::Cancel;
use pyrographer_core::terminal::{self, Done, Event, Protocol, Request, Upload};
use pyrographer_core::transport::SerialTransport;

/// What XMODEM pads the last block with, which `rx` keeps in the file.
const PAD: u8 = 0x1a;

/// How long a transfer may take before the pass gives up on it.
const TRANSFER_LIMIT: Duration = Duration::from_secs(90);

fn main() {
    let args = match Args::parse() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            eprintln!("usage: modembench --rx <path> --rb <path> [--latency-ms <n>] [--bytes <n>]");
            std::process::exit(2);
        }
    };

    let mut bench = Bench { checks: Vec::new() };
    let passes: [(&str, &Path, &[&str], Protocol); 3] = [
        (
            "pass 1: XMODEM to rx, which asks for the checksum",
            &args.rx,
            &[],
            Protocol::Xmodem,
        ),
        (
            "pass 2: XMODEM to rx -c, which asks for the CRC",
            &args.rx,
            &["-c"],
            Protocol::Xmodem,
        ),
        ("pass 3: YMODEM to rb", &args.rb, &[], Protocol::Ymodem),
    ];
    for (index, (title, receiver, flags, protocol)) in passes.into_iter().enumerate() {
        println!("== {title} ==");
        let tag = format!("pass {}", index + 1);
        if let Err(message) = pass(&args, &tag, receiver, flags, protocol, &mut bench) {
            bench.record(&format!("{tag}: the pass ran"), false, message);
        }
        println!();
    }

    bench.report();
    if bench.failed() {
        std::process::exit(1);
    }
}

/// What the harness was asked to run.
struct Args {
    rx: PathBuf,
    rb: PathBuf,
    latency: Duration,
    bytes: usize,
}

impl Args {
    fn parse() -> Result<Self, String> {
        let mut rx = None;
        let mut rb = None;
        let mut latency = Duration::from_millis(16);
        let mut bytes = 3000usize;
        let mut args = std::env::args().skip(1);
        while let Some(flag) = args.next() {
            let mut value = || args.next().ok_or(format!("{flag} takes a value"));
            match flag.as_str() {
                "--rx" => rx = Some(PathBuf::from(value()?)),
                "--rb" => rb = Some(PathBuf::from(value()?)),
                "--latency-ms" => {
                    let ms: u64 = value()?
                        .parse()
                        .map_err(|e| format!("--latency-ms takes milliseconds: {e}"))?;
                    latency = Duration::from_millis(ms);
                }
                "--bytes" => {
                    bytes = value()?
                        .parse()
                        .map_err(|e| format!("--bytes takes a length: {e}"))?;
                }
                other => return Err(format!("{other} is not an option")),
            }
        }
        Ok(Self {
            rx: rx.ok_or("--rx names lrzsz's rx")?,
            rb: rb.ok_or("--rb names lrzsz's rb")?,
            latency,
            bytes,
        })
    }
}

/// Send one file to one receiver, and record what held.
fn pass(
    args: &Args,
    tag: &str,
    receiver: &Path,
    flags: &[&str],
    protocol: Protocol,
    bench: &mut Bench,
) -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!(
        "pyrographer-modembench-{}-{}",
        std::process::id(),
        tag.replace(' ', "")
    ));
    let inbox = dir.join("inbox");
    std::fs::create_dir_all(&inbox).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;

    // A payload with every byte value in it, the control bytes included.
    let payload: Vec<u8> = (0..args.bytes).map(|i| (i * 7 + i / 251) as u8).collect();

    let mut command = Command::new(receiver);
    command.args(flags);
    // XMODEM carries no name, so `rx` is told one. `rb` takes it from the batch.
    if protocol == Protocol::Xmodem {
        command.arg("got.bin");
    }
    let typed: Vec<String> = std::iter::once(receiver.file_name().unwrap_or_default())
        .chain(command.get_args())
        .map(|part| part.to_string_lossy().into_owned())
        .collect();
    println!("  $ {}", typed.join(" "));
    let mut child = command
        .current_dir(&inbox)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", receiver.display()))?;
    let to_receiver = child.stdin.take().ok_or("the receiver took no input")?;
    let from_receiver = child.stdout.take().ok_or("the receiver gave no output")?;

    let line = Line::open(&dir, args.latency, to_receiver, from_receiver)?;
    let mut serial = SerialTransport::open(&line.near.display().to_string())
        .map_err(|e| format!("cannot open the near end: {e}"))?;

    let name = "payload.bin";
    let upload = Upload::new(name, payload.clone(), protocol).map_err(|e| e.to_string())?;
    let sent = send(&mut serial, upload);
    drop(serial);

    let exit = wait_for(&mut child, Duration::from_secs(5));
    drop(line);

    for event in &sent.events {
        println!("    | {event}");
    }

    bench.record(
        &format!("{tag}: the receiver accepted the end of the file"),
        sent.done,
        match (&sent.refused, sent.done) {
            (Some(why), _) => why.clone(),
            (None, true) => format!("{} bytes by {protocol}", payload.len()),
            (None, false) => "the session ended with the file unsent".to_string(),
        },
    );

    let eots = sent
        .events
        .iter()
        .filter(|event| {
            matches!(
                event,
                ModemEvent::Sent {
                    frame: Frame::Eot,
                    ..
                }
            )
        })
        .count();
    bench.record(
        &format!("{tag}: one EOT went out"),
        eots == 1,
        match sent.eot_answered_after {
            Some(after) => format!(
                "{eots} sent, accepted {:.3} s after the first",
                after.as_secs_f64()
            ),
            None => format!("{eots} sent, none accepted"),
        },
    );

    bench.record(
        &format!("{tag}: the receiver left with success"),
        exit == Some(0),
        match exit {
            Some(code) => format!("exit status {code}"),
            None => "still running five seconds after the transfer, and killed".to_string(),
        },
    );

    let got = std::fs::read(inbox.join(match protocol {
        Protocol::Xmodem => "got.bin",
        Protocol::Ymodem => name,
    }));
    let (whole, detail) = match (&got, protocol) {
        (Err(e), _) => (false, format!("no file: {e}")),
        // XMODEM carries no length, so the file comes back padded to a block.
        (Ok(got), Protocol::Xmodem) => {
            let padded = payload.len().div_ceil(128) * 128;
            let whole = got.len() == padded
                && got[..payload.len()] == payload[..]
                && got[payload.len()..].iter().all(|&b| b == PAD);
            (
                whole,
                format!(
                    "{} bytes, the file and {} of padding",
                    got.len(),
                    got.len().saturating_sub(payload.len())
                ),
            )
        }
        (Ok(got), Protocol::Ymodem) => (*got == payload, format!("{} bytes", got.len())),
    };
    bench.record(&format!("{tag}: the file arrived whole"), whole, detail);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// What a send reported.
struct Sent {
    /// The receiver accepted the end of the file.
    done: bool,
    /// Why the send was refused, when it was.
    refused: Option<String>,
    /// Every step the sender reported.
    events: Vec<ModemEvent>,
    /// How long after the first `EOT` its `ACK` came.
    eot_answered_after: Option<Duration>,
}

/// Run a terminal session that sends `upload` and leaves when the send ends.
fn send(serial: &mut SerialTransport, upload: Upload) -> Sent {
    let cancel = Cancel::new();
    let started = Instant::now();
    let mut pending = Some(Request::SendFile(upload));
    let mut sent = Sent {
        done: false,
        refused: None,
        events: Vec::new(),
        eot_answered_after: None,
    };
    let mut eot_at: Option<Instant> = None;

    let result = pollster::block_on(terminal::run(
        serial,
        &mut || pending.take(),
        &mut |event| {
            match event {
                Event::Transfer(step) => {
                    match step {
                        ModemEvent::Sent {
                            frame: Frame::Eot, ..
                        } => {
                            eot_at.get_or_insert_with(Instant::now);
                        }
                        ModemEvent::Accepted { frame: Frame::Eot } => {
                            sent.eot_answered_after = eot_at.map(|at| at.elapsed());
                        }
                        _ => {}
                    }
                    sent.events.push(step);
                }
                Event::Done(Done::File { .. }) => {
                    sent.done = true;
                    cancel.cancel();
                }
                Event::Refused(error) => {
                    sent.refused = Some(error.to_string());
                    cancel.cancel();
                }
                _ => {}
            }
            if started.elapsed() > TRANSFER_LIMIT {
                cancel.cancel();
            }
        },
        &cancel,
    ));
    if let Err(error) = result {
        sent.refused = Some(error.to_string());
    }
    sent
}

/// Wait for `child` to leave, and kill it when it does not. The exit status, or
/// `None` for a child that was killed.
fn wait_for(child: &mut Child, limit: Duration) -> Option<i32> {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// A serial line with latency, between a pseudo-terminal and a receiver's pipes.
///
/// `near` is the port the sender opens. Dropping the line takes it down, once the
/// receiver has left.
struct Line {
    near: PathBuf,
    socat: Child,
    relays: Vec<JoinHandle<()>>,
}

impl Line {
    fn open(
        dir: &Path,
        latency: Duration,
        to_receiver: ChildStdin,
        from_receiver: ChildStdout,
    ) -> Result<Self, String> {
        let near = dir.join("near");
        let relay = dir.join("relay");
        let socat = pty_pair(&near, &relay)?;
        let mut line = Self {
            near,
            socat,
            relays: Vec::new(),
        };

        let from_sender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&relay)
            .map_err(|e| format!("cannot open {}: {e}", relay.display()))?;
        let to_sender = from_sender
            .try_clone()
            .map_err(|e| format!("cannot share a pseudo-terminal: {e}"))?;
        line.relays.push(thread::spawn(move || {
            carry(from_sender, to_receiver, latency)
        }));
        line.relays.push(thread::spawn(move || {
            carry(from_receiver, to_sender, latency)
        }));
        Ok(line)
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        let _ = self.socat.kill();
        let _ = self.socat.wait();
        // With the pseudo-terminals gone, the read from the sender fails. The
        // receiver has left by now, so the read from it has ended too.
        for relay in self.relays.drain(..) {
            let _ = relay.join();
        }
    }
}

/// Carry bytes one way, holding each read for `latency` first.
fn carry(mut from: impl Read, mut to: impl Write, latency: Duration) {
    let mut buf = [0u8; 4096];
    loop {
        match from.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                thread::sleep(latency);
                if to.write_all(&buf[..n]).and_then(|()| to.flush()).is_err() {
                    return;
                }
            }
        }
    }
}

/// Two pseudo-terminals joined back to back by `socat`, named by links.
fn pty_pair(one: &Path, other: &Path) -> Result<Child, String> {
    let end = |link: &Path| format!("pty,raw,echo=0,link={}", link.display());
    let mut child = Command::new("socat")
        .arg(end(one))
        .arg(end(other))
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run socat: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !(one.exists() && other.exists()) {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("socat did not make its pseudo-terminals".to_string());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(child)
}

/// What held and what did not.
struct Bench {
    checks: Vec<(String, bool, String)>,
}

impl Bench {
    /// Note what a check expected and what it got.
    fn record(&mut self, what: &str, ok: bool, detail: impl Into<String>) {
        let detail = detail.into();
        println!("  [{}] {what}: {detail}", if ok { "ok" } else { "FAIL" });
        self.checks.push((what.to_string(), ok, detail));
    }

    /// Whether anything did not hold.
    fn failed(&self) -> bool {
        self.checks.iter().any(|(_, ok, _)| !ok)
    }

    /// The summary a report is pasted from.
    fn report(&self) {
        println!("== summary ==");
        for (what, ok, detail) in &self.checks {
            println!("{:<5} {what}: {detail}", if *ok { "ok" } else { "FAIL" });
        }
        let failed = self.checks.iter().filter(|(_, ok, _)| !ok).count();
        println!();
        println!("{} checks, {failed} failed", self.checks.len());
    }
}
