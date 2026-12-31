//! Cursors: a pair of marks (anchor, head) with a selection kind.
//!
//! A cursor is `(anchor: Mark, head: Mark, kind)` (DESIGN §3.1). Because both
//! ends are [marks](crate::mark), a cursor remaps automatically across edits,
//! including edits made through *other* views of the same buffer. `head ==
//! anchor` (same offset) means no selection.
//!
//! A [`View`](crate::view::View) holds its cursors, and the view's
//! [`Buffer`](crate::buffer::Buffer) holds their marks. Resolving or moving a
//! cursor therefore requires the buffer that owns its marks.

use crate::buffer::Buffer;
use crate::error::Result;
use crate::mark::{Bias, MarkId};
use crate::region::Region;

/// The shape of a selection: character-wise, line-wise, or block (rectangular).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CursorKind {
    /// Character-wise (the default).
    #[default]
    CharWise,
    /// Line-wise (whole lines, as in vim's `V`).
    LineWise,
    /// Block (rectangular) selection (as in vim's `Ctrl-V`).
    BlockWise,
}

/// A cursor: an anchor mark, a head (caret) mark, and a selection kind.
///
/// Construct via [`Cursor::new`], which allocates the backing marks in the
/// buffer. When a cursor is discarded, its marks must be freed via
/// [`marks`](Cursor::marks) (the owning [`View`](crate::view::View) does this).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    anchor: MarkId,
    head: MarkId,
    kind: CursorKind,
    /// Remembered column for vertical movement across lines of differing length.
    preferred_col: Option<usize>,
}

/// A cursor resolved to concrete byte offsets at a point in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedCursor {
    pub anchor: usize,
    pub head: usize,
    pub kind: CursorKind,
}

impl ResolvedCursor {
    /// The selected text range (normalized `start <= end`).
    pub fn region(&self) -> Region {
        Region::new(self.anchor, self.head)
    }

    /// Whether the cursor currently spans a selection.
    pub fn is_selection(&self) -> bool {
        self.anchor != self.head
    }

    /// The caret position (the head).
    pub fn caret(&self) -> usize {
        self.head
    }
}

/// A snapshot of a view's cursor set at a point in time.
///
/// Undo/redo capture this for the acting view before and after an edit group
/// (DESIGN §7) and replay it onto the view when navigating history. Some
/// commands move a caret in ways that mark remapping alone cannot reproduce
/// (e.g. "delete word, then jump home"), and restoring a snapshot is what puts
/// such a caret back.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CursorSnapshot {
    /// Resolved cursors in display order.
    pub cursors: Vec<ResolvedCursor>,
    /// Index of the primary cursor within `cursors`.
    pub primary: usize,
}

impl Cursor {
    /// Create a collapsed cursor at `offset`, allocating its marks in `buffer`.
    ///
    /// Both marks use right gravity ([`Bias::After`]) so that inserting text at
    /// a collapsed cursor pushes the cursor along rather than splitting it into
    /// a spurious selection.
    pub fn new(buffer: &mut Buffer, offset: usize, kind: CursorKind) -> Result<Self> {
        let anchor = buffer.create_mark(offset, Bias::After)?;
        let head = buffer.create_mark(offset, Bias::After)?;
        Ok(Self {
            anchor,
            head,
            kind,
            preferred_col: None,
        })
    }

    /// Rebuild a cursor from a resolved snapshot, allocating fresh marks at the
    /// snapshot's anchor and head offsets.
    ///
    /// Used to restore an acting view's cursors during undo/redo; the offsets
    /// must be valid in the buffer's current (already restored) text.
    pub fn from_resolved(buffer: &mut Buffer, resolved: &ResolvedCursor) -> Result<Self> {
        let anchor = buffer.create_mark(resolved.anchor, Bias::After)?;
        // Anchor and head can differ (the selection API takes both from the
        // caller), so the head can fail while the anchor succeeded. Free the
        // anchor rather than leak it.
        let head = match buffer.create_mark(resolved.head, Bias::After) {
            Ok(head) => head,
            Err(err) => {
                buffer.remove_mark(anchor);
                return Err(err);
            }
        };
        Ok(Self {
            anchor,
            head,
            kind: resolved.kind,
            preferred_col: None,
        })
    }

    pub fn kind(&self) -> CursorKind {
        self.kind
    }

    pub fn set_kind(&mut self, kind: CursorKind) {
        self.kind = kind;
    }

    /// The marks backing this cursor, for the owning view to free on removal.
    pub fn marks(&self) -> [MarkId; 2] {
        [self.anchor, self.head]
    }

    // ── Resolution ───────────────────────────────────────────────────

    /// The caret (head) byte offset, or `None` if the mark was freed.
    pub fn head_offset(&self, buffer: &Buffer) -> Option<usize> {
        buffer.mark_offset(self.head)
    }

    /// The anchor byte offset, or `None` if the mark was freed.
    pub fn anchor_offset(&self, buffer: &Buffer) -> Option<usize> {
        buffer.mark_offset(self.anchor)
    }

