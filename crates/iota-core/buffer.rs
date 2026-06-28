use camino::{Utf8Path, Utf8PathBuf};
use ropey::Rope;
use slotmap::new_key_type;

use crate::encoding::Encoding;
use crate::error::{Error, Result};

new_key_type! {
    /// Stable identifier for a buffer within the editor.
    pub struct BufferId;
}

#[derive(Debug, Clone)]
pub struct Buffer {
    rope: Rope,
    file_path: Option<Utf8PathBuf>,
    modified: bool,
    encoding: Encoding,
    /// Set when the buffer was loaded from a file containing invalid byte
    /// sequences for its encoding. Save is refused while this flag is true
    /// so we don't silently round-trip lossy transformations.
    lossy_load: bool,
}

impl Default for Buffer {
    fn default() -> Self {
        Self {
            rope: Rope::new(),
            file_path: None,
            modified: false,
            encoding: Encoding::default(),
            lossy_load: false,
        }
    }
}

impl From<&str> for Buffer {
    fn from(text: &str) -> Self {
        Self {
            rope: Rope::from_str(text),
            file_path: None,
            modified: false,
            encoding: Encoding::default(),
            lossy_load: false,
        }
    }
}

impl Buffer {
    pub fn new() -> Self {
        Self::default()
    }

    // ── Editing ──────────────────────────────────────────────────────

    /// Insert `text` at the given char offset.
    ///
    /// Valid offsets are `0..=len_chars()` (inserting at `len_chars()` appends).
    pub fn insert(&mut self, char_offset: usize, text: &str) -> Result<()> {
        let len = self.rope.len_chars();
        if char_offset > len {
            return Err(Error::OffsetOutOfBounds {
                offset: char_offset,
                len,
            });
        }
        self.rope.insert(char_offset, text);
        self.modified = true;
        Ok(())
    }

    /// Delete the char range `start..end`.
    ///
    /// Deleting an empty range (`start == end`) is a no-op.
    pub fn delete(&mut self, start: usize, end: usize) -> Result<()> {
        if start > end {
            return Err(Error::InvalidRange { start, end });
        }
        let len = self.rope.len_chars();
        if end > len {
            return Err(Error::OffsetOutOfBounds { offset: end, len });
        }
        if start == end {
            return Ok(());
        }
        self.rope.remove(start..end);
        self.modified = true;
        Ok(())
    }

    // ── Text Retrieval ───────────────────────────────────────────────

    /// Return the entire buffer contents as a `String`.
    pub fn text(&self) -> String {
        self.rope.to_string()
    }

    /// Return the char range `start..end` as a `String`.
    pub fn slice(&self, start: usize, end: usize) -> Result<String> {
        if start > end {
            return Err(Error::InvalidRange { start, end });
        }
        let len = self.rope.len_chars();
        if end > len {
            return Err(Error::OffsetOutOfBounds { offset: end, len });
        }
        Ok(self.rope.slice(start..end).to_string())
    }

    /// Return the character at the given char offset.
    pub fn char_at(&self, char_offset: usize) -> Result<char> {
        let len = self.rope.len_chars();
        if char_offset >= len {
            return Err(Error::OffsetOutOfBounds {
                offset: char_offset,
                len,
            });
        }
        Ok(self.rope.char(char_offset))
    }

    /// Return the contents of the given line (including its line ending, if any).
    ///
    /// Lines are 0-indexed.
    pub fn line(&self, line_idx: usize) -> Result<String> {
        let count = self.rope.len_lines();
        if line_idx >= count {
            return Err(Error::LineIndexOutOfBounds {
                index: line_idx,
                count,
            });
        }
        Ok(self.rope.line(line_idx).to_string())
    }

    // ── Measurements ─────────────────────────────────────────────────

    pub fn len_chars(&self) -> usize {
        self.rope.len_chars()
    }

    pub fn len_bytes(&self) -> usize {
        self.rope.len_bytes()
    }

    pub fn len_lines(&self) -> usize {
        self.rope.len_lines()
    }

    pub fn is_empty(&self) -> bool {
        self.rope.len_chars() == 0
    }

    /// Number of chars in the line's content, excluding its line ending.
    ///
    /// This is the maximum valid column value for `line_col_to_char`.
    pub fn line_content_len(&self, line_idx: usize) -> Result<usize> {
        let count = self.rope.len_lines();
        if line_idx >= count {
            return Err(Error::LineIndexOutOfBounds {
                index: line_idx,
                count,
            });
        }
        let line = self.rope.line(line_idx);
        Ok(strip_line_ending_len(line))
    }

