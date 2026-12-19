//! The console accumulator: the bytes a bootloader prompt has sent back, and
//! where in them a pattern appeared.
//!
//! It is a sans-I/O codec, like [`xmodem`](super::xmodem) and
//! [`splhdr`](super::splhdr). This crate defines a codec by the absence of I/O, not
//! by the shape of what it describes. It touches no transport, so scripted bytes pin
//! it, and it compiles to `wasm32` unchanged. [`console`](crate::console) does the
//! reading and writing that fills it, and the U-Boot driver in
//! [`uboot`](crate::uboot) calls [`console`](crate::console). The division matches
//! the one between [`xmodem`](super::xmodem) and [`recovery`](crate::recovery).
//!
//! # The cursor
//!
//! A prompt string remains in the transcript after it is matched. A matcher with no
//! cursor finds the **first** `=> ` on every call. From the second command onward,
//! it returns at once, and every result is off by one and looks plausible. A
//! [`Match`] therefore reports where it ended, and the caller advances the cursor
//! past it with [`Console::consume`]. A search always starts at the cursor.
//!
//! Offsets count from the first byte ever pushed to the stream, not from the start
//! of the retained buffer. A [`Match`] therefore stays valid across compaction.
//!
//! # Matching
//!
//! Patterns are byte strings matched against raw bytes, with no line splitting and
//! no normalization, for two reasons:
//!
//! - A prompt is `=> `, including its trailing space. Normalizing trailing
//!   whitespace would remove part of the prompt.
//! - Some U-Boot builds rewrite the autoboot countdown digit in place with
//!   backspaces. A line-oriented matcher has to interpret them, and a
//!   byte-oriented one matches past them. **\[DOC\]**
//!
//! The **earliest occurrence in the stream wins**, not the first pattern in the
//! list. This rule governs a wait on two patterns at once. A board already at a
//! prompt never prints the autoboot countdown, so a wait on both must resolve by what
//! the far end produced. A loop of `contains` over the patterns cannot do that. Ties
//! at the same start offset go to the longer pattern, which is the more specific
//! match.
//!
//! An empty pattern names nothing, and is skipped rather than matching everywhere.
//!
//! # Anchoring
//!
//! A prompt cannot match wherever it appears, because command output can contain
//! it. U-Boot's `crc32` prints `==> ` before the checksum, and that holds `=> `, the
//! default prompt. Matched anywhere, the prompt ends the command partway through its
//! own output line, and the rest arrives as the next command's answer.
//!
//! A [`Pattern::line_start`] therefore matches only where it begins a line. A line
//! begins after a line break, and after a control sequence that moves the cursor
//! to the first column. The second is the case a boot menu needs. It clears the
//! screen and moves the cursor home as it closes, and the prompt follows those
//! sequences directly, after the menu's own text.
//!
//! # The transcript
//!
//! A console failure over a serial line cannot be diagnosed without a transcript.
//! The console therefore retains what arrived, bounded to a tail. Compaction drops
//! only bytes before the cursor, so it cannot split a match. It also keeps a few
//! bytes behind the cursor, because an anchored match is judged by what precedes
//! it. [`Console::tail_text`] marks its output as a tail whenever it is one.

/// How much of the transcript a [`Console`] keeps by default.
///
/// It bounds memory and does not affect matching. The transcript is cut back to it
/// once it is half as long again. It then holds at most 96 KiB the cursor has
/// passed. Bytes at or after the cursor are never dropped. A console whose caller
/// has not consumed a match therefore grows past this size, and the match stays
/// whole.
pub const DEFAULT_TAIL: usize = 64 * 1024;

/// How much of the transcript [`Console::tail_text`] puts in an error message.
///
/// It is smaller than [`DEFAULT_TAIL`], because a person reading a failure needs
/// the board's last output, not the whole session.
pub const ERROR_TAIL: usize = 2048;

/// How many bytes behind the cursor compaction keeps.
///
/// An anchored match can begin at the cursor, and it is judged by what precedes it
/// on its line. This is room for the control sequences a closing boot menu prints
/// before its prompt, which come to 16 bytes in U-Boot.
const LOOKBEHIND: usize = 64;

