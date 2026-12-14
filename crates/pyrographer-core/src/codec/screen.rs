//! The text a terminal shows: what a serial line printed, as lines a person reads.
//!
//! A terminal program hands a board's bytes to a terminal emulator, which acts on
//! the control sequences in them. A window has no emulator, and printing the bytes
//! as they came would show a boot menu as escape codes. A [`Screen`] turns the bytes
//! into lines instead. It is sans-I/O, so scripted bytes pin it, and it compiles to
//! `wasm32` unchanged.
//!
//! # Not an emulator
//!
//! A [`Screen`] keeps lines and a cursor. It acts on the handful of controls a
//! bootloader draws with, and drops everything else:
//!
//! - Carriage return, line feed, backspace and tab. A line feed also returns to the
//!   first column, as a terminal's usual output mode makes it.
//! - Erase in line (`ESC[K`) and erase in display (`ESC[J`).
//! - Cursor position (`ESC[H`, `ESC[f`), the relative moves, and save and restore.
//! - Reverse video, which is how a boot menu marks the entry it has selected. It is
//!   kept as a [`Span`] of the line.
//!
//! Colors, scroll regions, insert and delete, and the alternate screen are dropped.
//! A line does not wrap at a terminal's width, because the window has none. UTF-8 is
//! decoded across reads, and a byte that does not decode shows as `.`.
//!
//! # Clearing the screen
//!
//! A terminal forgets what a cleared screen held, and a person reading back
//! through a session wants it kept. Clearing therefore keeps what was there as
//! scrollback, and opens a fresh region below it. A cursor position counts from the top of that
//! region. A boot menu clears the screen once, then positions each entry and redraws
//! it in place as the selection moves. It therefore reads as its menu, with the
//! selected entry marked, and the boot log before it is still there to scroll back
//! to.
//!
//! # Time
//!
//! Core reads no clock, because `Instant::now()` panics on `wasm32`. The caller
//! stamps each push, and a line keeps the stamp of the push that put its first
//! character there.

use std::collections::VecDeque;
use std::time::Duration;

/// How many lines a [`Screen`] keeps before it drops the oldest.
pub const MAX_LINES: usize = 10_000;

/// How wide a line grows before what follows starts a new one.
///
/// A line feed ends a line, and a line that never gets one would otherwise grow
/// without bound. Bytes read at the wrong rate are the usual cause.
pub const MAX_COLUMNS: usize = 1024;

/// How tall the screen is: how far below its top a cursor position can reach.
///
/// A real screen has a few dozen rows. A position past the last is clamped to it,
/// so a garbled sequence cannot make the screen allocate thousands of lines. A
/// line feed on the last row scrolls the screen, as a terminal's does.
const MAX_ROWS: usize = 64;

/// The most bytes of an operating-system command the screen swallows while it
/// waits for the command's end.
const OSC_MAX: u32 = 1024;

/// How many parameters one control sequence keeps. The ones after are dropped.
const MAX_PARAMS: usize = 16;

/// The largest value one parameter keeps.
const MAX_PARAM: u32 = 9_999;

/// How many columns a tab stop spans.
const TAB: usize = 8;

/// One character on a line, and how it is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cell {
    ch: char,
    reverse: bool,
}

const BLANK: Cell = Cell {
    ch: ' ',
    reverse: false,
};

/// A run of a line that is drawn one way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// The characters in the run.
    pub text: String,
    /// Whether the run is in reverse video. A boot menu marks its selected entry
    /// this way.
    pub reverse: bool,
}

/// One line of a [`Screen`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Line {
    cells: Vec<Cell>,
    at: Option<Duration>,
}

impl Line {
    /// The line's characters, with nothing to say how they are drawn.
    pub fn text(&self) -> String {
        self.cells.iter().map(|cell| cell.ch).collect()
    }

