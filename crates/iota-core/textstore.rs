//! The text storage abstraction behind [`Buffer`](crate::buffer::Buffer).
//!
//! [`TextStore`] lets the rope backing be replaced (e.g. by a CRDT-backed
//! store for collaborative editing) without touching the Lua API or the
//! editing pipeline (DESIGN §2.2, decision #10). [`RopeyStore`] is the only
//! Phase 1 implementation.
//!
//! The trait exposes only *primitive* operations: raw insert/remove and
//! position queries, all in **byte offsets**. Batch normalization, overlap
//! resolution, versioning, and undo recording are done one level up in
//! [`Buffer`](crate::buffer::Buffer), so they are written once rather than
//! per backend.

use std::fmt::Debug;

use ropey::{Rope, RopeSlice};

use crate::edit::ByteRange;

/// Byte-oriented text storage. Offsets are byte offsets on UTF-8 boundaries.
///
/// A line ends at LF, CRLF or a lone CR and nowhere else: the language server
/// protocol's set, so a line number means the same line to iota and to a
/// server. Form feed, VT, NEL, LS and PS are ordinary characters inside a
/// line. Tree-sitter ends a row at LF only; [`row_col`](TextStore::row_col)
/// is the conversion into its coordinates.
///
/// Callers are responsible for passing valid, on-boundary offsets;
/// [`Buffer`](crate::buffer::Buffer) validates before delegating here.
pub trait TextStore: Debug + Send + Sync {
    /// Total length in bytes.
    fn len_bytes(&self) -> usize;

    /// Number of lines (a trailing newline yields a final empty line).
    fn len_lines(&self) -> usize;

    /// The text in `range` as an owned `String`.
    fn slice(&self, range: ByteRange) -> String;

    /// Insert `text` at byte offset `at`.
    fn insert(&mut self, at: usize, text: &str);

    /// Remove the byte range `range`.
    fn remove(&mut self, range: ByteRange);

    /// The 0-indexed line containing byte offset `byte`.
    fn byte_to_line(&self, byte: usize) -> usize;

    /// The byte offset of the start of line `line`.
    fn line_to_byte(&self, line: usize) -> usize;

    /// The byte length of line `line`'s content, excluding its line ending.
    fn line_content_len_bytes(&self, line: usize) -> usize;

    /// The full text of line `line`, including its line ending if present.
    fn line_text(&self, line: usize) -> String;

    /// `byte` as a `(row, byte column)` in tree-sitter's coordinates, whose
    /// rows end at LF alone.
    fn row_col(&self, byte: usize) -> (usize, usize);

    /// Whether every line ends at an LF, making tree-sitter's row numbers the
    /// store's own line numbers. False exactly when the text holds a lone CR.
    fn rows_are_lines(&self) -> bool;

    /// The number of UTF-16 code units before `byte`, which must be a
    /// character boundary.
    fn byte_to_utf16(&self, byte: usize) -> usize;

    /// The byte offset of the character holding UTF-16 code unit `unit`
    /// (`0..=` the text's length in units). A unit inside a surrogate pair
    /// maps to the pair's start.
    fn utf16_to_byte(&self, unit: usize) -> usize;

    /// The character whose first byte is at `byte` (which must be a boundary).
    fn char_at(&self, byte: usize) -> char;

    /// Whether `byte` lies on a UTF-8 character boundary (or at the end).
    fn is_char_boundary(&self, byte: usize) -> bool;

    /// The contiguous text chunk containing byte offset `byte`, with the
    /// chunk's starting byte offset. `byte == len_bytes()` is valid and may
    /// yield an offset placing it at the chunk's end. Backends choose their
    /// own chunk granularity (a rope returns its leaves); consumers must only
    /// assume chunks tile the text in order.
    fn chunk_at_byte(&self, byte: usize) -> (&str, usize);

    /// A cheap snapshot of the store's current contents: a structural clone,
    /// not a byte copy. This is the primitive background parsing hands to
    /// another thread (`docs/async-loop.org` AL1-6). The snapshot and the
    /// live store diverge independently from the moment this returns, and a
    /// future CRDT-backed store must satisfy that cheaply too (§2.2,
    /// decision #10).
    fn clone_box(&self) -> Box<dyn TextStore>;
}

