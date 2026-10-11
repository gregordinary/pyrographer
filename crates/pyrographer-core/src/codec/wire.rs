//! The wire log: what crossed a serial line or a USB bulk pipe, in both
//! directions, as text a person reads.
//!
//! [`Wiretap`](crate::transport::Wiretap) reports each read, each write, each
//! change of rate, each control line set and each break as a [`Wire`]. This codec renders one into lines of hex and
//! ASCII, the way a terminal program's hex mode and log file show a line. It is
//! sans-I/O, so scripted bytes pin the layout, and it compiles to `wasm32`
//! unchanged.
//!
//! # Time
//!
//! Core reads no clock, because `Instant::now()` panics on `wasm32`. The caller
//! stamps each event as it arrives and passes the stamp in. A caller with no clock
//! passes `None`, and the column is left blank.
//!
//! # Layout
//!
//! A line is a stamp, a direction mark, up to 16 bytes in hex, and the same bytes
//! as ASCII between bars. An event longer than 16 bytes continues on lines with no
//! stamp, so the stamp marks where each event begins.
//!
//! | Mark | Direction |
//! |---|---|
//! | `>` | Written by the host, toward the board |
//! | `<` | Read by the host, from the board |
//! | `=` | The host changed the line: its rate, a control line, or a break |

use std::fmt::Write as _;
use std::time::Duration;

use crate::transport::Signal;

/// How many bytes one line of the log shows.
pub const BYTES_PER_LINE: usize = 16;

/// The width of the stamp column, which holds seconds to the microsecond.
const STAMP_WIDTH: usize = 12;

/// Something that crossed a serial line or a USB bulk pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire<'a> {
    /// Bytes the host wrote.
    Sent(&'a [u8]),
    /// Bytes the host read.
    Received(&'a [u8]),
    /// The host changed the line's rate to this many baud.
    Rate(u32),
    /// The host raised a control line, or dropped it.
    Signal(Signal, bool),
    /// The host held the line in break for this long.
    Break(Duration),
}

/// Render one event as log lines, each ending in a line feed.
///
/// `at` is how long after the session began the event happened, and `None`
/// leaves the stamp blank. An empty read or write renders as nothing, because
/// nothing crossed the line.
pub fn render(at: Option<Duration>, event: &Wire<'_>) -> String {
    let stamp = match at {
        Some(at) => format!("{:>w$.6}", at.as_secs_f64(), w = STAMP_WIDTH),
        None => " ".repeat(STAMP_WIDTH),
    };
    let blank = " ".repeat(STAMP_WIDTH);

    let (mark, bytes) = match event {
        Wire::Sent(bytes) => ('>', *bytes),
        Wire::Received(bytes) => ('<', *bytes),
        Wire::Rate(baud) => return format!("{stamp} = rate {baud}\n"),
        Wire::Signal(signal, asserted) => {
            let state = if *asserted { "raised" } else { "dropped" };
            return format!("{stamp} = {signal} {state}\n");
        }
        Wire::Break(hold) => {
            return format!("{stamp} = break held {} ms\n", hold.as_millis());
        }
    };

    let mut out = String::new();
    for (index, row) in bytes.chunks(BYTES_PER_LINE).enumerate() {
        let lead = if index == 0 { &stamp } else { &blank };
        let _ = writeln!(out, "{lead} {mark} {}  |{}|", hex(row), ascii(row));
    }
    out
}

/// Up to [`BYTES_PER_LINE`] bytes as hex, padded to a full line's width with a gap
/// after the eighth.
fn hex(row: &[u8]) -> String {
    let mut out = String::new();
    for index in 0..BYTES_PER_LINE {
        if index == BYTES_PER_LINE / 2 {
            out.push(' ');
        }
        match row.get(index) {
            Some(byte) => {
                let _ = write!(out, "{byte:02x}");
            }
            None => out.push_str("  "),
        }
        if index + 1 < BYTES_PER_LINE {
            out.push(' ');
        }
    }
    out
}

/// Bytes as ASCII, with every byte that is not printable shown as `.`.
fn ascii(row: &[u8]) -> String {
    row.iter()
        .map(|&byte| match byte {
            0x20..=0x7e => byte as char,
            _ => '.',
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One short write, stamped: the stamp, the mark, the hex padded to a full
    /// line, and the ASCII.
    #[test]
    fn a_short_write_is_one_line() {
        let line = render(Some(Duration::from_micros(1_500)), &Wire::Sent(b"=> \x03"));
        assert_eq!(
            line,
            "    0.001500 > 3d 3e 20 03                                       |=> .|\n"
        );
    }

    /// An event longer than a line continues with no stamp, so the stamp marks
    /// where the event began, and the hex columns line up.
    #[test]
    fn a_long_read_continues_unstamped_and_aligned() {
        let bytes: Vec<u8> = (0x40..0x40 + 20).collect();
        let out = render(Some(Duration::from_secs(2)), &Wire::Received(&bytes));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("    2.000000 < 40 41"), "{}", lines[0]);
        assert!(
            lines[1].starts_with("             < 50 51 52 53"),
            "{}",
            lines[1]
        );
        assert_eq!(
            lines[0].find('|'),
            lines[1].find('|'),
            "the ASCII column starts in the same place on every line"
        );
        assert!(lines[0].ends_with("|@ABCDEFGHIJKLMNO|"));
        assert!(lines[1].ends_with("|PQRS|"));
    }

    /// A change of rate is its own line, and a caller with no clock leaves the
    /// stamp blank.
    #[test]
    fn a_rate_change_reads_as_one_and_no_clock_leaves_a_blank() {
        assert_eq!(
            render(None, &Wire::Rate(921_600)),
            "             = rate 921600\n"
        );
    }

    /// A control line and a break are each a line of their own, as a change of
    /// rate is.
    #[test]
    fn a_control_line_and_a_break_read_as_what_the_host_did() {
        assert_eq!(
            render(None, &Wire::Signal(Signal::Rts, true)),
            "             = RTS raised\n"
        );
        assert_eq!(
            render(None, &Wire::Signal(Signal::Dtr, false)),
            "             = DTR dropped\n"
        );
        assert_eq!(
            render(
                Some(Duration::from_secs(1)),
                &Wire::Break(Duration::from_millis(250))
            ),
            "    1.000000 = break held 250 ms\n"
        );
    }

    /// Nothing crossed the line, so nothing is logged.
    #[test]
    fn an_empty_event_renders_as_nothing() {
        assert_eq!(render(None, &Wire::Sent(b"")), "");
    }
}
