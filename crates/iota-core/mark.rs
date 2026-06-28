//! Marks: byte positions the core keeps valid as a buffer changes.
//!
//! A [`Mark`](MarkId) is a stable handle whose byte offset the [`MarkStore`]
//! remaps on every applied edit batch (DESIGN §4.3). Marks are the foundation
//! for cursors, saved positions, demoted-coroutine captures, and view scroll
//! anchors — anything that must survive edits made elsewhere in the buffer.
//!
//! Each [`Buffer`](crate::buffer::Buffer) owns one `MarkStore`; remapping is
//! driven from the recorded changes of [`Buffer::apply`](crate::buffer::Buffer::apply).

use slotmap::{SlotMap, new_key_type};

use crate::edit::Edit;

new_key_type! {
    /// Stable identifier for a mark within a buffer's [`MarkStore`].
    pub struct MarkId;
}

/// Gravity of a mark when text is inserted exactly at its position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Bias {
    /// Left gravity: the mark stays *before* text inserted at its position
    /// (the insertion pushes past it). The default.
    #[default]
    Before,
    /// Right gravity: the mark moves to *after* text inserted at its position
    /// (it rides along with the insertion).
    After,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MarkData {
    offset: usize,
    bias: Bias,
}

/// A per-buffer collection of marks that remap across applied edits.
#[derive(Debug, Default)]
pub struct MarkStore {
    marks: SlotMap<MarkId, MarkData>,
}

impl MarkStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a mark at `offset` with the given gravity.
    ///
    /// Callers (e.g. [`Buffer`](crate::buffer::Buffer)) are responsible for
    /// validating that `offset` is in bounds and on a character boundary.
    pub fn insert(&mut self, offset: usize, bias: Bias) -> MarkId {
        self.marks.insert(MarkData { offset, bias })
    }

    /// The current byte offset of a mark, or `None` if it was removed.
    pub fn offset(&self, id: MarkId) -> Option<usize> {
        self.marks.get(id).map(|m| m.offset)
    }

    /// The gravity of a mark, or `None` if it was removed.
    pub fn bias(&self, id: MarkId) -> Option<Bias> {
        self.marks.get(id).map(|m| m.bias)
    }

    /// Move a mark to a new offset. Returns `false` if the mark was removed.
    pub fn set_offset(&mut self, id: MarkId, offset: usize) -> bool {
        match self.marks.get_mut(id) {
            Some(m) => {
                m.offset = offset;
                true
            }
            None => false,
        }
    }

    /// Remove a mark, returning its last offset.
    pub fn remove(&mut self, id: MarkId) -> Option<usize> {
        self.marks.remove(id).map(|m| m.offset)
    }

    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.marks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    /// Remap every mark across a batch of recorded changes.
    ///
    /// `changes` come straight from [`AppliedEdits::changes`](crate::edit::AppliedEdits::changes):
    /// recorded in reverse-positional order and guaranteed non-overlapping
    /// (overlaps were dropped during apply). Each change's offset is therefore
    /// valid in the coordinate space the mark is in when that change is
    /// processed, so applying the per-change transform in sequence is correct.
    ///
    /// O(marks × changes). An offset-ordered index would make this
    /// O(marks affected); that is a later performance concern (DESIGN §4.3).
    pub fn remap(&mut self, changes: &[Edit]) {
        if changes.is_empty() {
            return;
        }
        for mark in self.marks.values_mut() {
            for change in changes {
                mark.offset = remap_offset(mark.offset, mark.bias, change);
            }
        }
    }
}