/// A [`TextStore`] backed by a [`ropey::Rope`].
#[derive(Debug, Clone, Default)]
pub struct RopeyStore {
    rope: Rope,
    /// LF bytes in the rope. Ropey counts line breaks of every kind, so the
    /// difference between the two counts identifies a text with lone CRs in
    /// O(1).
    line_feeds: usize,
}

fn count_line_feeds(text: &str) -> usize {
    text.bytes().filter(|&byte| byte == b'\n').count()
}

impl RopeyStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_text(text: &str) -> Self {
        Self {
            rope: Rope::from_str(text),
            line_feeds: count_line_feeds(text),
        }
    }
}

impl TextStore for RopeyStore {
    fn len_bytes(&self) -> usize {
        self.rope.len_bytes()
    }

    fn len_lines(&self) -> usize {
        self.rope.len_lines()
    }

    fn slice(&self, range: ByteRange) -> String {
        self.rope.byte_slice(range).to_string()
    }

    fn insert(&mut self, at: usize, text: &str) {
        let char_idx = self.rope.byte_to_char(at);
        self.rope.insert(char_idx, text);
        self.line_feeds += count_line_feeds(text);
    }

    fn remove(&mut self, range: ByteRange) {
        let start = self.rope.byte_to_char(range.start);
        let end = self.rope.byte_to_char(range.end);
        self.line_feeds -= self
            .rope
            .slice(start..end)
            .chunks()
            .map(count_line_feeds)
            .sum::<usize>();
        self.rope.remove(start..end);
    }

    fn byte_to_line(&self, byte: usize) -> usize {
        self.rope.byte_to_line(byte)
    }

    fn line_to_byte(&self, line: usize) -> usize {
        self.rope.line_to_byte(line)
    }

    fn line_content_len_bytes(&self, line: usize) -> usize {
        strip_line_ending_byte_len(self.rope.line(line))
    }

    fn line_text(&self, line: usize) -> String {
        self.rope.line(line).to_string()
    }

    fn row_col(&self, byte: usize) -> (usize, usize) {
        if self.rows_are_lines() {
            let line = self.rope.byte_to_line(byte);
            return (line, byte - self.rope.line_to_byte(line));
        }
        // No index counts LFs alone, so a text with lone CRs needs a scan.
        let mut row = 0;
        let mut row_start = 0;
        let mut at = 0;
        for chunk in self.rope.byte_slice(..byte).chunks() {
            row += count_line_feeds(chunk);
            if let Some(last) = chunk.rfind('\n') {
                row_start = at + last + 1;
            }
            at += chunk.len();
        }
        (row, byte - row_start)
    }

    fn rows_are_lines(&self) -> bool {
        self.rope.len_lines() == self.line_feeds + 1
    }

    fn byte_to_utf16(&self, byte: usize) -> usize {
        self.rope.char_to_utf16_cu(self.rope.byte_to_char(byte))
    }

    fn utf16_to_byte(&self, unit: usize) -> usize {
        self.rope.char_to_byte(self.rope.utf16_cu_to_char(unit))
    }

    fn char_at(&self, byte: usize) -> char {
        self.rope.char(self.rope.byte_to_char(byte))
    }

    fn is_char_boundary(&self, byte: usize) -> bool {
        // A character never spans two chunks. Asking the one that holds `byte`
        // takes a single descent, which a caller creating marks by the ten
        // thousand notices.
        if byte > self.rope.len_bytes() {
            return false;
        }
        let (chunk, start, _, _) = self.rope.chunk_at_byte(byte);
        chunk.is_char_boundary(byte - start)
    }

    fn chunk_at_byte(&self, byte: usize) -> (&str, usize) {
        let (chunk, start, _, _) = self.rope.chunk_at_byte(byte);
        (chunk, start)
    }

    fn clone_box(&self) -> Box<dyn TextStore> {
        Box::new(self.clone())
    }
}