    // ── Position Conversion ──────────────────────────────────────────

    /// Return the 0-indexed line number for the given char offset.
    ///
    /// Accepts `0..=len_chars()` (the end-of-buffer position returns the last line).
    pub fn char_to_line(&self, char_offset: usize) -> Result<usize> {
        let len = self.rope.len_chars();
        if char_offset > len {
            return Err(Error::OffsetOutOfBounds {
                offset: char_offset,
                len,
            });
        }
        Ok(self.rope.char_to_line(char_offset))
    }

    /// Convert a char offset to a (line, col) pair, both 0-indexed.
    ///
    /// The column is measured in chars from the start of the line.
    pub fn char_to_line_col(&self, char_offset: usize) -> Result<(usize, usize)> {
        let len = self.rope.len_chars();
        if char_offset > len {
            return Err(Error::OffsetOutOfBounds {
                offset: char_offset,
                len,
            });
        }
        let line = self.rope.char_to_line(char_offset);
        let line_start = self.rope.line_to_char(line);
        let col = char_offset - line_start;
        Ok((line, col))
    }

    /// Convert a (line, col) pair to a char offset, both 0-indexed.
    ///
    /// The column is clamped to the line's content length (excluding line ending).
    /// Columns beyond the content are rejected with `ColumnOutOfBounds`.
    pub fn line_col_to_char(&self, line: usize, col: usize) -> Result<usize> {
        let line_count = self.rope.len_lines();
        if line >= line_count {
            return Err(Error::LineIndexOutOfBounds {
                index: line,
                count: line_count,
            });
        }
        let line_start = self.rope.line_to_char(line);
        let line_slice = self.rope.line(line);
        let content_len = strip_line_ending_len(line_slice);
        if col > content_len {
            return Err(Error::ColumnOutOfBounds {
                line,
                col,
                line_len: content_len,
            });
        }
        Ok(line_start + col)
    }

    /// Return the char offset of the start of the given line.
    pub fn line_to_char(&self, line_idx: usize) -> Result<usize> {
        let count = self.rope.len_lines();
        if line_idx >= count {
            return Err(Error::LineIndexOutOfBounds {
                index: line_idx,
                count,
            });
        }
        Ok(self.rope.line_to_char(line_idx))
    }

    // ── Metadata ─────────────────────────────────────────────────────

    pub fn file_path(&self) -> Option<&Utf8Path> {
        self.file_path.as_deref()
    }

    pub fn set_file_path(&mut self, path: Option<Utf8PathBuf>) {
        self.file_path = path;
    }

    pub fn is_modified(&self) -> bool {
        self.modified
    }

    pub fn set_modified(&mut self, modified: bool) {
        self.modified = modified;
    }

    pub fn encoding(&self) -> Encoding {
        self.encoding
    }

    /// Override the buffer's encoding (e.g. user picks "save as UTF-8").
    pub fn set_encoding(&mut self, encoding: Encoding) {
        self.encoding = encoding;
    }

    /// Whether the buffer was loaded with lossy decoding.
    ///
    /// Save will refuse while this is true. Call
    /// [`acknowledge_lossy_load`](Self::acknowledge_lossy_load) once the
    /// user has accepted that saving will not preserve the original bytes.
    pub fn is_lossy_load(&self) -> bool {
        self.lossy_load
    }

    /// Clear the `lossy_load` flag, allowing save to proceed.
    pub fn acknowledge_lossy_load(&mut self) {
        self.lossy_load = false;
    }

    /// Construct a freshly loaded buffer.
    ///
    /// Used by `io::load_buffer`; not intended for general callers. Sets
    /// `modified = false` because newly loaded content matches disk.
    pub fn from_loaded(
        text: &str,
        file_path: Option<Utf8PathBuf>,
        encoding: Encoding,
        lossy_load: bool,
    ) -> Self {
        Self {
            rope: Rope::from_str(text),
            file_path,
            modified: false,
            encoding,
            lossy_load,
        }
    }
}

