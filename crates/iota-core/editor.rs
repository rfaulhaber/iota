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

use slotmap::SlotMap;

use crate::buffer::{Buffer, BufferId};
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
    /// The single implicit workspace (decision #9; UI exposes one until Phase 11).
    default_workspace: WorkspaceId,
}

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
            default_workspace,
        }
    }

    // ── Buffers ──────────────────────────────────────────────────────

    /// Insert a buffer and add it to the default workspace.
    pub fn create_buffer(&mut self, buffer: Buffer) -> BufferId {
        let id = self.buffers.insert(buffer);
        self.workspaces[self.default_workspace].add_buffer(id);
        id
    }

    pub fn create_buffer_from_text(&mut self, text: &str) -> BufferId {
        self.create_buffer(Buffer::from(text))
    }

    /// Close a buffer, discarding every view that observed it.
    pub fn close_buffer(&mut self, id: BufferId) -> Option<Buffer> {
        if let Some(view_ids) = self.buffer_views.remove(&id) {
            for view_id in view_ids {
                self.views.remove(view_id);
            }
        }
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
        let buffer = self.buffers.get_mut(buffer_id).ok_or(Error::BufferNotFound)?;
        let view = View::new(buffer_id, buffer)?;
        let view_id = self.views.insert(view);
        self.buffer_views.entry(buffer_id).or_default().insert(view_id);
        Ok(view_id)
    }

    /// Close a view, freeing its cursor marks from the buffer.
    pub fn close_view(&mut self, view_id: ViewId) -> Result<()> {
        let mut view = self.views.remove(view_id).ok_or(Error::ViewNotFound)?;
        let buffer_id = view.buffer_id();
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

    // Forward-compatibility (decision #9): the workspace API is plural from
    // Phase 1. Un-ignore when settings resolution lands (Phase 3/11).
    #[test]
    #[ignore = "two-workspace settings resolution is Phase 3/11"]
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
}
