//! Reading a serial console: the read loop, the transcript sink, and the passive
//! [`watch`].
//!
//! This module is the I/O half of [`codec::console`](crate::codec::console), as
//! [`recovery`](crate::recovery) is the I/O half of
//! [`xmodem`](crate::codec::xmodem). The codec accumulates and matches. This module
//! runs the loop that fills the codec from a [`Serial`] line. The U-Boot driver in
//! [`uboot`](crate::uboot) calls it.
//!
//! # Scope
//!
//! Every part of pyrographer drives a device that is **not running an operating
//! system**. That covers on-chip boot code, a loader, and a DFU stub or recovery
//! agent. A bootloader prompt is in that set. It is the last stage before an OS, and the
//! stage a maskrom bootstrap hands off to. A board's storage is still addressable
//! there as a raw medium.
//!
//! pyrographer does not drive a **login prompt**. Driving one means credentials, a
//! service manager and a distribution's contract, and this crate has machinery for
//! none of them. The passive [`watch`] covers unattended assertion over a serial
//! line without any of that. A node prints its verdict to the console, and the host
//! reads it.
//!
//! # Read budgets
//!
//! `Instant::now()` panics on `wasm32`, so nothing in core measures elapsed time. A
//! wait therefore counts reads rather than a [`Duration`]. Each read carries the
//! transport's own deadline, so a count still bounds the wait in wall-clock time,
//! and core needs no clock. The XMODEM sender in [`modem`](crate::modem) counts its
//! waits the same way ([`EOT_QUIET_READS`](crate::modem::EOT_QUIET_READS)).
//!
//! A read returns as soon as any bytes arrive, so a far end that is printing spends
//! reads fast. A board's boot log can cost a hundred reads before its autoboot
//! countdown appears. A wait for a prompt or a verdict therefore counts only the
//! **quiet** reads, as [`Patience`] describes. [`wait_for`] and [`watch`] wait that
//! way. [`look_for`] counts every read, for a moment of watching or a far end that
//! answers at once.
//!
//! A read that reaches its deadline with no bytes returns [`Error::Timeout`], not
//! `Ok(0)`. Silence therefore costs one read, and the wait continues. Any other
//! error is a real failure and is returned at once. A wait that ends with no match
//! returns [`Error::Protocol`] carrying the transcript tail. A console failure over
//! a serial line cannot be diagnosed without a transcript.
//!
//! [`Duration`]: std::time::Duration

use crate::codec::console::{Console, Match, Pattern, unescape};
use crate::progress::Cancel;
use crate::transport::Serial;
use crate::{Error, Result};

/// Where a console session sends the bytes as they arrive.
///
/// It is a plain closure, the same idiom as
/// [`ProgressSink`](crate::progress::ProgressSink), so core needs no dependency to
/// carry one. The CLI writes straight to the terminal, a window appends to the
/// transcript its next frame draws, and a test collects into a `Vec`.
///
/// Byte counts do not describe a console session, so the sink receives the bytes
/// themselves, not a [`Progress`](crate::progress::Progress) event. The bytes stream
/// out as they arrive, because a console that prints nothing while it waits looks
/// exactly like a hang. Pass `&mut |_| {}` to ignore them.
pub type ConsoleSink<'a> = &'a mut dyn FnMut(&[u8]);

/// How many quiet reads in a row a wait allows, unless a caller says otherwise.
///
/// Each read carries the serial transport's own deadline, one second on the native
/// transport, so this is about 30 seconds of silence. A far end that is printing
/// keeps the wait open, up to [`MAX_BYTES`] of output. The wait ends as soon as its
/// pattern arrives.
pub const DEFAULT_READS: u32 = 30;

/// The most output a wait reads before it ends with no match, unless a caller says
/// otherwise.
///
/// It bounds a far end that never falls quiet, such as a board in a reboot loop. At
/// 115200 baud it is about a minute and a half of output.
pub const MAX_BYTES: u64 = 1024 * 1024;

/// What a serial console line ends with.
///
/// It is a carriage return, the byte a terminal sends for the Enter key. The far end
/// therefore receives the same byte it gets from a person at a terminal. U-Boot's
/// line reader ends a line on either `\r` or `\n`, so both work. **\[DOC\]**
pub const LINE_END: &[u8] = b"\r";

/// The most bytes one read takes from the line.
const READ_CHUNK: usize = 512;