    /// The line as runs that are each drawn one way.
    pub fn spans(&self) -> Vec<Span> {
        let mut spans: Vec<Span> = Vec::new();
        for cell in &self.cells {
            match spans.last_mut() {
                Some(span) if span.reverse == cell.reverse => span.text.push(cell.ch),
                _ => spans.push(Span {
                    text: cell.ch.to_string(),
                    reverse: cell.reverse,
                }),
            }
        }
        spans
    }

    /// When the line's first character arrived, in the caller's time, if the caller
    /// passed a time.
    pub fn at(&self) -> Option<Duration> {
        self.at
    }

    /// Whether the line holds no characters.
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }
}

/// Where the escape parser is between bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Parse {
    /// Ordinary text.
    Ground,
    /// After `ESC`.
    Escape,
    /// Inside a control sequence, after `ESC [`.
    Csi {
        params: Vec<u32>,
        current: Option<u32>,
        /// A private marker (`?`, `>`, `=`, `<`) or an intermediate byte, which
        /// marks a sequence this screen does not act on.
        ignored: bool,
    },
    /// Inside an operating-system command, after `ESC ]`, until `BEL` or `ESC \`,
    /// with how many bytes of it have gone by.
    Osc(u32),
    /// One byte to drop, after an `ESC` that selects a character set.
    Skip,
}

/// What a serial line printed, as lines and a cursor.
#[derive(Debug, Clone)]
pub struct Screen {
    lines: VecDeque<Line>,
    /// The cursor's line, as an index into `lines`.
    row: usize,
    /// The cursor's column.
    col: usize,
    /// The first line of the screen region a cursor position counts from.
    top: usize,
    /// A saved cursor, as a line below `top` and a column.
    saved: Option<(usize, usize)>,
    /// Whether what is printed now is in reverse video.
    reverse: bool,
    parse: Parse,
    /// The bytes of a UTF-8 character still arriving, and how many it needs.
    utf8: Vec<u8>,
    utf8_needs: usize,
    /// Whether a lone carriage return starts a new line.
    cr_new_line: bool,
    /// Whether the byte before this one was a carriage return.
    after_cr: bool,
    /// The time of the push being read.
    now: Option<Duration>,
}

impl Default for Screen {
    fn default() -> Self {
        Self::new()
    }
}

impl Screen {
    /// An empty screen, with the cursor at the start of its first line.
    pub fn new() -> Self {
        Self {
            lines: VecDeque::from([Line::default()]),
            row: 0,
            col: 0,
            top: 0,
            saved: None,
            reverse: false,
            parse: Parse::Ground,
            utf8: Vec::new(),
            utf8_needs: 0,
            cr_new_line: false,
            after_cr: false,
            now: None,
        }
    }

    /// Choose whether a lone carriage return starts a new line.
    ///
    /// A far end that ends its lines with a carriage return alone would otherwise
    /// print every line over the one before. A carriage return followed by a line
    /// feed still starts one line, not two. It applies to what is pushed next.
    pub fn set_cr_new_line(&mut self, on: bool) {
        self.cr_new_line = on;
    }

    /// How many lines the screen holds.
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// The line at `index`, counting from the oldest kept.
    pub fn line(&self, index: usize) -> Option<&Line> {
        self.lines.get(index)
    }

    /// Every line, from the oldest kept.
    pub fn lines(&self) -> impl Iterator<Item = &Line> {
        self.lines.iter()
    }

    /// The whole screen as text, one line per line, each ending in a line feed.
    ///
    /// With `stamps`, each line begins with the time its first character arrived,
    /// as [`stamp`] writes it. A trailing empty line, where the cursor waits, is
    /// left out.
    pub fn text(&self, stamps: bool) -> String {
        let mut out = String::new();
        let mut kept = self.lines.len();
        while kept > 0 && self.lines[kept - 1].is_empty() {
            kept -= 1;
        }
        for line in self.lines.iter().take(kept) {
            if stamps {
                out.push_str(&stamp(line.at));
            }
            out.push_str(&line.text());
            out.push('\n');
        }
        out
    }

