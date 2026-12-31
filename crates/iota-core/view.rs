//! Views: a viewport into one buffer with its own cursor set.
//!
//! A [`View`] holds a `BufferId`, a non-empty ordered list of [`Cursor`]s with
//! a designated primary, and what a client sees of it (DESIGN §2.1, §3.1).
//! Cursors belong to views, never to buffers; two views of the same buffer have
//! independent cursors. Because cursors are marks in the buffer, and the first
//! visible line an anchor in it, every view's remap automatically when the
//! buffer is edited — no matter which view drove the edit (DESIGN §3.2).
//!
//! Where a window is scrolled to is not the view's: each client showing a view
//! has a place of its own in the buffer, and the server keeps those
//! (docs/display.org).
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
use crate::witness::CaretWitness;

new_key_type! {
    /// Stable identifier for a view within the editor.
    pub struct ViewId;
}

/// A named, view-scoped decoration layer (docs/search.org): absolute byte
/// ranges with opaque style ids, valid only against the buffer version
/// stamped here. Core stores overlays; it never interprets style ids or
/// validates ranges against text. The Lua boundary validates at set time, and
/// the render path drops a stale overlay wholesale rather than remapping it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Overlay {
    /// The buffer version the spans were computed against.
    pub version: u64,
    /// Byte ranges with interned style ids, kept sorted by start
    /// ([`View::set_overlay`] sorts stably, so a later same-range span wins
    /// under the render merge).
    pub spans: Vec<(ByteRange, u32)>,
}

/// What was last asked of a view's windows ([`View::show_from`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollRequest {
    /// Which request of the view's it is, counted from 1.
    pub number: u64,
    /// Where the line to begin at starts.
    pub top: usize,
}

/// A viewport into a buffer with an independent cursor set.
#[derive(Debug)]
pub struct View {
    buffer: BufferId,
    cursors: Vec<Cursor>,
    primary: usize,
    /// The first line on screen in the window this view last described to
    /// commands. Anchored in the buffer, so that it is still that line between
    /// an edit and the next render.
    scroll_top: AnchorId,
    /// How many lines that window shows.
    viewport_height: usize,
    /// The line the windows were last asked to begin at. Anchored as well: a
    /// command can edit between its request and the render that carries it out.
    show_from: AnchorId,
    /// How many requests there were.
    requests: u64,
    /// How many there were when a window last carried one out.
    requests_taken: u64,
    /// Where that window is taken to begin once the commands that ran since the
    /// last render are drawn ([`View::settle`]). The next three are of the same
    /// moment.
    settled_top: AnchorId,
    /// How many requests there were.
    requests_settled: u64,
    /// Whether the window was following the caret.
    follows: bool,
    /// Where the caret was.
    witness: CaretWitness,
    /// Counts the edits made through this view.
    own_edits: u64,
    /// The editing state this view is in (`"insert"`, `"normal"`, …). Core
    /// stores it as an opaque per-view label and never interprets it; its
    /// meaning — keymaps, fallback, cursor shape — lives in Lua
    /// (docs/keymap-state-mode.org). It is here, not in a Lua side table,
    /// because it is read on every keystroke and by the render path, and is
    /// genuinely view-scoped.
    state: String,
    /// Named decoration layers (docs/search.org). View-scoped (DESIGN §2.1)
    /// so two views of one buffer hold independent searches while clients
    /// sharing a view share highlights.
    overlays: HashMap<String, Overlay>,
    /// Bumped on every overlay mutation. Overlay changes bump no buffer
    /// version, so the render path compares this instead to know that a
    /// repaint is due. It compares per connection, so each mirror sharing the
    /// view catches up.
    overlay_epoch: u64,
}

/// The state a freshly opened view starts in: a modeless self-insert baseline.
const DEFAULT_STATE: &str = "insert";

