//! Tree-structured undo over [`Edit`] changes (byte offsets).
//!
//! The recorded-change type lives in [`crate::edit`]; this module is the
//! history structure that stores, inverts, and navigates batches of them.
//!
//! Beyond text, each committed node optionally carries [`UndoCursors`]: the
//! acting view and a before/after snapshot of its cursor set (DESIGN §7). The
//! tree only stores this metadata — applying inverse edits and restoring the
//! snapshot onto a view is the [`Editor`](crate::editor::Editor)'s job, since
//! cursors live in views, not buffers.

pub use crate::edit::Edit;

use crate::cursor::CursorSnapshot;
use crate::encoding::Encoding;
use crate::view::ViewId;

/// How a buffer's text came from bytes, which decides whether and how it may
/// go back to them. It belongs to the text a load installed and to whatever is
/// edited from it, so an undo past a load returns to the earlier text's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Provenance {
    pub encoding: Encoding,
    /// The bytes did not decode cleanly, so writing the text back would lose
    /// some of them.
    pub lossy: bool,
}

/// Cursor/view state attached to a committed undo node (DESIGN §7).
///
/// Records which view drove the edit and that view's cursor set immediately
/// before and after the group. Undo restores `before`; redo restores `after`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoCursors {
    /// The view that drove the edit group.
    pub view: ViewId,
    /// The acting view's cursors before the group was applied.
    pub before: CursorSnapshot,
    /// The acting view's cursors after the group was applied.
    pub after: CursorSnapshot,
}

/// The outcome of an undo or redo step: the inverse/forward edits applied to
/// the buffer plus the cursor state to restore (if the node carried any).
#[derive(Debug, Clone)]
pub struct UndoStep {
    /// Changes applied to the buffer to perform the step, in application order.
    pub edits: Vec<Edit>,
    /// Cursor/view state recorded on the navigated node, if any.
    pub cursors: Option<UndoCursors>,
}

// ── Tree internals ──────────────────────────────────────────────────

/// A node in the undo tree.
///
/// The root node (index 0) represents the initial buffer state and carries
/// no edits. Every other node stores the edit group that transitions from
/// the parent state to this state.
#[derive(Debug)]
struct UndoNode {
    /// The edits that transition from the parent's state to this state.
    edits: Vec<Edit>,
    /// Parent node, or `None` for the root.
    parent: Option<usize>,
    /// Child nodes (branches).
    children: Vec<usize>,
    /// Preferred child for redo (set when undoing away from a child).
    preferred_child: Option<usize>,
    /// Monotonically increasing sequence number for chronological ordering.
    /// Reserved for future time-based traversal (vim `g-`/`g+`).
    #[allow(dead_code)]
    seq: u64,
    /// Acting view + cursor snapshots, stamped after commit (DESIGN §7).
    /// `None` for the root and for edits not driven through a view (e.g. direct
    /// buffer edits in tests).
    cursors: Option<UndoCursors>,
    /// For a node that holds a load: the [`Provenance`] of the text on the
    /// side of the node the buffer is not on. Crossing the node exchanges it
    /// with the buffer's, so an acknowledged lossy load stays acknowledged for
    /// its own text and for no other.
    across: Option<Provenance>,
}

// ── UndoTree ────────────────────────────────────────────────────────

/// A tree-structured undo history.
///
/// Unlike linear undo, the undo tree preserves all historical states as
/// branches. When the user undoes and then makes new edits, the old redo
/// history is kept as a sibling branch rather than being discarded.
///
/// This structure supports both vim-style undo (`u` / `C-r` with branch
/// navigation) and emacs-style undo (the tree can be walked in chronological
/// order) from the same underlying data.
///
/// # Undo boundary model
///
/// Edits accumulate in a pending group via [`record`](UndoTree::record).
/// Call [`commit`](UndoTree::commit) to finalize the pending group as a
/// single undo step. The caller controls undo granularity by choosing when
/// to commit — this keeps boundary policy out of the data structure.
///
/// [`undo`](UndoTree::undo) and [`redo`](UndoTree::redo) automatically
/// commit any pending edits before navigating.
#[derive(Debug)]
pub struct UndoTree {
    /// Arena of tree nodes.
    nodes: Vec<UndoNode>,
    /// Current position in the tree.
    current: usize,
    /// Edits accumulated but not yet committed as a node.
    pending: Vec<Edit>,
    /// Cursor/view state for the pending group: `before` from the group's
    /// first transaction, `after` from its last. Stamped onto the node at
    /// [`commit`](UndoTree::commit) — including the automatic commit inside
    /// [`undo`](UndoTree::undo)/[`redo`](UndoTree::redo), which is what makes
    /// undoing a still-open coalesced group restore the right cursors.
    pending_cursors: Option<UndoCursors>,
    /// The provenance before the pending group's first load, if it holds one.
    pending_load: Option<Provenance>,
    /// Next sequence number to assign.
    next_seq: u64,
}