/// Return the number of content chars in a line slice (excluding trailing line endings).
fn strip_line_ending_len(line: ropey::RopeSlice<'_>) -> usize {
    let mut len = line.len_chars();
    if len > 0 && line.char(len - 1) == '\n' {
        len -= 1;
    }
    if len > 0 && line.char(len - 1) == '\r' {
        len -= 1;
    }
    len
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    // ── Construction ─────────────────────────────────────────────────

    #[test]
    fn new_buffer_is_empty() {
        let buf = Buffer::new();
        assert!(buf.is_empty());
        assert_eq!(buf.len_chars(), 0);
        assert_eq!(buf.len_lines(), 1);
        assert!(!buf.is_modified());
    }

    #[test]
    fn from_str_preserves_content() {
        let buf = Buffer::from("hello\nworld");
        assert_eq!(buf.text(), "hello\nworld");
        assert_eq!(buf.len_chars(), 11);
        assert_eq!(buf.len_lines(), 2);
        assert!(!buf.is_modified());
    }

    // ── Insert ───────────────────────────────────────────────────────

    #[test]
    fn insert_at_beginning() {
        let mut buf = Buffer::from("world");
        buf.insert(0, "hello ").ok();
        assert_eq!(buf.text(), "hello world");
        assert!(buf.is_modified());
    }

    #[test]
    fn insert_at_end() {
        let mut buf = Buffer::from("hello");
        buf.insert(5, " world").ok();
        assert_eq!(buf.text(), "hello world");
    }

    #[test]
    fn insert_in_middle() {
        let mut buf = Buffer::from("hllo");
        buf.insert(1, "e").ok();
        assert_eq!(buf.text(), "hello");
    }

    #[test]
    fn insert_out_of_bounds() {
        let mut buf = Buffer::from("hi");
        let err = buf.insert(10, "x").unwrap_err();
        assert!(matches!(
            err,
            Error::OffsetOutOfBounds { offset: 10, len: 2 }
        ));
    }

    #[test]
    fn insert_into_empty_buffer() {
        let mut buf = Buffer::new();
        buf.insert(0, "hello").ok();
        assert_eq!(buf.text(), "hello");
    }

    // ── Delete ───────────────────────────────────────────────────────

    #[test]
    fn delete_range() {
        let mut buf = Buffer::from("hello world");
        buf.delete(5, 11).ok();
        assert_eq!(buf.text(), "hello");
        assert!(buf.is_modified());
    }

    #[test]
    fn delete_empty_range_is_noop() {
        let mut buf = Buffer::from("hello");
        buf.delete(2, 2).ok();
        assert_eq!(buf.text(), "hello");
        assert!(!buf.is_modified());
    }

    #[test]
    fn delete_invalid_range() {
        let mut buf = Buffer::from("hello");
        let err = buf.delete(3, 1).unwrap_err();
        assert!(matches!(err, Error::InvalidRange { start: 3, end: 1 }));
    }

    #[test]
    fn delete_out_of_bounds() {
        let mut buf = Buffer::from("hi");
        let err = buf.delete(0, 10).unwrap_err();
        assert!(matches!(
            err,
            Error::OffsetOutOfBounds { offset: 10, len: 2 }
        ));
    }

    // ── Text Retrieval ───────────────────────────────────────────────

    #[test]
    fn slice_returns_substring() {
        let buf = Buffer::from("hello world");
        assert_eq!(buf.slice(0, 5).ok(), Some("hello".into()));
        assert_eq!(buf.slice(6, 11).ok(), Some("world".into()));
    }

    #[test]
    fn slice_empty_range() {
        let buf = Buffer::from("hello");
        assert_eq!(buf.slice(2, 2).ok(), Some(String::new()));
    }

    #[test]
    fn char_at_returns_correct_char() {
        let buf = Buffer::from("héllo");
        assert_eq!(buf.char_at(0).ok(), Some('h'));
        assert_eq!(buf.char_at(1).ok(), Some('é'));
        assert_eq!(buf.char_at(2).ok(), Some('l'));
    }

    #[test]
    fn char_at_out_of_bounds() {
        let buf = Buffer::from("hi");
        assert!(buf.char_at(2).is_err());
    }

    #[test]
    fn line_returns_content_with_ending() {
        let buf = Buffer::from("hello\nworld\n");
        assert_eq!(buf.line(0).ok(), Some("hello\n".into()));
        assert_eq!(buf.line(1).ok(), Some("world\n".into()));
        // ropey reports a trailing empty line after the final \n
        assert_eq!(buf.line(2).ok(), Some(String::new()));
    }

    #[test]
    fn line_out_of_bounds() {
        let buf = Buffer::from("hello");
        assert!(buf.line(1).is_err());
    }

    // ── Line Content Length ──────────────────────────────────────────

    #[test]
    fn line_content_len_strips_lf() {
        let buf = Buffer::from("hello\nworld\n");
        assert_eq!(buf.line_content_len(0).ok(), Some(5)); // "hello" without \n
        assert_eq!(buf.line_content_len(1).ok(), Some(5)); // "world" without \n
        assert_eq!(buf.line_content_len(2).ok(), Some(0)); // empty trailing line
    }

    #[test]
    fn line_content_len_strips_crlf() {
        let buf = Buffer::from("hello\r\nworld\r\n");
        assert_eq!(buf.line_content_len(0).ok(), Some(5));
        assert_eq!(buf.line_content_len(1).ok(), Some(5));
    }

    #[test]
    fn line_content_len_no_ending() {
        let buf = Buffer::from("hello");
        assert_eq!(buf.line_content_len(0).ok(), Some(5));
    }

    // ── Position Conversion ──────────────────────────────────────────

    #[test]
    fn char_to_line_basic() {
        let buf = Buffer::from("hello\nworld\nfoo");
        assert_eq!(buf.char_to_line(0).ok(), Some(0)); // 'h'
        assert_eq!(buf.char_to_line(5).ok(), Some(0)); // '\n'
        assert_eq!(buf.char_to_line(6).ok(), Some(1)); // 'w'
        assert_eq!(buf.char_to_line(12).ok(), Some(2)); // 'f'
    }

    #[test]
    fn char_to_line_at_end_of_buffer() {
        let buf = Buffer::from("hello\n");
        // char offset 6 == len_chars(), should be the trailing empty line
        assert_eq!(buf.char_to_line(6).ok(), Some(1));
    }

    #[test]
    fn char_to_line_col_basic() {
        let buf = Buffer::from("hello\nworld");
        assert_eq!(buf.char_to_line_col(0).ok(), Some((0, 0)));
        assert_eq!(buf.char_to_line_col(4).ok(), Some((0, 4)));
        assert_eq!(buf.char_to_line_col(6).ok(), Some((1, 0)));
        assert_eq!(buf.char_to_line_col(10).ok(), Some((1, 4)));
    }

    #[test]
    fn char_to_line_col_at_end_of_buffer() {
        let buf = Buffer::from("hello\nworld");
        // len_chars() = 11, should be (1, 5) — end of "world"
        assert_eq!(buf.char_to_line_col(11).ok(), Some((1, 5)));
    }

    #[test]
    fn line_col_to_char_basic() {
        let buf = Buffer::from("hello\nworld");
        assert_eq!(buf.line_col_to_char(0, 0).ok(), Some(0));
        assert_eq!(buf.line_col_to_char(0, 5).ok(), Some(5)); // end of "hello"
        assert_eq!(buf.line_col_to_char(1, 0).ok(), Some(6));
        assert_eq!(buf.line_col_to_char(1, 5).ok(), Some(11)); // end of "world"
    }

    #[test]
    fn line_col_to_char_end_of_line_with_newline() {
        let buf = Buffer::from("hello\nworld");
        // col 5 on line 0 = end of content (the \n is at char offset 5, but
        // content_len is 5, so col=5 maps to the position just past 'o')
        assert_eq!(buf.line_col_to_char(0, 5).ok(), Some(5));
    }

    #[test]
    fn line_col_to_char_column_out_of_bounds() {
        let buf = Buffer::from("hello\nworld");
        // line 0 has content_len=5, col=6 is out of bounds
        let err = buf.line_col_to_char(0, 6).unwrap_err();
        assert!(matches!(
            err,
            Error::ColumnOutOfBounds {
                line: 0,
                col: 6,
                line_len: 5
            }
        ));
    }

    #[test]
    fn line_col_to_char_line_out_of_bounds() {
        let buf = Buffer::from("hello");
        assert!(buf.line_col_to_char(1, 0).is_err());
    }

    #[test]
    fn line_col_round_trip() {
        let buf = Buffer::from("hello\nworld\nfoo bar\n");
        for offset in 0..buf.len_chars() {
            let (line, col) = buf.char_to_line_col(offset).ok().unwrap();
            let round_tripped = buf.line_col_to_char(line, col).ok().unwrap();
            assert_eq!(
                offset, round_tripped,
                "round trip failed at offset {offset}"
            );
        }
    }

    #[test]
    fn line_col_round_trip_at_end() {
        let buf = Buffer::from("hello");
        let (line, col) = buf.char_to_line_col(5).ok().unwrap(); // end of buffer
        assert_eq!(buf.line_col_to_char(line, col).ok(), Some(5));
    }

    // ── Position Conversion: edge cases ──────────────────────────────

    #[test]
    fn empty_buffer_position_conversion() {
        let buf = Buffer::new();
        assert_eq!(buf.char_to_line(0).ok(), Some(0));
        assert_eq!(buf.char_to_line_col(0).ok(), Some((0, 0)));
        assert_eq!(buf.line_col_to_char(0, 0).ok(), Some(0));
    }

    #[test]
    fn trailing_newline_creates_empty_line() {
        let buf = Buffer::from("hello\n");
        assert_eq!(buf.len_lines(), 2);
        assert_eq!(buf.line_content_len(0).ok(), Some(5));
        assert_eq!(buf.line_content_len(1).ok(), Some(0));
        // cursor at start of empty trailing line
        assert_eq!(buf.line_col_to_char(1, 0).ok(), Some(6));
    }

    #[test]
    fn multibyte_chars_counted_correctly() {
        // "café" = 4 chars (é is one Unicode scalar value)
        let buf = Buffer::from("café");
        assert_eq!(buf.len_chars(), 4);
        assert_eq!(buf.char_at(3).ok(), Some('é'));
        assert_eq!(buf.line_content_len(0).ok(), Some(4));
    }

    #[test]
    fn unicode_characters_counted_correctly() {
        let buf = Buffer::from("我喜欢猫");
        assert_eq!(buf.len_chars(), 4);
        assert_eq!(buf.line_content_len(0).ok(), Some(4));
    }

    // ── Metadata ─────────────────────────────────────────────────────

    #[test]
    fn file_path_default_is_none() {
        let buf = Buffer::new();
        assert!(buf.file_path().is_none());
    }

    #[test]
    fn set_and_get_file_path() {
        let mut buf = Buffer::new();
        buf.set_file_path(Some(Utf8PathBuf::from("/tmp/test.txt")));
        assert_eq!(buf.file_path(), Some(Utf8Path::new("/tmp/test.txt")));
    }

    #[test]
    fn modified_tracks_edits() {
        let mut buf = Buffer::from("hello");
        assert!(!buf.is_modified());
        buf.insert(0, "x").ok();
        assert!(buf.is_modified());
        buf.set_modified(false);
        assert!(!buf.is_modified());
    }

    #[test]
    fn default_encoding_is_utf8() {
        let buf = Buffer::new();
        assert_eq!(buf.encoding(), Encoding::Utf8);
        assert!(!buf.is_lossy_load());
    }

    #[test]
    fn set_encoding_changes_value() {
        let mut buf = Buffer::new();
        buf.set_encoding(Encoding::Utf8Bom);
        assert_eq!(buf.encoding(), Encoding::Utf8Bom);
    }

    #[test]
    fn from_loaded_sets_metadata_and_clean_modified() {
        let buf = Buffer::from_loaded(
            "hello",
            Some(Utf8PathBuf::from("/tmp/x.txt")),
            Encoding::Utf8Bom,
            true,
        );
        assert_eq!(buf.text(), "hello");
        assert_eq!(buf.encoding(), Encoding::Utf8Bom);
        assert_eq!(buf.file_path(), Some(Utf8Path::new("/tmp/x.txt")));
        assert!(buf.is_lossy_load());
        assert!(!buf.is_modified());
    }

    #[test]
    fn acknowledge_lossy_load_clears_flag() {
        let mut buf = Buffer::from_loaded("x", None, Encoding::Utf8, true);
        assert!(buf.is_lossy_load());
        buf.acknowledge_lossy_load();
        assert!(!buf.is_lossy_load());
    }

    #[test]
    fn line_to_char_basic() {
        let buf = Buffer::from("hello\nworld\nfoo");
        assert_eq!(buf.line_to_char(0).ok(), Some(0));
        assert_eq!(buf.line_to_char(1).ok(), Some(6));
        assert_eq!(buf.line_to_char(2).ok(), Some(12));
    }

    #[test]
    fn line_to_char_out_of_bounds() {
        let buf = Buffer::from("hello");
        assert!(buf.line_to_char(1).is_err());
    }
}
