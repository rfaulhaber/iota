//! Views: a viewport into one buffer with its own cursor set.
//!
//! A [`View`] holds a `BufferId`, a non-empty ordered list of [`Cursor`]s with
//! a designated primary, and a scroll position (DESIGN §2.1, §3.1). Cursors
//! belong to views, never to buffers; two views of the same buffer have
//! independent cursors and scroll. Because cursors are marks in the buffer,
//! and the scroll position an anchor in it, every view's remap automatically
//! when the buffer is edited — no matter which view drove the edit (§3.2).
//!
//! A view references its buffer by id only. Operations that create, move, or
//! remove cursors therefore take the owning [`Buffer`] so they can manage the
//! backing marks.

use std::collections::HashMap;

use slotmap::new_key_type;

use crate::anchor::AnchorId;
use crate::buffer::{Buffer, BufferId};
use crate::cursor::{Cursor, CursorKind, CursorSnapshot, ResolvedCursor};
use crate::edit::ByteRange;
use crate::error::{Error, Result};
use crate::mark::{Bias, MarkId};

new_key_type! {
    /// Stable identifier for a view within the editor.
    pub struct ViewId;
}

/// A named, view-scoped decoration layer (docs/search.org §5): absolute byte
/// ranges with opaque style ids, valid only against the buffer version
/// stamped here. Core stores overlays; it never interprets style ids or
/// validates ranges against text — the Lua boundary validates at set time,
/// and the render path drops a stale overlay wholesale rather than remapping
/// it (decision S-4).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Overlay {
    /// The buffer version the spans were computed against.
    pub version: u64,
    /// Byte ranges with interned style ids, kept sorted by start
    /// ([`View::set_overlay`] sorts, stably — a later same-range span wins
    /// under the render merge).
    pub spans: Vec<(ByteRange, u32)>,
}

/// A viewport into a buffer with an independent cursor set.
#[derive(Debug)]
pub struct View {
    buffer: BufferId,
    cursors: Vec<Cursor>,
    primary: usize,
    /// The topmost visible line, anchored in the buffer so an edit made
    /// elsewhere does not scroll the text under it.
    scroll_top: AnchorId,
    /// Where the primary caret was when the view was last drawn, as a mark:
    /// a caret still on it has been carried by edits and moved by nothing
    /// else. `None` until the first draw, and from an edit made through this
    /// view until the next.
    drawn_caret: Option<MarkId>,
    /// Counts the edits made through this view.
    own_edits: u64,
    /// Visible text rows (G1-2). View-scoped because scroll is view-scoped:
    /// mirrors at different terminal sizes share one viewport, so the last
    /// reported size wins — the same rule scroll already follows. Written from
    /// the client's `Resize`; read by the render clamp and Lua page motions.
    viewport_height: usize,
    /// The editing state this view is in (`"insert"`, `"normal"`, …). Core
    /// stores it as an opaque per-view label and never interprets it; its
    /// meaning — keymaps, fallback, cursor shape — lives in Lua (keymap design
    /// §4). It is here, not in a Lua side table, because it is read on every
    /// keystroke and by the render path, and is genuinely view-scoped.
    state: String,
    /// Named decoration layers (docs/search.org §5) — the view-local highlight
    /// slot DESIGN §2.1 reserved. View-scoped so two views of one buffer hold
    /// independent searches while clients sharing a view share highlights.
    overlays: HashMap<String, Overlay>,
    /// Bumped on every overlay mutation. Overlay changes bump no buffer
    /// version, so the render path compares this instead to know a repaint is
    /// due — per connection, so view-sharing mirrors each catch up.
    overlay_epoch: u64,
}

/// The state a freshly opened view starts in: a modeless self-insert baseline.
const DEFAULT_STATE: &str = "insert";

/// Viewport height before any client reports a size — the classic 24-row
/// terminal, matching the server's pre-`Resize` connection default.
const DEFAULT_VIEWPORT_HEIGHT: usize = 24;

impl View {
    /// Create a view on `buffer_id`, with a single collapsed cursor at offset 0.
    ///
    /// `buffer` must be the buffer identified by `buffer_id` (it owns the
    /// cursor's marks). The view belongs to no editor, so no edit counts as its
    /// own; [`Editor::open_view`](crate::editor::Editor::open_view) makes one
    /// that does.
    pub fn new(buffer_id: BufferId, buffer: &mut Buffer) -> Result<Self> {
        Self::with_id(ViewId::default(), buffer_id, buffer)
    }

