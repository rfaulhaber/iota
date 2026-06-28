//! Workspaces: a settings scope and a buffer-membership set.
//!
//! A workspace groups buffers and (from Phase 3) scopes settings, modes, and
//! keybindings to a project root. Exactly one implicit workspace exists until
//! Phase 11, but the API is plural from Phase 1 (decision #9) so later
//! multi-project support is an additive change, not a restructure.
//!
//! Settings resolution itself is Phase 3; this type currently carries only the
//! root directory and buffer membership.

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
            buffers: HashSet::new(),
        }
    }

    pub fn root(&self) -> Option<&Utf8Path> {
        self.root.as_deref()
    }

    pub fn set_root(&mut self, root: Option<Utf8PathBuf>) {
        self.root = root;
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
}
