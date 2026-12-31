//! `iota.workspace` — the Lua surface over `Editor`'s workspaces
//! (`docs/workspaces_sessions.org` §3).
//!
//! Decision #9 made the API plural from day one behind a single
//! `iota.workspace.current()`; Phase 11 fills it in. The engine side is
//! deliberately mechanism only — handles, the membership index, a marker
//! walk — and every policy question (which workspace a file joins, what a
//! root is, what closing does to the buffers) lives in
//! `runtime/core/workspace.lua`, so a package or a config can replace it
//! without touching Rust.

use camino::{Utf8Path, Utf8PathBuf};
use iota_core::editor::Editor;
use iota_core::error::Error;
use iota_core::workspace::{Workspace, WorkspaceId};
use mlua::{IntoLuaMulti, Lua, MetaMethod, UserData, UserDataRef, Value};
use slotmap::Key;

use crate::buffer::BufferHandle;
use crate::io_effects::resolve_path;
use crate::project_search::{self, ProjectSearchHandle};

pub struct WorkspaceHandle {
    id: WorkspaceId,
}

impl WorkspaceHandle {
    pub(crate) fn new(id: WorkspaceId) -> Self {
        Self { id }
    }

    pub(crate) fn workspace_id(&self) -> WorkspaceId {
        self.id
    }
}

fn editor_missing() -> mlua::Error {
    mlua::Error::external("editor not initialized")
}

fn workspace_gone() -> mlua::Error {
    mlua::Error::external("workspace is gone")
}

/// A refusal as the `nil, { code, message }` pair (DESIGN §9).
fn refusal(lua: &Lua, code: &str, message: String) -> mlua::Result<mlua::MultiValue> {
    let err = lua.create_table()?;
    err.set("code", code)?;
    err.set("message", message)?;
    (Value::Nil, err).into_lua_multi(lua)
}

impl UserData for WorkspaceHandle {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("id", |_lua, this, ()| Ok(this.id.data().as_ffi()));

        methods.add_meta_method(MetaMethod::Eq, |_lua, this, other: UserDataRef<Self>| {
            Ok(this.id == other.id)
        });

        methods.add_method("root", |lua, this, ()| {
            let editor = lua.app_data_ref::<Editor>().ok_or_else(editor_missing)?;
            Ok(editor
                .workspace(this.id)
                .and_then(|ws| ws.root())
                .map(|root| root.to_string()))
        });

        // A root is stored resolved, the spelling `for_path` compares buffer
        // paths in: `ROOT .. "/a"` on Windows, a relative root or a trailing
        // separator would otherwise never contain a path.
        methods.add_method("set_root", |lua, this, root: Option<String>| {
            let mut editor = lua.app_data_mut::<Editor>().ok_or_else(editor_missing)?;
            let workspace = editor.workspace_mut(this.id).ok_or_else(workspace_gone)?;
            workspace.set_root(root.as_deref().map(resolve_path));
            Ok(())
        });

        methods.add_method("name", |lua, this, ()| {
            let editor = lua.app_data_ref::<Editor>().ok_or_else(editor_missing)?;
            Ok(editor.workspace(this.id).map(Workspace::name))
        });

        methods.add_method("set_name", |lua, this, name: Option<String>| {
            let mut editor = lua.app_data_mut::<Editor>().ok_or_else(editor_missing)?;
            let workspace = editor.workspace_mut(this.id).ok_or_else(workspace_gone)?;
            workspace.set_name(name);
            Ok(())
        });

        methods.add_method("is_default", |lua, this, ()| {
            let editor = lua.app_data_ref::<Editor>().ok_or_else(editor_missing)?;
            Ok(editor.default_workspace() == this.id)
        });

        // The member buffers in editor order, so "the most recent" is the
        // last one — the same order `iota.buffers()` reports.
        methods.add_method("buffers", |lua, this, ()| {
            let editor = lua.app_data_ref::<Editor>().ok_or_else(editor_missing)?;
            let workspace = editor.workspace(this.id).ok_or_else(workspace_gone)?;
            let handles: Vec<BufferHandle> = editor
                .buffer_ids()
                .filter(|id| workspace.contains_buffer(*id))
                .map(BufferHandle::new)
                .collect();
            Ok(handles)
        });

        // Move a buffer here (WS-3's raw step; `iota.workspace.place` is the
        // policy over it). A closed buffer or workspace is a programmer error.
        methods.add_method("adopt", |lua, this, buffer: UserDataRef<BufferHandle>| {
            let mut editor = lua.app_data_mut::<Editor>().ok_or_else(editor_missing)?;
            editor
                .move_buffer(buffer.id(), this.id)
                .map_err(mlua::Error::external)?;
            crate::display::touch(lua);
            Ok(())
        });

        // Remove the workspace. Refused as `nil, err` while it has buffers
        // or when it is the default: both are conditions the caller can
        // change, not mistakes.
        methods.add_method("close", |lua, this, ()| {
            let mut editor = lua.app_data_mut::<Editor>().ok_or_else(editor_missing)?;
            match editor.close_workspace(this.id) {
                Ok(()) => true.into_lua_multi(lua),
                Err(Error::WorkspaceNotEmpty { buffers }) => refusal(
                    lua,
                    "not_empty",
                    format!("workspace still has {buffers} buffer(s)"),
                ),
                Err(Error::DefaultWorkspace) => refusal(
                    lua,
                    "default",
                    "the default workspace cannot be closed".to_owned(),
                ),
                Err(err) => Err(mlua::Error::external(err)),
            }
        });