impl Default for UndoTree {
    fn default() -> Self {
        Self::new()
    }
}

impl UndoTree {
    /// Create a new undo tree with only a root node (the initial state).
    pub fn new() -> Self {
        let root = UndoNode {
            edits: Vec::new(),
            parent: None,
            children: Vec::new(),
            preferred_child: None,
            seq: 0,
            cursors: None,
            across: None,
        };
        Self {
            nodes: vec![root],
            current: 0,
            pending: Vec::new(),
            pending_cursors: None,
            pending_load: None,
            next_seq: 1,
        }
    }

    // ── Recording ────────────────────────────────────────────────────

    /// Record a single atomic edit into the pending group.
    ///
    /// The edit is not yet an undo step — call [`commit`](UndoTree::commit)
    /// to finalize the current group.
    pub fn record(&mut self, edit: Edit) {
        self.pending.push(edit);
    }

    /// Note that the pending group loads other bytes over text whose
    /// provenance is `before`. A load whose text happens to equal what it
    /// replaced records no edit, and still becomes a node.
    pub(crate) fn record_load(&mut self, before: Provenance) {
        self.pending_load.get_or_insert(before);
    }

    /// Commit pending edits as a new undo node (a single undo step).
    ///
    /// The new node becomes a child of the current node, and the current
    /// position advances to it. With nothing pending, this is a no-op.
    ///
    /// Returns `true` if a node was created.
    pub fn commit(&mut self) -> bool {
        if !self.has_pending() {
            return false;
        }

        let edits = std::mem::take(&mut self.pending);
        let seq = self.next_seq;
        self.next_seq += 1;

        let new_id = self.nodes.len();
        self.nodes.push(UndoNode {
            edits,
            parent: Some(self.current),
            children: Vec::new(),
            preferred_child: None,
            seq,
            cursors: self.pending_cursors.take(),
            across: self.pending_load.take(),
        });

        self.nodes[self.current].children.push(new_id);
        self.current = new_id;

        true
    }