    /// Resolve both ends to concrete offsets, or `None` if a mark was freed.
    pub fn resolve(&self, buffer: &Buffer) -> Option<ResolvedCursor> {
        Some(ResolvedCursor {
            anchor: self.anchor_offset(buffer)?,
            head: self.head_offset(buffer)?,
            kind: self.kind,
        })
    }

    /// Whether the cursor currently spans a selection.
    pub fn has_selection(&self, buffer: &Buffer) -> bool {
        match (self.anchor_offset(buffer), self.head_offset(buffer)) {
            (Some(a), Some(h)) => a != h,
            _ => false,
        }
    }

    // ── Movement ─────────────────────────────────────────────────────

    /// Move the caret to `offset`, collapsing any selection (anchor follows).
    pub fn move_to(&self, buffer: &mut Buffer, offset: usize) -> Result<()> {
        buffer.set_mark(self.head, offset)?;
        buffer.set_mark(self.anchor, offset)?;
        Ok(())
    }

    /// Move the caret to `offset`, leaving the anchor in place (extends a
    /// selection).
    pub fn extend_to(&self, buffer: &mut Buffer, offset: usize) -> Result<()> {
        buffer.set_mark(self.head, offset)?;
        Ok(())
    }

    /// Collapse the selection by moving the anchor to the caret.
    pub fn collapse(&self, buffer: &mut Buffer) -> Result<()> {
        if let Some(head) = self.head_offset(buffer) {
            buffer.set_mark(self.anchor, head)?;
        }
        Ok(())
    }

    // ── Preferred column ─────────────────────────────────────────────

    pub fn preferred_col(&self) -> Option<usize> {
        self.preferred_col
    }

    pub fn set_preferred_col(&mut self, col: usize) {
        self.preferred_col = Some(col);
    }

    pub fn clear_preferred_col(&mut self) {
        self.preferred_col = None;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn new_cursor_is_collapsed() {
        let mut buf = Buffer::from("hello world");
        let c = Cursor::new(&mut buf, 5, CursorKind::CharWise).unwrap();
        let r = c.resolve(&buf).unwrap();
        assert_eq!(r.anchor, 5);
        assert_eq!(r.head, 5);
        assert!(!r.is_selection());
        assert_eq!(r.caret(), 5);
        assert!(!c.has_selection(&buf));
        assert_eq!(buf.mark_count(), 2);
    }

    #[test]
    fn extend_creates_selection() {
        let mut buf = Buffer::from("hello world");
        let c = Cursor::new(&mut buf, 0, CursorKind::CharWise).unwrap();
        c.extend_to(&mut buf, 5).unwrap();
        let r = c.resolve(&buf).unwrap();
        assert_eq!((r.anchor, r.head), (0, 5));
        assert!(r.is_selection());
        assert_eq!(r.region(), Region::new(0, 5));
    }

    #[test]
    fn move_to_collapses() {
        let mut buf = Buffer::from("hello world");
        let c = Cursor::new(&mut buf, 0, CursorKind::CharWise).unwrap();
        c.extend_to(&mut buf, 5).unwrap();
        c.move_to(&mut buf, 8).unwrap();
        let r = c.resolve(&buf).unwrap();
        assert_eq!((r.anchor, r.head), (8, 8));
        assert!(!r.is_selection());
    }

    #[test]
    fn collapse_moves_anchor_to_head() {
        let mut buf = Buffer::from("hello world");
        let c = Cursor::new(&mut buf, 2, CursorKind::CharWise).unwrap();
        c.extend_to(&mut buf, 7).unwrap();
        c.collapse(&mut buf).unwrap();
        let r = c.resolve(&buf).unwrap();
        assert_eq!((r.anchor, r.head), (7, 7));
    }

    #[test]
    fn cursor_remaps_across_edits() {
        let mut buf = Buffer::from("hello world");
        let c = Cursor::new(&mut buf, 6, CursorKind::CharWise).unwrap(); // "world"
        buf.insert(0, ">>").unwrap();
        assert_eq!(c.head_offset(&buf), Some(8));
    }

    #[test]
    fn selection_remaps_across_edits() {
        let mut buf = Buffer::from("hello world");
        let c = Cursor::new(&mut buf, 6, CursorKind::CharWise).unwrap();
        c.extend_to(&mut buf, 11).unwrap(); // select "world"
        buf.delete(0, 6).unwrap(); // remove "hello "
        let r = c.resolve(&buf).unwrap();
        assert_eq!((r.anchor, r.head), (0, 5));
        assert_eq!(buf.text(), "world");
    }

    #[test]
    fn preferred_col_lifecycle() {
        let mut buf = Buffer::from("hello");
        let mut c = Cursor::new(&mut buf, 0, CursorKind::CharWise).unwrap();
        assert!(c.preferred_col().is_none());
        c.set_preferred_col(15);
        assert_eq!(c.preferred_col(), Some(15));
        c.clear_preferred_col();
        assert!(c.preferred_col().is_none());
    }
}
