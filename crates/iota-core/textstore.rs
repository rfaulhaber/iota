//! The text storage abstraction behind [`Buffer`](crate::buffer::Buffer).
//!
//! [`TextStore`] is the seam that lets the rope backing be replaced (e.g. by a
//! CRDT-backed store for collaborative editing) without touching the Lua API
//! or the editing pipeline (DESIGN §2.2, decision #10). [`RopeyStore`] is the
//! only Phase 1 implementation.
//!
//! The trait deliberately exposes only *primitive* operations: raw
//! insert/remove and position queries, all in **byte offsets**. Batch
//! normalization, overlap resolution, versioning, and undo recording live one
//! level up in [`Buffer`](crate::buffer::Buffer) so they are written once
//! rather than per backend.

use std::fmt::Debug;

use ropey::{Rope, RopeSlice};

use crate::edit::ByteRange;

/// Byte-oriented text storage. Offsets are byte offsets on UTF-8 boundaries.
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
    /// another thread (`docs/async-loop.org` AL1-6) — the snapshot and the
    /// live store diverge independently from the moment this returns, and a
    /// future CRDT-backed store must satisfy that cheaply too (§2.2,
    /// decision #10).
    fn clone_box(&self) -> Box<dyn TextStore>;
}

/// A [`TextStore`] backed by a [`ropey::Rope`].
#[derive(Debug, Clone, Default)]
pub struct RopeyStore {
    rope: Rope,
}

impl RopeyStore {
    pub fn new() -> Self {
        Self { rope: Rope::new() }
    }

    pub fn from_text(text: &str) -> Self {
        Self {
            rope: Rope::from_str(text),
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
    }

    fn remove(&mut self, range: ByteRange) {
        let start = self.rope.byte_to_char(range.start);
        let end = self.rope.byte_to_char(range.end);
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

    fn char_at(&self, byte: usize) -> char {
        self.rope.char(self.rope.byte_to_char(byte))
    }

    fn is_char_boundary(&self, byte: usize) -> bool {
        // `byte_to_char` rounds a non-boundary byte down to the char that
        // contains it; round-tripping back to a byte only matches when `byte`
        // was itself a boundary.
        byte <= self.rope.len_bytes()
            && self.rope.char_to_byte(self.rope.byte_to_char(byte)) == byte
    }

    fn chunk_at_byte(&self, byte: usize) -> (&str, usize) {
        let (chunk, start, _, _) = self.rope.chunk_at_byte(byte);
        (chunk, start)
    }

    fn clone_box(&self) -> Box<dyn TextStore> {
        Box::new(self.clone())
    }
}

/// Byte length of a line slice excluding a trailing `\n` or `\r\n`.
fn strip_line_ending_byte_len(line: RopeSlice<'_>) -> usize {
    let nchars = line.len_chars();
    let mut len = line.len_bytes();
    if nchars > 0 && line.char(nchars - 1) == '\n' {
        len -= 1; // '\n' is one byte
        if nchars > 1 && line.char(nchars - 2) == '\r' {
            len -= 1; // '\r' is one byte
        }
    }
    len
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
}