    /// Whether there are uncommitted pending edits.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty() || self.pending_load.is_some()
    }

    /// Exchange the buffer's provenance with the current node's, for the step
    /// about to leave it (an undo) or that has just entered it (a redo). The
    /// root holds no load, so an undo with nowhere to go exchanges nothing.
    pub(crate) fn cross(&mut self, provenance: &mut Provenance) {
        if let Some(across) = &mut self.nodes[self.current].across {
            std::mem::swap(across, provenance);
        }
    }

    // ── Cursor / view metadata (DESIGN §7) ───────────────────────────

    /// Merge one transaction's cursor/view state into the pending group.
    ///
    /// The first merge fixes the group's `view` and `before`; every merge
    /// updates `after` — so a group spanning several coalesced transactions
    /// restores like a single-command node. The caller (the
    /// [`Editor`](crate::editor::Editor)) is responsible for committing the
    /// group first when the acting view changes.
    pub fn merge_pending_cursors(&mut self, cursors: UndoCursors) {
        match &mut self.pending_cursors {
            Some(existing) => existing.after = cursors.after,
            none => *none = Some(cursors),
        }
    }

    /// The view that drove the pending group, if any transaction stamped it.
    pub fn pending_view(&self) -> Option<ViewId> {
        self.pending_cursors.as_ref().map(|c| c.view)
    }

    /// Cursor/view state of the current node — what an [`undo`](UndoTree::undo)
    /// of this node should restore (its `before` snapshot).
    pub fn current_cursors(&self) -> Option<&UndoCursors> {
        self.nodes[self.current].cursors.as_ref()
    }

    /// Cursor/view state of the node a plain [`redo`](UndoTree::redo) would move
    /// to — what that redo should restore (its `after` snapshot).
    pub fn redo_target_cursors(&self) -> Option<&UndoCursors> {
        self.redo_target()
            .and_then(|id| self.nodes[id].cursors.as_ref())
    }

    /// Discard all pending edits without committing them.
    ///
    /// Returns the inverse of the discarded edits in reverse order.
    /// The caller can apply these to the buffer to reverse the pending
    /// changes.
    pub fn discard_pending(&mut self) -> Vec<Edit> {
        self.pending_cursors = None;
        self.pending_load = None;
        let pending = std::mem::take(&mut self.pending);
        pending.iter().rev().map(|e| e.inverse()).collect()
    }

    // ── Navigation ───────────────────────────────────────────────────

    /// Undo: commit any pending edits, then move to the parent node.
    ///
    /// Returns the edits to apply to the buffer to reverse the current
    /// node's changes (the node's edits, inversed, in reverse order).
    /// Returns `None` if already at the root with no pending edits.
    pub fn undo(&mut self) -> Option<Vec<Edit>> {
        self.commit();

        let parent_id = self.nodes[self.current].parent?;

        let inverse: Vec<Edit> = self.nodes[self.current]
            .edits
            .iter()
            .rev()
            .map(|e| e.inverse())
            .collect();

        // Remember which child we came from so redo returns here.
        self.nodes[parent_id].preferred_child = Some(self.current);
        self.current = parent_id;

        Some(inverse)
    }

    /// Redo: commit any pending edits, then move to the preferred child.
    ///
    /// The preferred child is the branch most recently visited via
    /// [`undo`]. If no child has been visited yet, the most recently
    /// created child is used.
    ///
    /// Returns the edits to apply to the buffer, or `None` if the current
    /// node has no children.
    pub fn redo(&mut self) -> Option<Vec<Edit>> {
        self.commit();

        let child_id = self.redo_target()?;
        let edits = self.nodes[child_id].edits.clone();
        self.current = child_id;

        Some(edits)
    }

    /// The node a plain [`redo`](UndoTree::redo) would move to: the preferred
    /// child if still valid, else the most recently created child.
    fn redo_target(&self) -> Option<usize> {
        let current = &self.nodes[self.current];
        current
            .preferred_child
            .filter(|id| current.children.contains(id))
            .or_else(|| current.children.last().copied())
    }

    /// Redo along a specific branch by its index in the children list.
    ///
    /// Commits any pending edits first. Updates the preferred child to the
    /// selected branch.
    ///
    /// Returns the edits to apply, or `None` if `branch` is out of bounds.
    pub fn redo_branch(&mut self, branch: usize) -> Option<Vec<Edit>> {
        self.commit();

        let child_id = *self.nodes[self.current].children.get(branch)?;
        let edits = self.nodes[child_id].edits.clone();

        self.nodes[self.current].preferred_child = Some(child_id);
        self.current = child_id;

        Some(edits)
    }

    // ── Queries ──────────────────────────────────────────────────────

    /// Whether undo is possible.
    ///
    /// Returns `true` if there are pending edits (which will be committed
    /// and then undone) or if the current node is not the root.
    pub fn can_undo(&self) -> bool {
        self.has_pending() || self.nodes[self.current].parent.is_some()
    }

    /// Whether redo is possible (current node has children).
    ///
    /// Note: if there are pending edits, they will be committed first on
    /// a redo call, creating a new leaf — at which point redo will not be
    /// possible.
    pub fn can_redo(&self) -> bool {
        !self.nodes[self.current].children.is_empty()
    }

    /// Number of redo branches from the current node.
    pub fn redo_branch_count(&self) -> usize {
        self.nodes[self.current].children.len()
    }

    /// Total number of committed undo steps (nodes excluding the root).
    pub fn len(&self) -> usize {
        self.nodes.len() - 1
    }

    /// Whether the tree has no committed edits and no pending edits.
    pub fn is_empty(&self) -> bool {
        self.nodes.len() == 1 && !self.has_pending()
    }

    /// How many undo steps deep the current position is from the root.
    pub fn depth(&self) -> usize {
        let mut count = 0;
        let mut id = self.current;
        while let Some(parent) = self.nodes[id].parent {
            count += 1;
            id = parent;
        }
        count
    }

    /// Whether the current position is at the root (initial state).
    pub fn is_at_root(&self) -> bool {
        self.current == 0
    }

    /// Whether the current position is at a leaf (no children).
    pub fn is_at_leaf(&self) -> bool {
        self.nodes[self.current].children.is_empty()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Apply a sequence of edits to a `String`, simulating buffer operations.
    ///
    /// Positions are byte offsets, matching the `Edit` semantics.
    fn apply_edits(buf: &mut String, edits: &[Edit]) {
        for edit in edits {
            match edit {
                Edit::Insert { pos, text } => {
                    buf.insert_str(*pos, text);
                }
                Edit::Delete { pos, text } => {
                    buf.replace_range(*pos..*pos + text.len(), "");
                }
            }
        }
    }

    // ── Edit ─────────────────────────────────────────────────────────

    #[test]
    fn edit_inverse_insert() {
        let edit = Edit::Insert {
            pos: 5,
            text: "hello".into(),
        };
        assert_eq!(
            edit.inverse(),
            Edit::Delete {
                pos: 5,
                text: "hello".into()
            }
        );
    }

    #[test]
    fn edit_inverse_delete() {
        let edit = Edit::Delete {
            pos: 3,
            text: "abc".into(),
        };
        assert_eq!(
            edit.inverse(),
            Edit::Insert {
                pos: 3,
                text: "abc".into()
            }
        );
    }

    #[test]
    fn edit_double_inverse_is_identity() {
        let edit = Edit::Insert {
            pos: 0,
            text: "x".into(),
        };
        assert_eq!(edit.inverse().inverse(), edit);
    }

    #[test]
    fn edit_accessors() {
        let edit = Edit::Insert {
            pos: 42,
            text: "hi".into(),
        };
        assert_eq!(edit.pos(), 42);
        assert_eq!(edit.text(), "hi");

        let edit = Edit::Delete {
            pos: 7,
            text: "bye".into(),
        };
        assert_eq!(edit.pos(), 7);
        assert_eq!(edit.text(), "bye");
    }

    // ── Construction ─────────────────────────────────────────────────

    #[test]
    fn new_tree_is_empty() {
        let tree = UndoTree::new();
        assert!(tree.is_empty());
        assert_eq!(tree.len(), 0);
        assert!(tree.is_at_root());
        assert!(tree.is_at_leaf());
        assert!(!tree.can_undo());
        assert!(!tree.can_redo());
        assert!(!tree.has_pending());
        assert_eq!(tree.depth(), 0);
    }

    #[test]
    fn default_equals_new() {
        let a = UndoTree::new();
        let b = UndoTree::default();
        assert_eq!(a.len(), b.len());
        assert_eq!(a.is_empty(), b.is_empty());
    }

    // ── Recording and commit ─────────────────────────────────────────

    #[test]
    fn record_marks_pending() {
        let mut tree = UndoTree::new();
        assert!(!tree.has_pending());
        tree.record(Edit::Insert {
            pos: 0,
            text: "a".into(),
        });
        assert!(tree.has_pending());
        assert!(!tree.is_empty()); // pending edits count
    }

    #[test]
    fn commit_creates_node() {
        let mut tree = UndoTree::new();
        tree.record(Edit::Insert {
            pos: 0,
            text: "a".into(),
        });
        assert!(tree.commit());
        assert_eq!(tree.len(), 1);
        assert!(!tree.has_pending());
        assert!(!tree.is_at_root());
        assert_eq!(tree.depth(), 1);
    }

    #[test]
    fn commit_empty_is_noop() {
        let mut tree = UndoTree::new();
        assert!(!tree.commit());
        assert_eq!(tree.len(), 0);
        assert!(tree.is_at_root());
    }

    #[test]
    fn multiple_records_one_commit_is_one_step() {
        let mut tree = UndoTree::new();
        tree.record(Edit::Insert {
            pos: 0,
            text: "a".into(),
        });
        tree.record(Edit::Insert {
            pos: 1,
            text: "b".into(),
        });
        tree.record(Edit::Insert {
            pos: 2,
            text: "c".into(),
        });
        tree.commit();
        assert_eq!(tree.len(), 1);
        assert_eq!(tree.depth(), 1);
    }

    #[test]
    fn multiple_commits_are_multiple_steps() {
        let mut tree = UndoTree::new();

        tree.record(Edit::Insert {
            pos: 0,
            text: "a".into(),
        });
        tree.commit();

        tree.record(Edit::Insert {
            pos: 1,
            text: "b".into(),
        });
        tree.commit();

        tree.record(Edit::Insert {
            pos: 2,
            text: "c".into(),
        });
        tree.commit();

        assert_eq!(tree.len(), 3);
        assert_eq!(tree.depth(), 3);
    }

    // ── Discard pending ──────────────────────────────────────────────

    #[test]
    fn discard_pending_returns_inverse() {
        let mut tree = UndoTree::new();
        tree.record(Edit::Insert {
            pos: 0,
            text: "a".into(),
        });
        tree.record(Edit::Insert {
            pos: 1,
            text: "b".into(),
        });

        let inverse = tree.discard_pending();
        assert!(!tree.has_pending());
        assert_eq!(inverse.len(), 2);
        // Reversed order
        assert_eq!(
            inverse[0],
            Edit::Delete {
                pos: 1,
                text: "b".into()
            }
        );
        assert_eq!(
            inverse[1],
            Edit::Delete {
                pos: 0,
                text: "a".into()
            }
        );
    }

    #[test]
    fn discard_pending_empty_returns_empty() {
        let mut tree = UndoTree::new();
        assert!(tree.discard_pending().is_empty());
    }

    // ── Basic undo ───────────────────────────────────────────────────

    #[test]
    fn undo_returns_inverse_edits() {
        let mut tree = UndoTree::new();
        tree.record(Edit::Insert {
            pos: 0,
            text: "hello".into(),
        });
        tree.commit();

        let inverse = tree.undo();
        assert!(inverse.is_some());
        let inverse = inverse.unwrap();
        assert_eq!(inverse.len(), 1);
        assert_eq!(
            inverse[0],
            Edit::Delete {
                pos: 0,
                text: "hello".into()
            }
        );
        assert!(tree.is_at_root());
    }

    #[test]
    fn undo_at_root_returns_none() {
        let mut tree = UndoTree::new();
        assert!(tree.undo().is_none());
    }

    #[test]
    fn undo_commits_pending_first() {
        let mut tree = UndoTree::new();
        tree.record(Edit::Insert {
            pos: 0,
            text: "a".into(),
        });
        // Don't commit explicitly — undo should do it.
        let inverse = tree.undo();
        assert!(inverse.is_some());
        assert_eq!(tree.len(), 1); // node was committed
        assert!(tree.is_at_root());
    }

    #[test]
    fn undo_multi_edit_group_reversed() {
        let mut tree = UndoTree::new();
        tree.record(Edit::Delete {
            pos: 0,
            text: "h".into(),
        });
        tree.record(Edit::Insert {
            pos: 0,
            text: "H".into(),
        });
        tree.commit();

        let inverse = tree.undo().unwrap();
        // Reversed: first undo the Insert, then undo the Delete
        assert_eq!(inverse.len(), 2);
        assert_eq!(
            inverse[0],
            Edit::Delete {
                pos: 0,
                text: "H".into()
            }
        );
        assert_eq!(
            inverse[1],
            Edit::Insert {
                pos: 0,
                text: "h".into()
            }
        );
    }

    // ── Basic redo ───────────────────────────────────────────────────

    #[test]
    fn redo_after_undo() {
        let mut tree = UndoTree::new();
        tree.record(Edit::Insert {
            pos: 0,
            text: "hello".into(),
        });
        tree.commit();
        tree.undo();

        let edits = tree.redo();
        assert!(edits.is_some());
        let edits = edits.unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(
            edits[0],
            Edit::Insert {
                pos: 0,
                text: "hello".into()
            }
        );
        assert!(!tree.is_at_root());
        assert_eq!(tree.depth(), 1);
    }

    #[test]
    fn redo_at_leaf_returns_none() {
        let mut tree = UndoTree::new();
        tree.record(Edit::Insert {
            pos: 0,
            text: "a".into(),
        });
        tree.commit();
        assert!(tree.redo().is_none());
    }

    #[test]
    fn redo_with_no_history_returns_none() {
        let mut tree = UndoTree::new();
        assert!(tree.redo().is_none());
    }

    // ── Undo/redo round trips ────────────────────────────────────────

    #[test]
    fn undo_redo_round_trip_single() {
        let mut text = String::new();
        let mut tree = UndoTree::new();

        let edit = Edit::Insert {
            pos: 0,
            text: "hello".into(),
        };
        apply_edits(&mut text, std::slice::from_ref(&edit));
        tree.record(edit);
        tree.commit();
        assert_eq!(text, "hello");

        // Undo
        apply_edits(&mut text, &tree.undo().unwrap());
        assert_eq!(text, "");

        // Redo
        apply_edits(&mut text, &tree.redo().unwrap());
        assert_eq!(text, "hello");
    }

    #[test]
    fn undo_redo_round_trip_multiple() {
        let mut text = String::new();
        let mut tree = UndoTree::new();

        // Step 1: insert "hello"
        let edit = Edit::Insert {
            pos: 0,
            text: "hello".into(),
        };
        apply_edits(&mut text, std::slice::from_ref(&edit));
        tree.record(edit);
        tree.commit();

        // Step 2: insert " world"
        let edit = Edit::Insert {
            pos: 5,
            text: " world".into(),
        };
        apply_edits(&mut text, std::slice::from_ref(&edit));
        tree.record(edit);
        tree.commit();
        assert_eq!(text, "hello world");

        // Undo step 2
        apply_edits(&mut text, &tree.undo().unwrap());
        assert_eq!(text, "hello");

        // Undo step 1
        apply_edits(&mut text, &tree.undo().unwrap());
        assert_eq!(text, "");

        // Redo step 1
        apply_edits(&mut text, &tree.redo().unwrap());
        assert_eq!(text, "hello");

        // Redo step 2
        apply_edits(&mut text, &tree.redo().unwrap());
        assert_eq!(text, "hello world");
    }

    #[test]
    fn sequential_undos_restore_initial_state() {
        let mut text = "initial".to_string();
        let mut tree = UndoTree::new();

        // Edit group 1: replace "initial" with "first"
        let edits = vec![
            Edit::Delete {
                pos: 0,
                text: "initial".into(),
            },
            Edit::Insert {
                pos: 0,
                text: "first".into(),
            },
        ];
        apply_edits(&mut text, &edits);
        for e in edits {
            tree.record(e);
        }
        tree.commit();
        assert_eq!(text, "first");

        // Edit group 2: replace "first" with "second"
        let edits = vec![
            Edit::Delete {
                pos: 0,
                text: "first".into(),
            },
            Edit::Insert {
                pos: 0,
                text: "second".into(),
            },
        ];
        apply_edits(&mut text, &edits);
        for e in edits {
            tree.record(e);
        }
        tree.commit();
        assert_eq!(text, "second");

        // Edit group 3: replace "second" with "third"
        let edits = vec![
            Edit::Delete {
                pos: 0,
                text: "second".into(),
            },
            Edit::Insert {
                pos: 0,
                text: "third".into(),
            },
        ];
        apply_edits(&mut text, &edits);
        for e in edits {
            tree.record(e);
        }
        tree.commit();
        assert_eq!(text, "third");

        // Undo all three groups
        apply_edits(&mut text, &tree.undo().unwrap());
        assert_eq!(text, "second");
        apply_edits(&mut text, &tree.undo().unwrap());
        assert_eq!(text, "first");
        apply_edits(&mut text, &tree.undo().unwrap());
        assert_eq!(text, "initial");

        assert!(tree.is_at_root());
        assert!(tree.undo().is_none());
    }

    // ── Branching ────────────────────────────────────────────────────

    #[test]
    fn branch_created_on_edit_after_undo() {
        let mut tree = UndoTree::new();

        tree.record(Edit::Insert {
            pos: 0,
            text: "A".into(),
        });
        tree.commit(); // node 1: root → A

        tree.record(Edit::Insert {
            pos: 1,
            text: "B".into(),
        });
        tree.commit(); // node 2: A → B

        tree.undo(); // back to A

        tree.record(Edit::Insert {
            pos: 1,
            text: "C".into(),
        });
        tree.commit(); // node 3: A → C (branch!)

        // A now has 2 children (B and C)
        assert_eq!(tree.depth(), 2);
        assert_eq!(tree.len(), 3); // A, B, C
    }

    #[test]
    fn redo_prefers_last_undone_branch() {
        let mut text = String::new();
        let mut tree = UndoTree::new();

        // Insert "A"
        let edit = Edit::Insert {
            pos: 0,
            text: "A".into(),
        };
        apply_edits(&mut text, std::slice::from_ref(&edit));
        tree.record(edit);
        tree.commit();

        // Insert "B" → "AB"
        let edit = Edit::Insert {
            pos: 1,
            text: "B".into(),
        };
        apply_edits(&mut text, std::slice::from_ref(&edit));
        tree.record(edit);
        tree.commit();
        assert_eq!(text, "AB");

        // Undo B → "A"
        apply_edits(&mut text, &tree.undo().unwrap());
        assert_eq!(text, "A");

        // Branch: insert "C" → "AC"
        let edit = Edit::Insert {
            pos: 1,
            text: "C".into(),
        };
        apply_edits(&mut text, std::slice::from_ref(&edit));
        tree.record(edit);
        tree.commit();
        assert_eq!(text, "AC");

        // Undo C → "A"
        apply_edits(&mut text, &tree.undo().unwrap());
        assert_eq!(text, "A");

        // Redo should go to C (most recently undone), not B
        apply_edits(&mut text, &tree.redo().unwrap());
        assert_eq!(text, "AC");
    }

    #[test]
    fn redo_falls_back_to_last_child_when_no_preferred() {
        let mut tree = UndoTree::new();

        // Create branch A from root
        tree.record(Edit::Insert {
            pos: 0,
            text: "A".into(),
        });
        tree.commit();
        tree.undo();

        // Create branch B from root
        tree.record(Edit::Insert {
            pos: 0,
            text: "B".into(),
        });
        tree.commit();
        tree.undo();

        // preferred_child is B (last undone). Redo should go there.
        let edits = tree.redo().unwrap();
        assert_eq!(
            edits[0],
            Edit::Insert {
                pos: 0,
                text: "B".into()
            }
        );
    }

    #[test]
    fn all_branches_preserved() {
        let mut tree = UndoTree::new();

        // root → A → B
        tree.record(Edit::Insert {
            pos: 0,
            text: "A".into(),
        });
        tree.commit();
        tree.record(Edit::Insert {
            pos: 1,
            text: "B".into(),
        });
        tree.commit();

        // Undo B, branch to C: root → A → {B, C}
        tree.undo();
        tree.record(Edit::Insert {
            pos: 1,
            text: "C".into(),
        });
        tree.commit();

        // Undo C, undo A, branch to D: root → {A, D}
        tree.undo();
        tree.undo();
        tree.record(Edit::Insert {
            pos: 0,
            text: "D".into(),
        });
        tree.commit();

        assert_eq!(tree.len(), 4); // A, B, C, D

        // Navigate back to root
        tree.undo();
        assert!(tree.is_at_root());
        assert_eq!(tree.redo_branch_count(), 2); // A and D

        // Reach A via branch 0
        let edits = tree.redo_branch(0).unwrap();
        assert_eq!(
            edits[0],
            Edit::Insert {
                pos: 0,
                text: "A".into()
            }
        );

        // A has 2 children: B and C
        assert_eq!(tree.redo_branch_count(), 2);
    }

    // ── redo_branch ──────────────────────────────────────────────────

    #[test]
    fn redo_branch_selects_specific_child() {
        let mut tree = UndoTree::new();

        // Create 3 branches from root
        for label in ["A", "B", "C"] {
            tree.record(Edit::Insert {
                pos: 0,
                text: label.into(),
            });
            tree.commit();
            tree.undo();
        }

        assert_eq!(tree.redo_branch_count(), 3);

        let edits = tree.redo_branch(0).unwrap();
        assert_eq!(
            edits[0],
            Edit::Insert {
                pos: 0,
                text: "A".into()
            }
        );
    }

    #[test]
    fn redo_branch_out_of_bounds() {
        let mut tree = UndoTree::new();
        tree.record(Edit::Insert {
            pos: 0,
            text: "a".into(),
        });
        tree.commit();
        tree.undo();

        assert!(tree.redo_branch(5).is_none());
    }

    #[test]
    fn redo_branch_updates_preferred() {
        let mut tree = UndoTree::new();

        // Create two branches from root
        tree.record(Edit::Insert {
            pos: 0,
            text: "A".into(),
        });
        tree.commit();
        tree.undo();

        tree.record(Edit::Insert {
            pos: 0,
            text: "B".into(),
        });
        tree.commit();
        tree.undo();

        // Select branch 0 (A) explicitly
        tree.redo_branch(0);
        tree.undo();

        // Now plain redo should prefer A (branch 0)
        let edits = tree.redo().unwrap();
        assert_eq!(
            edits[0],
            Edit::Insert {
                pos: 0,
                text: "A".into()
            }
        );
    }

    // ── can_undo / can_redo ──────────────────────────────────────────

    #[test]
    fn can_undo_with_pending() {
        let mut tree = UndoTree::new();
        assert!(!tree.can_undo());
        tree.record(Edit::Insert {
            pos: 0,
            text: "a".into(),
        });
        assert!(tree.can_undo());
    }

    #[test]
    fn can_undo_with_committed() {
        let mut tree = UndoTree::new();
        tree.record(Edit::Insert {
            pos: 0,
            text: "a".into(),
        });
        tree.commit();
        assert!(tree.can_undo());
    }

    #[test]
    fn can_redo_after_undo() {
        let mut tree = UndoTree::new();
        tree.record(Edit::Insert {
            pos: 0,
            text: "a".into(),
        });
        tree.commit();
        assert!(!tree.can_redo());
        tree.undo();
        assert!(tree.can_redo());
    }

    #[test]
    fn can_redo_false_at_leaf() {
        let mut tree = UndoTree::new();
        tree.record(Edit::Insert {
            pos: 0,
            text: "a".into(),
        });
        tree.commit();
        assert!(!tree.can_redo());
    }

    // ── Depth and navigation state ───────────────────────────────────

    #[test]
    fn depth_tracks_position() {
        let mut tree = UndoTree::new();
        assert_eq!(tree.depth(), 0);

        tree.record(Edit::Insert {
            pos: 0,
            text: "a".into(),
        });
        tree.commit();
        assert_eq!(tree.depth(), 1);

        tree.record(Edit::Insert {
            pos: 1,
            text: "b".into(),
        });
        tree.commit();
        assert_eq!(tree.depth(), 2);

        tree.undo();
        assert_eq!(tree.depth(), 1);

        tree.undo();
        assert_eq!(tree.depth(), 0);
    }

    #[test]
    fn is_at_root_and_leaf() {
        let mut tree = UndoTree::new();
        assert!(tree.is_at_root());
        assert!(tree.is_at_leaf());

        tree.record(Edit::Insert {
            pos: 0,
            text: "a".into(),
        });
        tree.commit();
        assert!(!tree.is_at_root());
        assert!(tree.is_at_leaf());

        tree.undo();
        assert!(tree.is_at_root());
        assert!(!tree.is_at_leaf()); // root now has a child
    }

    // ── Edge cases ───────────────────────────────────────────────────

    #[test]
    fn undo_with_only_pending_at_root() {
        let mut tree = UndoTree::new();
        tree.record(Edit::Insert {
            pos: 0,
            text: "x".into(),
        });

        // Undo should commit the pending edit, then undo it
        let inverse = tree.undo().unwrap();
        assert_eq!(
            inverse[0],
            Edit::Delete {
                pos: 0,
                text: "x".into()
            }
        );
        assert!(tree.is_at_root());
        assert_eq!(tree.len(), 1); // the committed node exists
    }

    #[test]
    fn redo_with_pending_commits_first() {
        let mut tree = UndoTree::new();

        // Create a child
        tree.record(Edit::Insert {
            pos: 0,
            text: "A".into(),
        });
        tree.commit();
        tree.undo();
        assert!(tree.can_redo());

        // Add pending edits and try to redo
        tree.record(Edit::Insert {
            pos: 0,
            text: "B".into(),
        });
        // Redo commits pending first (creating branch B as new leaf),
        // then tries to redo from B, which has no children → None
        let result = tree.redo();
        assert!(result.is_none());
        assert_eq!(tree.len(), 2); // A and B both exist
    }

    // ── Simulated editing scenarios ──────────────────────────────────

    #[test]
    fn n_edits_n_undos_restores_state() {
        let mut text = String::from("hello world");
        let original = text.clone();
        let mut tree = UndoTree::new();

        // A series of varied edit groups
        let edit_groups: Vec<Vec<Edit>> = vec![
            vec![Edit::Delete {
                pos: 0,
                text: "hello".into(),
            }],
            vec![Edit::Insert {
                pos: 0,
                text: "goodbye".into(),
            }],
            vec![
                Edit::Delete {
                    pos: 7,
                    text: " ".into(),
                },
                Edit::Insert {
                    pos: 7,
                    text: ", cruel ".into(),
                },
            ],
            vec![Edit::Insert {
                pos: 0,
                text: "Oh, ".into(),
            }],
        ];

        for group in &edit_groups {
            apply_edits(&mut text, group);
            for edit in group {
                tree.record(edit.clone());
            }
            tree.commit();
        }

        assert_ne!(text, original);

        // Undo all
        for _ in 0..edit_groups.len() {
            if let Some(inverse) = tree.undo() {
                apply_edits(&mut text, &inverse);
            }
        }

        assert_eq!(text, original);
    }

    #[test]
    fn interleaved_undo_redo_preserves_consistency() {
        let mut text = String::new();
        let mut tree = UndoTree::new();

        // Step 1
        let edit = Edit::Insert {
            pos: 0,
            text: "aaa".into(),
        };
        apply_edits(&mut text, std::slice::from_ref(&edit));
        tree.record(edit);
        tree.commit();
        assert_eq!(text, "aaa");

        // Step 2
        let edit = Edit::Insert {
            pos: 3,
            text: "bbb".into(),
        };
        apply_edits(&mut text, std::slice::from_ref(&edit));
        tree.record(edit);
        tree.commit();
        assert_eq!(text, "aaabbb");

        // Step 3
        let edit = Edit::Insert {
            pos: 6,
            text: "ccc".into(),
        };
        apply_edits(&mut text, std::slice::from_ref(&edit));
        tree.record(edit);
        tree.commit();
        assert_eq!(text, "aaabbbccc");

        // Undo 3 → "aaabbb"
        apply_edits(&mut text, &tree.undo().unwrap());
        assert_eq!(text, "aaabbb");

        // Undo 2 → "aaa"
        apply_edits(&mut text, &tree.undo().unwrap());
        assert_eq!(text, "aaa");

        // Redo 2 → "aaabbb"
        apply_edits(&mut text, &tree.redo().unwrap());
        assert_eq!(text, "aaabbb");

        // Redo 3 → "aaabbbccc"
        apply_edits(&mut text, &tree.redo().unwrap());
        assert_eq!(text, "aaabbbccc");

        // Undo all → ""
        apply_edits(&mut text, &tree.undo().unwrap());
        apply_edits(&mut text, &tree.undo().unwrap());
        apply_edits(&mut text, &tree.undo().unwrap());
        assert_eq!(text, "");
    }

    #[test]
    fn branch_undo_redo_with_buffer() {
        let mut text = String::new();
        let mut tree = UndoTree::new();

        // Insert "A"
        let edit = Edit::Insert {
            pos: 0,
            text: "A".into(),
        };
        apply_edits(&mut text, std::slice::from_ref(&edit));
        tree.record(edit);
        tree.commit();

        // Insert "B" → "AB"
        let edit = Edit::Insert {
            pos: 1,
            text: "B".into(),
        };
        apply_edits(&mut text, std::slice::from_ref(&edit));
        tree.record(edit);
        tree.commit();
        assert_eq!(text, "AB");

        // Undo B → "A"
        apply_edits(&mut text, &tree.undo().unwrap());
        assert_eq!(text, "A");

        // Branch: insert "C" → "AC"
        let edit = Edit::Insert {
            pos: 1,
            text: "C".into(),
        };
        apply_edits(&mut text, std::slice::from_ref(&edit));
        tree.record(edit);
        tree.commit();
        assert_eq!(text, "AC");

        // Undo C → "A"
        apply_edits(&mut text, &tree.undo().unwrap());
        assert_eq!(text, "A");

        // redo → C (preferred) → "AC"
        apply_edits(&mut text, &tree.redo().unwrap());
        assert_eq!(text, "AC");

        // Undo C → "A", then explicit redo_branch(0) for B → "AB"
        apply_edits(&mut text, &tree.undo().unwrap());
        assert_eq!(text, "A");
        apply_edits(&mut text, &tree.redo_branch(0).unwrap());
        assert_eq!(text, "AB");
    }

    #[test]
    fn deep_branch_navigation() {
        let mut tree = UndoTree::new();

        // Build a chain: root → 1 → 2 → 3 → 4 → 5
        for i in 0..5 {
            tree.record(Edit::Insert {
                pos: i,
                text: format!("{i}"),
            });
            tree.commit();
        }
        assert_eq!(tree.depth(), 5);

        // Undo 3 levels
        tree.undo();
        tree.undo();
        tree.undo();
        assert_eq!(tree.depth(), 2);

        // Branch from depth 2
        tree.record(Edit::Insert {
            pos: 0,
            text: "X".into(),
        });
        tree.commit();
        assert_eq!(tree.depth(), 3);

        // Total nodes: 5 (original chain) + 1 (branch) = 6
        assert_eq!(tree.len(), 6);
    }
}