/// Byte length of a line slice excluding its line ending (`\n`, `\r\n` or a
/// lone `\r`, all of them one byte per character).
fn strip_line_ending_byte_len(line: RopeSlice<'_>) -> usize {
    let len = line.len_bytes();
    let from_end = |n: usize| line.get_byte(len.checked_sub(n)?);
    match from_end(1) {
        Some(b'\n') if from_end(2) == Some(b'\r') => len - 2,
        Some(b'\n' | b'\r') => len - 1,
        _ => len,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn clone_box_is_isolated_from_later_mutation_of_the_original() {
        let mut store: Box<dyn TextStore> = Box::new(RopeyStore::from_text("hello world"));
        let snapshot = store.clone_box();

        store.insert(5, ", there");
        store.remove(0..2);

        assert_eq!(snapshot.slice(0..snapshot.len_bytes()), "hello world");
        assert_eq!(store.slice(0..store.len_bytes()), "llo, there world");
    }

    /// Characters that end a line in one model or another, with fillers of
    /// every UTF-8 and UTF-16 width.
    const ALPHABET: [&str; 12] = [
        "\r", "\n", "\r\n", "\u{b}", "\u{c}", "\u{85}", "\u{2028}", "\u{2029}", "x", "é", "漢",
        "😀",
    ];

    fn step(seed: &mut u64) -> usize {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (*seed >> 33) as usize
    }

    /// Line contents by the language server protocol's rule.
    fn protocol_lines(text: &str) -> Vec<String> {
        text.replace("\r\n", "\n")
            .split(['\n', '\r'])
            .map(str::to_owned)
            .collect()
    }

    /// Every line of `store`, and the positions at every `stride`th
    /// character, against a scan of its text.
    fn check_against_a_scan(store: &RopeyStore, stride: usize) {
        let text = store.slice(0..store.len_bytes());
        let lines = protocol_lines(&text);
        assert_eq!(store.len_lines(), lines.len(), "{text:?}");
        for (line, content) in lines.iter().enumerate() {
            let start = store.line_to_byte(line);
            let end = start + store.line_content_len_bytes(line);
            assert_eq!(&text[start..end], content, "line {line} of {text:?}");
        }
        assert_eq!(
            store.rows_are_lines(),
            !text.replace("\r\n", "\n").contains('\r'),
            "{text:?}"
        );
        for (byte, _) in text
            .char_indices()
            .step_by(stride)
            .chain([(text.len(), ' ')])
        {
            let before = &text[..byte];
            let row = before.matches('\n').count();
            let row_start = before.rfind('\n').map_or(0, |last| last + 1);
            assert_eq!(store.row_col(byte), (row, byte - row_start), "{text:?}");
            let units = before.encode_utf16().count();
            assert_eq!(store.byte_to_utf16(byte), units, "{text:?}");
            assert_eq!(store.utf16_to_byte(units), byte, "{text:?}");
        }
    }

    fn edit_at_random(store: &mut RopeyStore, seed: &mut u64) {
        let len = store.len_bytes();
        let at = (0..=step(seed) % (len + 1))
            .rev()
            .find(|&byte| store.is_char_boundary(byte))
            .unwrap();
        if step(seed).is_multiple_of(3) {
            let end = (at + step(seed) % 5..=len)
                .find(|&byte| store.is_char_boundary(byte))
                .unwrap_or(len);
            store.remove(at..end);
        } else {
            let text: String = (0..1 + step(seed) % 3)
                .map(|_| ALPHABET[step(seed) % ALPHABET.len()])
                .collect();
            store.insert(at, &text);
        }
    }

    #[test]
    fn lines_rows_and_utf16_units_agree_with_a_scan_after_any_edit() {
        let mut seed = 7;
        let mut store = RopeyStore::from_text("a\rb\r\nc\n");
        for _ in 0..1000 {
            if store.len_bytes() > 80 {
                store.remove(0..store.len_bytes());
            }
            edit_at_random(&mut store, &mut seed);
            check_against_a_scan(&store, 1);
        }
        // Across rope leaves, where a CRLF can be split between two of them.
        let text: String = (0..6000)
            .map(|_| ALPHABET[step(&mut seed) % ALPHABET.len()])
            .collect();
        let mut store = RopeyStore::from_text(&text);
        for _ in 0..30 {
            for _ in 0..10 {
                edit_at_random(&mut store, &mut seed);
            }
            check_against_a_scan(&store, 501);
        }
    }

    #[test]
    fn a_unit_inside_a_surrogate_pair_answers_its_character() {
        let store = RopeyStore::from_text("a😀b");
        assert_eq!(store.utf16_to_byte(2), 1);
        assert_eq!(store.utf16_to_byte(3), 5);
    }
}