    /// Forget everything, as if nothing had been printed.
    ///
    /// The choice of what a carriage return does is kept, and so is a sequence or
    /// a character half-read. The bytes that finish it are still to come.
    pub fn clear(&mut self) {
        self.lines.clear();
        self.lines.push_back(Line::default());
        self.row = 0;
        self.col = 0;
        self.top = 0;
        self.saved = None;
    }

    /// Read `bytes` onto the screen. `at` is when they arrived, in the caller's
    /// time, and `None` leaves the lines they start unstamped.
    pub fn push(&mut self, bytes: &[u8], at: Option<Duration>) {
        self.now = at;
        for &byte in bytes {
            self.byte(byte);
        }
    }

    fn byte(&mut self, byte: u8) {
        match std::mem::replace(&mut self.parse, Parse::Ground) {
            Parse::Ground => self.ground(byte),
            Parse::Escape => self.escape(byte),
            Parse::Csi {
                params,
                current,
                ignored,
            } => self.csi(byte, params, current, ignored),
            // An operating system command names a window title, which is short. One
            // whose end never arrives, as when a break eats it, stops swallowing
            // the board's text after `OSC_MAX` bytes.
            Parse::Osc(len) => match byte {
                0x07 => {}
                0x1b => self.parse = Parse::Escape,
                _ if len < OSC_MAX => self.parse = Parse::Osc(len + 1),
                _ => {}
            },
            Parse::Skip => {}
        }
    }

    fn ground(&mut self, byte: u8) {
        if self.utf8_needs > 0 {
            if byte & 0xc0 == 0x80 {
                self.utf8.push(byte);
                if self.utf8.len() == self.utf8_needs {
                    let decoded = std::str::from_utf8(&self.utf8)
                        .ok()
                        .and_then(|s| s.chars().next());
                    self.utf8.clear();
                    self.utf8_needs = 0;
                    self.print(decoded.unwrap_or('.'));
                }
                return;
            }
            // A character cut short shows as one `.`, and this byte is read
            // afresh.
            self.utf8.clear();
            self.utf8_needs = 0;
            self.print('.');
        }

        let after_cr = std::mem::replace(&mut self.after_cr, false);
        match byte {
            0x1b => self.parse = Parse::Escape,
            b'\r' => {
                if self.cr_new_line {
                    self.new_line();
                } else {
                    self.col = 0;
                }
                self.after_cr = true;
            }
            b'\n' => {
                // A line feed after a carriage return that already started a line
                // is the second half of one line end.
                if !(self.cr_new_line && after_cr) {
                    self.new_line();
                }
            }
            0x08 => self.col = self.col.saturating_sub(1),
            b'\t' => self.col = ((self.col / TAB + 1) * TAB).min(MAX_COLUMNS - 1),
            0x20..=0x7e => self.print(byte as char),
            0xc2..=0xdf => self.start_utf8(byte, 2),
            0xe0..=0xef => self.start_utf8(byte, 3),
            0xf0..=0xf4 => self.start_utf8(byte, 4),
            // A byte that cannot begin a character.
            0x80..=0xc1 | 0xf5..=0xff => self.print('.'),
            // Any other control is not drawn, as a terminal does not draw it.
            _ => {}
        }
    }

    fn start_utf8(&mut self, byte: u8, len: usize) {
        self.utf8.clear();
        self.utf8.push(byte);
        self.utf8_needs = len;
    }

    fn escape(&mut self, byte: u8) {
        match byte {
            b'[' => {
                self.parse = Parse::Csi {
                    params: Vec::new(),
                    current: None,
                    ignored: false,
                };
            }
            b']' => self.parse = Parse::Osc(0),
            b'(' | b')' | b'*' | b'+' | b'#' | b'%' => self.parse = Parse::Skip,
            b'7' => self.save(),
            b'8' => self.restore(),
            b'c' => {
                self.reverse = false;
                self.clear_screen();
            }
            b'D' => self.line_feed(),
            b'E' => self.new_line(),
            b'M' => self.row = self.row.saturating_sub(1).max(self.top),
            // An escape that begins another sequence restarts it.
            0x1b => self.parse = Parse::Escape,
            // Anything else is dropped.
            _ => {}
        }
    }

