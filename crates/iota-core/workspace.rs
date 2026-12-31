//! Workspaces: a settings scope and a buffer-membership set.
//!
//! A workspace groups buffers and (from Phase 3) scopes settings, modes, and
//! keybindings to a project root. Exactly one implicit workspace exists until
//! Phase 11, but the API is plural from Phase 1 (decision #9) so later
//! multi-project support is an additive change, not a restructure.
//!
//! Settings resolve in Lua over the membership (`docs/workspaces_sessions.org`
//! WS-1, WS-5); this type carries the root directory, a display name and the
//! buffer set. Membership is exclusive and the [`Editor`](crate::editor::Editor)
//! keeps the buffer-to-workspace index beside it: `add_buffer` / `remove_buffer`
//! are the raw set operations, and `Editor::create_buffer_in` /
//! `Editor::move_buffer` / `Editor::close_buffer` are the paths that keep the
//! index and the sets consistent.

use std::collections::HashSet;

use camino::{Utf8Path, Utf8PathBuf};
use slotmap::new_key_type;

use crate::buffer::BufferId;

new_key_type! {
    /// Stable identifier for a workspace within the editor.
    pub struct WorkspaceId;
}

/// A settings scope grouping a set of buffers.
#[derive(Debug, Default)]
pub struct Workspace {
    root: Option<Utf8PathBuf>,
    /// An explicit display name; `None` means "derive it from the root".
    name: Option<String>,
    buffers: HashSet<BufferId>,
}

impl Workspace {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a workspace rooted at `root`.
    pub fn with_root(root: Utf8PathBuf) -> Self {
        Self {
            root: Some(root),
            name: None,
            buffers: HashSet::new(),
        }
    }

    pub fn root(&self) -> Option<&Utf8Path> {
        self.root.as_deref()
    }

    pub fn set_root(&mut self, root: Option<Utf8PathBuf>) {
        self.root = root;
    }

    /// The display name: the explicit one, else the root's last component,
    /// else `"default"` (the implicit workspace before the server roots it).
    pub fn name(&self) -> String {
        if let Some(name) = &self.name {
            return name.clone();
        }
        self.root
            .as_deref()
            .and_then(Utf8Path::file_name)
            .filter(|name| !name.is_empty())
            .map_or_else(|| "default".to_owned(), str::to_owned)
    }

    pub fn set_name(&mut self, name: Option<String>) {
        self.name = name;
    }

    /// Add a buffer to this workspace. Returns `true` if it was newly added.
    pub fn add_buffer(&mut self, id: BufferId) -> bool {
        self.buffers.insert(id)
    }

    /// Remove a buffer from this workspace. Returns `true` if it was present.
    pub fn remove_buffer(&mut self, id: BufferId) -> bool {
        self.buffers.remove(&id)
    }

    pub fn contains_buffer(&self, id: BufferId) -> bool {
        self.buffers.contains(&id)
    }

    pub fn buffers(&self) -> impl Iterator<Item = BufferId> + '_ {
        self.buffers.iter().copied()
    }

    #[allow(clippy::len_without_is_empty)]
    pub fn buffer_count(&self) -> usize {
        self.buffers.len()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use slotmap::SlotMap;

    fn buffer_id() -> BufferId {
        let mut sm: SlotMap<BufferId, ()> = SlotMap::with_key();
        sm.insert(())
    }

    #[test]
    fn membership() {
        let mut ws = Workspace::new();
        let b = buffer_id();
        assert!(ws.add_buffer(b));
        assert!(!ws.add_buffer(b)); // already present
        assert!(ws.contains_buffer(b));
        assert_eq!(ws.buffer_count(), 1);
        assert!(ws.remove_buffer(b));
        assert!(!ws.contains_buffer(b));
    }

    #[test]
    fn root_roundtrip() {
        let ws = Workspace::with_root(Utf8PathBuf::from("/home/x/proj"));
        assert_eq!(ws.root(), Some(Utf8Path::new("/home/x/proj")));
    }

    #[test]
    fn name_derives_from_the_root_unless_set() {
        let mut ws = Workspace::with_root(Utf8PathBuf::from("/home/x/proj"));
        assert_eq!(ws.name(), "proj");
        ws.set_name(Some("work".to_owned()));
        assert_eq!(ws.name(), "work");
        ws.set_name(None);
        assert_eq!(ws.name(), "proj");
        assert_eq!(Workspace::new().name(), "default");
        assert_eq!(
            Workspace::with_root(Utf8PathBuf::from("/")).name(),
            "default"
        );
    }
}