/// The escape byte that begins a control sequence.
const ESC: u8 = 0x1b;

/// A byte string to look for, and where on a line it can begin.
///
/// Most patterns match wherever they appear. A prompt is the exception, and the
/// [module documentation](self#anchoring) says why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pattern<'a> {
    /// The bytes to match.
    pub bytes: &'a [u8],
    /// Whether the match must begin a line. See [`Pattern::line_start`].
    pub line_start: bool,
}

impl<'a> Pattern<'a> {
    /// Bytes that match wherever they appear.
    pub const fn anywhere(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            line_start: false,
        }
    }

    /// Bytes that match only where they begin a line.
    ///
    /// A line begins in three places:
    ///
    /// - After a line feed or a carriage return.
    /// - After a control sequence that moves the cursor to the first column, as
    ///   `ESC [ 1 ; 1 H` does.
    /// - At the start of the stream.
    ///
    /// Other control characters and sequences print nothing and leave the column
    /// alone, such as a color change or clearing the screen. A match after them is
    /// judged by what came before them. Any other byte before the match, back to
    /// where the line began, means the match does not begin the line.
    pub const fn line_start(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            line_start: true,
        }
    }
}

/// Where a pattern appeared in the stream.
///
/// The offsets are counted from the first byte ever pushed to the [`Console`],
/// so they stay meaningful across compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Match {
    /// Which of the patterns matched, as an index into the slice that was
    /// searched. A caller waiting on several patterns at once uses it to learn
    /// which one the far end produced.
    pub pattern: usize,
    /// Where the match begins, in bytes from the start of the stream.
    pub start: u64,
    /// Where it ends, and where the cursor goes once the match is consumed.
    pub end: u64,
}

/// The bytes a console has sent back, and a cursor into them.
///
/// The caller pushes what arrives, finds a pattern, consumes the match, and
/// searches again.
#[derive(Debug, Clone)]
pub struct Console {
    /// The retained transcript.
    buf: Vec<u8>,
    /// The stream offset of `buf[0]`: how many bytes compaction has dropped.
    base: u64,
    /// Where the next search starts, as a stream offset.
    cursor: u64,
    /// How much of the transcript to keep.
    tail: usize,
}

impl Default for Console {
    fn default() -> Self {
        Self::new()
    }
}

impl Console {
    /// A console that has seen nothing, keeping [`DEFAULT_TAIL`] of transcript.
    pub fn new() -> Self {
        Self::with_tail(DEFAULT_TAIL)
    }

    /// A console that keeps `tail` bytes of transcript.
    ///
    /// Bytes at or after the cursor are kept regardless, and so are a few bytes
    /// behind it. The value is therefore a floor on what is retained, and the
    /// buffer can grow past it.
    pub fn with_tail(tail: usize) -> Self {
        Self {
            buf: Vec::new(),
            base: 0,
            cursor: 0,
            tail,
        }
    }

