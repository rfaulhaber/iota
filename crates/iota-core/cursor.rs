use crate::error::{Error, Result};
use crate::region::Region;

/// The shape of a selection: character-wise, line-wise, or block (rectangular).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SelectionKind {
    /// Character-wise selection (the default).
    Char,
    /// Line-wise selection (whole lines, as in vim's `V`).
    Line,
    /// Block (rectangular) selection (as in vim's `Ctrl-V`).
    Block,
}

/// An active selection: an anchor position and a kind.
///
/// The selected region spans from the anchor to the cursor's position.
/// The anchor is where the selection was started; the cursor may be before
/// or after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Selection {
    anchor: usize,
    kind: SelectionKind,
}

impl Selection {
    pub fn anchor(&self) -> usize {
        self.anchor
    }

    pub fn kind(&self) -> SelectionKind {
        self.kind
    }
}

/// A single cursor in a buffer.
///
/// Stores a byte-offset position, an optional selection, and an optional
/// preferred column for vertical movement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    /// The caret position as a byte offset.
    position: usize,
    /// Active selection, if any.
    selection: Option<Selection>,
    /// Remembered column for vertical movement across lines of different lengths.
    preferred_col: Option<usize>,
}

impl Cursor {
    pub fn new(position: usize) -> Self {
        Self {
            position,
            selection: None,
            preferred_col: None,
        }
    }

    // ── Position ─────────────────────────────────────────────────────

    pub fn position(&self) -> usize {
        self.position
    }

    pub fn set_position(&mut self, position: usize) {
        self.position = position;
    }

    // ── Selection ────────────────────────────────────────────────────

    pub fn selection(&self) -> Option<&Selection> {
        self.selection.as_ref()
    }

    pub fn has_selection(&self) -> bool {
        self.selection.is_some()
    }

    /// Start a selection anchored at the current position.
    pub fn start_selection(&mut self, kind: SelectionKind) {
        self.selection = Some(Selection {
            anchor: self.position,
            kind,
        });
    }

    /// Start a selection with a specific anchor point and kind.
    pub fn start_selection_at(&mut self, anchor: usize, kind: SelectionKind) {
        self.selection = Some(Selection { anchor, kind });
    }

    /// Drop the current selection.
    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    /// Return the selected text range as a [`Region`], or `None` if no
    /// selection is active.
    ///
    /// The region is normalized (`start <= end`) regardless of whether the
    /// cursor is before or after the anchor.
    pub fn selection_region(&self) -> Option<Region> {
        self.selection
            .as_ref()
            .map(|sel| Region::new(sel.anchor, self.position))
    }

    // ── Preferred Column ─────────────────────────────────────────────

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

/// An ordered collection of cursors with a designated primary.
///
/// Invariants:
/// - Always contains at least one cursor.
/// - `primary` is always a valid index.
///
/// Call [`normalize`](CursorSet::normalize) after batch edits to sort cursors
/// by position and merge duplicates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorSet {
    cursors: Vec<Cursor>,
    primary: usize,
}

impl CursorSet {
    /// Create a cursor set with a single cursor at the given byte offset.
    pub fn new(position: usize) -> Self {
        Self {
            cursors: vec![Cursor::new(position)],
            primary: 0,
        }
    }

    // ── Primary cursor ───────────────────────────────────────────────

    pub fn primary(&self) -> &Cursor {
        &self.cursors[self.primary]
    }

    pub fn primary_mut(&mut self) -> &mut Cursor {
        &mut self.cursors[self.primary]
    }

    pub fn primary_index(&self) -> usize {
        self.primary
    }

    pub fn set_primary(&mut self, index: usize) -> Result<()> {
        if index >= self.cursors.len() {
            return Err(Error::CursorIndexOutOfBounds {
                index,
                count: self.cursors.len(),
            });
        }
        self.primary = index;
        Ok(())
    }

    // ── Access ───────────────────────────────────────────────────────

    pub fn get(&self, index: usize) -> Option<&Cursor> {
        self.cursors.get(index)
    }