        // Spawn a streaming project-wide search over the workspace root
        // (docs/search.org §9): returns the handle whose `take`/`search_wait`
        // loop the consuming command drives, or `nil, err` for the
        // environmental failures (no root to walk, pattern typo).
        methods.add_method("search_async", |lua, this, spec: mlua::Table| {
            let (spec, range) = crate::buffer::parse_search_spec(&spec)?;
            if range.is_some() {
                return Err(mlua::Error::external(
                    "in_range is not supported by project search (files are searched whole)",
                ));
            }
            let root = {
                let editor = lua.app_data_ref::<Editor>().ok_or_else(editor_missing)?;
                editor
                    .workspace(this.id)
                    .and_then(|ws| ws.root())
                    .map(Utf8PathBuf::from)
            };
            let Some(root) = root else {
                return refusal(lua, "no_root", "workspace has no root directory".to_owned());
            };
            match project_search::spawn(lua, root, &spec)? {
                Ok(token) => ProjectSearchHandle::new(token).into_lua_multi(lua),
                Err(err) => crate::buffer::search_failure(lua, err),
            }
        });
    }
}

/// The nearest ancestor of `start` (itself included) containing one of
/// `markers`, or `None`. A few `stat`s per directory level, synchronous:
/// this runs at startup and on `workspace-open`, never on a keystroke.
pub(crate) fn detect_root(start: &Utf8Path, markers: &[String]) -> Option<Utf8PathBuf> {
    if markers.is_empty() {
        return None;
    }
    let mut dir = Some(start);
    while let Some(d) = dir {
        if markers
            .iter()
            .any(|marker| fs_err::metadata(d.join(marker).as_std_path()).is_ok())
        {
            return Some(d.to_owned());
        }
        dir = d.parent();
    }
    None
}

/// Register `iota.workspace` on the `iota` global: `current()` (the default
/// workspace), `list()`, `of(buffer)`, `create(root)` and the marker walk
/// behind `iota.workspace.detect`. Called from `register_api`, so the table
/// exists in every embedding; only `search_async` additionally needs
/// `project_search::install`.
pub(crate) fn install_into(lua: &Lua, iota: &mlua::Table) -> mlua::Result<()> {
    let workspace = lua.create_table()?;
    workspace.set(
        "current",
        lua.create_function(|lua, ()| {
            let editor = lua.app_data_ref::<Editor>().ok_or_else(editor_missing)?;
            Ok(WorkspaceHandle::new(editor.default_workspace()))
        })?,
    )?;
    workspace.set(
        "list",
        lua.create_function(|lua, ()| {
            let editor = lua.app_data_ref::<Editor>().ok_or_else(editor_missing)?;
            let handles: Vec<WorkspaceHandle> =
                editor.workspace_ids().map(WorkspaceHandle::new).collect();
            Ok(handles)
        })?,
    )?;
    workspace.set(
        "of",
        lua.create_function(|lua, buffer: UserDataRef<BufferHandle>| {
            let editor = lua.app_data_ref::<Editor>().ok_or_else(editor_missing)?;
            Ok(editor.workspace_of(buffer.id()).map(WorkspaceHandle::new))
        })?,
    )?;
    // The raw constructor: a rooted workspace, nothing else, its root
    // resolved as `set_root` resolves one. `open` in Lua also detects the
    // project root and finds an existing workspace first.
    workspace.set(
        "create",
        lua.create_function(|lua, root: String| {
            let mut editor = lua.app_data_mut::<Editor>().ok_or_else(editor_missing)?;
            let id = editor.create_workspace(Workspace::with_root(resolve_path(&root)));
            Ok(WorkspaceHandle::new(id))
        })?,
    )?;
    workspace.set(
        "__detect",
        lua.create_function(|_lua, (start, markers): (String, Vec<String>)| {
            Ok(detect_root(Utf8Path::new(&start), &markers).map(Utf8PathBuf::into_string))
        })?,
    )?;
    iota.set("workspace", workspace)?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn detect_root_walks_up_to_the_nearest_marker() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        fs_err::create_dir_all(root.join("proj").join("src").join("deep").as_std_path()).unwrap();
        fs_err::create_dir(root.join("proj").join(".git").as_std_path()).unwrap();
        let markers = vec![".git".to_owned(), ".hg".to_owned()];
        let deep = root.join("proj").join("src").join("deep");
        assert_eq!(detect_root(&deep, &markers), Some(root.join("proj")));
        assert_eq!(
            detect_root(&root.join("proj"), &markers),
            Some(root.join("proj"))
        );
        // A marker file (not only a directory) counts, and the nearest wins.
        fs_err::write(root.join("proj").join("src").join(".hg").as_std_path(), "").unwrap();
        assert_eq!(
            detect_root(&deep, &markers),
            Some(root.join("proj").join("src"))
        );
        assert_eq!(detect_root(&deep, &[]), None);
    }
}