    fn csi(&mut self, byte: u8, mut params: Vec<u32>, mut current: Option<u32>, ignored: bool) {
        match byte {
            b'0'..=b'9' => {
                let digit = u32::from(byte - b'0');
                let value = current
                    .unwrap_or(0)
                    .saturating_mul(10)
                    .saturating_add(digit);
                current = Some(value.min(MAX_PARAM));
                self.parse = Parse::Csi {
                    params,
                    current,
                    ignored,
                };
            }
            b';' => {
                if params.len() < MAX_PARAMS {
                    params.push(current.unwrap_or(0));
                }
                self.parse = Parse::Csi {
                    params,
                    current: None,
                    ignored,
                };
            }
            // A private marker, or an intermediate byte.
            0x3c..=0x3f | 0x20..=0x2f => {
                self.parse = Parse::Csi {
                    params,
                    current,
                    ignored: true,
                };
            }
            0x40..=0x7e => {
                if let Some(value) = current
                    && params.len() < MAX_PARAMS
                {
                    params.push(value);
                }
                if !ignored {
                    self.dispatch(byte, &params);
                }
            }
            // Cancel and substitute abandon the sequence. An escape starts another.
            0x18 | 0x1a => {}
            0x1b => self.parse = Parse::Escape,
            // A control inside a sequence is acted on, and the sequence goes on.
            0x00..=0x1f => {
                self.ground(byte);
                self.parse = Parse::Csi {
                    params,
                    current,
                    ignored,
                };
            }
            // Anything else abandons the sequence.
            _ => {}
        }
    }

    /// Act on a control sequence that ended in `last`.
    fn dispatch(&mut self, last: u8, params: &[u32]) {
        // The first parameter, where a missing or zero one means 1.
        let count = params.first().copied().filter(|&n| n > 0).unwrap_or(1) as usize;
        let mode = params.first().copied().unwrap_or(0);
        match last {
            b'A' => self.row = self.row.saturating_sub(count).max(self.top),
            b'B' | b'e' => self.down(count),
            b'C' | b'a' => self.col = (self.col + count).min(MAX_COLUMNS - 1),
            b'D' => self.col = self.col.saturating_sub(count),
            b'E' => {
                self.down(count);
                self.col = 0;
            }
            b'F' => {
                self.row = self.row.saturating_sub(count).max(self.top);
                self.col = 0;
            }
            b'G' | b'`' => self.col = (count - 1).min(MAX_COLUMNS - 1),
            b'H' | b'f' => {
                let row = params.first().copied().filter(|&n| n > 0).unwrap_or(1) as usize;
                let col = params.get(1).copied().filter(|&n| n > 0).unwrap_or(1) as usize;
                self.move_to(row - 1, col - 1);
            }
            b'd' => self.move_to(count - 1, self.col),
            b'J' => match mode {
                0 => self.erase_below(),
                1 => self.erase_above(),
                _ => self.clear_screen(),
            },
            b'K' => {
                let line = &mut self.lines[self.row];
                match mode {
                    0 => line.cells.truncate(self.col),
                    1 => {
                        let end = (self.col + 1).min(line.cells.len());
                        line.cells[..end].fill(BLANK);
                    }
                    _ => line.cells.clear(),
                }
            }
            b'm' => {
                if params.is_empty() {
                    self.reverse = false;
                }
                for &param in params {
                    match param {
                        0 | 27 => self.reverse = false,
                        7 => self.reverse = true,
                        _ => {}
                    }
                }
            }
            b's' => self.save(),
            b'u' => self.restore(),
            _ => {}
        }
    }