    /// [`new`](View::new) for the view an editor is about to hold as `id`,
    /// under which its scroll anchor is kept.
    pub(crate) fn with_id(id: ViewId, buffer_id: BufferId, buffer: &mut Buffer) -> Result<Self> {
        let cursor = Cursor::new(buffer, 0, CursorKind::CharWise)?;
        Ok(Self {
            buffer: buffer_id,
            cursors: vec![cursor],
            primary: 0,
            scroll_top: buffer.create_scroll_anchor(id),
            drawn_caret: None,
            own_edits: 0,
            viewport_height: DEFAULT_VIEWPORT_HEIGHT,
            state: DEFAULT_STATE.to_owned(),
            overlays: HashMap::new(),
            overlay_epoch: 0,
        })
    }

    pub fn buffer_id(&self) -> BufferId {
        self.buffer
    }

    // ── State (keymap design §4) ─────────────────────────────────────

    /// The view's current editing state label.
    pub fn state(&self) -> &str {
        &self.state
    }

    /// Switch the view to `state`. The label is opaque to core; resolution and
    /// rendering give it meaning.
    pub fn set_state(&mut self, state: impl Into<String>) {
        self.state = state.into();
    }

    // ── Overlays (docs/search.org §5) ─────────────────────────────────

    /// Replace the overlay in `namespace`. Spans are sorted by start (stably,
    /// so a later same-range span keeps winning the render merge) and the
    /// epoch is bumped so every connection showing this view repaints.
    pub fn set_overlay(&mut self, namespace: impl Into<String>, mut overlay: Overlay) {
        overlay.spans.sort_by_key(|(range, _)| range.start);
        self.overlays.insert(namespace.into(), overlay);
        self.overlay_epoch += 1;
    }

    /// Remove the overlay in `namespace`; `true` if one existed.
    pub fn clear_overlay(&mut self, namespace: &str) -> bool {
        let removed = self.overlays.remove(namespace).is_some();
        if removed {
            self.overlay_epoch += 1;
        }
        removed
    }

    pub fn overlays(&self) -> &HashMap<String, Overlay> {
        &self.overlays
    }

    /// Monotone counter over overlay mutations; render state compares it to
    /// decide a repaint is due (overlay changes bump no buffer version).
    pub fn overlay_epoch(&self) -> u64 {
        self.overlay_epoch
    }

    /// Drop every overlay not stamped `version` — the buffer moved on, and
    /// stale byte ranges may split codepoints or overrun lines; a repaint
    /// without highlights is honest (docs/search.org §12). `true` when
    /// anything was dropped (the epoch bumped).
    pub fn drop_stale_overlays(&mut self, version: u64) -> bool {
        let before = self.overlays.len();
        self.overlays
            .retain(|_, overlay| overlay.version == version);
        let dropped = self.overlays.len() != before;
        if dropped {
            self.overlay_epoch += 1;
        }
        dropped
    }

    // ── Cursors ──────────────────────────────────────────────────────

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

    pub fn cursors(&self) -> &[Cursor] {
        &self.cursors
    }

    pub fn get(&self, index: usize) -> Option<&Cursor> {
        self.cursors.get(index)
    }

    pub fn get_mut(&mut self, index: usize) -> Option<&mut Cursor> {
        self.cursors.get_mut(index)
    }

    /// A view always has at least one cursor, so `is_empty` is intentionally
    /// omitted — it would always return `false`.
    #[allow(clippy::len_without_is_empty)]
    pub fn cursor_count(&self) -> usize {
        self.cursors.len()
    }

    /// Resolve every cursor to concrete offsets in display order.
    pub fn resolved_cursors(&self, buffer: &Buffer) -> Vec<ResolvedCursor> {
        self.cursors
            .iter()
            .filter_map(|c| c.resolve(buffer))
            .collect()
    }