/// Which list a watched pattern came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    /// One of the patterns being waited for.
    Expected,
    /// One of the patterns that mean the far end reported a failure.
    Failed,
}

/// What a [`watch`] saw.
///
/// **A watch reports what appeared, and asserts nothing.** A failure pattern is
/// returned as a finding, not raised as an error. The caller decides whether a board
/// printing `FAIL` ends a script.
///
/// A watch returns an error only after the line falls quiet for the reads it
/// allows, or sends [`MAX_BYTES`] with no match. The error states only that the
/// pattern did not appear. It does not claim the far end failed. The cause can be
/// any of these:
///
/// - A failure
/// - A slow boot
/// - A wrong baud rate
/// - A console on another UART
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watched {
    /// Which list the pattern came from.
    pub seen: Seen,
    /// Its index within that list.
    pub index: usize,
    /// The pattern itself, as the bytes that were matched.
    pub pattern: Vec<u8>,
    /// Where it appeared, in bytes from the start of the session.
    pub at: u64,
}

/// Read from `serial` into `console` until one of `patterns` appears, or `patience`
/// runs out.
///
/// It is [`look_for_patiently`] plus one step that turns a wait with no match into
/// an error. The error is [`Error::Protocol`]. It names what was waited for, says
/// why the wait ended, and carries the transcript tail. Nothing is consumed. The
/// caller decides what a match means, and advances the cursor with
/// [`Console::consume`].
pub async fn wait_for<S: Serial>(
    serial: &mut S,
    console: &mut Console,
    patterns: &[Pattern<'_>],
    patience: Patience,
    sink: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<Match> {
    let start = console.stream_len();
    match look_for_patiently(serial, console, patterns, patience, sink, cancel).await? {
        Some(found) => Ok(found),
        None => Err(Error::Protocol(format!(
            "nothing matching {} arrived on the console {}. Recent console output:\n{}",
            name_patterns(patterns),
            patience.why_it_ended(console.stream_len() - start),
            console.tail_text(),
        ))),
    }
}

/// Read from `serial` into `console` until one of `patterns` appears, spending at
/// most `budget` reads.
///
/// Every read counts, whether it brings bytes or not, so this wait is short against
/// a far end that is printing. It suits a far end that answers at once, and a
/// moment of watching. A wait for a prompt or a verdict uses [`wait_for`] instead.
///
/// It searches first, because the bytes that answer this wait can arrive while the
/// previous wait is still being satisfied. A read that timed out is silence. It
/// costs one read, and the loop continues. Every byte read goes to `sink` as it
/// arrives. Nothing is consumed, and a budget spent with no match is `Ok(None)`, for
/// a caller to whom a missing pattern is an answer.
pub async fn look_for<S: Serial>(
    serial: &mut S,
    console: &mut Console,
    patterns: &[Pattern<'_>],
    budget: u32,
    sink: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<Option<Match>> {
    let mut buf = [0u8; READ_CHUNK];
    let mut from = console.cursor();

    for _ in 0..budget {
        if let Some(found) = console.find_from(patterns, from) {
            return Ok(Some(found));
        }
        from = searched_to(console, patterns);
        if cancel.is_canceled() {
            return Err(Error::Canceled);
        }
        match serial.read(&mut buf).await {
            Ok(n) => {
                sink(&buf[..n]);
                console.push(&buf[..n]);
            }
            // Silence. On a console that is exactly what waiting looks like: the
            // board is booting, or thinking, or has not been powered on yet.
            Err(Error::Timeout { .. }) => continue,
            Err(other) => return Err(other),
        }
    }

    // The last read's bytes have not been searched yet: the budget counts reads,
    // not searches.
    Ok(console.find_from(patterns, from))
}

/// Where the next search of a read loop can start, after a search that found
/// nothing in everything `console` holds.
///
/// A match that begins earlier would have ended inside what was searched.
fn searched_to(console: &Console, patterns: &[Pattern<'_>]) -> u64 {
    let longest = patterns.iter().map(|pattern| pattern.bytes.len()).max();
    let overlap = longest.unwrap_or(0).saturating_sub(1) as u64;
    console.stream_len().saturating_sub(overlap)
}

/// How long a wait lasts against a far end that prints while it works.
///
/// A budget of reads suits a far end that answers and then falls quiet. It does not
/// suit one that prints all the way through a long job. A recovery agent writing
/// flash prints a dot per page, and a board coming up prints banner after banner.
/// Each burst of output costs a read, so a read budget runs out while the far end
/// is plainly still working.
///
/// This wait is measured in silence instead. A read that returns bytes costs
/// nothing, and the wait ends after [`silent_reads`](Self::silent_reads) reads in a
/// row return none. A far end that is printing is working, and one that has gone
/// quiet for that long has stopped. A far end that never falls quiet is bounded by
/// [`max_bytes`](Self::max_bytes), so the wait still ends.
///
/// A bootloader prompt is such a far end too. It prints a boot log before its
/// countdown, and some commands print pages before the next prompt. The U-Boot
/// driver waits this way for both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Patience {
    /// How many reads in a row can come back empty before the wait ends.
    pub silent_reads: u32,
    /// How many bytes the far end can send before the wait ends anyway.
    pub max_bytes: u64,
    /// How many empty reads the wait can take in all, whether or not bytes came
    /// between them, or `None` for no such bound.
    ///
    /// Silence in a row starts over with every byte. A far end that prints a line
    /// every few seconds therefore keeps such a wait alive for as long as it prints.
    /// Watching a board boot wants that. A command that has an answer to give does
    /// not. A board that reset into something else prints without answering, and
    /// this bound ends the wait for it.
    pub total_silent_reads: Option<u32>,
}

impl Patience {
    /// A wait that ends after `silent_reads` quiet reads in a row, or after
    /// [`MAX_BYTES`] of output with no match.
    pub const fn quiet_for(silent_reads: u32) -> Self {
        Self {
            silent_reads,
            max_bytes: MAX_BYTES,
            total_silent_reads: None,
        }
    }

    /// Why a wait that found nothing ended, given how many bytes it read.
    ///
    /// It is the end of a sentence, as in "nothing arrived on the console before
    /// the line fell quiet for 30 reads in a row".
    pub fn why_it_ended(&self, received: u64) -> String {
        if received >= self.max_bytes {
            format!("in {received} bytes of output")
        } else if let Some(total) = self.total_silent_reads {
            format!(
                "before the line fell quiet for {} reads in a row, or for {total} reads in all",
                self.silent_reads
            )
        } else {
            format!(
                "before the line fell quiet for {} reads in a row",
                self.silent_reads
            )
        }
    }
}

/// Read the rest of the line the far end is printing, and return it as it was
/// printed, less its line break.
///
/// The text already in `console` after the cursor counts. `who` names the far end
/// in the error for a line that never ends within `patience`.
pub async fn rest_of_line<S: Serial>(
    serial: &mut S,
    console: &mut Console,
    patience: Patience,
    who: &str,
    sink: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<String> {
    let found = look_for_patiently(
        serial,
        console,
        &[Pattern::anywhere(b"\n")],
        patience,
        sink,
        cancel,
    )
    .await?;
    let Some(found) = found else {
        return Err(Error::Protocol(format!(
            "{who} stopped partway through a line. Recent console output:\n{}",
            console.tail_text()
        )));
    };
    let line = crate::codec::console::text(console.before(&found)).to_string();
    console.consume(&found);
    Ok(line)
}

/// Read from `serial` into `console` until one of `patterns` appears, for as long
/// as the far end keeps talking.
///
/// It is [`look_for`] with the budget [`Patience`] describes in place of a count of
/// reads. It returns `Ok(None)` when the far end has been silent for
/// [`Patience::silent_reads`] reads in a row, or has sent [`Patience::max_bytes`]
/// with no match. Every byte read goes to `sink` as it arrives.
pub async fn look_for_patiently<S: Serial>(
    serial: &mut S,
    console: &mut Console,
    patterns: &[Pattern<'_>],
    patience: Patience,
    sink: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<Option<Match>> {
    let mut buf = [0u8; READ_CHUNK];
    let mut silent = 0;
    let mut all_silent: u32 = 0;
    let mut received: u64 = 0;
    let mut from = console.cursor();

    loop {
        if let Some(found) = console.find_from(patterns, from) {
            return Ok(Some(found));
        }
        from = searched_to(console, patterns);
        if silent >= patience.silent_reads
            || received >= patience.max_bytes
            || patience
                .total_silent_reads
                .is_some_and(|total| all_silent >= total)
        {
            return Ok(None);
        }
        if cancel.is_canceled() {
            return Err(Error::Canceled);
        }
        match serial.read(&mut buf).await {
            // A read is meant to report silence as a timeout. One that returns no
            // bytes is silence all the same, and counts as such.
            Ok(0) | Err(Error::Timeout { .. }) => {
                silent += 1;
                all_silent = all_silent.saturating_add(1);
            }
            Ok(n) => {
                silent = 0;
                received += n as u64;
                sink(&buf[..n]);
                console.push(&buf[..n]);
            }
            Err(other) => return Err(other),
        }
    }
}

/// Watch a console for the patterns that mean it worked, and the ones that mean
/// it did not.
///
/// It is the simplest consumer of the accumulator, and the most widely applicable.
/// It needs no prompt, no echo handling, and no login or credentials. A node that
/// runs its own self-test at boot needs exactly this from a host. The node prints
/// its verdict to the console, and the host reads it.
///
/// Both lists are matched at once, and the **earliest occurrence in the stream
/// wins**. A board that prints `FAIL` before `PASS` therefore reports the `FAIL`,
/// whichever list was passed first. The transcript streams out to `sink` as it
/// arrives. A node prints its whole boot log before its verdict. The wait therefore
/// lasts until the line falls quiet for `reads` reads in a row, as [`Patience`]
/// describes.
///
/// It returns [`Error::InvalidRequest`] for an empty pattern, and for a call with
/// nothing to look for. Either wait could only end with nothing found.
pub async fn watch<S: Serial>(
    serial: &mut S,
    expect: &[Vec<u8>],
    fail: &[Vec<u8>],
    reads: u32,
    sink: ConsoleSink<'_>,
    cancel: &Cancel,
) -> Result<Watched> {
    if expect.is_empty() && fail.is_empty() {
        return Err(Error::InvalidRequest(
            "a watch needs at least one pattern to look for, and none was given".to_string(),
        ));
    }
    if expect.iter().chain(fail).any(|pattern| pattern.is_empty()) {
        return Err(Error::InvalidRequest(
            "an empty pattern cannot match anything. Give the watch the bytes the device \
             prints"
                .to_string(),
        ));
    }

    // One search over both lists, so the earliest in the stream wins rather than
    // the first list passed. The index says which list it came from.
    let patterns: Vec<Pattern<'_>> = expect
        .iter()
        .chain(fail)
        .map(|pattern| Pattern::anywhere(pattern))
        .collect();

    let mut console = Console::new();
    let patience = Patience::quiet_for(reads);
    let found = wait_for(serial, &mut console, &patterns, patience, sink, cancel).await?;

    let (seen, index) = if found.pattern < expect.len() {
        (Seen::Expected, found.pattern)
    } else {
        (Seen::Failed, found.pattern - expect.len())
    };
    Ok(Watched {
        seen,
        index,
        pattern: patterns[found.pattern].bytes.to_vec(),
        at: found.start,
    })
}

/// Read a caller's pattern, from a command line or a field in a window, into the
/// bytes it names.
///
/// Matching is byte-oriented, so a pattern uses the escapes
/// [`codec::console::unescape`](crate::codec::console::unescape) defines. Every
/// front-end reads its patterns through this function. It returns the crate's own
/// error type, so a caller has one kind of failure to handle.
pub fn pattern(text: &str) -> Result<Vec<u8>> {
    unescape(text).map_err(|why| Error::InvalidRequest(format!("'{text}' is not a pattern: {why}")))
}

/// Name the patterns a wait was watching for, in an error a person reads.
fn name_patterns(patterns: &[Pattern<'_>]) -> String {
    if patterns.is_empty() {
        return "anything".to_string();
    }
    patterns
        .iter()
        .map(|pattern| {
            format!(
                "\"{}\"",
                String::from_utf8_lossy(pattern.bytes).escape_debug()
            )
        })
        .collect::<Vec<_>>()
        .join(" or ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::testing::{ScriptedSerial, SerialStep};

    /// Drive a watch against a scripted console.
    fn run_watch(
        steps: Vec<SerialStep>,
        expect: &[&str],
        fail: &[&str],
        budget: u32,
    ) -> (Result<Watched>, Vec<u8>) {
        let mut serial = ScriptedSerial::new(steps);
        let mut seen = Vec::new();
        let expect: Vec<Vec<u8>> = expect.iter().map(|p| p.as_bytes().to_vec()).collect();
        let fail: Vec<Vec<u8>> = fail.iter().map(|p| p.as_bytes().to_vec()).collect();
        let result = pollster::block_on(watch(
            &mut serial,
            &expect,
            &fail,
            budget,
            &mut |bytes| seen.extend_from_slice(bytes),
            &Cancel::new(),
        ));
        (result, seen)
    }

    /// A far end that prints a line now and then keeps a wait alive by silence in a
    /// row, and a bound on silence in all ends it.
    #[test]
    fn a_bound_on_silence_in_all_ends_a_wait_that_printing_would_extend() {
        let mut steps = Vec::new();
        for _ in 0..4 {
            steps.push(SerialStep::Rx(b"still here\r\n".to_vec()));
            steps.extend([SerialStep::Timeout, SerialStep::Timeout]);
        }
        let wait = |total| {
            let mut serial = ScriptedSerial::new(steps.clone()).may_stop_early();
            let mut console = Console::new();
            pollster::block_on(look_for_patiently(
                &mut serial,
                &mut console,
                &[Pattern::anywhere(b"=> ")],
                Patience {
                    total_silent_reads: total,
                    ..Patience::quiet_for(3)
                },
                &mut |_| {},
                &Cancel::new(),
            ))
            .expect("a wait that ends is an answer")
        };
        assert_eq!(wait(Some(5)), None, "five silent reads in all end it");
    }

    /// A complete watch: a board boots and prints its verdict, and the host reads
    /// the verdict from the console. The transcript streams out as it arrives,
    /// because a console that prints nothing while it waits is indistinguishable
    /// from a hang.
    #[test]
    fn a_watch_reports_the_pattern_that_appeared() {
        let (watched, transcript) = run_watch(
            vec![
                SerialStep::Rx(b"[    0.00] booting\r\n".to_vec()),
                SerialStep::Timeout,
                SerialStep::Rx(b"selftest: PASS\r\n".to_vec()),
            ],
            &["PASS"],
            &["FAIL"],
            8,
        );

        let watched = watched.expect("PASS arrived");
        assert_eq!(watched.seen, Seen::Expected);
        assert_eq!(watched.index, 0);
        assert_eq!(watched.pattern, b"PASS");
        assert!(
            transcript.starts_with(b"[    0.00] booting"),
            "the transcript streams out as it arrives"
        );
    }

    /// The earliest occurrence in the stream wins, across both lists. The board
    /// printed `FAIL` first, so `FAIL` is reported. The expected pattern was passed
    /// first, and appears later in the same read.
    #[test]
    fn a_failure_that_came_first_wins_over_a_success_that_came_later() {
        let (watched, _) = run_watch(
            vec![SerialStep::Rx(b"stage1: FAIL\r\nstage2: PASS\r\n".to_vec())],
            &["PASS"],
            &["FAIL"],
            8,
        );

        let watched = watched.expect("something matched");
        assert_eq!(watched.seen, Seen::Failed);
        assert_eq!(watched.pattern, b"FAIL");
    }

    /// Silence is waited through, because a board that has not been powered on yet
    /// has not failed. Once the line has been quiet for the reads the watch allows,
    /// the error says the pattern did not appear, and carries what the far end did
    /// send.
    #[test]
    fn silence_is_waited_through_and_a_quiet_line_ends_the_watch_with_the_transcript() {
        let (watched, _) = run_watch(
            vec![
                SerialStep::Timeout,
                SerialStep::Rx(b"U-Boot SPL 2026.04\r\n".to_vec()),
                SerialStep::Timeout,
                SerialStep::Timeout,
            ],
            &["PASS"],
            &[],
            2,
        );

        let Err(Error::Protocol(message)) = watched else {
            panic!("a quiet line with no match is a protocol failure, not a match");
        };
        assert!(message.contains("\"PASS\""), "{message}");
        assert!(message.contains("quiet for 2 reads"), "{message}");
        assert!(
            message.contains("U-Boot SPL 2026.04"),
            "the transcript is the error message: {message}"
        );
    }

    /// A node prints its whole boot log before its verdict, and a read returns as
    /// soon as any bytes arrive. Here the log takes far more reads than the watch
    /// allows, and the verdict is still seen, because a read that brings bytes
    /// costs nothing.
    #[test]
    fn a_long_boot_log_is_waited_through() {
        let mut steps: Vec<SerialStep> = (0..200)
            .map(|line| SerialStep::Rx(format!("[{line:4}] probing\r\n").into_bytes()))
            .collect();
        steps.push(SerialStep::Timeout);
        steps.push(SerialStep::Rx(b"selftest: PASS\r\n".to_vec()));

        let (watched, _) = run_watch(steps, &["PASS"], &[], 3);
        assert_eq!(watched.expect("the verdict arrived").seen, Seen::Expected);
    }

    /// A port that disconnects mid-watch is a real failure, and the watch returns
    /// it at once. Only a quiet port is waited through.
    #[test]
    fn a_line_that_drops_is_not_mistaken_for_silence() {
        let (watched, _) = run_watch(
            vec![
                SerialStep::Rx(b"booting\r\n".to_vec()),
                SerialStep::Disconnect,
            ],
            &["PASS"],
            &[],
            8,
        );
        assert!(matches!(watched, Err(Error::Disconnected)), "{watched:?}");
    }

    /// A watch with nothing to look for, or with a pattern that names no bytes,
    /// could only end with the budget spent. Both are refused before the line is
    /// read.
    #[test]
    fn a_watch_with_nothing_to_look_for_is_refused() {
        let (watched, _) = run_watch(vec![], &[], &[], 4);
        assert!(
            matches!(watched, Err(Error::InvalidRequest(_))),
            "{watched:?}"
        );

        let (watched, _) = run_watch(vec![], &[""], &[], 4);
        assert!(
            matches!(watched, Err(Error::InvalidRequest(_))),
            "{watched:?}"
        );
    }

    /// Cancellation is checked between reads. A watch left running in a window
    /// therefore stops before its next read once the button is pressed. It does not
    /// run out its budget first.
    #[test]
    fn a_canceled_watch_stops_between_reads() {
        let mut serial =
            ScriptedSerial::new(vec![SerialStep::Rx(b"booting\r\n".to_vec())]).may_stop_early();
        let cancel = Cancel::new();
        cancel.cancel();
        let result = pollster::block_on(watch(
            &mut serial,
            &[b"PASS".to_vec()],
            &[],
            8,
            &mut |_| {},
            &cancel,
        ));
        assert!(matches!(result, Err(Error::Canceled)), "{result:?}");
    }

    /// Run a patient wait for `pattern` against a scripted line.
    fn run_patiently(steps: Vec<SerialStep>, patience: Patience) -> Result<Option<Match>> {
        let mut serial = ScriptedSerial::new(steps);
        let mut console = Console::new();
        let result = pollster::block_on(look_for_patiently(
            &mut serial,
            &mut console,
            &[Pattern::anywhere(b"updata success")],
            patience,
            &mut |_| {},
            &Cancel::new(),
        ));
        serial.assert_drained();
        result
    }

    /// A far end that keeps printing keeps the wait open. Here it prints more
    /// bursts than the silence allowance, with a quiet read between some of them,
    /// and the pattern still arrives. A budget of reads would have run out on the
    /// dots.
    #[test]
    fn a_far_end_that_keeps_printing_is_waited_for() {
        let mut steps = vec![SerialStep::Rx(b"updata first section\r\n".to_vec())];
        for _ in 0..10 {
            steps.push(SerialStep::Rx(b"....".to_vec()));
            steps.push(SerialStep::Timeout);
        }
        steps.push(SerialStep::Rx(b"\r\nupdata success\r\n".to_vec()));
        let patience = Patience {
            silent_reads: 2,
            max_bytes: 4096,
            total_silent_reads: None,
        };
        let found = run_patiently(steps, patience).expect("no failure");
        assert!(
            found.is_some(),
            "the verdict arrived while the far end was busy"
        );
    }

    /// Silence ends the wait. After the allowance of quiet reads in a row, the wait
    /// returns no match, and reads no further.
    #[test]
    fn silence_in_a_row_ends_a_patient_wait() {
        let steps = vec![
            SerialStep::Rx(b"updata first section".to_vec()),
            SerialStep::Timeout,
            SerialStep::Timeout,
            SerialStep::Timeout,
        ];
        let patience = Patience {
            silent_reads: 3,
            max_bytes: 4096,
            total_silent_reads: None,
        };
        assert_eq!(run_patiently(steps, patience).expect("no failure"), None);
    }

    /// A far end that never falls quiet still ends the wait, once it has sent the
    /// most bytes the wait allows.
    #[test]
    fn a_far_end_that_never_falls_quiet_is_bounded_by_bytes() {
        let steps = vec![
            SerialStep::Rx(vec![b'.'; 64]),
            SerialStep::Rx(vec![b'.'; 64]),
        ];
        let patience = Patience {
            silent_reads: 2,
            max_bytes: 128,
            total_silent_reads: None,
        };
        assert_eq!(run_patiently(steps, patience).expect("no failure"), None);
    }
}