    /// Put `ch` at the cursor and move past it.
    fn print(&mut self, ch: char) {
        if self.col >= MAX_COLUMNS {
            self.new_line();
        }
        let cell = Cell {
            ch,
            reverse: self.reverse,
        };
        let now = self.now;
        let line = &mut self.lines[self.row];
        if line.cells.len() < self.col {
            line.cells.resize(self.col, BLANK);
        }
        if self.col < line.cells.len() {
            line.cells[self.col] = cell;
        } else {
            line.cells.push(cell);
        }
        if line.at.is_none() {
            line.at = now;
        }
        self.col += 1;
    }

    /// Move to the first column of the next line, opening one at the end.
    fn new_line(&mut self) {
        self.line_feed();
        self.col = 0;
    }

    /// Move to the next line, keeping the column, and opening one at the end.
    ///
    /// A line feed at the foot of a screen scrolls it, so the top of the region
    /// follows the cursor down once the cursor is [`MAX_ROWS`] below it.
    fn line_feed(&mut self) {
        self.reach(self.row + 1);
        if self.row - self.top > MAX_ROWS {
            self.top = self.row - MAX_ROWS;
        }
    }

    /// Move the cursor down `count` lines, keeping the column. A cursor move stops
    /// at the foot of the screen, as a terminal's does, and never scrolls it.
    fn down(&mut self, count: usize) {
        let row = (self.row + count).min(self.top + MAX_ROWS);
        self.reach(row);
    }

    /// Move to `row` and `col` of the screen region.
    fn move_to(&mut self, row: usize, col: usize) {
        self.reach(self.top + row.min(MAX_ROWS));
        self.col = col.min(MAX_COLUMNS - 1);
    }

    /// Make the cursor's line `row`, opening lines up to it, and drop the oldest
    /// lines past [`MAX_LINES`].
    fn reach(&mut self, row: usize) {
        while self.lines.len() <= row {
            self.lines.push_back(Line::default());
        }
        self.row = row;
        while self.lines.len() > MAX_LINES {
            self.lines.pop_front();
            self.row = self.row.saturating_sub(1);
            self.top = self.top.saturating_sub(1);
        }
    }

    /// Clear the screen: keep what it held as scrollback, and open a fresh region
    /// below the last line that holds anything.
    fn clear_screen(&mut self) {
        let start = self
            .lines
            .iter()
            .rposition(|line| !line.is_empty())
            .map_or(0, |last| last + 1);
        self.lines.truncate(start);
        self.top = start;
        self.col = 0;
        self.reach(start);
    }

    /// Erase from the cursor to the end of the screen.
    ///
    /// From the very top of the screen, that is the whole screen. A program that
    /// homes the cursor and erases below it is clearing the screen, and what the
    /// screen held is kept as scrollback, as [`clear_screen`](Self::clear_screen)
    /// keeps it.
    fn erase_below(&mut self) {
        if self.row == self.top && self.col == 0 {
            self.clear_screen();
            return;
        }
        self.lines[self.row].cells.truncate(self.col);
        self.lines.truncate(self.row + 1);
    }

    /// Erase from the top of the screen to the cursor.
    fn erase_above(&mut self) {
        for index in self.top..self.row {
            self.lines[index].cells.clear();
        }
        let line = &mut self.lines[self.row];
        let end = (self.col + 1).min(line.cells.len());
        line.cells[..end].fill(BLANK);
    }

    fn save(&mut self) {
        self.saved = Some((self.row.saturating_sub(self.top), self.col));
    }

    fn restore(&mut self) {
        if let Some((row, col)) = self.saved {
            self.move_to(row, col);
        }
    }
}

