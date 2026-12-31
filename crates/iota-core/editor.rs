//! The editor: the single owner of all server-side state.
//!
//! `Editor` owns the buffers, views, and workspaces and the `buffer_views`
//! reverse index (DESIGN §2.1). There is no global mutable state outside it.
//! Cursors live in views; views reference buffers by id; workspaces scope
//! buffer membership (and, from Phase 3, settings).
//!
//! `ClientConn`/`clients` are intentionally absent until Phase 4, when the
//! protocol exists and there is something concrete for a client to be.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use slotmap::SlotMap;

use crate::buffer::{Buffer, BufferId};
use crate::edit::EditOp;
use crate::error::{Error, Result};
use crate::view::{View, ViewId};
use crate::workspace::{Workspace, WorkspaceId};

/// The root of all editor state.
#[derive(Debug)]
pub struct Editor {
    workspaces: SlotMap<WorkspaceId, Workspace>,
    buffers: SlotMap<BufferId, Buffer>,
    views: SlotMap<ViewId, View>,
    /// Reverse index: which views observe a given buffer.
    buffer_views: HashMap<BufferId, HashSet<ViewId>>,
    /// Buffers whose undo group is held open by an explicit
    /// [`begin_undo_group`](Editor::begin_undo_group), keyed to the holding
    /// view (DESIGN §7).
    undo_holds: HashMap<BufferId, ViewId>,
    /// Reverse index: the one workspace each buffer belongs to (WS-1).
    buffer_workspace: HashMap<BufferId, WorkspaceId>,
    /// The implicit workspace every buffer joins unless placed elsewhere
    /// (decision #9); the one that cannot be closed.
    default_workspace: WorkspaceId,
    /// The state label every freshly opened view starts in (G5-1). Opaque to
    /// core, like [`View`]'s own state field; meaning lives in Lua. The
    /// core (`View::new`) baseline of `"insert"` is right for a modeless
    /// package (base/cua) and wrong for a modal one — `iota.state.set_default`
    /// lets a package (vim) claim it once, at config load, before any view
    /// exists to migrate.
    default_view_state: String,
}

/// The decision-16 default for how long a coalesced insert group may sit idle
/// before the next edit starts a new undo node.
pub const DEFAULT_COALESCE_IDLE: Duration = Duration::from_secs(2);

/// The engine default for [`Editor::default_view_state`] until a package
/// overrides it — matches [`View`]'s own modeless baseline.
const DEFAULT_VIEW_STATE: &str = "insert";

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}

impl Editor {
    pub fn new() -> Self {
        let mut workspaces = SlotMap::with_key();
        let default_workspace = workspaces.insert(Workspace::new());
        Self {
            workspaces,
            buffers: SlotMap::with_key(),
            views: SlotMap::with_key(),
            buffer_views: HashMap::new(),
            undo_holds: HashMap::new(),
            buffer_workspace: HashMap::new(),
            default_workspace,
            default_view_state: DEFAULT_VIEW_STATE.to_owned(),
        }
    }

    // ── Buffers ──────────────────────────────────────────────────────

    /// Insert a buffer and add it to the default workspace.
    pub fn create_buffer(&mut self, buffer: Buffer) -> BufferId {
        let id = self.buffers.insert(buffer);
        self.workspaces[self.default_workspace].add_buffer(id);
        self.buffer_workspace.insert(id, self.default_workspace);
        id
    }

    /// Insert a buffer into `workspace` (WS-3's placement).
    pub fn create_buffer_in(&mut self, workspace: WorkspaceId, buffer: Buffer) -> Result<BufferId> {
        if !self.workspaces.contains_key(workspace) {
            return Err(Error::WorkspaceNotFound);
        }
        let id = self.buffers.insert(buffer);
        self.workspaces[workspace].add_buffer(id);
        self.buffer_workspace.insert(id, workspace);
        Ok(id)
    }

    pub fn create_buffer_from_text(&mut self, text: &str) -> BufferId {
        self.create_buffer(Buffer::from(text))
    }

    /// Move a buffer to `workspace`, leaving the one it was in. A no-op when
    /// it is already there.
    pub fn move_buffer(&mut self, id: BufferId, workspace: WorkspaceId) -> Result<()> {
        if !self.buffers.contains_key(id) {
            return Err(Error::BufferNotFound);
        }
        if !self.workspaces.contains_key(workspace) {
            return Err(Error::WorkspaceNotFound);
        }
        if let Some(previous) = self.buffer_workspace.insert(id, workspace)
            && previous != workspace
            && let Some(old) = self.workspaces.get_mut(previous)
        {
            old.remove_buffer(id);
        }
        self.workspaces[workspace].add_buffer(id);
        Ok(())
    }

    /// The workspace a buffer belongs to; `None` for a closed buffer.
    pub fn workspace_of(&self, id: BufferId) -> Option<WorkspaceId> {
        self.buffer_workspace.get(&id).copied()
    }

