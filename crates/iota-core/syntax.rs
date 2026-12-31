//! The syntax-edit log: buffer changes in the form an incremental parser
//! consumes (`docs/treesitter.org` §3).
//!
//! Like damage tracking, records are accumulated on the buffer's single
//! mutation path ([`Buffer::apply`](crate::buffer::Buffer::apply) and
//! undo/redo replay share it) and drained by the consumer
//! ([`Buffer::take_syntax_edits`](crate::buffer::Buffer::take_syntax_edits)).
//! Points are resolved at mutation time: the start point against the
//! pre-change store, both end points derived from the change's own text.
//! Nothing here can be reconstructed correctly after the fact, so the log is
//! kept in the core rather than in the syntax layer.
//!
//! The log is bounded: past [`SYNTAX_EDIT_CAP`] it stops recording and the
//! next drain reports [`SyntaxDrain::Overflowed`], telling the consumer to
//! reparse from scratch. A buffer with no syntax consumer attached therefore
//! uses O(cap) memory and does not grow without bound.

/// A `(row, byte-column)` position in tree-sitter's coordinates: a row ends at
/// LF alone, so with a lone CR in the text a row is not a buffer line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditPoint {
    pub row: usize,
    pub col: usize,
}

/// One applied change, described for `Tree::edit`-style consumers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxEdit {
    pub start_byte: usize,
    pub old_end_byte: usize,
    pub new_end_byte: usize,
    pub start_point: EditPoint,
    pub old_end_point: EditPoint,
    pub new_end_point: EditPoint,
}

impl SyntaxEdit {
    /// Describe an insertion of `text` at `start`/`start_point`.
    pub(crate) fn insert(start: usize, start_point: EditPoint, text: &str) -> Self {
        Self {
            start_byte: start,
            old_end_byte: start,
            new_end_byte: start + text.len(),
            start_point,
            old_end_point: start_point,
            new_end_point: advance(start_point, text),
        }
    }

    /// Describe a deletion of `text` (the removed content) at `start`.
    pub(crate) fn delete(start: usize, start_point: EditPoint, text: &str) -> Self {
        Self {
            start_byte: start,
            old_end_byte: start + text.len(),
            new_end_byte: start,
            start_point,
            old_end_point: advance(start_point, text),
            new_end_point: start_point,
        }
    }
}

/// Advance `start` over `text`: same row plus byte length when the text has
/// no newline, else the row count of the text's newlines with the column
/// restarting after the last one.
fn advance(start: EditPoint, text: &str) -> EditPoint {
    match text.rfind('\n') {
        None => EditPoint {
            row: start.row,
            col: start.col + text.len(),
        },
        Some(last) => EditPoint {
            row: start.row + text.bytes().filter(|&b| b == b'\n').count(),
            col: text.len() - last - 1,
        },
    }
}

/// Records kept before the log declares overflow. Generous for interactive
/// editing (a keystroke batch is one record per cursor); a detached buffer
/// hits it after ~this many changes and then needs a full reparse.
const SYNTAX_EDIT_CAP: usize = 512;

/// The accumulated, bounded syntax-edit log.
#[derive(Debug, Clone, Default)]
pub(crate) struct SyntaxLog {
    edits: Vec<SyntaxEdit>,
    overflowed: bool,
}

impl SyntaxLog {
    /// Whether [`record`](Self::record) would keep an edit. Resolving an
    /// edit's points can scan the text, so callers skip it when the log is
    /// full.
    pub(crate) fn is_recording(&self) -> bool {
        !self.overflowed
    }

    pub(crate) fn record(&mut self, edit: SyntaxEdit) {
        if self.overflowed {
            return;
        }
        if self.edits.len() >= SYNTAX_EDIT_CAP {
            self.edits.clear();
            self.overflowed = true;
            return;
        }
        self.edits.push(edit);
    }

    pub(crate) fn take(&mut self) -> SyntaxDrain {
        let overflowed = std::mem::take(&mut self.overflowed);
        let edits = std::mem::take(&mut self.edits);
        if overflowed {
            SyntaxDrain::Overflowed
        } else {
            SyntaxDrain::Edits(edits)
        }
    }
}

/// A drained syntax-edit log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyntaxDrain {
    /// The changes since the last drain, in application order (possibly none).
    Edits(Vec<SyntaxEdit>),
    /// The cap was hit, so the changes cannot be replayed: reparse from
    /// scratch.
    Overflowed,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn p(row: usize, col: usize) -> EditPoint {
        EditPoint { row, col }
    }

    #[test]
    fn advance_stays_on_the_row_without_newlines() {
        assert_eq!(advance(p(3, 5), "abc"), p(3, 8));
    }

    #[test]
    fn advance_crosses_rows_and_restarts_the_column() {
        assert_eq!(advance(p(3, 5), "ab\ncd\nef"), p(5, 2));
        assert_eq!(advance(p(0, 0), "\n"), p(1, 0));
    }

    #[test]
    fn insert_and_delete_are_mirror_images() {
        let ins = SyntaxEdit::insert(10, p(1, 4), "x\ny");
        let del = SyntaxEdit::delete(10, p(1, 4), "x\ny");
        assert_eq!(ins.new_end_byte, 13);
        assert_eq!(ins.new_end_point, p(2, 1));
        assert_eq!(del.old_end_byte, ins.new_end_byte);
        assert_eq!(del.old_end_point, ins.new_end_point);
        assert_eq!(del.new_end_point, ins.old_end_point);
    }

    #[test]
    fn log_overflows_past_the_cap_and_resets_on_take() {
        let mut log = SyntaxLog::default();
        for i in 0..=SYNTAX_EDIT_CAP {
            log.record(SyntaxEdit::insert(i, p(0, i), "a"));
        }
        assert_eq!(log.take(), SyntaxDrain::Overflowed);
        log.record(SyntaxEdit::insert(0, p(0, 0), "b"));
        assert!(matches!(log.take(), SyntaxDrain::Edits(edits) if edits.len() == 1));
    }
}