    /// Add a collapsed cursor at `offset`, allocating its marks in `buffer`.
    pub fn add_cursor(&mut self, buffer: &mut Buffer, offset: usize) -> Result<()> {
        let cursor = Cursor::new(buffer, offset, CursorKind::CharWise)?;
        self.cursors.push(cursor);
        Ok(())
    }

    /// Remove the cursor at `index`, freeing its marks.
    ///
    /// Fails if this is the last cursor or the index is out of bounds. Adjusts
    /// the primary index to remain valid.
    pub fn remove_cursor(&mut self, buffer: &mut Buffer, index: usize) -> Result<()> {
        if self.cursors.len() <= 1 {
            return Err(Error::LastCursor);
        }
        if index >= self.cursors.len() {
            return Err(Error::CursorIndexOutOfBounds {
                index,
                count: self.cursors.len(),
            });
        }
        let removed = self.cursors.remove(index);
        free_marks(buffer, &removed);
        if self.primary > index {
            self.primary -= 1;
        } else if self.primary >= self.cursors.len() {
            self.primary = self.cursors.len() - 1;
        }
        Ok(())
    }

    /// Reduce to a single cursor, freeing the others' marks and keeping the
    /// primary.
    pub fn collapse_to_primary(&mut self, buffer: &mut Buffer) {
        let primary = self.cursors[self.primary];
        for (i, cursor) in self.cursors.iter().enumerate() {
            if i != self.primary {
                free_marks(buffer, cursor);
            }
        }
        self.cursors.clear();
        self.cursors.push(primary);
        self.primary = 0;
    }

    /// Sort cursors by caret offset and merge cursors that coincide (same
    /// anchor and head), freeing the merged-away cursors' marks.
    ///
    /// Preserves the primary cursor's identity: afterwards the primary points
    /// to the cursor at (or nearest after) the previous primary's caret.
    pub fn normalize(&mut self, buffer: &mut Buffer) {
        let primary_head = self.primary().head_offset(buffer).unwrap_or(0);

        self.cursors
            .sort_by_key(|c| c.head_offset(buffer).unwrap_or(0));

        let mut i = 1;
        while i < self.cursors.len() {
            let same = self.cursors[i].head_offset(buffer)
                == self.cursors[i - 1].head_offset(buffer)
                && self.cursors[i].anchor_offset(buffer)
                    == self.cursors[i - 1].anchor_offset(buffer);
            if same {
                let removed = self.cursors.remove(i);
                free_marks(buffer, &removed);
            } else {
                i += 1;
            }
        }

        self.primary = self
            .cursors
            .iter()
            .position(|c| c.head_offset(buffer).unwrap_or(0) >= primary_head)
            .unwrap_or(self.cursors.len() - 1);
    }

    /// Free the marks of every cursor and the scroll anchor — call before
    /// dropping the view so they don't linger in the buffer.
    pub fn release(&mut self, buffer: &mut Buffer) {
        buffer.remove_scroll_anchor(self.scroll_top);
        self.forget_drawn_caret(buffer);
        for cursor in &self.cursors {
            free_marks(buffer, cursor);
        }
        self.cursors.clear();
    }

    // ── Undo snapshot / restore (DESIGN §7) ──────────────────────────

    /// Capture the current cursor set as a [`CursorSnapshot`] for undo history.
    pub fn snapshot(&self, buffer: &Buffer) -> CursorSnapshot {
        CursorSnapshot {
            cursors: self.resolved_cursors(buffer),
            primary: self.primary,
        }
    }

    /// Replace the cursor set with the one captured in `snapshot`, allocating
    /// fresh marks in `buffer` and freeing the old ones.
    ///
    /// Used by undo/redo and the Lua selection API. **Atomic:** the new cursors
    /// are built first; if any offset is invalid (out of bounds or mid-codepoint
    /// — the selection API takes caller-supplied offsets) the marks allocated so
    /// far are freed and the view is left untouched, so a bad snapshot never
    /// corrupts the cursor set or leaks marks. A snapshot always holds at least
    /// one cursor; an empty one becomes a single collapsed cursor at the origin
    /// to preserve the non-empty invariant.
    pub fn restore(&mut self, buffer: &mut Buffer, snapshot: &CursorSnapshot) -> Result<()> {
        let mut rebuilt = Vec::with_capacity(snapshot.cursors.len());
        for resolved in &snapshot.cursors {
            match Cursor::from_resolved(buffer, resolved) {
                Ok(cursor) => rebuilt.push(cursor),
                Err(err) => {
                    for cursor in &rebuilt {
                        free_marks(buffer, cursor);
                    }
                    return Err(err);
                }
            }
        }

        for cursor in &self.cursors {
            free_marks(buffer, cursor);
        }

        if rebuilt.is_empty() {
            rebuilt.push(Cursor::new(buffer, 0, CursorKind::CharWise)?);
            self.primary = 0;
        } else {
            self.primary = snapshot.primary.min(rebuilt.len() - 1);
        }
        self.cursors = rebuilt;
        Ok(())
    }