    /// Close a buffer, discarding every view that observed it.
    pub fn close_buffer(&mut self, id: BufferId) -> Option<Buffer> {
        self.undo_holds.remove(&id);
        if let Some(view_ids) = self.buffer_views.remove(&id) {
            for view_id in view_ids {
                self.views.remove(view_id);
            }
        }
        // The index names the one workspace the buffer is in, but the raw
        // `Workspace::add_buffer` is public (the Phase 1 forward-compat test
        // uses it), so every set is swept rather than trusted.
        self.buffer_workspace.remove(&id);
        for workspace in self.workspaces.values_mut() {
            workspace.remove_buffer(id);
        }
        self.buffers.remove(id)
    }

    pub fn buffer(&self, id: BufferId) -> Option<&Buffer> {
        self.buffers.get(id)
    }

    pub fn buffer_mut(&mut self, id: BufferId) -> Option<&mut Buffer> {
        self.buffers.get_mut(id)
    }

    pub fn buffer_ids(&self) -> impl Iterator<Item = BufferId> {
        self.buffers.keys()
    }

    // ── Views ────────────────────────────────────────────────────────

    /// Open a fresh view on a buffer, returning its id.
    ///
    /// This is the default behaviour when a client opens a buffer: each gets
    /// independent cursors and scroll (§3.2). To mirror an existing view,
    /// attach a window to its `ViewId` instead (Phase 4).
    pub fn open_view(&mut self, buffer_id: BufferId) -> Result<ViewId> {
        let buffer = self
            .buffers
            .get_mut(buffer_id)
            .ok_or(Error::BufferNotFound)?;
        let view_id = self.views.try_insert_with_key(|id| {
            let mut view = View::with_id(id, buffer_id, buffer)?;
            view.set_state(self.default_view_state.as_str());
            Ok::<_, Error>(view)
        })?;
        self.buffer_views
            .entry(buffer_id)
            .or_default()
            .insert(view_id);
        Ok(view_id)
    }

    /// Set the state label every subsequently opened view starts in (G5-1).
    /// Does not affect views already open. Core stores the label opaquely
    /// and never interprets it — `iota.state.set_default` (keymap.lua)
    /// validates the name is a defined state before calling through.
    pub fn set_default_view_state(&mut self, name: &str) {
        self.default_view_state = name.to_owned();
    }

    /// Close a view, freeing its cursor marks from the buffer. A hold the view
    /// had on its buffer's undo group is released (committing the group).
    pub fn close_view(&mut self, view_id: ViewId) -> Result<()> {
        let mut view = self.views.remove(view_id).ok_or(Error::ViewNotFound)?;
        let buffer_id = view.buffer_id();
        if self.undo_holds.get(&buffer_id) == Some(&view_id) {
            self.undo_holds.remove(&buffer_id);
            if let Some(buffer) = self.buffers.get_mut(buffer_id) {
                buffer.commit_undo();
            }
        }
        if let Some(buffer) = self.buffers.get_mut(buffer_id) {
            view.release(buffer);
        }
        if let Some(views) = self.buffer_views.get_mut(&buffer_id) {
            views.remove(&view_id);
            if views.is_empty() {
                self.buffer_views.remove(&buffer_id);
            }
        }
        Ok(())
    }

    pub fn view(&self, id: ViewId) -> Option<&View> {
        self.views.get(id)
    }

    pub fn view_mut(&mut self, id: ViewId) -> Option<&mut View> {
        self.views.get_mut(id)
    }

    pub fn view_ids(&self) -> impl Iterator<Item = ViewId> {
        self.views.keys()
    }

