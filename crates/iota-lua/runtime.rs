use iota_core::{buffer::Buffer, editor::Editor};
use mlua::{FromLuaMulti, Lua};

use crate::buffer::BufferHandle;
use crate::view::ViewHandle;

/// Wraps a [`Lua`] VM with the editor's shared state and registered API.
///
/// The runtime owns the Lua VM, stores the [`Editor`] in `app_data`,
/// and exposes the `iota` global table for Lua scripts.
pub struct LuaRuntime {
    lua: Lua,
}

/// Drop the relative entries (`./?.lua`, `./?.so`) from `require`'s search
/// paths. The working directory is the project being edited, and a `require`
/// that misses everywhere else must not run a file found there.
fn drop_relative_search_paths(lua: &Lua) -> mlua::Result<()> {
    let package: mlua::Table = lua.globals().get("package")?;
    for key in ["path", "cpath"] {
        let entries: String = package.get(key)?;
        let kept: Vec<&str> = entries
            .split(';')
            // `!` is the directory of the executable, on Windows.
            .filter(|entry| entry.starts_with('!') || camino::Utf8Path::new(entry).is_absolute())
            .collect();
        package.set(key, kept.join(";"))?;
    }
    Ok(())
}

impl LuaRuntime {
    /// Create a new Lua runtime, registering the editor API.
    ///
    /// The provided [`Editor`] is stored inside the Lua VM's `app_data`
    /// and is accessible to all userdata methods via `lua.app_data_ref()`
    /// / `lua.app_data_mut()`.
    pub fn new(state: Editor) -> mlua::Result<Self> {
        let lua = Lua::new();
        drop_relative_search_paths(&lua)?;
        lua.set_app_data(state);

        Self::register_api(&lua)?;

        Ok(Self { lua })
    }

    /// Execute a Lua chunk, discarding the result.
    pub fn exec(&self, code: &str) -> mlua::Result<()> {
        self.lua.load(code).exec()
    }

    /// Evaluate a Lua expression, returning the result.
    pub fn eval<T: FromLuaMulti>(&self, code: &str) -> mlua::Result<T> {
        self.lua.load(code).eval()
    }

    /// Direct access to the underlying [`Lua`] VM.
    pub fn lua(&self) -> &Lua {
        &self.lua
    }