/// Transform a single byte offset across one recorded change.
fn remap_offset(p: usize, bias: Bias, change: &Edit) -> usize {
    match change {
        Edit::Insert { pos, text } => {
            let len = text.len();
            // Equal-position behaviour is the only place bias matters.
            if p > *pos || (p == *pos && bias == Bias::After) {
                p + len
            } else {
                p
            }
        }
        Edit::Delete { pos, text } => {
            let len = text.len();
            let end = pos + len;
            if p <= *pos {
                p
            } else if p >= end {
                p - len
            } else {
                // The deletion swallowed the mark; clamp it to the cut point.
                *pos
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn store_with(offset: usize, bias: Bias) -> (MarkStore, MarkId) {
        let mut s = MarkStore::new();
        let id = s.insert(offset, bias);
        (s, id)
    }

    #[test]
    fn create_and_resolve() {
        let (s, id) = store_with(5, Bias::Before);
        assert_eq!(s.offset(id), Some(5));
        assert_eq!(s.bias(id), Some(Bias::Before));
        assert_eq!(s.len(), 1);
    }

    #[test]
    fn remove_returns_last_offset() {
        let (mut s, id) = store_with(5, Bias::Before);
        assert_eq!(s.remove(id), Some(5));
        assert_eq!(s.offset(id), None);
        assert!(s.is_empty());
    }

    #[test]
    fn insert_before_shifts_right() {
        let (mut s, id) = store_with(5, Bias::Before);
        s.remap(&[Edit::Insert {
            pos: 2,
            text: "abc".into(),
        }]);
        assert_eq!(s.offset(id), Some(8));
    }

    #[test]
    fn insert_after_does_not_move() {
        let (mut s, id) = store_with(5, Bias::Before);
        s.remap(&[Edit::Insert {
            pos: 7,
            text: "abc".into(),
        }]);
        assert_eq!(s.offset(id), Some(5));
    }

    #[test]
    fn insert_at_mark_respects_bias() {
        let (mut before, b) = store_with(5, Bias::Before);
        let (mut after, a) = store_with(5, Bias::After);
        let edit = Edit::Insert {
            pos: 5,
            text: "XY".into(),
        };
        before.remap(std::slice::from_ref(&edit));
        after.remap(std::slice::from_ref(&edit));
        assert_eq!(before.offset(b), Some(5)); // left gravity: stays
        assert_eq!(after.offset(a), Some(7)); // right gravity: rides along
    }

    #[test]
    fn delete_before_shifts_left() {
        let (mut s, id) = store_with(10, Bias::Before);
        s.remap(&[Edit::Delete {
            pos: 2,
            text: "abc".into(),
        }]);
        assert_eq!(s.offset(id), Some(7));
    }

    #[test]
    fn delete_after_does_not_move() {
        let (mut s, id) = store_with(3, Bias::Before);
        s.remap(&[Edit::Delete {
            pos: 5,
            text: "abc".into(),
        }]);
        assert_eq!(s.offset(id), Some(3));
    }

    #[test]
    fn delete_covering_mark_clamps_to_start() {
        let (mut s, id) = store_with(6, Bias::Before);
        // delete [4, 9) — the mark at 6 is inside it
        s.remap(&[Edit::Delete {
            pos: 4,
            text: "abcde".into(),
        }]);
        assert_eq!(s.offset(id), Some(4));
    }

    #[test]
    fn delete_boundary_endpoints_unchanged() {
        let (mut at_start, a) = store_with(4, Bias::Before);
        let (mut at_end, b) = store_with(9, Bias::Before);
        let edit = Edit::Delete {
            pos: 4,
            text: "abcde".into(),
        };
        at_start.remap(std::slice::from_ref(&edit));
        at_end.remap(std::slice::from_ref(&edit));
        assert_eq!(at_start.offset(a), Some(4)); // p == pos: unchanged
        assert_eq!(at_end.offset(b), Some(4)); // p == end: shifts left by len
    }

    #[test]
    fn batch_of_changes_composes() {
        // Mirrors a reverse-positional batch: higher offset first.
        let (mut s, id) = store_with(5, Bias::Before);
        s.remap(&[
            Edit::Insert {
                pos: 8,
                text: "ZZ".into(),
            },
            Edit::Insert {
                pos: 2,
                text: "YY".into(),
            },
        ]);
        // Only the insert at 2 is before the mark.
        assert_eq!(s.offset(id), Some(7));
    }

    #[test]
    fn empty_batch_is_noop() {
        let (mut s, id) = store_with(5, Bias::Before);
        s.remap(&[]);
        assert_eq!(s.offset(id), Some(5));
    }
}