    pub fn get_mut(&mut self, index: usize) -> Option<&mut Cursor> {
        self.cursors.get_mut(index)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Cursor> {
        self.cursors.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Cursor> {
        self.cursors.iter_mut()
    }

    /// A `CursorSet` always contains at least one cursor, so `is_empty` is
    /// intentionally omitted — it would always return `false`.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.cursors.len()
    }

    // ── Mutation ─────────────────────────────────────────────────────

    /// Add a cursor to the set.
    pub fn add(&mut self, cursor: Cursor) {
        self.cursors.push(cursor);
    }

    /// Remove the cursor at `index`.
    ///
    /// Fails if this is the last cursor or if the index is out of bounds.
    /// Adjusts the primary index to remain valid.
    pub fn remove(&mut self, index: usize) -> Result<()> {
        if self.cursors.len() <= 1 {
            return Err(Error::LastCursor);
        }
        if index >= self.cursors.len() {
            return Err(Error::CursorIndexOutOfBounds {
                index,
                count: self.cursors.len(),
            });
        }
        self.cursors.remove(index);
        if self.primary > index {
            self.primary -= 1;
        } else if self.primary >= self.cursors.len() {
            self.primary = self.cursors.len() - 1;
        }
        Ok(())
    }

    /// Sort cursors by position and merge cursors at the same position.
    ///
    /// Preserves the primary cursor's identity: after normalization, the
    /// primary index points to the cursor at (or nearest after) the original
    /// primary's position.
    pub fn normalize(&mut self) {
        let primary_pos = self.cursors[self.primary].position();

        self.cursors.sort_by_key(|c| c.position());
        self.cursors.dedup_by(|a, b| a.position() == b.position());

        // Restore primary to the cursor at or nearest after the original position.
        self.primary = self
            .cursors
            .iter()
            .position(|c| c.position() >= primary_pos)
            .unwrap_or(self.cursors.len() - 1);
    }

    /// Reduce to a single cursor, keeping only the primary.
    pub fn collapse_to_primary(&mut self) {
        let primary = self.cursors[self.primary];
        self.cursors.clear();
        self.cursors.push(primary);
        self.primary = 0;
    }

    /// Clear all selections on every cursor.
    pub fn clear_selections(&mut self) {
        for cursor in &mut self.cursors {
            cursor.clear_selection();
        }
    }
}

impl From<Cursor> for CursorSet {
    fn from(cursor: Cursor) -> Self {
        Self {
            cursors: vec![cursor],
            primary: 0,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    // ── Cursor ───────────────────────────────────────────────────────

    #[test]
    fn new_cursor_has_no_selection() {
        let c = Cursor::new(10);
        assert_eq!(c.position(), 10);
        assert!(!c.has_selection());
        assert!(c.selection_region().is_none());
        assert!(c.preferred_col().is_none());
    }

    #[test]
    fn set_position() {
        let mut c = Cursor::new(0);
        c.set_position(42);
        assert_eq!(c.position(), 42);
    }

    #[test]
    fn start_and_clear_selection() {
        let mut c = Cursor::new(5);
        c.start_selection(SelectionKind::Char);
        assert!(c.has_selection());
        assert_eq!(c.selection().map(|s| s.anchor()), Some(5));
        assert_eq!(c.selection().map(|s| s.kind()), Some(SelectionKind::Char));

        c.clear_selection();
        assert!(!c.has_selection());
    }

    #[test]
    fn selection_region_forward() {
        let mut c = Cursor::new(5);
        c.start_selection(SelectionKind::Char);
        c.set_position(10);
        let region = c.selection_region().map(|r| (r.start(), r.end()));
        assert_eq!(region, Some((5, 10)));
    }

    #[test]
    fn selection_region_backward() {
        let mut c = Cursor::new(10);
        c.start_selection(SelectionKind::Char);
        c.set_position(3);
        // Region normalizes: start <= end
        let region = c.selection_region().map(|r| (r.start(), r.end()));
        assert_eq!(region, Some((3, 10)));
    }

    #[test]
    fn selection_region_zero_width() {
        let mut c = Cursor::new(5);
        c.start_selection(SelectionKind::Char);
        // cursor hasn't moved, so region is empty
        let region = c.selection_region();
        assert_eq!(region, Some(Region::point(5)));
    }

    #[test]
    fn start_selection_at_different_anchor() {
        let mut c = Cursor::new(10);
        c.start_selection_at(2, SelectionKind::Line);
        assert_eq!(c.selection().map(|s| s.anchor()), Some(2));
        assert_eq!(c.selection().map(|s| s.kind()), Some(SelectionKind::Line));
        let region = c.selection_region().map(|r| (r.start(), r.end()));
        assert_eq!(region, Some((2, 10)));
    }

    #[test]
    fn preferred_col_lifecycle() {
        let mut c = Cursor::new(0);
        assert!(c.preferred_col().is_none());
        c.set_preferred_col(15);
        assert_eq!(c.preferred_col(), Some(15));
        c.clear_preferred_col();
        assert!(c.preferred_col().is_none());
    }

    // ── CursorSet basics ─────────────────────────────────────────────

    #[test]
    fn new_cursor_set_has_one_cursor() {
        let cs = CursorSet::new(0);
        assert_eq!(cs.len(), 1);
        assert_eq!(cs.primary().position(), 0);
        assert_eq!(cs.primary_index(), 0);
    }

    #[test]
    fn add_cursor() {
        let mut cs = CursorSet::new(0);
        cs.add(Cursor::new(10));
        cs.add(Cursor::new(20));
        assert_eq!(cs.len(), 3);
        // primary unchanged
        assert_eq!(cs.primary_index(), 0);
    }

    #[test]
    fn get_and_get_mut() {
        let mut cs = CursorSet::new(5);
        cs.add(Cursor::new(15));
        assert_eq!(cs.get(0).map(|c| c.position()), Some(5));
        assert_eq!(cs.get(1).map(|c| c.position()), Some(15));
        assert!(cs.get(2).is_none());

        if let Some(c) = cs.get_mut(1) {
            c.set_position(25);
        }
        assert_eq!(cs.get(1).map(|c| c.position()), Some(25));
    }

    #[test]
    fn set_primary() {
        let mut cs = CursorSet::new(0);
        cs.add(Cursor::new(10));
        cs.set_primary(1).ok();
        assert_eq!(cs.primary_index(), 1);
        assert_eq!(cs.primary().position(), 10);
    }

    #[test]
    fn set_primary_out_of_bounds() {
        let mut cs = CursorSet::new(0);
        let err = cs.set_primary(5).unwrap_err();
        assert!(matches!(
            err,
            Error::CursorIndexOutOfBounds { index: 5, count: 1 }
        ));
    }

    // ── Remove ───────────────────────────────────────────────────────

    #[test]
    fn remove_cursor() {
        let mut cs = CursorSet::new(0);
        cs.add(Cursor::new(10));
        cs.add(Cursor::new(20));
        cs.remove(1).ok();
        assert_eq!(cs.len(), 2);
        assert_eq!(cs.get(0).map(|c| c.position()), Some(0));
        assert_eq!(cs.get(1).map(|c| c.position()), Some(20));
    }

    #[test]
    fn remove_adjusts_primary_when_before() {
        let mut cs = CursorSet::new(0);
        cs.add(Cursor::new(10));
        cs.add(Cursor::new(20));
        cs.set_primary(2).ok();
        // Remove index 0, primary should shift from 2 to 1
        cs.remove(0).ok();
        assert_eq!(cs.primary_index(), 1);
        assert_eq!(cs.primary().position(), 20);
    }

    #[test]
    fn remove_adjusts_primary_when_at_end() {
        let mut cs = CursorSet::new(0);
        cs.add(Cursor::new(10));
        cs.set_primary(1).ok();
        // Remove the primary cursor
        cs.remove(1).ok();
        assert_eq!(cs.primary_index(), 0);
        assert_eq!(cs.primary().position(), 0);
    }

    #[test]
    fn cannot_remove_last_cursor() {
        let mut cs = CursorSet::new(0);
        let err = cs.remove(0).unwrap_err();
        assert!(matches!(err, Error::LastCursor));
    }

    #[test]
    fn remove_out_of_bounds() {
        let mut cs = CursorSet::new(0);
        cs.add(Cursor::new(10));
        let err = cs.remove(5).unwrap_err();
        assert!(matches!(
            err,
            Error::CursorIndexOutOfBounds { index: 5, count: 2 }
        ));
    }

    // ── Normalize ────────────────────────────────────────────────────

    #[test]
    fn normalize_sorts_by_position() {
        let mut cs = CursorSet::new(20);
        cs.add(Cursor::new(5));
        cs.add(Cursor::new(15));
        cs.normalize();
        let positions: Vec<usize> = cs.iter().map(|c| c.position()).collect();
        assert_eq!(positions, vec![5, 15, 20]);
    }

    #[test]
    fn normalize_deduplicates() {
        let mut cs = CursorSet::new(10);
        cs.add(Cursor::new(10));
        cs.add(Cursor::new(5));
        cs.normalize();
        assert_eq!(cs.len(), 2);
        let positions: Vec<usize> = cs.iter().map(|c| c.position()).collect();
        assert_eq!(positions, vec![5, 10]);
    }

    #[test]
    fn normalize_preserves_primary_identity() {
        let mut cs = CursorSet::new(20);
        cs.add(Cursor::new(5));
        cs.add(Cursor::new(10));
        // Primary is cursor at position 20
        cs.normalize();
        // After sort: [5, 10, 20]. Primary should point to 20.
        assert_eq!(cs.primary().position(), 20);
    }

    #[test]
    fn normalize_primary_survives_dedup() {
        let mut cs = CursorSet::new(10);
        cs.add(Cursor::new(10)); // duplicate of primary
        cs.add(Cursor::new(5));
        cs.normalize();
        // Deduped to [5, 10]. Primary was at 10, should still point there.
        assert_eq!(cs.primary().position(), 10);
    }

    // ── Collapse & Clear ─────────────────────────────────────────────

    #[test]
    fn collapse_to_primary() {
        let mut cs = CursorSet::new(5);
        cs.add(Cursor::new(10));
        cs.add(Cursor::new(20));
        cs.set_primary(1).ok();
        cs.collapse_to_primary();
        assert_eq!(cs.len(), 1);
        assert_eq!(cs.primary().position(), 10);
        assert_eq!(cs.primary_index(), 0);
    }

    #[test]
    fn clear_selections() {
        let mut cs = CursorSet::new(0);
        cs.primary_mut().start_selection(SelectionKind::Char);
        cs.add(Cursor::new(10));
        if let Some(c) = cs.get_mut(1) {
            c.start_selection(SelectionKind::Line);
        }
        assert!(cs.iter().all(|c| c.has_selection()));

        cs.clear_selections();
        assert!(cs.iter().all(|c| !c.has_selection()));
    }

    // ── From<Cursor> ─────────────────────────────────────────────────

    #[test]
    fn cursor_set_from_cursor() {
        let mut cursor = Cursor::new(42);
        cursor.set_preferred_col(7);
        let cs = CursorSet::from(cursor);
        assert_eq!(cs.len(), 1);
        assert_eq!(cs.primary().position(), 42);
        assert_eq!(cs.primary().preferred_col(), Some(7));
    }

    // ── Iteration ────────────────────────────────────────────────────

    #[test]
    fn iter_visits_all_cursors() {
        let mut cs = CursorSet::new(0);
        cs.add(Cursor::new(10));
        cs.add(Cursor::new(20));
        let positions: Vec<usize> = cs.iter().map(|c| c.position()).collect();
        assert_eq!(positions, vec![0, 10, 20]);
    }

    #[test]
    fn iter_mut_modifies_all_cursors() {
        let mut cs = CursorSet::new(0);
        cs.add(Cursor::new(10));
        for c in cs.iter_mut() {
            c.set_position(c.position() + 1);
        }
        let positions: Vec<usize> = cs.iter().map(|c| c.position()).collect();
        assert_eq!(positions, vec![1, 11]);
    }
}