    // ── Scroll ───────────────────────────────────────────────────────

    /// Byte offset of the topmost visible line: its start, or a place inside
    /// it once a deletion has joined it onto the line before.
    pub fn scroll_top(&self, buffer: &Buffer) -> usize {
        buffer.scroll_anchor(self.scroll_top).unwrap_or(0)
    }

    /// Put the line starting at `offset` at the top.
    pub fn set_scroll_top(&mut self, buffer: &mut Buffer, offset: usize) {
        buffer.set_scroll_anchor(self.scroll_top, offset);
    }

    /// Record the primary caret as drawn where it is.
    pub fn set_drawn_caret(&mut self, buffer: &mut Buffer) {
        let Some(head) = self.primary().head_offset(buffer) else {
            return;
        };
        let kept = self
            .drawn_caret
            .is_some_and(|mark| buffer.set_mark(mark, head).unwrap_or(false));
        if !kept {
            // The caret's own gravity, so the two ride an insertion together.
            self.drawn_caret = buffer.create_mark(head, Bias::After).ok();
        }
    }

    /// Whether whatever moved the primary caret since it was last drawn was
    /// edits made elsewhere, and nothing this view did.
    pub fn caret_was_carried(&self, buffer: &Buffer) -> bool {
        self.drawn_caret
            .and_then(|mark| buffer.mark_offset(mark))
            .is_some_and(|drawn| self.primary().head_offset(buffer) == Some(drawn))
    }

    /// How many edits were made through this view, undo and redo included.
    /// Typing carries every mark at the caret along with it, so a caret still
    /// on its mark can have moved all the same if this went up.
    pub fn own_edits(&self) -> u64 {
        self.own_edits
    }

    pub(crate) fn count_own_edit(&mut self) {
        self.own_edits += 1;
    }

    /// This view edited its buffer: where its caret goes is its own doing.
    pub(crate) fn forget_drawn_caret(&mut self, buffer: &mut Buffer) {
        if let Some(mark) = self.drawn_caret.take() {
            buffer.remove_mark(mark);
        }
    }

    /// Visible text rows (G1-2): the last size a client reported, 24 until one
    /// does. Read by the render's follow-caret clamp and Lua page motions.
    pub fn viewport_height(&self) -> usize {
        self.viewport_height
    }

    pub fn set_viewport_height(&mut self, rows: usize) {
        self.viewport_height = rows.max(1);
    }
}

