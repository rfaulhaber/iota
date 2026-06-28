//! Edit intentions, recorded changes, and batch-application results.
//!
//! All positions are **byte offsets** into a buffer's UTF-8 text (DESIGN §2.2).
//!
//! Two representations exist on purpose:
//!
//! - [`EditOp`] is an *intention* — what a caller (a Lua command, a cursor)
//!   wants done. A delete is expressed as a range; the caller need not know the
//!   text it removes.
//! - [`Edit`] is a *recorded change* — the result of applying an intention,
//!   carrying enough information to invert it (a delete records the removed
//!   text). Undo stores these.
//!
//! [`Buffer::apply`](crate::buffer::Buffer::apply) turns a batch of [`EditOp`]s
//! into an [`AppliedEdits`], which is the single source of truth that feeds
//! undo, mark remapping, tree-sitter invalidation, and protocol deltas.

use std::ops::Range;

/// A half-open byte range `start..end` into a buffer.
pub type ByteRange = Range<usize>;

/// An edit intention submitted to [`Buffer::apply`](crate::buffer::Buffer::apply).
///
/// Positions are byte offsets and must fall on UTF-8 character boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditOp {
    /// Insert `text` at byte offset `at`.
    Insert { at: usize, text: String },
    /// Delete the byte range `range`.
    Delete { range: ByteRange },
}

impl EditOp {
    /// The lowest byte offset this edit touches (its sort key for
    /// reverse-positional normalization).
    pub fn start(&self) -> usize {
        match self {
            EditOp::Insert { at, .. } => *at,
            EditOp::Delete { range } => range.start,
        }
    }

    /// The `[start, end)` byte span this edit occupies. An insert is a
    /// zero-width span at its insertion point.
    pub fn span(&self) -> (usize, usize) {
        match self {
            EditOp::Insert { at, .. } => (*at, *at),
            EditOp::Delete { range } => (range.start, range.end),
        }
    }

    /// Whether this edit changes nothing (empty insert text or empty range).
    pub fn is_noop(&self) -> bool {
        match self {
            EditOp::Insert { text, .. } => text.is_empty(),
            EditOp::Delete { range } => range.start == range.end,
        }
    }
}

/// A recorded, reversible change produced by applying an [`EditOp`].
///
/// Positions are byte offsets. A `Delete` carries the text it removed so the
/// change can be inverted for undo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    /// `text` was inserted at byte offset `pos`.
    Insert { pos: usize, text: String },
    /// `text` was deleted starting at byte offset `pos`.
    Delete { pos: usize, text: String },
}

impl Edit {
    /// Return the change that reverses this one.
    pub fn inverse(&self) -> Edit {
        match self {
            Edit::Insert { pos, text } => Edit::Delete {
                pos: *pos,
                text: text.clone(),
            },
            Edit::Delete { pos, text } => Edit::Insert {
                pos: *pos,
                text: text.clone(),
            },
        }
    }

    /// The byte offset where this change takes effect.
    pub fn pos(&self) -> usize {
        match self {
            Edit::Insert { pos, .. } | Edit::Delete { pos, .. } => *pos,
        }
    }

    /// The text involved in this change.
    pub fn text(&self) -> &str {
        match self {
            Edit::Insert { text, .. } | Edit::Delete { text, .. } => text,
        }
    }
}

/// The result of applying a batch of edits to a buffer.
///
/// This is the canonical output of [`Buffer::apply`](crate::buffer::Buffer::apply):
/// every consumer that must react to an edit (undo, marks, tree-sitter,
/// protocol deltas) derives its work from this one value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedEdits {
    /// The buffer version after this batch (incremented once per applied batch).
    pub version: u64,
    /// The recorded changes, in the order they were applied
    /// (reverse-positional: highest offset first, so lower offsets stay valid
    /// during application).
    pub changes: Vec<Edit>,
    /// Intentions dropped because they overlapped an already-applied edit in
    /// the same batch (the conservative rule of DESIGN §3.4).
    pub dropped: Vec<EditOp>,
}