    /// Register the `iota` global table and its factory functions.
    fn register_api(lua: &Lua) -> mlua::Result<()> {
        let iota = lua.create_table()?;

        // `iota.create_buffer(text?, opts?)`: `opts.workspace` places the
        // buffer (WS-3); without it the default workspace, as always.
        iota.set(
            "create_buffer",
            lua.create_function(|lua, (text, opts): (Option<String>, Option<mlua::Table>)| {
                let workspace = match &opts {
                    Some(opts) => opts
                        .get::<Option<mlua::UserDataRef<crate::workspace::WorkspaceHandle>>>(
                            "workspace",
                        )?
                        .map(|handle| handle.workspace_id()),
                    None => None,
                };
                let mut state = lua
                    .app_data_mut::<Editor>()
                    .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
                let buffer = match text {
                    Some(t) => Buffer::from(t.as_str()),
                    None => Buffer::new(),
                };
                let id = match workspace {
                    Some(workspace) => state
                        .create_buffer_in(workspace, buffer)
                        .map_err(mlua::Error::external)?,
                    None => state.create_buffer(buffer),
                };

                Ok(BufferHandle::new(id))
            })?,
        )?;

        // Open a fresh core view on a buffer handle's buffer, returning its own
        // `ViewHandle` (G3-2). The one new engine surface splits need: window.lua
        // creates the view a new window shows this way. Independent cursors/scroll
        // by default (DESIGN §3.2), like any freshly opened view.
        iota.set(
            "open_view",
            lua.create_function(|lua, buffer: mlua::UserDataRef<BufferHandle>| {
                let mut editor = lua
                    .app_data_mut::<Editor>()
                    .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
                let view_id = editor
                    .open_view(buffer.id())
                    .map_err(mlua::Error::external)?;
                Ok(ViewHandle::new(view_id))
            })?,
        )?;

        // `iota.buffers()` (W1-5): the open buffers as an array of handles, in
        // editor order — the enumeration primitive layout restore resolves
        // paths against, and the one a user buffer-switcher needs.
        iota.set(
            "buffers",
            lua.create_function(|lua, ()| {
                let editor = lua
                    .app_data_ref::<Editor>()
                    .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
                let handles: Vec<BufferHandle> =
                    editor.buffer_ids().map(BufferHandle::new).collect();
                Ok(handles)
            })?,
        )?;

        // Raw setter behind `iota.state.set_default` (runtime/core/keymap.lua,
        // G5-1): that wrapper validates the state is defined before calling
        // through, so this trusts its argument and just stamps the `Editor`.
        iota.set(
            "__set_default_state",
            lua.create_function(|lua, name: String| {
                let mut editor = lua
                    .app_data_mut::<Editor>()
                    .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
                editor.set_default_view_state(&name);
                Ok(())
            })?,
        )?;

        // `iota.workspace.current()` (decision #9: plural API over the one
        // implicit workspace). Handle methods live in `workspace.rs`.
        crate::workspace::install_into(lua, &iota)?;

        // The crate version is the editor's: every crate takes the
        // workspace's. The help index prints it (DP-3).
        iota.set("version", env!("CARGO_PKG_VERSION"))?;

        lua.globals().set("iota", iota)?;

        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn runtime() -> LuaRuntime {
        LuaRuntime::new(Editor::new()).unwrap()
    }

    #[test]
    fn create_empty_buffer() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local buf = iota.create_buffer()
            assert(buf:is_empty(), "new buffer should be empty")
            assert(buf:len_bytes() == 0)
        "#,
        )
    }

    #[test]
    fn create_buffer_from_text() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local buf = iota.create_buffer("hello world")
            assert(buf:text() == "hello world")
            assert(buf:len_bytes() == 11)
            assert(buf:len_lines() == 1)
        "#,
        )
    }

    #[test]
    fn buffer_insert_and_delete() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local buf = iota.create_buffer("hello")
            buf:insert(5, " world")
            assert(buf:text() == "hello world")

            buf:delete(5, 11)
            assert(buf:text() == "hello")
        "#,
        )
    }

    #[test]
    fn buffer_slice_and_char_at() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local buf = iota.create_buffer("hello world")
            assert(buf:slice(0, 5) == "hello")
            assert(buf:slice(6, 11) == "world")
            assert(buf:char_at(0) == "h")
            assert(buf:char_at(4) == "o")
        "#,
        )
    }

    #[test]
    fn buffer_text_shape_predicates_never_raise() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            -- "a é" bytes: a0 ' '1 é(2..4).
            local buf = iota.create_buffer("a é")
            assert(buf:is_char_boundary(2))
            assert(not buf:is_char_boundary(3))
            assert(buf:matches_before(1, "a"))
            assert(buf:matches_after(2, "é"))
            -- Off-boundary, underflowing and past-the-end spans are answers,
            -- not errors: `slice` raises on each of these.
            assert(not buf:matches_before(4, "a"))
            assert(not buf:matches_before(0, "a"))
            assert(not buf:matches_after(2, "ééé"))
        "#,
        )
    }

    #[test]
    fn buffer_line_access() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local buf = iota.create_buffer("hello\nworld\n")
            assert(buf:len_lines() == 3)
            assert(buf:line(0) == "hello\n")
            assert(buf:line(1) == "world\n")
            assert(buf:line_content_len(0) == 5)
        "#,
        )
    }

    #[test]
    fn buffer_position_conversion() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local buf = iota.create_buffer("hello\nworld")
            assert(buf:byte_to_line(0) == 0)
            assert(buf:byte_to_line(6) == 1)

            local line, col = buf:byte_to_line_col(8)
            assert(line == 1, "expected line 1, got " .. line)
            assert(col == 2, "expected col 2, got " .. col)

            assert(buf:line_col_to_byte(1, 0) == 6)
            assert(buf:line_to_byte(1) == 6)
        "#,
        )
    }

    #[test]
    fn buffer_metadata() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local buf = iota.create_buffer("hello")
            assert(buf:file_path() == nil)

            buf:set_file_path("/tmp/test.txt")
            assert(buf:file_path() == "/tmp/test.txt")

            buf:set_file_path(nil)
            assert(buf:file_path() == nil)
        "#,
        )
    }

    #[test]
    fn buffer_modified_tracking() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local buf = iota.create_buffer("hello")
            assert(not buf:is_modified())
            buf:insert(5, "!")
            assert(buf:is_modified())
        "#,
        )
    }

    #[test]
    fn buffer_version_counts_batches() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local buf = iota.create_buffer("hello")
            assert(buf:version() == 0)
            buf:insert(5, "!")
            assert(buf:version() == 1)
            buf:delete(0, 1)
            assert(buf:version() == 2)
        "#,
        )
    }

    #[test]
    fn marks_remap_across_edits() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local buf = iota.create_buffer("hello world")
            local m = buf:create_mark(6)
            assert(m:position() == 6)

            -- An insert before the mark pushes it right.
            buf:insert(0, ">> ")
            assert(m:position() == 9)

            -- A delete spanning the mark clamps it to the deletion start.
            buf:delete(3, 12)
            assert(m:position() == 3)
            m:free()
        "#,
        )
    }

    #[test]
    fn mark_bias_controls_insert_at_position() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local buf = iota.create_buffer("ab")
            local before = buf:create_mark(1, "before")
            local after = buf:create_mark(1, "after")
            buf:insert(1, "xx")
            assert(before:position() == 1, "before-gravity mark moved")
            assert(after:position() == 3, "after-gravity mark did not ride")
            before:free()
            after:free()
        "#,
        )
    }

    #[test]
    fn freed_mark_raises_on_read_and_refree_is_noop() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local buf = iota.create_buffer("hello")
            local m = buf:create_mark(2)
            m:free()
            m:free() -- idempotent
            local ok, err = pcall(function() return m:position() end)
            assert(not ok, "reading a freed mark should raise")
            assert(tostring(err):find("freed"), "unexpected error: " .. tostring(err))
        "#,
        )
    }

    #[test]
    fn require_searches_no_relative_directory() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            for _, key in ipairs({ "path", "cpath" }) do
              assert(#package[key] > 0, key .. " keeps the installed directories")
              for entry in package[key]:gmatch("[^;]+") do
                assert(not entry:match("^%."), key .. " has " .. entry)
              end
            end
        "#,
        )
    }

    #[test]
    fn invalid_mark_bias_raises() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local buf = iota.create_buffer("hello")
            local ok, err = pcall(function() return buf:create_mark(0, "sideways") end)
            assert(not ok)
            assert(tostring(err):find("bias"), "unexpected error: " .. tostring(err))
        "#,
        )
    }

    #[test]
    fn multiple_buffers_are_independent() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local a = iota.create_buffer("aaa")
            local b = iota.create_buffer("bbb")
            a:insert(3, "!")
            assert(a:text() == "aaa!")
            assert(b:text() == "bbb")
        "#,
        )
    }

    #[test]
    fn error_on_out_of_bounds() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local buf = iota.create_buffer("hi")
            local ok, err = pcall(function() buf:insert(100, "x") end)
            assert(not ok, "expected error for out-of-bounds insert")
            local msg = tostring(err)
            assert(string.find(msg, "out of bounds"), "error should mention out of bounds: " .. msg)
        "#,
        )
    }

    // The former `iota.load_buffer` / `buf:save()` exec_async tests were retired
    // with the mlua-async mechanism (AL2-6). Their proofs moved:
    //
    // - utf8/BOM/lossy *load* and atomic *save* round-trips are covered directly
    //   by `iota_core::io::tests` (`load_utf8_clean`, `load_utf8_with_bom`,
    //   `load_invalid_bytes_marks_lossy`, `save_writes_bytes_and_clears_modified`,
    //   `save_round_trips_utf8_bom`, `save_refuses_lossy_load`,
    //   `save_without_path_errors`), which still exercise the same job bodies.
    // - the Lua-facing effect flow (stage → yield → apply, refusals, new-file,
    //   read errors) is covered by the dispatch+pump tests in `command.rs`
    //   (`save_writes_file_through_dispatch`, `stage_save_refuses_lossy_and_pathless`,
    //   `edit_loads_file_through_effect_path`, `edit_missing_file_opens_new_file`,
    //   `edit_of_a_directory_errors_and_leaves_buffer`, …).
    // - the old `load_missing_file → ENOENT` proof is intentionally *not*
    //   preserved: the effect path applies the G5-2 new-file rule instead of
    //   erroring, verified by `edit_missing_file_opens_new_file`.
}