fn free_marks(buffer: &mut Buffer, cursor: &Cursor) {
    for mark in cursor.marks() {
        buffer.remove_mark(mark);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::editor::Editor;

    fn view_on(text: &str) -> (Editor, BufferId, ViewId) {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text(text);
        let v = ed.open_view(b).unwrap();
        (ed, b, v)
    }

    #[test]
    fn new_view_has_one_cursor_at_origin() {
        let (ed, b, v) = view_on("hello");
        let view = ed.view(v).unwrap();
        let buffer = ed.buffer(b).unwrap();
        assert_eq!(view.cursor_count(), 1);
        assert_eq!(view.primary().head_offset(buffer), Some(0));
    }

    #[test]
    fn new_view_starts_in_insert_state() {
        let (mut ed, _b, v) = view_on("hello");
        assert_eq!(ed.view(v).unwrap().state(), "insert");
        ed.view_mut(v).unwrap().set_state("normal");
        assert_eq!(ed.view(v).unwrap().state(), "normal");
    }

    #[test]
    fn add_and_remove_cursors_manage_marks() {
        let (mut ed, b, v) = view_on("hello world");
        {
            let (view, buffer) = ed.view_and_buffer_mut(v).unwrap();
            view.add_cursor(buffer, 6).unwrap();
            assert_eq!(view.cursor_count(), 2);
            // 2 cursors × 2 marks
            assert_eq!(buffer.mark_count(), 4);
            view.remove_cursor(buffer, 1).unwrap();
            assert_eq!(view.cursor_count(), 1);
            assert_eq!(buffer.mark_count(), 2);
        }
        let _ = b;
    }

    #[test]
    fn cannot_remove_last_cursor() {
        let (mut ed, _b, v) = view_on("hello");
        let (view, buffer) = ed.view_and_buffer_mut(v).unwrap();
        assert!(matches!(
            view.remove_cursor(buffer, 0).unwrap_err(),
            Error::LastCursor
        ));
    }

    #[test]
    fn collapse_to_primary_frees_other_marks() {
        let (mut ed, _b, v) = view_on("hello world");
        let (view, buffer) = ed.view_and_buffer_mut(v).unwrap();
        view.add_cursor(buffer, 3).unwrap();
        view.add_cursor(buffer, 6).unwrap();
        assert_eq!(buffer.mark_count(), 6);
        view.collapse_to_primary(buffer);
        assert_eq!(view.cursor_count(), 1);
        assert_eq!(buffer.mark_count(), 2);
    }

    #[test]
    fn normalize_sorts_and_dedups() {
        let (mut ed, _b, v) = view_on("hello world foo");
        let (view, buffer) = ed.view_and_buffer_mut(v).unwrap();
        // primary is at 0; add out of order and a duplicate of one of them
        view.add_cursor(buffer, 12).unwrap();
        view.add_cursor(buffer, 6).unwrap();
        view.add_cursor(buffer, 6).unwrap(); // duplicate caret
        assert_eq!(view.cursor_count(), 4);
        view.normalize(buffer);
        let offsets: Vec<usize> = view
            .resolved_cursors(buffer)
            .iter()
            .map(|c| c.head)
            .collect();
        assert_eq!(offsets, vec![0, 6, 12]);
        // the duplicate's marks were freed: 3 cursors × 2 marks
        assert_eq!(buffer.mark_count(), 6);
    }

    #[test]
    fn snapshot_restore_round_trips_cursors_and_marks() {
        let (mut ed, _b, v) = view_on("hello world foo");
        let (view, buffer) = ed.view_and_buffer_mut(v).unwrap();
        view.add_cursor(buffer, 6).unwrap();
        view.add_cursor(buffer, 12).unwrap();
        view.set_primary(1).unwrap();
        let snap = view.snapshot(buffer);
        assert_eq!(buffer.mark_count(), 6);

        // Move everything around, then restore.
        view.collapse_to_primary(buffer);
        view.primary().move_to(buffer, 0).unwrap();
        assert_eq!(buffer.mark_count(), 2);

        view.restore(buffer, &snap).unwrap();
        assert_eq!(view.cursor_count(), 3);
        assert_eq!(view.primary_index(), 1);
        let offsets: Vec<usize> = view
            .resolved_cursors(buffer)
            .iter()
            .map(|c| c.head)
            .collect();
        assert_eq!(offsets, vec![0, 6, 12]);
        // Old marks freed, new ones allocated: still 3 cursors × 2 marks.
        assert_eq!(buffer.mark_count(), 6);
    }

    #[test]
    fn restore_with_invalid_offset_leaves_view_unchanged() {
        // The Lua selection API feeds caller offsets through restore; a bad one
        // must not free the existing marks or empty the cursor set (which would
        // panic the next primary() access).
        let (mut ed, _b, v) = view_on("hello");
        let (view, buffer) = ed.view_and_buffer_mut(v).unwrap();
        let before = view.snapshot(buffer);
        assert_eq!(buffer.mark_count(), 2);

        let bad = CursorSnapshot {
            cursors: vec![ResolvedCursor {
                anchor: 0,
                head: 9999, // out of bounds
                kind: CursorKind::CharWise,
            }],
            primary: 0,
        };
        assert!(view.restore(buffer, &bad).is_err());

        // View intact: original cursor, no leaked marks, primary still valid.
        assert_eq!(view.cursor_count(), 1);
        assert_eq!(buffer.mark_count(), 2);
        assert_eq!(view.snapshot(buffer), before);
        let _ = view.primary().head_offset(buffer); // would panic if empty
    }

    #[test]
    fn two_views_have_independent_cursors() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("hello world");
        let v1 = ed.open_view(b).unwrap();
        let v2 = ed.open_view(b).unwrap();

        // Move v2's caret to 6, leave v1's at 0.
        {
            let (view2, buffer) = ed.view_and_buffer_mut(v2).unwrap();
            view2.primary().move_to(buffer, 6).unwrap();
        }
        let buffer = ed.buffer(b).unwrap();
        assert_eq!(ed.view(v1).unwrap().primary().head_offset(buffer), Some(0));
        assert_eq!(ed.view(v2).unwrap().primary().head_offset(buffer), Some(6));
    }

    #[test]
    fn edit_remaps_cursors_in_all_views() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("hello world");
        let v1 = ed.open_view(b).unwrap();
        let v2 = ed.open_view(b).unwrap();
        {
            let (view2, buffer) = ed.view_and_buffer_mut(v2).unwrap();
            view2.primary().move_to(buffer, 6).unwrap();
        }

        // Edit the buffer directly (as if driven by v1). Both views' cursors
        // are marks in this buffer, so both remap.
        ed.buffer_mut(b).unwrap().insert(0, ">>").unwrap();

        let buffer = ed.buffer(b).unwrap();
        // v1 cursor was at 0 with right gravity → rides the insertion to 2.
        assert_eq!(ed.view(v1).unwrap().primary().head_offset(buffer), Some(2));
        // v2 cursor was at 6 → shifts to 8.
        assert_eq!(ed.view(v2).unwrap().primary().head_offset(buffer), Some(8));
    }

    // ── Overlays (docs/search.org §5) ─────────────────────────────────

    #[test]
    fn overlay_set_clear_and_epoch() {
        let mut buffer = Buffer::from("hello");
        let mut view = View::new(BufferId::default(), &mut buffer).unwrap();
        assert_eq!(view.overlay_epoch(), 0);

        view.set_overlay(
            "search",
            Overlay {
                version: 0,
                spans: vec![(0..2, 1)],
            },
        );
        assert_eq!(view.overlay_epoch(), 1);
        assert_eq!(view.overlays()["search"].spans, vec![(0..2, 1)]);

        assert!(view.clear_overlay("search"));
        assert_eq!(view.overlay_epoch(), 2);
        // Clearing nothing bumps nothing: repeated clears stay idempotent.
        assert!(!view.clear_overlay("search"));
        assert_eq!(view.overlay_epoch(), 2);
    }

    #[test]
    fn overlay_spans_sort_stably_on_set() {
        let mut buffer = Buffer::from("hello world");
        let mut view = View::new(BufferId::default(), &mut buffer).unwrap();
        // Out-of-order input, plus a same-range pair whose later entry
        // (the "current match" span) must stay after its twin.
        view.set_overlay(
            "search",
            Overlay {
                version: 0,
                spans: vec![(6..9, 1), (0..3, 1), (0..3, 2)],
            },
        );
        assert_eq!(
            view.overlays()["search"].spans,
            vec![(0..3, 1), (0..3, 2), (6..9, 1)]
        );
    }

    #[test]
    fn stale_overlays_drop_wholesale() {
        let mut buffer = Buffer::from("hello");
        let mut view = View::new(BufferId::default(), &mut buffer).unwrap();
        view.set_overlay(
            "search",
            Overlay {
                version: 0,
                spans: vec![(0..2, 1)],
            },
        );
        view.set_overlay(
            "fresh",
            Overlay {
                version: 1,
                spans: vec![(0..1, 2)],
            },
        );
        let epoch = view.overlay_epoch();

        assert!(view.drop_stale_overlays(1));
        assert!(!view.overlays().contains_key("search"));
        assert!(view.overlays().contains_key("fresh"));
        assert_eq!(view.overlay_epoch(), epoch + 1);
        // Nothing left to drop: no bump.
        assert!(!view.drop_stale_overlays(1));
        assert_eq!(view.overlay_epoch(), epoch + 1);
    }
}