/// Viewport height before any client reports a size: the classic 24-row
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
            viewport_height: DEFAULT_VIEWPORT_HEIGHT,
            show_from: buffer.create_scroll_anchor(id),
            requests: 0,
            requests_taken: 0,
            settled_top: buffer.create_scroll_anchor(id),
            requests_settled: 0,
            follows: true,
            witness: CaretWitness::new(buffer, 0)?,
            own_edits: 0,
            state: DEFAULT_STATE.to_owned(),
            overlays: HashMap::new(),
            overlay_epoch: 0,
        })
    }

    pub fn buffer_id(&self) -> BufferId {
        self.buffer
    }

    // ── State (docs/keymap-state-mode.org) ───────────────────────────

    /// The view's current editing state label.
    pub fn state(&self) -> &str {
        &self.state
    }

    /// Switch the view to `state`. The label is opaque to core; resolution and
    /// rendering give it meaning.
    pub fn set_state(&mut self, state: impl Into<String>) {
        self.state = state.into();
    }

    // ── Overlays (docs/search.org) ────────────────────────────────────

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

    /// Drop every overlay not stamped `version`.
    ///
    /// The buffer has changed since those were computed, and stale byte ranges
    /// may split codepoints or overrun lines, so a repaint without highlights
    /// is preferred (docs/search.org). Returns `true` when anything was
    /// dropped (the epoch bumped).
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

    /// A view always has at least one cursor, so `is_empty` is omitted: it
    /// would always return `false`.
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
    /// Afterwards the primary is the first cursor, in caret order, at or after
    /// the previous primary's caret. That is the previous primary unless
    /// another cursor shares its caret.
    pub fn normalize(&mut self, buffer: &mut Buffer) {
        let primary_head = self.primary().head_offset(buffer).unwrap_or(0);

        self.cursors
            .sort_by_key(|c| c.head_offset(buffer).unwrap_or(0));

        let mut i = 1;
        while i < self.cursors.len() {
            // Cursors that share a caret are next to each other but in no order
            // among themselves, so the twin may be further back than one.
            let head = self.cursors[i].head_offset(buffer);
            let anchor = self.cursors[i].anchor_offset(buffer);
            let same = self.cursors[..i]
                .iter()
                .rev()
                .take_while(|cursor| cursor.head_offset(buffer) == head)
                .any(|cursor| cursor.anchor_offset(buffer) == anchor);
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

    /// Free the marks of every cursor and the scroll anchors. Call this before
    /// dropping the view so they don't linger in the buffer.
    pub fn release(&mut self, buffer: &mut Buffer) {
        buffer.remove_scroll_anchor(self.scroll_top);
        buffer.remove_scroll_anchor(self.show_from);
        buffer.remove_scroll_anchor(self.settled_top);
        self.witness.release(buffer);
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
    /// are built first. If any offset is invalid (out of bounds or
    /// mid-codepoint, since the selection API takes caller-supplied offsets),
    /// the marks allocated so far are freed and the view is left untouched, so
    /// a bad snapshot never corrupts the cursor set or leaks marks. A snapshot
    /// always holds at least one cursor; an empty one becomes a single
    /// collapsed cursor at the origin to preserve the non-empty invariant.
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

    // ── What is on screen ────────────────────────────────────────────

    /// Say what a window shows of this view: its first line, by the byte offset
    /// `top`, how many lines, and whether it `follows` the caret. This is what a
    /// command is told (docs/display.org) and moves no window.
    pub fn set_visible(&mut self, buffer: &mut Buffer, top: usize, rows: usize, follows: bool) {
        // Putting an anchor where it is would lose what an undo needs to bring
        // a deleted line back.
        for anchor in [self.scroll_top, self.settled_top] {
            if buffer.scroll_anchor(anchor) != Some(top) {
                buffer.set_scroll_anchor(anchor, top);
            }
        }
        self.viewport_height = rows.max(1);
        self.settle_here(buffer, follows);
    }

    /// Byte offset of the first visible line: its start, or a place inside it
    /// once a deletion has joined it onto the line before.
    pub fn scroll_top(&self, buffer: &Buffer) -> usize {
        buffer.scroll_anchor(self.scroll_top).unwrap_or(0)
    }

    /// Visible lines, 24 until a window says otherwise.
    pub fn viewport_height(&self) -> usize {
        self.viewport_height
    }

    /// Ask every window on this view to begin at `line`, or at the last line when
    /// there is no such line. Each does when it is next rendered, and from there
    /// goes the least distance that shows the caret (docs/display.org).
    pub fn show_from(&mut self, buffer: &mut Buffer, line: usize) -> Result<()> {
        let line = line.min(buffer.len_lines().saturating_sub(1));
        let top = buffer.line_to_byte(line)?;
        buffer.set_scroll_anchor(self.show_from, top);
        self.requests += 1;
        Ok(())
    }

    /// The last request made by [`show_from`](View::show_from), if any was.
    pub fn scroll_request(&self, buffer: &Buffer) -> Option<ScrollRequest> {
        (self.requests > 0).then(|| ScrollRequest {
            number: self.requests,
            top: buffer.scroll_anchor(self.show_from).unwrap_or(0),
        })
    }

    /// The number of the last request a window has carried out, `0` before the
    /// first. A window opened after that was not there to be asked.
    pub fn scroll_requests_taken(&self) -> u64 {
        self.requests_taken
    }

    /// Say that a window has carried out the last request, or that the user has
    /// scrolled since.
    pub fn take_scroll_request(&mut self) {
        self.requests_taken = self.requests;
    }

    /// The first line on screen or, between the keys of a macro, the one that
    /// [`settle`](View::settle) has taken to be.
    pub fn top_line(&self, buffer: &Buffer) -> Result<usize> {
        buffer.byte_to_line(buffer.scroll_anchor(self.settled_top).unwrap_or(0))
    }

    /// The first line the windows will have when they are next rendered, as far
    /// as the server can tell, which is as if every line were one row high.
    /// Several commands can run between two renders, and one that scrolls by what
    /// is on screen has to go on from there.
    pub fn next_top_line(&self, buffer: &Buffer) -> Result<usize> {
        Ok(self.next_window(buffer)?.0)
    }

    /// Say that a command has run and another follows before the next render. The
    /// windows are taken to be where a render would have put them, so that what
    /// the next command does counts from there: after a page up and a few lines
    /// up the caret is no longer at the bottom.
    pub fn settle(&mut self, buffer: &mut Buffer) -> Result<()> {
        let (line, follows) = self.next_window(buffer)?;
        let caret = self.caret(buffer);
        let moved = self.witness.moved(buffer, caret, self.own_edits)
            || buffer.byte_to_line(caret)? != self.witness.line();
        // A window that nothing has happened to is where it is, whatever the count
        // of its lines says: in wrapped text that can be from before it was moved.
        // As in a window, an anchor that is on the line already stays: an undo
        // may have to bring the line back.
        if self.asks() || (moved && line != self.top_line(buffer)?) {
            buffer.set_scroll_anchor(self.settled_top, buffer.line_to_byte(line)?);
        }
        self.settle_here(buffer, follows);
        Ok(())
    }

    /// The first line of the windows after a render of this moment, and whether
    /// they follow the caret by then.
    fn next_window(&self, buffer: &Buffer) -> Result<(usize, bool)> {
        let top = match self.scroll_request(buffer) {
            Some(request) if self.asks() => buffer.byte_to_line(request.top)?,
            _ => self.top_line(buffer)?,
        };
        let caret = self.caret(buffer);
        let moved = self.witness.moved(buffer, caret, self.own_edits);
        if !(self.asks() || self.follows || moved) {
            return Ok((top, false));
        }
        let caret = buffer.byte_to_line(caret)?;
        let lowest = (caret + 1).saturating_sub(self.viewport_height);
        Ok((top.max(lowest).min(caret), true))
    }

    /// Whether a request is waiting that was not settled yet.
    fn asks(&self) -> bool {
        self.requests != self.requests_settled
    }

    fn settle_here(&mut self, buffer: &mut Buffer, follows: bool) {
        let caret = self.caret(buffer);
        self.witness.look(buffer, caret, self.own_edits);
        self.follows = follows;
        self.requests_settled = self.requests;
    }

    fn caret(&self, buffer: &Buffer) -> usize {
        self.primary().head_offset(buffer).unwrap_or(0)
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
            // 2 cursors × 2 marks, and where the caret was last seen
            assert_eq!(buffer.mark_count(), 5);
            view.remove_cursor(buffer, 1).unwrap();
            assert_eq!(view.cursor_count(), 1);
            assert_eq!(buffer.mark_count(), 3);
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
        assert_eq!(buffer.mark_count(), 7);
        view.collapse_to_primary(buffer);
        assert_eq!(view.cursor_count(), 1);
        assert_eq!(buffer.mark_count(), 3);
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
        // the duplicate's marks were freed: 3 cursors × 2 marks, and one more
        assert_eq!(buffer.mark_count(), 7);
    }

    /// The twins share their caret with a third cursor, which the sort by caret
    /// leaves between them.
    #[test]
    fn normalize_merges_twins_that_another_cursor_separates() {
        let (mut ed, _b, v) = view_on("abcdefgh");
        let (view, buffer) = ed.view_and_buffer_mut(v).unwrap();
        let mut snapshot = view.snapshot(buffer);
        let row = |anchor| ResolvedCursor {
            anchor,
            head: 5,
            ..snapshot.cursors[0]
        };
        snapshot.cursors = vec![row(0), row(3), row(0)];
        view.restore(buffer, &snapshot).unwrap();
        view.normalize(buffer);
        let anchors: Vec<usize> = view
            .resolved_cursors(buffer)
            .iter()
            .map(|cursor| cursor.anchor)
            .collect();
        assert_eq!(anchors, [0, 3]);
    }

    #[test]
    fn snapshot_restore_round_trips_cursors_and_marks() {
        let (mut ed, _b, v) = view_on("hello world foo");
        let (view, buffer) = ed.view_and_buffer_mut(v).unwrap();
        view.add_cursor(buffer, 6).unwrap();
        view.add_cursor(buffer, 12).unwrap();
        view.set_primary(1).unwrap();
        let snap = view.snapshot(buffer);
        assert_eq!(buffer.mark_count(), 7);

        // Move everything around, then restore.
        view.collapse_to_primary(buffer);
        view.primary().move_to(buffer, 0).unwrap();
        assert_eq!(buffer.mark_count(), 3);

        view.restore(buffer, &snap).unwrap();
        assert_eq!(view.cursor_count(), 3);
        assert_eq!(view.primary_index(), 1);
        let offsets: Vec<usize> = view
            .resolved_cursors(buffer)
            .iter()
            .map(|c| c.head)
            .collect();
        assert_eq!(offsets, vec![0, 6, 12]);
        // Old marks freed, new ones allocated: still 3 cursors × 2 marks, and one more.
        assert_eq!(buffer.mark_count(), 7);
    }

    #[test]
    fn restore_with_invalid_offset_leaves_view_unchanged() {
        // The Lua selection API feeds caller offsets through restore; a bad one
        // must not free the existing marks or empty the cursor set (which would
        // panic the next primary() access).
        let (mut ed, _b, v) = view_on("hello");
        let (view, buffer) = ed.view_and_buffer_mut(v).unwrap();
        let before = view.snapshot(buffer);
        assert_eq!(buffer.mark_count(), 3);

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
        assert_eq!(buffer.mark_count(), 3);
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
        // v1 cursor was at 0 with right gravity, so it moves with the insertion
        // to 2.
        assert_eq!(ed.view(v1).unwrap().primary().head_offset(buffer), Some(2));
        // v2 cursor was at 6, so it shifts to 8.
        assert_eq!(ed.view(v2).unwrap().primary().head_offset(buffer), Some(8));
    }

    // ── Overlays (docs/search.org) ────────────────────────────────────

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

    /// Ten lines are on screen from line 20 on, and the caret is on line 25.
    #[test]
    fn the_next_first_line_is_known_before_the_render() {
        let view_at = |caret: usize| {
            let text: String = (0..100).map(|_| "text\n").collect();
            let mut buffer = Buffer::from(text.as_str());
            let mut view = View::new(BufferId::default(), &mut buffer).unwrap();
            view.primary().move_to(&mut buffer, caret * 5).unwrap();
            view.set_visible(&mut buffer, 20 * 5, 10, false);
            (buffer, view)
        };
        for (line, next) in [(25, 20), (29, 20), (30, 21), (19, 19), (0, 0), (99, 90)] {
            let (mut buffer, view) = view_at(25);
            view.primary().move_to(&mut buffer, line * 5).unwrap();
            assert_eq!(view.next_top_line(&buffer).unwrap(), next, "to {line}");
        }
        for (asked, next) in [(22, 22), (25, 25), (40, 25), (16, 16), (0, 16)] {
            let (mut buffer, mut view) = view_at(25);
            view.show_from(&mut buffer, asked).unwrap();
            assert_eq!(view.next_top_line(&buffer).unwrap(), next, "from {asked}");
            // The caret moves within what is on screen by then.
            view.settle(&mut buffer).unwrap();
            view.primary().move_to(&mut buffer, (next + 3) * 5).unwrap();
            assert_eq!(view.next_top_line(&buffer).unwrap(), next, "from {asked}");
        }
        // The user has scrolled away from the caret, and it was not moved.
        let (mut buffer, view) = view_at(70);
        assert_eq!(view.next_top_line(&buffer).unwrap(), 20);
        // Nor by an edit that carries it along.
        buffer.insert(0, "one more\n").unwrap();
        assert_eq!(view.next_top_line(&buffer).unwrap(), 21);
    }

    /// The window has the caret in it, but the count of its lines is from an
    /// earlier one that had fewer.
    #[test]
    fn only_what_happens_moves_the_first_line() {
        let text: String = (0..100).map(|_| "text\n").collect();
        let mut buffer = Buffer::from(text.as_str());
        let mut view = View::new(BufferId::default(), &mut buffer).unwrap();
        view.primary().move_to(&mut buffer, 25 * 5).unwrap();
        view.set_visible(&mut buffer, 20 * 5, 3, true);
        view.settle(&mut buffer).unwrap();
        assert_eq!(view.top_line(&buffer).unwrap(), 20);
        // An edit that pushes the caret down can push it out of the window.
        buffer.insert(22 * 5, "one more\n").unwrap();
        assert_eq!(view.top_line(&buffer).unwrap(), 20);
        view.settle(&mut buffer).unwrap();
        assert_eq!(view.top_line(&buffer).unwrap(), 24);
        view.show_from(&mut buffer, 25).unwrap();
        assert_eq!(view.top_line(&buffer).unwrap(), 24);
        view.settle(&mut buffer).unwrap();
        assert_eq!(view.top_line(&buffer).unwrap(), 25);
    }
}