/// A line's time, as a column to put in front of it.
///
/// Seconds to the millisecond, in brackets and a fixed width, so the text after it
/// lines up. A line with no time gets a blank of the same width.
pub fn stamp(at: Option<Duration>) -> String {
    match at {
        Some(at) => format!("[{:>10.3}] ", at.as_secs_f64()),
        None => " ".repeat(13),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(bytes: &[u8]) -> Screen {
        let mut screen = Screen::new();
        screen.push(bytes, None);
        screen
    }

    fn texts(screen: &Screen) -> Vec<String> {
        screen.lines().map(Line::text).collect()
    }

    /// An operating-system command whose end never comes does not swallow the
    /// board's text for good. One that ends is swallowed whole.
    #[test]
    fn an_osc_with_no_end_gives_the_text_back() {
        let mut screen = Screen::new();
        screen.push(b"\x1b]0;a title\x07shown\r\n", None);
        screen.push(b"\x1b]", None);
        screen.push(&vec![b'x'; OSC_MAX as usize + 1], None);
        screen.push(b"after", None);
        let text: String = screen
            .lines()
            .map(|line| line.text())
            .collect::<Vec<_>>()
            .join("|");
        assert!(text.contains("shown"), "{text}");
        assert!(!text.contains("title"), "{text}");
        assert!(text.contains("after"), "{text}");
    }

    /// Lines end at a line feed, whether a carriage return comes before it or not.
    #[test]
    fn lines_end_at_a_line_feed() {
        let shown = screen(b"U-Boot 2026.10\r\nDRAM:  1 GiB\nCore: 51 devices");
        assert_eq!(
            texts(&shown),
            ["U-Boot 2026.10", "DRAM:  1 GiB", "Core: 51 devices"]
        );
    }

    /// A countdown rewritten in place, by a carriage return or by backspaces, reads
    /// as its last value.
    #[test]
    fn a_countdown_rewritten_in_place_reads_as_its_last_value() {
        let by_return =
            screen(b"Hit any key to stop autoboot:  2\rHit any key to stop autoboot:  1");
        assert_eq!(texts(&by_return), ["Hit any key to stop autoboot:  1"]);

        let by_backspace = screen(b"Hit any key to stop autoboot:  3\x08\x08\x08  2");
        assert_eq!(texts(&by_backspace), ["Hit any key to stop autoboot:  2"]);

        let erased = screen(b"\x1b[2K\rHit any key to stop autoboot: 2\x1b[2K\rHit any key: 0");
        assert_eq!(texts(&erased), ["Hit any key: 0"]);
    }

    /// Colors and other sequences the screen does not act on are dropped, with
    /// nothing of them left in the text.
    #[test]
    fn colors_and_other_sequences_are_dropped() {
        let shown =
            screen(b"[\x1b[0;32m  OK  \x1b[0m] Started\x1b[?25l\x1b]0;title\x07 here\x1b(B.");
        assert_eq!(texts(&shown), ["[  OK  ] Started here."]);
        assert!(
            shown
                .line(0)
                .unwrap()
                .spans()
                .iter()
                .all(|span| !span.reverse)
        );
    }

    /// OpenWrt's BPI-R3 boot menu, as U-Boot 2025.10 draws it: the same bytes the
    /// U-Boot driver's tests use.
    const R3_MENU: &[u8] = b"\x1b[?25l\x1b[2J\x1b[1;1H\x1b[1;1H\x1b[2K\x1b[2;3H\
        ( ( ( OpenWrt ) ) )  [SD card]\x1b[K\x1b[3;1H\x1b[2K\
        \x1b[4;7H\x1b[7m1. Run default boot command.\x1b[0m\
        \x1b[5;7H  2. Boot system via TFTP.\
        \x1b[9;7H  6. Install bootloader, recovery and production to NOR.\
        \x1b[10;7H  7. Install bootloader, recovery and production to NAND.\
        \x1b[14;1H\x1b[2K\x1b[15;3HPress UP/DOWN to move, ENTER to select, ESC to quit\x1b[K\
        \x1b[16;1H\x1b[2K\x1b[15;3HHit any key to stop autoboot: 3 ";

    /// A boot menu reads as its menu, below the boot log it cleared, with the
    /// selected entry in reverse video.
    #[test]
    fn a_boot_menu_reads_as_its_menu_with_the_selection_marked() {
        let mut shown = screen(b"U-Boot 2025.10\r\nNet:   eth0\r\n");
        shown.push(R3_MENU, None);
        let lines = texts(&shown);

        assert_eq!(lines[0], "U-Boot 2025.10", "the log is kept as scrollback");
        assert_eq!(lines[1], "Net:   eth0");
        assert_eq!(lines[3], "  ( ( ( OpenWrt ) ) )  [SD card]");
        assert_eq!(lines[5], "      1. Run default boot command.");
        assert_eq!(lines[6], "        2. Boot system via TFTP.");
        assert_eq!(
            lines[10],
            "        6. Install bootloader, recovery and production to NOR."
        );
        // The countdown is drawn over the start of the help line, with no erase
        // after it, so the rest of that line stays as a terminal would show it.
        assert_eq!(
            lines[16],
            "  Hit any key to stop autoboot: 3 select, ESC to quit"
        );

        let selected = shown.line(5).unwrap().spans();
        assert_eq!(
            selected,
            [
                Span {
                    text: "      ".to_string(),
                    reverse: false
                },
                Span {
                    text: "1. Run default boot command.".to_string(),
                    reverse: true
                },
            ]
        );
    }

    /// Moving the selection redraws the menu in place, so the menu is not drawn a
    /// second time and the mark moves.
    #[test]
    fn a_redrawn_menu_moves_its_mark_in_place() {
        let mut shown = screen(R3_MENU);
        let before = shown.line_count();
        shown.push(
            b"\x1b[4;7H  1. Run default boot command.\x1b[5;7H\x1b[7m2. Boot system via TFTP.\x1b[0m",
            None,
        );
        assert_eq!(shown.line_count(), before, "redrawn, not drawn again");
        let first = shown.line(3).unwrap();
        assert_eq!(first.text(), "        1. Run default boot command.");
        assert!(first.spans().iter().all(|span| !span.reverse));
        let second = shown.line(4).unwrap().spans();
        assert!(
            second
                .iter()
                .any(|span| span.reverse && span.text == "2. Boot system via TFTP.")
        );
    }

    /// A menu that closes clears the screen and homes the cursor, and the prompt
    /// after it starts a region of its own, below the menu.
    #[test]
    fn the_prompt_after_a_closed_menu_starts_below_it() {
        let mut shown = screen(R3_MENU);
        shown.push(b"\x1b[15;1H\x1b[2K\x1b[?25h\x1b[2J\x1b[1;1HMT7986> ", None);
        let lines = texts(&shown);
        assert_eq!(lines.last().unwrap(), "MT7986> ");
        assert!(
            lines
                .iter()
                .any(|line| line.contains("1. Run default boot command."))
        );
    }

    /// Homing the cursor and erasing below it clears the screen, and keeps what it
    /// held. Erasing below from partway down erases what is below.
    #[test]
    fn home_and_erase_below_clears_the_screen_and_keeps_its_lines() {
        assert_eq!(
            texts(&screen(b"one\r\ntwo\r\n\x1b[H\x1b[Jthree")),
            ["one", "two", "three"]
        );
        assert_eq!(
            texts(&screen(b"one\r\ntwo\r\nthree\x1b[2;2H\x1b[J")),
            ["one", "t"]
        );
    }

    /// Clearing an empty screen, or one just cleared, opens no blank lines.
    #[test]
    fn clearing_twice_opens_no_blank_lines() {
        let shown = screen(b"\x1b[2J\x1b[2J\x1b[Hfirst\r\n\x1b[2J\x1b[2J\x1b[Hsecond");
        assert_eq!(texts(&shown), ["first", "second"]);
    }

    /// Erase in line clears the cursor's end of the line, its start, or all of it.
    #[test]
    fn erase_in_line_clears_the_part_it_names() {
        assert_eq!(texts(&screen(b"abcdef\x1b[3D\x1b[K")), ["abc"]);
        assert_eq!(texts(&screen(b"abcdef\x1b[3D\x1b[1K")), ["    ef"]);
        assert_eq!(texts(&screen(b"abcdef\x1b[2Kx")), ["      x"]);
    }

    /// A character split across two reads is decoded whole, and a byte that does
    /// not decode shows as `.`.
    #[test]
    fn utf8_is_decoded_across_reads() {
        let mut shown = Screen::new();
        shown.push(b"caf\xc3", None);
        shown.push(b"\xa9 \xe2\x94", None);
        shown.push(b"\x80 \xff \xc3x", None);
        assert_eq!(texts(&shown), ["caf\u{e9} \u{2500} . .x"]);
    }

    /// A sequence split across two reads is acted on whole.
    #[test]
    fn a_sequence_split_across_reads_is_acted_on() {
        let mut shown = Screen::new();
        shown.push(b"menu \x1b[", None);
        shown.push(b"7mentry\x1b", None);
        shown.push(b"[0m done", None);
        assert_eq!(texts(&shown), ["menu entry done"]);
        assert!(
            shown
                .line(0)
                .unwrap()
                .spans()
                .iter()
                .any(|span| span.reverse && span.text == "entry")
        );
    }

    /// With the option on, a lone carriage return starts a line, and a carriage
    /// return with a line feed still starts one, not two.
    #[test]
    fn a_lone_carriage_return_can_start_a_line() {
        let mut shown = Screen::new();
        shown.set_cr_new_line(true);
        shown.push(b"one\rtwo\r\nthree\r", None);
        shown.push(b"\nfour", None);
        assert_eq!(texts(&shown), ["one", "two", "three", "four"]);
    }

    /// A tab moves to the next stop, and what follows is padded to it.
    #[test]
    fn a_tab_moves_to_the_next_stop() {
        assert_eq!(texts(&screen(b"ab\tc")), ["ab      c"]);
    }

    /// A line keeps the time of the push that put its first character there, and
    /// the text can carry it.
    #[test]
    fn a_line_keeps_the_time_its_first_character_arrived() {
        let mut shown = Screen::new();
        shown.push(b"first", Some(Duration::from_millis(1_500)));
        shown.push(b" half\r\n", Some(Duration::from_secs(2)));
        shown.push(b"second\r\n", Some(Duration::from_secs(3)));
        assert_eq!(
            shown.line(0).unwrap().at(),
            Some(Duration::from_millis(1_500))
        );
        assert_eq!(shown.line(1).unwrap().at(), Some(Duration::from_secs(3)));
        assert_eq!(
            shown.text(true),
            "[     1.500] first half\n[     3.000] second\n"
        );
        assert_eq!(shown.text(false), "first half\nsecond\n");
    }

    /// The screen keeps its newest lines, a long line wraps, and a garbled cursor
    /// position cannot make it allocate.
    #[test]
    fn the_screen_is_bounded() {
        let mut shown = Screen::new();
        for n in 0..MAX_LINES + 50 {
            shown.push(format!("line {n}\r\n").as_bytes(), None);
        }
        assert_eq!(shown.line_count(), MAX_LINES);
        assert_eq!(
            shown.line(MAX_LINES - 2).unwrap().text(),
            format!("line {}", MAX_LINES + 49)
        );

        let wide = screen(&vec![b'x'; MAX_COLUMNS + 3]);
        assert_eq!(wide.line_count(), 2);
        assert_eq!(wide.line(1).unwrap().text(), "xxx");

        let far = screen(b"\x1b[9999;9999Hx");
        assert!(far.line_count() <= MAX_ROWS + 1, "{}", far.line_count());
        assert!(far.line(far.line_count() - 1).unwrap().text().len() <= MAX_COLUMNS);
    }

    /// Clearing forgets the lines and keeps the cursor at the start.
    #[test]
    fn clear_forgets_everything() {
        let mut shown = screen(b"one\r\ntwo");
        shown.clear();
        shown.push(b"three", None);
        assert_eq!(texts(&shown), ["three"]);
    }
}
