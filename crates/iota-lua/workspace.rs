//! `iota.workspace` — the Lua surface over `Editor`'s workspaces.
//!
//! Decision #9: exactly one implicit workspace exists until Phase 11, but the
//! API is plural from day one — `iota.workspace.current()` returns a handle,
//! and everything hangs off handles so multi-workspace lands additively. The
//! surface is deliberately minimal: the root (the project-search walk root,
//! set to the server's working directory at startup) and `search_async`
//! (`docs/search.org` §9, SR-6).

use camino::Utf8PathBuf;
use iota_core::editor::Editor;
use iota_core::workspace::WorkspaceId;
use mlua::{IntoLuaMulti, Lua, UserData, Value};

use crate::project_search::{self, ProjectSearchHandle};

pub struct WorkspaceHandle {
    id: WorkspaceId,
}

fn editor_missing() -> mlua::Error {
    mlua::Error::external("editor not initialized")
}

impl UserData for WorkspaceHandle {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("root", |lua, this, ()| {
            let editor = lua.app_data_ref::<Editor>().ok_or_else(editor_missing)?;
            Ok(editor
                .workspace(this.id)
                .and_then(|ws| ws.root())
                .map(|root| root.to_string()))
        });

        methods.add_method("set_root", |lua, this, root: Option<String>| {
            let mut editor = lua.app_data_mut::<Editor>().ok_or_else(editor_missing)?;
            let workspace = editor
                .workspace_mut(this.id)
                .ok_or_else(|| mlua::Error::external("workspace is gone"))?;
            workspace.set_root(root.map(Utf8PathBuf::from));
            Ok(())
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
                let err = lua.create_table()?;
                err.set("code", "no_root")?;
                err.set("message", "workspace has no root directory")?;
                return (Value::Nil, err).into_lua_multi(lua);
            };
            match project_search::spawn(lua, root, &spec)? {
                Ok(token) => ProjectSearchHandle::new(token).into_lua_multi(lua),
                Err(err) => crate::buffer::search_failure(lua, err),
            }
        });
    }
}

/// Register `iota.workspace` on the `iota` global: `current()` returns the
/// handle for the implicit default workspace. Called from `register_api`, so
/// the table exists in every embedding; only `search_async` additionally
/// needs `project_search::install`.
pub(crate) fn install_into(lua: &Lua, iota: &mlua::Table) -> mlua::Result<()> {
    let workspace = lua.create_table()?;
    workspace.set(
        "current",
        lua.create_function(|lua, ()| {
            let editor = lua.app_data_ref::<Editor>().ok_or_else(editor_missing)?;
            Ok(WorkspaceHandle {
                id: editor.default_workspace(),
            })
        })?,
    )?;
    iota.set("workspace", workspace)?;
    Ok(())
}