    /// Take bytes that arrived from the far end.
    ///
    /// It compacts afterward, and drops only bytes the cursor has already passed.
    /// Compaction therefore cannot split a match.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        self.compact();
    }

    /// Drop transcript from the front, never past the cursor, and never the
    /// [`LOOKBEHIND`] bytes just behind it.
    ///
    /// A drop moves every byte kept, so it waits until more than half a tail can
    /// go. Each byte is then moved a bounded number of times, however small the
    /// pushes are, and a long session costs time in proportion to its length.
    fn compact(&mut self) {
        let over = self.buf.len().saturating_sub(self.tail);
        let passed = self.buf_index(self.cursor).saturating_sub(LOOKBEHIND);
        let drop = over.min(passed);
        if drop == 0 || drop <= self.tail / 2 {
            return;
        }
        self.buf.drain(..drop);
        self.base += drop as u64;
    }

    /// Where a stream offset sits in the retained buffer.
    ///
    /// It saturates, so an offset from before the retained tail reads as the tail's
    /// start rather than panicking. Every offset this crate returns is at or after
    /// the cursor, and the cursor is never dropped. The saturation only guards a
    /// caller that holds an offset from somewhere else.
    fn buf_index(&self, offset: u64) -> usize {
        offset.saturating_sub(self.base).min(self.buf.len() as u64) as usize
    }

    /// The earliest occurrence of any of `patterns` at or after the cursor.
    ///
    /// Earliest in the stream wins, and a tie at the same offset goes to the longer
    /// pattern. Empty patterns are skipped, and an anchored pattern is skipped
    /// wherever it does not begin a line. Nothing is consumed:
    /// [`consume`](Self::consume) does that.
    pub fn find(&self, patterns: &[Pattern<'_>]) -> Option<Match> {
        self.find_from(patterns, 0)
    }

    /// [`find`](Self::find), counting only matches that begin at or after stream
    /// offset `from`.
    ///
    /// A read loop uses it to skip what an earlier search already covered. After a
    /// search over a stream of length `n` finds nothing, no match can begin before
    /// `n` less the longest pattern's length, plus one. Searching the whole
    /// transcript after every read would make a long wait quadratic in its output.
    pub fn find_from(&self, patterns: &[Pattern<'_>], from: u64) -> Option<Match> {
        let from = self.buf_index(self.cursor.max(from));

        let mut best: Option<Match> = None;
        for (index, pattern) in patterns.iter().enumerate() {
            let Some(at) = self.first_from(from, pattern) else {
                continue;
            };
            let start = self.base + at as u64;
            let found = Match {
                pattern: index,
                start,
                end: start + pattern.bytes.len() as u64,
            };
            // Earliest start wins; the longer match wins a tie, being the more
            // specific of the two.
            let better = match best {
                None => true,
                Some(best) => {
                    found.start < best.start || (found.start == best.start && found.end > best.end)
                }
            };
            if better {
                best = Some(found);
            }
        }
        best
    }

    /// Where `pattern` first occurs at or after buffer index `from`, counting only
    /// the places it is allowed to begin.
    fn first_from(&self, mut from: usize, pattern: &Pattern<'_>) -> Option<usize> {
        if pattern.bytes.is_empty() {
            return None;
        }
        loop {
            let at = from + find_sub(&self.buf[from..], pattern.bytes)?;
            if !pattern.line_start || begins_line(&self.buf[..at]) {
                return Some(at);
            }
            from = at + 1;
        }
    }

    /// Advance the cursor past a match, so the next search starts after it.
    pub fn consume(&mut self, found: &Match) {
        self.cursor = self.cursor.max(found.end);
        self.compact();
    }

    /// Advance the cursor past everything pushed so far.
    ///
    /// The bytes stay in the transcript, and no later search finds them. A caller
    /// uses it after handling a stretch of the stream by other means. The XMODEM
    /// sender does, with the control bytes of a transfer.
    pub fn skip_to_end(&mut self) {
        self.cursor = self.stream_len();
        self.compact();
    }

    /// What lay between the cursor and a match: a command's output, between the
    /// echo of the command and the prompt that follows it.
    pub fn before(&self, found: &Match) -> &[u8] {
        let from = self.buf_index(self.cursor);
        let to = self.buf_index(found.start).max(from);
        &self.buf[from..to]
    }

    /// The bytes the match itself covers.
    pub fn matched(&self, found: &Match) -> &[u8] {
        let from = self.buf_index(found.start);
        let to = self.buf_index(found.end).max(from);
        &self.buf[from..to]
    }

    /// Where the next search starts, in bytes from the start of the stream.
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// What has been read and not yet consumed: the bytes after the cursor.
    pub fn unread(&self) -> &[u8] {
        let unread = (self.stream_len() - self.cursor()) as usize;
        &self.buf[self.buf.len() - unread.min(self.buf.len())..]
    }

    /// How many bytes have ever been pushed.
    pub fn stream_len(&self) -> u64 {
        self.base + self.buf.len() as u64
    }

    /// The transcript that is still retained.
    pub fn transcript(&self) -> &[u8] {
        &self.buf
    }

    /// Whether anything has been dropped from the front of the transcript.
    pub fn truncated(&self) -> bool {
        self.base > 0
    }

    /// The end of the transcript, as prose for an error a person reads.
    ///
    /// Carriage returns are dropped and unprintable bytes become `.`, so a
    /// transcript full of countdown backspaces does not scramble the terminal it
    /// is printed to. The output opens with a marker in two cases: compaction
    /// dropped the beginning, or only the last [`ERROR_TAIL`] bytes are shown.
    pub fn tail_text(&self) -> String {
        let from = self.buf.len().saturating_sub(ERROR_TAIL);
        let mut out = String::new();
        if self.truncated() || from > 0 {
            out.push_str("...(earlier console output not shown)...\n");
        }
        out.push_str(&text(&self.buf[from..]));
        out
    }
}

/// Where `needle` first occurs in `hay`.
fn find_sub(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > hay.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Whether a match that `before` precedes begins a line, as
/// [`Pattern::line_start`] defines it.
///
/// The retained transcript running out counts as a line start. At the start of the
/// stream that is a guess: a port opened while the far end prints begins partway
/// through a line. After compaction, [`LOOKBEHIND`] bytes of nothing but
/// control sequences would have to precede the match for the cut to be reached.
fn begins_line(mut before: &[u8]) -> bool {
    while let Some(&last) = before.last() {
        if last == b'\n' || last == b'\r' {
            return true;
        }
        let skipped = match escape_ending(before) {
            Some((_, Column::First)) => return true,
            Some((_, Column::Other)) => return false,
            Some((len, Column::Unmoved)) => len,
            None if last < 0x20 || last == 0x7f => 1,
            None => return false,
        };
        before = &before[..before.len() - skipped];
    }
    true
}

/// Where a control sequence leaves the cursor's column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Column {
    /// The first column, which begins a line.
    First,
    /// Some other column the sequence sets or moves to.
    Other,
    /// Where it was. The sequence changes color, clears, or moves up or down.
    Unmoved,
}

/// The escape sequence that ends `bytes`, if one does: its length, and where it
/// leaves the cursor's column.
///
/// Two shapes are recognized. A control sequence is the escape byte, `[`, any
/// parameter and intermediate bytes, and a final byte, as in `ESC [ 1 ; 1 H`. A
/// two-byte escape is the escape byte and one more, as in `ESC 7`.
fn escape_ending(bytes: &[u8]) -> Option<(usize, Column)> {
    let len = bytes.len();
    let last = *bytes.last()?;
    if (0x40..=0x7e).contains(&last) {
        let mut at = len - 1;
        while at > 0 && (0x20..=0x3f).contains(&bytes[at - 1]) {
            at -= 1;
        }
        if at >= 2 && bytes[at - 1] == b'[' && bytes[at - 2] == ESC {
            let column = column_after(last, &bytes[at..len - 1]);
            return Some((len - (at - 2), column));
        }
    }
    if len >= 2 && bytes[len - 2] == ESC && (0x20..=0x7e).contains(&last) {
        return Some((2, Column::Unmoved));
    }
    None
}

/// Where a control sequence with this final byte and these parameters leaves the
/// cursor's column.
///
/// A position sets the row and then the column, and a missing column is the first.
/// A horizontal position sets the column alone. Next line and previous line go to
/// the first column. Moving left or right lands somewhere else. Everything else
/// leaves the column where it was.
fn column_after(last: u8, params: &[u8]) -> Column {
    let numbers = || params.split(|&b| b == b';');
    let first_column = |param: Option<&[u8]>| match param {
        None | Some(b"") | Some(b"0") | Some(b"1") => Column::First,
        Some(_) => Column::Other,
    };
    match last {
        b'H' | b'f' => first_column(numbers().nth(1)),
        b'G' | b'`' => first_column(numbers().next()),
        b'E' | b'F' => Column::First,
        b'C' | b'D' => Column::Other,
        _ => Column::Unmoved,
    }
}

/// Console bytes as text a person can read.
///
/// Carriage returns are dropped and unprintable bytes become `.`. A transcript
/// carrying an autoboot countdown's backspaces therefore reads as the text the board
/// sent, and does not rewrite the terminal it is shown in. Line feeds and tabs are
/// kept, because they carry the layout of what the console printed.
///
/// It is the only rendering core does. Every front-end uses it, and so does every
/// error message built in core, so a transcript reads the same everywhere.
pub fn text(bytes: &[u8]) -> String {
    bytes
        .iter()
        .filter(|&&b| b != b'\r')
        .map(|&b| match b {
            b'\n' | b'\t' => b as char,
            0x20..=0x7e => b as char,
            _ => '.',
        })
        .collect()
}

/// Read a pattern written with backslash escapes into the bytes it names.
///
/// Matching is byte-oriented, so a pattern must be able to name any byte. The
/// escapes are:
///
/// - `\n`, `\r` and `\t`
/// - `\0`
/// - `\\`
/// - `\xNN`, for any byte at all
///
/// Every other character stands for itself. An escape that names no byte is
/// refused, not passed through. A typo is therefore caught where it was typed, and
/// does not become a pattern that can never match.
///
/// The CLI's `--expect` and the window's text field both rely on this function, so a
/// pattern means the same thing in both.
pub fn unescape(pattern: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(pattern.len());
    let mut chars = pattern.chars();

    while let Some(c) = chars.next() {
        if c != '\\' {
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        match chars.next() {
            Some('n') => out.push(b'\n'),
            Some('r') => out.push(b'\r'),
            Some('t') => out.push(b'\t'),
            Some('0') => out.push(0),
            Some('\\') => out.push(b'\\'),
            Some('x') => {
                let hi = chars.next();
                let lo = chars.next();
                let (Some(hi), Some(lo)) = (hi, lo) else {
                    return Err("\\x needs two hex digits, as in \\x1b".to_string());
                };
                let byte = super::hex_u64(&format!("{hi}{lo}"))
                    .and_then(|byte| u8::try_from(byte).ok())
                    .ok_or_else(|| format!("\\x{hi}{lo} is not two hex digits"))?;
                out.push(byte);
            }
            Some(other) => {
                return Err(format!(
                    "\\{other} names no byte. The escapes are \\n \\r \\t \\0 \\\\ and \\xNN, and \
                     a lone backslash is written \\\\"
                ));
            }
            None => {
                return Err("the pattern ends in a lone backslash. Write it as \\\\".to_string());
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The prompt appears once and is matched once. Without a cursor, the second
    /// search would find the first prompt again and return at once. Every later
    /// command would then read the previous command's output.
    #[test]
    fn a_consumed_match_is_not_found_again() {
        let mut console = Console::new();
        console.push(b"U-Boot 2026.04\n=> ");

        let first = console
            .find(&[Pattern::anywhere(b"=> ")])
            .expect("the prompt arrived");
        console.consume(&first);
        assert!(
            console.find(&[Pattern::anywhere(b"=> ")]).is_none(),
            "the prompt in the transcript is behind the cursor and must not match again"
        );

        console.push(b"version\r\nU-Boot 2026.04\n=> ");
        let second = console
            .find(&[Pattern::anywhere(b"=> ")])
            .expect("the next prompt arrived");
        assert!(
            second.start > first.end,
            "the second prompt is a later one, not the first found again"
        );
    }

    /// Skipping to the end hides everything pushed so far from the next search, and
    /// keeps it in the transcript. Bytes pushed afterward are found as usual.
    #[test]
    fn skipping_to_the_end_hides_what_was_pushed_and_keeps_the_transcript() {
        let mut console = Console::new();
        console.push(b"CCCC\x06\x06");
        console.skip_to_end();
        assert!(
            console.find(&[Pattern::anywhere(b"CCCC")]).is_none(),
            "behind the cursor now"
        );
        assert_eq!(
            console.transcript(),
            b"CCCC\x06\x06",
            "still in the transcript"
        );

        console.push(b"CCCC");
        let found = console
            .find(&[Pattern::anywhere(b"CCCC")])
            .expect("a later run");
        assert_eq!(found.start, 6);
    }

    /// The earliest occurrence wins, whatever order the patterns are listed in. A
    /// board that is counting down prints the banner and later the prompt. A board
    /// already at a prompt never prints the banner. A wait on both must resolve by
    /// which one the far end produced, which a loop of `contains` cannot do.
    #[test]
    fn the_earliest_occurrence_wins_whatever_order_it_was_listed_in() {
        let banner = Pattern::anywhere(b"Hit any key to stop autoboot");
        let prompt = Pattern::anywhere(b"=> ");

        let mut counting = Console::new();
        counting.push(b"Hit any key to stop autoboot:  2 \n=> ");
        // The prompt is listed first, and the banner still wins: it came first.
        let found = counting.find(&[prompt, banner]).expect("both are there");
        assert_eq!(
            found.pattern, 1,
            "the banner is what the board produced first"
        );

        let mut at_prompt = Console::new();
        at_prompt.push(b"=> ");
        let found = at_prompt
            .find(&[prompt, banner])
            .expect("the prompt is there");
        assert_eq!(found.pattern, 0, "this board never printed a countdown");
    }

    /// Two patterns starting at the same byte: the longer one is the more
    /// specific match, and it is the one reported.
    #[test]
    fn a_tie_goes_to_the_longer_pattern() {
        let mut console = Console::new();
        console.push(b"boot_targets=mmc0\n");

        let found = console
            .find(&[
                Pattern::anywhere(b"boot_targets"),
                Pattern::anywhere(b"boot_targets=mmc0"),
            ])
            .expect("both start at the same byte");
        assert_eq!(found.pattern, 1);
        assert_eq!(console.matched(&found), b"boot_targets=mmc0");
    }

    /// A pattern split across two arrivals still matches. A serial read has no
    /// framing to align to, and the accumulator makes the byte stream searchable
    /// across reads.
    #[test]
    fn a_pattern_split_across_reads_still_matches() {
        let mut console = Console::new();
        console.push(b"Hit any key to sto");
        assert!(
            console
                .find(&[Pattern::anywhere(b"stop autoboot")])
                .is_none()
        );
        console.push(b"p autoboot:  3 ");
        assert!(
            console
                .find(&[Pattern::anywhere(b"stop autoboot")])
                .is_some()
        );
    }

    /// Compaction cannot split a match. The tail here is tiny, and far more than
    /// that arrives. Nothing at or after the cursor is ever dropped, nor the few
    /// bytes just behind it, so a pattern that straddles the point where a cut
    /// would fall still matches.
    #[test]
    fn compaction_drops_only_what_the_cursor_has_passed() {
        let mut console = Console::with_tail(16);

        console.push(&[b'.'; 200]);
        assert!(
            !console.truncated(),
            "nothing has been consumed, so nothing may be dropped"
        );
        assert_eq!(console.transcript().len(), 200);

        // Consume the first 150 bytes. Only those may go, less the lookbehind.
        console.consume(&Match {
            pattern: 0,
            start: 0,
            end: 150,
        });
        console.push(b"=> ");
        assert!(console.truncated(), "the passed-over bytes were dropped");
        assert_eq!(
            console.transcript().len(),
            LOOKBEHIND + 50 + 3,
            "the lookbehind, the unconsumed bytes, and the prompt are kept"
        );

        // And the offsets still line up after the drop.
        let found = console
            .find(&[Pattern::anywhere(b"=> ")])
            .expect("the prompt is retained");
        assert_eq!(found.end, console.stream_len());
        assert_eq!(console.matched(&found), b"=> ");
    }

    /// What lay between the cursor and the prompt is a command's output. A match
    /// reports where it starts, as well as where it ends, so that a caller can read
    /// that output.
    #[test]
    fn the_bytes_before_a_match_are_the_output() {
        let mut console = Console::new();
        console.push(b"printenv boot_targets\r\nboot_targets=mmc0 usb0\r\n=> ");

        let echo = console
            .find(&[Pattern::anywhere(b"printenv boot_targets")])
            .expect("the echo");
        console.consume(&echo);

        let prompt = console
            .find(&[Pattern::anywhere(b"=> ")])
            .expect("the prompt");
        assert_eq!(console.before(&prompt), b"\r\nboot_targets=mmc0 usb0\r\n");
    }

    /// An empty pattern names nothing. If it matched everywhere, a wait on it would
    /// return at once, every time. A caller that passed one by accident never
    /// intends that.
    #[test]
    fn an_empty_pattern_matches_nothing() {
        let mut console = Console::new();
        console.push(b"=> ");
        assert!(console.find(&[Pattern::anywhere(b"")]).is_none());
        // And it does not spoil a real pattern beside it.
        let found = console
            .find(&[Pattern::anywhere(b""), Pattern::anywhere(b"=> ")])
            .expect("the real one matches");
        assert_eq!(found.pattern, 1);
    }

    /// An error message is prose. Carriage returns and the countdown's backspaces
    /// would scramble the terminal it is printed to, so they are removed and the
    /// text is kept.
    #[test]
    fn the_tail_is_rendered_for_a_person_to_read() {
        let mut console = Console::new();
        console.push(b"autoboot:  3 \x08\x08\x082 \r\nU-Boot\r\n");
        let text = console.tail_text();
        assert!(text.contains("autoboot:  3 ...2 \nU-Boot\n"), "{text}");
        assert!(!text.contains('\r'), "{text}");
        assert!(
            !text.starts_with("...(earlier"),
            "nothing was dropped: {text}"
        );
    }

    /// Pushes a byte at a time do not each move the transcript. It grows past its
    /// tail until half a tail can be dropped, and is then cut back to the tail.
    #[test]
    fn compaction_waits_for_half_a_tail() {
        let mut console = Console::with_tail(1000);
        console.push(&[b'.'; 1000]);
        console.skip_to_end();
        for grown in 1..=500 {
            console.push(b".");
            console.skip_to_end();
            assert_eq!(console.transcript().len(), 1000 + grown, "nothing dropped");
        }
        console.push(b".");
        assert_eq!(console.transcript().len(), 1000, "cut back to the tail");
        assert_eq!(console.stream_len(), 1501);
    }

    /// A transcript that lost its beginning says so, rather than reading as the
    /// whole of what the board said.
    #[test]
    fn a_compacted_tail_says_it_is_a_tail() {
        let mut console = Console::with_tail(8);
        console.push(&[b'.'; 200]);
        console.consume(&Match {
            pattern: 0,
            start: 0,
            end: 200,
        });
        console.push(b"=> ");
        assert!(console.tail_text().starts_with("...(earlier"));
    }

    /// The defect anchoring exists for. U-Boot's `crc32` prints `==> ` before the
    /// checksum, and `==> ` holds the prompt `=> `. Matched anywhere, the prompt
    /// ends the command at the `=`, and the checksum becomes the next command's
    /// output. Anchored, the match is the real prompt, and the line is whole.
    #[test]
    fn an_anchored_prompt_is_not_found_inside_command_output() {
        let mut console = Console::new();
        console.push(
            b"crc32 0x40000000 0x100\r\n\
              crc32 for 40000000 ... 400000ff ==> e417ec0a\r\n=> ",
        );
        let echo = console
            .find(&[Pattern::anywhere(b"crc32 0x40000000 0x100")])
            .expect("the echo");
        console.consume(&echo);

        let prompt = console
            .find(&[Pattern::line_start(b"=> ")])
            .expect("the real prompt");
        assert_eq!(
            prompt.end,
            console.stream_len(),
            "the last bytes are the prompt"
        );
        assert_eq!(
            text(console.before(&prompt)),
            "\ncrc32 for 40000000 ... 400000ff ==> e417ec0a\n"
        );

        // Unanchored, the same search stops at the `==> `.
        let early = console.find(&[Pattern::anywhere(b"=> ")]).unwrap();
        assert!(early.start < prompt.start);
    }

    /// A value that holds the prompt partway through a line is output, and so is a
    /// custom prompt printed partway through one.
    #[test]
    fn an_anchored_prompt_inside_a_line_is_skipped() {
        let mut console = Console::new();
        console.push(b"bootmenu_9=Reset => factory\r\n=> ");
        let found = console.find(&[Pattern::line_start(b"=> ")]).unwrap();
        assert_eq!(found.end, console.stream_len());

        let mut console = Console::new();
        console.push(b"echo MT7986> \r\nMT7986> \r\nMT7986> ");
        let found = console.find(&[Pattern::line_start(b"MT7986> ")]).unwrap();
        assert_eq!(text(console.before(&found)), "echo MT7986> \n");
    }

    /// A line begins after a line feed, after a carriage return, and at the start
    /// of the stream. U-Boot prints a carriage return and a line feed before a
    /// prompt that follows output, and `<INTERRUPT>` and a line end before the
    /// prompt Ctrl-C brings back.
    #[test]
    fn a_line_begins_after_a_line_end_and_at_the_start_of_the_stream() {
        for transcript in [
            &b"=> "[..],
            b"version\r\n=> ",
            b"<INTERRUPT>\r\n=> ",
            b"countdown\r=> ",
        ] {
            let mut console = Console::new();
            console.push(transcript);
            assert!(
                console.find(&[Pattern::line_start(b"=> ")]).is_some(),
                "{:?}",
                text(transcript)
            );
        }
    }

    /// A boot menu that closes clears the screen and moves the cursor home, and the
    /// prompt follows with no line end before it, after the menu's own text. The
    /// move home begins a line. A color change or a clear moves nothing, so what
    /// came before it decides.
    #[test]
    fn a_control_sequence_to_the_first_column_begins_a_line() {
        for (transcript, begins) in [
            (
                &b"autoboot: 3 \x1b[15;1H\x1b[2K\x1b[?25h\x1b[2J\x1b[1;1H=> "[..],
                true,
            ),
            (b"menu\x1b[H=> ", true),
            (b"menu\x1b[7H=> ", true),
            (b"menu\x1b[1G=> ", true),
            (b"menu\x1b[E=> ", true),
            (b"\r\n\x1b[0m\x1b7\x08=> ", true),
            (b"menu\x1b[2;3H=> ", false),
            (b"menu\x1b[5C=> ", false),
            (b"value\x1b[0m=> ", false),
            (b"value\x1b[2J=> ", false),
        ] {
            let mut console = Console::new();
            console.push(transcript);
            assert_eq!(
                console.find(&[Pattern::line_start(b"=> ")]).is_some(),
                begins,
                "{:?}",
                String::from_utf8_lossy(transcript)
            );
        }
    }

    /// The judgement survives compaction. The byte before the cursor is kept, so a
    /// prompt at the cursor is still judged by what came before it.
    #[test]
    fn anchoring_reads_what_compaction_kept_behind_the_cursor() {
        for (before, begins) in [(&b"\r\n"[..], true), (b"==", false)] {
            let mut console = Console::with_tail(4);
            let mut stream = vec![b'.'; 300];
            stream.extend_from_slice(before);
            console.push(&stream);
            console.skip_to_end();
            console.push(b"=> ");
            assert!(console.truncated(), "compaction ran");
            assert_eq!(
                console.find(&[Pattern::line_start(b"=> ")]).is_some(),
                begins,
                "after {:?}",
                text(before)
            );
        }
    }

    /// Earliest-wins and anchoring together. A prompt partway through a line is
    /// not a match at all, so a banner later in the stream is what the wait finds.
    #[test]
    fn an_unanchored_occurrence_does_not_win_the_earliest_place() {
        let mut console = Console::new();
        console.push(b"a=> b\r\nHit any key to stop autoboot: 2 ");
        let found = console
            .find(&[
                Pattern::line_start(b"=> "),
                Pattern::anywhere(b"Hit any key to stop autoboot"),
            ])
            .expect("the banner");
        assert_eq!(found.pattern, 1);
    }

    /// A pattern is bytes, and the escapes can write any byte.
    #[test]
    fn escapes_name_the_bytes_they_say_they_do() {
        assert_eq!(unescape("=> ").unwrap(), b"=> ");
        assert_eq!(unescape(r"a\nb").unwrap(), b"a\nb");
        assert_eq!(unescape(r"\r\n").unwrap(), b"\r\n");
        assert_eq!(unescape(r"\x1b[0m").unwrap(), b"\x1b[0m");
        assert_eq!(unescape(r"back\\slash").unwrap(), br"back\slash");
        assert_eq!(unescape(r"\0").unwrap(), b"\0");
    }

    /// An escape that names nothing is a typo, and a typo becomes a pattern that
    /// can never match. Refusing it where it was typed is cheaper than spending a
    /// whole budget against a board that was answering all along.
    #[test]
    fn an_escape_that_names_nothing_is_refused() {
        assert!(unescape(r"\q").is_err());
        assert!(unescape(r"\x").is_err());
        assert!(unescape(r"\xzz").is_err());
        assert!(unescape("ends in a backslash\\").is_err());
    }
}