    /// The views observing a buffer.
    pub fn views_of(&self, buffer_id: BufferId) -> impl Iterator<Item = ViewId> + '_ {
        self.buffer_views
            .get(&buffer_id)
            .into_iter()
            .flat_map(|views| views.iter().copied())
    }

    /// Borrow a view and its buffer together, for cursor operations that must
    /// touch both. They live in separate maps, so this hands out two disjoint
    /// mutable borrows.
    pub fn view_and_buffer_mut(&mut self, view_id: ViewId) -> Option<(&mut View, &mut Buffer)> {
        let view = self.views.get_mut(view_id)?;
        let buffer = self.buffers.get_mut(view.buffer_id())?;
        Some((view, buffer))
    }

    // ── Editing & Undo (DESIGN §7) ───────────────────────────────────

    /// Run a command against a view and its buffer as one undo step.
    ///
    /// Snapshots the acting view's cursors, runs `f` (which performs the text
    /// edits via [`Buffer::apply`] and any cursor moves), and commits the
    /// buffer's pending undo group before and after — one command, one node.
    /// While the buffer's group is [held](Editor::begin_undo_group) by
    /// `view_id`, the transaction coalesces into the group instead.
    pub fn transact<F>(&mut self, view_id: ViewId, f: F) -> Result<()>
    where
        F: FnOnce(&mut View, &mut Buffer) -> Result<()>,
    {
        self.transact_grouped(view_id, None, f)
    }

    /// Run a command like [`transact`](Editor::transact), but coalesce its
    /// edits into the buffer's pending undo group (DESIGN §7).
    ///
    /// The group breaks first — committing as its own node — if it has been
    /// idle longer than `idle` (`None` = never; checked lazily, no timers) or
    /// if a different view drove it. Consecutive self-inserts routed through
    /// here form the decision-16 default of one node per typing burst.
    pub fn transact_coalescing<F>(
        &mut self,
        view_id: ViewId,
        idle: Option<Duration>,
        f: F,
    ) -> Result<()>
    where
        F: FnOnce(&mut View, &mut Buffer) -> Result<()>,
    {
        self.transact_grouped(view_id, Some(idle), f)
    }

    /// The shared transaction body. `coalesce` is `None` for a boundary
    /// transaction, `Some(idle)` for a coalescing one; an active hold
    /// overrides either (the holder always coalesces with no idle break, and
    /// any other view is forced to a boundary so its edits never join the
    /// held group).
    fn transact_grouped<F>(
        &mut self,
        view_id: ViewId,
        coalesce: Option<Option<Duration>>,
        f: F,
    ) -> Result<()>
    where
        F: FnOnce(&mut View, &mut Buffer) -> Result<()>,
    {
        let buffer_id = self
            .views
            .get(view_id)
            .ok_or(Error::ViewNotFound)?
            .buffer_id();
        let coalesce = match self.undo_holds.get(&buffer_id) {
            Some(&holder) if holder == view_id => Some(None),
            Some(_) => None,
            None => coalesce,
        };

        let (view, buffer) = self
            .view_and_buffer_mut(view_id)
            .ok_or(Error::ViewNotFound)?;
        let break_first = match coalesce {
            None => true,
            Some(idle) => {
                buffer.has_pending_undo()
                    && (buffer.undo_pending_view() != Some(view_id)
                        || idle.is_some_and(|limit| {
                            buffer
                                .undo_pending_since()
                                .is_some_and(|at| at.elapsed() >= limit)
                        }))
            }
        };
        if break_first {
            buffer.commit_undo();
        }

        let before = view.snapshot(buffer);
        view.forget_drawn_caret(buffer);
        view.count_own_edit();
        buffer.set_acting_view(Some(view_id));
        let outcome = f(view, buffer);
        buffer.set_acting_view(None);
        outcome?;
        let after = view.snapshot(buffer);
        buffer.merge_pending_undo_cursors(view_id, before, after);
        if coalesce.is_none() {
            buffer.commit_undo();
        }
        Ok(())
    }

    /// Hold `view_id`'s buffer's undo group open: until
    /// [`end_undo_group`](Editor::end_undo_group), every transaction from this
    /// view coalesces into one node regardless of its requested grouping.
    ///
    /// Any pending group is committed first (the group starts clean). A
    /// repeated begin by the same holder is a no-op, so replay closures can
    /// wrap themselves defensively; a begin while another view holds takes
    /// the hold over (committing that group).
    pub fn begin_undo_group(&mut self, view_id: ViewId) -> Result<()> {
        let buffer_id = self
            .views
            .get(view_id)
            .ok_or(Error::ViewNotFound)?
            .buffer_id();
        if self.undo_holds.get(&buffer_id) == Some(&view_id) {
            return Ok(());
        }
        if let Some(buffer) = self.buffers.get_mut(buffer_id) {
            buffer.commit_undo();
        }
        self.undo_holds.insert(buffer_id, view_id);
        Ok(())
    }

    /// Release a hold taken by [`begin_undo_group`](Editor::begin_undo_group),
    /// committing the held group as one node. A no-op when `view_id` does not
    /// hold its buffer's group, so an unconditional end is always safe.
    pub fn end_undo_group(&mut self, view_id: ViewId) -> Result<()> {
        let buffer_id = self
            .views
            .get(view_id)
            .ok_or(Error::ViewNotFound)?
            .buffer_id();
        if self.undo_holds.get(&buffer_id) == Some(&view_id) {
            self.undo_holds.remove(&buffer_id);
            if let Some(buffer) = self.buffers.get_mut(buffer_id) {
                buffer.commit_undo();
            }
        }
        Ok(())
    }

    /// Force an undo boundary on `view_id`'s buffer: commit the pending group
    /// now, even under a hold (the hold itself survives; subsequent edits
    /// start a fresh group). This is the Lua `view:undo_boundary()` primitive.
    pub fn undo_boundary(&mut self, view_id: ViewId) -> Result<()> {
        let buffer_id = self
            .views
            .get(view_id)
            .ok_or(Error::ViewNotFound)?
            .buffer_id();
        let buffer = self
            .buffers
            .get_mut(buffer_id)
            .ok_or(Error::BufferNotFound)?;
        buffer.commit_undo();
        Ok(())
    }

    /// Commit the pending undo group because the view's cursors moved
    /// (decision 16: motion breaks coalescing) — unless the group is held,
    /// since an explicit group means "one node until release".
    pub fn undo_break_on_motion(&mut self, view_id: ViewId) -> Result<()> {
        let buffer_id = self
            .views
            .get(view_id)
            .ok_or(Error::ViewNotFound)?
            .buffer_id();
        if self.undo_holds.contains_key(&buffer_id) {
            return Ok(());
        }
        let buffer = self
            .buffers
            .get_mut(buffer_id)
            .ok_or(Error::BufferNotFound)?;
        buffer.commit_undo();
        Ok(())
    }

    /// Run a batch edit against `buffer_id` as its own undo step — the
    /// view-less [`transact`](Editor::transact) for buffer-level batch
    /// primitives (`replace_all`, docs/search.org §8.1) that must not join a
    /// pending typing burst. Break-first and commit-after are hold-aware
    /// exactly like [`transact`](Editor::transact); with no view there is no
    /// cursor snapshot to stamp — cursors follow the edit through mark
    /// remapping, and undo restores text without a cursor restore.
    pub fn transact_buffer<T, F>(&mut self, buffer_id: BufferId, f: F) -> Result<T>
    where
        F: FnOnce(&mut Buffer) -> Result<T>,
    {
        let held = self.undo_holds.contains_key(&buffer_id);
        let buffer = self
            .buffers
            .get_mut(buffer_id)
            .ok_or(Error::BufferNotFound)?;
        if !held {
            buffer.commit_undo();
        }
        let value = f(buffer)?;
        if !held {
            buffer.commit_undo();
        }
        Ok(value)
    }

    /// Apply a batch of text edits through `view_id` as one undo step.
    ///
    /// Convenience over [`transact`](Editor::transact) for the common case of a
    /// pure text edit with no explicit cursor repositioning; the view's cursors
    /// follow the edit automatically through mark remapping.
    pub fn edit(&mut self, view_id: ViewId, ops: &[EditOp]) -> Result<()> {
        self.transact(view_id, |_view, buffer| {
            buffer.apply(ops)?;
            Ok(())
        })
    }

    /// Undo the last edit group on `view_id`'s buffer, restoring the acting
    /// view's cursors. Returns `false` if there was nothing to undo.
    ///
    /// The cursor state is restored on the *acting* view recorded with the edit
    /// (DESIGN §7), which may differ from `view_id`; other views observing the
    /// buffer follow the text change through their marks.
    pub fn undo(&mut self, view_id: ViewId) -> Result<bool> {
        let view = self.views.get_mut(view_id).ok_or(Error::ViewNotFound)?;
        let buffer = self
            .buffers
            .get_mut(view.buffer_id())
            .ok_or(Error::BufferNotFound)?;
        view.forget_drawn_caret(buffer);
        view.count_own_edit();
        buffer.set_acting_view(Some(view_id));
        let step = buffer.undo();
        buffer.set_acting_view(None);
        let Some(step) = step else {
            return Ok(false);
        };
        if let Some(cursors) = step.cursors
            && let Some((view, buffer)) = self.view_and_buffer_mut(cursors.view)
        {
            view.restore(buffer, &cursors.before)?;
        }
        Ok(true)
    }

    /// Redo the next edit group on `view_id`'s buffer, restoring the acting
    /// view's post-edit cursors. Returns `false` if there was nothing to redo.
    pub fn redo(&mut self, view_id: ViewId) -> Result<bool> {
        let view = self.views.get_mut(view_id).ok_or(Error::ViewNotFound)?;
        let buffer = self
            .buffers
            .get_mut(view.buffer_id())
            .ok_or(Error::BufferNotFound)?;
        view.forget_drawn_caret(buffer);
        view.count_own_edit();
        buffer.set_acting_view(Some(view_id));
        let step = buffer.redo();
        buffer.set_acting_view(None);
        let Some(step) = step else {
            return Ok(false);
        };
        if let Some(cursors) = step.cursors
            && let Some((view, buffer)) = self.view_and_buffer_mut(cursors.view)
        {
            view.restore(buffer, &cursors.after)?;
        }
        Ok(true)
    }

    // ── Workspaces ───────────────────────────────────────────────────

    pub fn default_workspace(&self) -> WorkspaceId {
        self.default_workspace
    }

    pub fn create_workspace(&mut self, workspace: Workspace) -> WorkspaceId {
        self.workspaces.insert(workspace)
    }

    pub fn workspace(&self, id: WorkspaceId) -> Option<&Workspace> {
        self.workspaces.get(id)
    }

    pub fn workspace_mut(&mut self, id: WorkspaceId) -> Option<&mut Workspace> {
        self.workspaces.get_mut(id)
    }

    pub fn workspace_ids(&self) -> impl Iterator<Item = WorkspaceId> {
        self.workspaces.keys()
    }

    /// Remove a workspace. The default one is refused, and so is one that
    /// still has buffers: closing or moving them is the caller's decision,
    /// made where their views and journals are also settled (WS-1).
    pub fn close_workspace(&mut self, id: WorkspaceId) -> Result<()> {
        if id == self.default_workspace {
            return Err(Error::DefaultWorkspace);
        }
        let workspace = self.workspaces.get(id).ok_or(Error::WorkspaceNotFound)?;
        let buffers = workspace.buffer_count();
        if buffers > 0 {
            return Err(Error::WorkspaceNotEmpty { buffers });
        }
        self.workspaces.remove(id);
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn new_editor_has_default_workspace() {
        let ed = Editor::new();
        assert_eq!(ed.workspace_ids().count(), 1);
        assert!(ed.workspace(ed.default_workspace()).is_some());
    }

    #[test]
    fn created_buffer_joins_default_workspace() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("hi");
        let ws = ed.workspace(ed.default_workspace()).unwrap();
        assert!(ws.contains_buffer(b));
    }

    #[test]
    fn open_view_registers_reverse_index() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("hi");
        let v = ed.open_view(b).unwrap();
        assert_eq!(ed.views_of(b).collect::<Vec<_>>(), vec![v]);
    }

    #[test]
    fn open_view_stamps_the_default_state() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("hi");

        // Unset: the engine's "insert" baseline.
        let v1 = ed.open_view(b).unwrap();
        assert_eq!(ed.view(v1).unwrap().state(), "insert");

        // Set: subsequent views pick up the new default; the earlier view is
        // untouched.
        ed.set_default_view_state("normal");
        let v2 = ed.open_view(b).unwrap();
        assert_eq!(ed.view(v2).unwrap().state(), "normal");
        assert_eq!(ed.view(v1).unwrap().state(), "insert");
    }

    #[test]
    fn open_view_on_missing_buffer_errors() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("hi");
        ed.close_buffer(b);
        assert!(matches!(ed.open_view(b), Err(Error::BufferNotFound)));
    }

    #[test]
    fn close_view_frees_marks_and_index() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("hello");
        let v = ed.open_view(b).unwrap();
        assert_eq!(ed.buffer(b).unwrap().mark_count(), 2);
        ed.close_view(v).unwrap();
        assert_eq!(ed.buffer(b).unwrap().mark_count(), 0);
        assert_eq!(ed.views_of(b).count(), 0);
    }

    #[test]
    fn close_buffer_discards_its_views() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("hello");
        let v1 = ed.open_view(b).unwrap();
        let v2 = ed.open_view(b).unwrap();
        ed.close_buffer(b);
        assert!(ed.view(v1).is_none());
        assert!(ed.view(v2).is_none());
        assert_eq!(ed.views_of(b).count(), 0);
    }

    // ── Editing & undo ───────────────────────────────────────────────

    #[test]
    fn edit_through_view_is_undoable() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("hello");
        let v = ed.open_view(b).unwrap();

        ed.edit(
            v,
            &[EditOp::Insert {
                at: 5,
                text: " world".into(),
            }],
        )
        .unwrap();
        assert_eq!(ed.buffer(b).unwrap().text(), "hello world");

        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "hello");
        assert!(ed.redo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "hello world");
    }

    /// Invariant #4: N edits followed by N undos restores the text *and* the
    /// acting view's cursor state — including caret moves that mark remapping
    /// alone could not reconstruct.
    #[test]
    fn undo_restores_text_and_acting_cursors() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("hello world");
        let v = ed.open_view(b).unwrap();

        let orig_text = ed.buffer(b).unwrap().text();
        let orig_cursors = {
            let (view, buffer) = ed.view_and_buffer_mut(v).unwrap();
            view.snapshot(buffer)
        };

        // Each command edits text *and* jumps the caret somewhere the edit does
        // not imply, so correct restoration depends on the stored snapshot.
        ed.transact(v, |view, buffer| {
            buffer.apply(&[EditOp::Insert {
                at: 11,
                text: "!".into(),
            }])?;
            view.primary().move_to(buffer, 0)?; // jump home
            Ok(())
        })
        .unwrap();

        ed.transact(v, |view, buffer| {
            buffer.apply(&[EditOp::Delete { range: 0..6 }])?; // drop "hello "
            let end = buffer.len_bytes();
            view.primary().move_to(buffer, end)?; // jump to end
            Ok(())
        })
        .unwrap();

        assert_ne!(ed.buffer(b).unwrap().text(), orig_text);

        assert!(ed.undo(v).unwrap());
        assert!(ed.undo(v).unwrap());
        assert!(!ed.undo(v).unwrap()); // history exhausted

        assert_eq!(ed.buffer(b).unwrap().text(), orig_text);
        let restored = {
            let (view, buffer) = ed.view_and_buffer_mut(v).unwrap();
            view.snapshot(buffer)
        };
        assert_eq!(restored, orig_cursors);
    }

    #[test]
    fn redo_restores_post_edit_cursors() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("abc");
        let v = ed.open_view(b).unwrap();

        ed.transact(v, |view, buffer| {
            buffer.apply(&[EditOp::Insert {
                at: 3,
                text: "XYZ".into(),
            }])?;
            view.primary().move_to(buffer, 0)?; // post-edit caret at home
            Ok(())
        })
        .unwrap();
        let after = {
            let (view, buffer) = ed.view_and_buffer_mut(v).unwrap();
            view.snapshot(buffer)
        };

        ed.undo(v).unwrap();
        ed.redo(v).unwrap();

        assert_eq!(ed.buffer(b).unwrap().text(), "abcXYZ");
        let restored = {
            let (view, buffer) = ed.view_and_buffer_mut(v).unwrap();
            view.snapshot(buffer)
        };
        assert_eq!(restored, after);
    }

    #[test]
    fn undo_restores_the_acting_view_not_the_invoking_one() {
        // v1 drives an edit; undoing via v2 still restores v1's caret (§7),
        // while v2's own caret only follows the text through its marks.
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("hello world");
        let v1 = ed.open_view(b).unwrap();
        let v2 = ed.open_view(b).unwrap();

        ed.transact(v1, |view, buffer| {
            buffer.apply(&[EditOp::Insert {
                at: 0,
                text: "XX".into(),
            }])?;
            let end = buffer.len_bytes();
            view.primary().move_to(buffer, end)?; // v1 caret jumps to end
            Ok(())
        })
        .unwrap();

        // Undo is invoked through v2, but the node recorded v1 as the actor.
        assert!(ed.undo(v2).unwrap());

        let buffer = ed.buffer(b).unwrap();
        // v1 restored to its pre-edit caret (origin).
        assert_eq!(ed.view(v1).unwrap().primary().head_offset(buffer), Some(0));
        assert_eq!(buffer.text(), "hello world");
    }

    #[test]
    fn an_edit_counts_for_the_view_it_was_made_through() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("hello");
        let views = [ed.open_view(b).unwrap(), ed.open_view(b).unwrap()];
        let counts = |ed: &Editor| views.map(|view| ed.view(view).unwrap().own_edits());
        let insert = [EditOp::Insert {
            at: 0,
            text: "XX".into(),
        }];
        ed.edit(views[0], &insert).unwrap();
        assert_eq!(counts(&ed), [1, 0]);
        ed.undo(views[1]).unwrap();
        assert_eq!(counts(&ed), [1, 1]);
        ed.redo(views[0]).unwrap();
        assert_eq!(counts(&ed), [2, 1]);
        ed.buffer_mut(b).unwrap().insert(0, "XX").unwrap();
        assert_eq!(counts(&ed), [2, 1]);
    }

    // ── Undo grouping (DESIGN §7, decision 16) ───────────────────────

    fn snapshot_of(ed: &mut Editor, v: ViewId) -> crate::cursor::CursorSnapshot {
        let (view, buffer) = ed.view_and_buffer_mut(v).unwrap();
        view.snapshot(buffer)
    }

    /// `transact_buffer` (the view-less §8.1 transact) never joins a pending
    /// coalesced group: one undo reverts the batch alone, a second reverts
    /// the burst.
    #[test]
    fn transact_buffer_is_its_own_undo_step() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("");
        let v = ed.open_view(b).unwrap();

        // A typing burst whose group is still pending.
        ed.transact_coalescing(v, None, |_view, buffer| {
            buffer.apply(&[EditOp::Insert {
                at: 0,
                text: "cat".into(),
            }])?;
            Ok(())
        })
        .unwrap();

        ed.transact_buffer(b, |buffer| {
            buffer.apply(&[
                EditOp::Delete { range: 0..3 },
                EditOp::Insert {
                    at: 0,
                    text: "dog".into(),
                },
            ])
        })
        .unwrap();
        assert_eq!(ed.buffer(b).unwrap().text(), "dog");

        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "cat", "batch undone alone");
        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "", "burst is its own node");
    }

    /// Under an explicit hold, `transact_buffer` coalesces like everything
    /// else — a hold means "one node until release".
    #[test]
    fn transact_buffer_respects_an_undo_hold() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("");
        let v = ed.open_view(b).unwrap();

        ed.begin_undo_group(v).unwrap();
        ed.transact(v, |_view, buffer| {
            buffer.apply(&[EditOp::Insert {
                at: 0,
                text: "cat".into(),
            }])?;
            Ok(())
        })
        .unwrap();
        ed.transact_buffer(b, |buffer| {
            buffer.apply(&[EditOp::Insert {
                at: 3,
                text: " dog".into(),
            }])
        })
        .unwrap();
        ed.end_undo_group(v).unwrap();

        assert_eq!(ed.buffer(b).unwrap().text(), "cat dog");
        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "", "held edits are one node");
    }

    fn insert_at(
        ed: &mut Editor,
        v: ViewId,
        coalesce: Option<Option<Duration>>,
        at: usize,
        s: &str,
    ) {
        let op = EditOp::Insert { at, text: s.into() };
        match coalesce {
            None => ed.transact(v, |_view, buffer| {
                buffer.apply(std::slice::from_ref(&op))?;
                Ok(())
            }),
            Some(idle) => ed.transact_coalescing(v, idle, |_view, buffer| {
                buffer.apply(std::slice::from_ref(&op))?;
                Ok(())
            }),
        }
        .unwrap();
    }

    #[test]
    fn coalesced_transacts_form_one_undo_node() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("");
        let v = ed.open_view(b).unwrap();

        insert_at(&mut ed, v, Some(None), 0, "a");
        insert_at(&mut ed, v, Some(None), 1, "b");
        insert_at(&mut ed, v, Some(None), 2, "c");
        assert_eq!(ed.buffer(b).unwrap().text(), "abc");

        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "");
        assert!(!ed.undo(v).unwrap());

        assert!(ed.redo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "abc");
    }

    /// The ordering regression: undoing while the coalesced group is still
    /// open must restore the cursors recorded on *that group* — commit happens
    /// inside undo, after the group's metadata was already merged.
    #[test]
    fn undo_with_open_group_restores_group_cursors() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("hello");
        let v = ed.open_view(b).unwrap();
        let orig = snapshot_of(&mut ed, v);

        ed.transact_coalescing(v, None, |view, buffer| {
            buffer.apply(&[EditOp::Insert {
                at: 5,
                text: "!".into(),
            }])?;
            let end = buffer.len_bytes();
            view.primary().move_to(buffer, end)?;
            Ok(())
        })
        .unwrap();

        // No explicit boundary before undoing: the group is still pending.
        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "hello");
        assert_eq!(snapshot_of(&mut ed, v), orig);
    }

    #[test]
    fn boundary_transact_commits_pending_group_first() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("");
        let v = ed.open_view(b).unwrap();

        insert_at(&mut ed, v, Some(None), 0, "ab");
        insert_at(&mut ed, v, None, 2, "X"); // boundary: own node

        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "ab");
        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "");
    }

    #[test]
    fn idle_zero_breaks_coalescing_and_none_never_does() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("");
        let v = ed.open_view(b).unwrap();

        // Duration::ZERO: every elapsed time counts as idle → two nodes.
        insert_at(&mut ed, v, Some(Some(Duration::ZERO)), 0, "a");
        insert_at(&mut ed, v, Some(Some(Duration::ZERO)), 1, "b");
        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "a");
        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "");

        // idle = None: never breaks on time → one node.
        insert_at(&mut ed, v, Some(None), 0, "a");
        insert_at(&mut ed, v, Some(None), 1, "b");
        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "");
    }

    #[test]
    fn foreign_view_breaks_coalescing() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("");
        let v1 = ed.open_view(b).unwrap();
        let v2 = ed.open_view(b).unwrap();

        insert_at(&mut ed, v1, Some(None), 0, "a");
        insert_at(&mut ed, v2, Some(None), 1, "b"); // different actor → new group

        assert!(ed.undo(v1).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "a");
        assert!(ed.undo(v1).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "");
    }

    #[test]
    fn undo_group_melds_boundary_transacts() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("");
        let v = ed.open_view(b).unwrap();

        ed.begin_undo_group(v).unwrap();
        insert_at(&mut ed, v, None, 0, "a");
        insert_at(&mut ed, v, None, 1, "b");
        insert_at(&mut ed, v, None, 2, "c");
        ed.end_undo_group(v).unwrap();

        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "");
        assert!(!ed.undo(v).unwrap());
    }

    #[test]
    fn foreign_edit_during_hold_is_its_own_node() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("");
        let v1 = ed.open_view(b).unwrap();
        let v2 = ed.open_view(b).unwrap();

        ed.begin_undo_group(v1).unwrap();
        insert_at(&mut ed, v1, None, 0, "a");
        insert_at(&mut ed, v2, None, 1, "X"); // commits "a", own node, hold survives
        insert_at(&mut ed, v1, None, 2, "b");
        ed.end_undo_group(v1).unwrap();

        // Three nodes: "a", "X", "b".
        assert!(ed.undo(v1).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "aX");
        assert!(ed.undo(v1).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "a");
        assert!(ed.undo(v1).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "");
    }

    #[test]
    fn undo_boundary_forces_a_split_even_under_hold() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("");
        let v = ed.open_view(b).unwrap();

        ed.begin_undo_group(v).unwrap();
        insert_at(&mut ed, v, None, 0, "a");
        ed.undo_boundary(v).unwrap();
        insert_at(&mut ed, v, None, 1, "b");
        ed.end_undo_group(v).unwrap();

        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "a");
        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "");
    }

    #[test]
    fn motion_break_commits_unless_held() {
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("");
        let v = ed.open_view(b).unwrap();

        // Unheld: motion splits the coalesced group.
        insert_at(&mut ed, v, Some(None), 0, "a");
        ed.undo_break_on_motion(v).unwrap();
        insert_at(&mut ed, v, Some(None), 1, "b");
        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "a");
        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "");

        // Held: motion does not split.
        ed.begin_undo_group(v).unwrap();
        insert_at(&mut ed, v, None, 0, "a");
        ed.undo_break_on_motion(v).unwrap();
        insert_at(&mut ed, v, None, 1, "b");
        ed.end_undo_group(v).unwrap();
        assert!(ed.undo(v).unwrap());
        assert_eq!(ed.buffer(b).unwrap().text(), "");
    }

    // Forward-compatibility (decision #9): the workspace API is plural from
    // Phase 1; un-ignored by Phase 11 (docs/workspaces_sessions.org PS-2)
    // with the API it was written against unchanged.
    #[test]
    fn two_workspaces_isolate_buffer_membership() {
        let mut ed = Editor::new();
        let ws_a = ed.default_workspace();
        let ws_b = ed.create_workspace(Workspace::new());

        let b = ed.create_buffer_from_text("shared-by-default-ws");
        assert!(ed.workspace(ws_a).unwrap().contains_buffer(b));
        assert!(!ed.workspace(ws_b).unwrap().contains_buffer(b));

        ed.workspace_mut(ws_b).unwrap().add_buffer(b);
        assert!(ed.workspace(ws_b).unwrap().contains_buffer(b));
    }

    // ── Phase 11 PS-2: membership with a reverse index (WS-1) ─────────────

    #[test]
    fn create_buffer_in_places_and_indexes() {
        let mut ed = Editor::new();
        let ws_b = ed.create_workspace(Workspace::new());
        let b = ed.create_buffer_in(ws_b, Buffer::from("x")).unwrap();
        assert_eq!(ed.workspace_of(b), Some(ws_b));
        assert!(ed.workspace(ws_b).unwrap().contains_buffer(b));
        assert!(
            !ed.workspace(ed.default_workspace())
                .unwrap()
                .contains_buffer(b)
        );
        let d = ed.create_buffer_from_text("y");
        assert_eq!(ed.workspace_of(d), Some(ed.default_workspace()));
    }

    #[test]
    fn create_buffer_in_a_closed_workspace_is_refused() {
        let mut ed = Editor::new();
        let ws_b = ed.create_workspace(Workspace::new());
        ed.close_workspace(ws_b).unwrap();
        assert!(matches!(
            ed.create_buffer_in(ws_b, Buffer::from("x")),
            Err(Error::WorkspaceNotFound)
        ));
        assert_eq!(ed.buffer_ids().count(), 0, "nothing inserted on refusal");
    }

    #[test]
    fn move_buffer_updates_both_sets_and_the_index() {
        let mut ed = Editor::new();
        let ws_a = ed.default_workspace();
        let ws_b = ed.create_workspace(Workspace::new());
        let b = ed.create_buffer_from_text("x");

        ed.move_buffer(b, ws_b).unwrap();
        assert_eq!(ed.workspace_of(b), Some(ws_b));
        assert!(!ed.workspace(ws_a).unwrap().contains_buffer(b));
        assert!(ed.workspace(ws_b).unwrap().contains_buffer(b));

        // Idempotent, and back again.
        ed.move_buffer(b, ws_b).unwrap();
        assert_eq!(ed.workspace(ws_b).unwrap().buffer_count(), 1);
        ed.move_buffer(b, ws_a).unwrap();
        assert_eq!(ed.workspace_of(b), Some(ws_a));
        assert!(ed.workspace(ws_b).unwrap().buffer_count() == 0);

        let gone = ed.create_workspace(Workspace::new());
        ed.close_workspace(gone).unwrap();
        assert!(matches!(
            ed.move_buffer(b, gone),
            Err(Error::WorkspaceNotFound)
        ));
        assert_eq!(
            ed.workspace_of(b),
            Some(ws_a),
            "a refused move changes nothing"
        );
        ed.close_buffer(b);
        assert!(matches!(
            ed.move_buffer(b, ws_b),
            Err(Error::BufferNotFound)
        ));
    }

    #[test]
    fn close_buffer_clears_the_index_and_every_set() {
        let mut ed = Editor::new();
        let ws_b = ed.create_workspace(Workspace::new());
        let b = ed.create_buffer_in(ws_b, Buffer::from("x")).unwrap();
        // The raw set operation the forward-compat test uses puts the buffer
        // in a second set behind the index's back; a close sweeps both.
        ed.workspace_mut(ed.default_workspace())
            .unwrap()
            .add_buffer(b);
        assert!(ed.close_buffer(b).is_some());
        assert_eq!(ed.workspace_of(b), None);
        assert!(!ed.workspace(ws_b).unwrap().contains_buffer(b));
        assert!(
            !ed.workspace(ed.default_workspace())
                .unwrap()
                .contains_buffer(b)
        );
    }

    #[test]
    fn close_workspace_refuses_the_default_and_a_populated_one() {
        let mut ed = Editor::new();
        assert!(matches!(
            ed.close_workspace(ed.default_workspace()),
            Err(Error::DefaultWorkspace)
        ));
        let ws_b = ed.create_workspace(Workspace::new());
        let b = ed.create_buffer_in(ws_b, Buffer::from("x")).unwrap();
        assert!(matches!(
            ed.close_workspace(ws_b),
            Err(Error::WorkspaceNotEmpty { buffers: 1 })
        ));
        ed.move_buffer(b, ed.default_workspace()).unwrap();
        ed.close_workspace(ws_b).unwrap();
        assert!(ed.workspace(ws_b).is_none());
        assert!(matches!(
            ed.close_workspace(ws_b),
            Err(Error::WorkspaceNotFound)
        ));
        assert_eq!(ed.workspace_ids().count(), 1);
    }

    #[test]
    fn index_and_sets_agree_under_random_placement() {
        // Every buffer is in exactly the workspace the index names, whatever
        // sequence of creates, moves and closes produced the state.
        let mut ed = Editor::new();
        let mut workspaces = vec![ed.default_workspace()];
        for _ in 0..3 {
            workspaces.push(ed.create_workspace(Workspace::new()));
        }
        let mut buffers = Vec::new();
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..400 {
            match next() % 3 {
                0 => {
                    let ws = workspaces[(next() % 4) as usize];
                    buffers.push(ed.create_buffer_in(ws, Buffer::new()).unwrap());
                }
                1 if !buffers.is_empty() => {
                    let b = buffers[(next() % buffers.len() as u64) as usize];
                    let ws = workspaces[(next() % 4) as usize];
                    ed.move_buffer(b, ws).unwrap();
                }
                _ if !buffers.is_empty() => {
                    let b = buffers.swap_remove((next() % buffers.len() as u64) as usize);
                    ed.close_buffer(b);
                }
                _ => {}
            }
            for &b in &buffers {
                let home = ed.workspace_of(b).unwrap();
                for &ws in &workspaces {
                    assert_eq!(
                        ed.workspace(ws).unwrap().contains_buffer(b),
                        ws == home,
                        "buffer in exactly its indexed workspace"
                    );
                }
            }
            let total: usize = workspaces
                .iter()
                .map(|&ws| ed.workspace(ws).unwrap().buffer_count())
                .sum();
            assert_eq!(total, buffers.len());
        }
    }
}
