use camino::Utf8PathBuf;
use iota_core::{buffer::Buffer, editor::Editor, error::Error as CoreError, io};
use mlua::{FromLuaMulti, Lua};

use crate::buffer::BufferHandle;
use crate::error::LuaOutcomeExt;
use crate::view::ViewHandle;

/// Wraps a [`Lua`] VM with the editor's shared state and registered API.
///
/// The runtime owns the Lua VM, stores the [`Editor`] in `app_data`,
/// and exposes the `iota` global table for Lua scripts.
pub struct LuaRuntime {
    lua: Lua,
}

impl LuaRuntime {
    /// Create a new Lua runtime, registering the editor API.
    ///
    /// The provided [`Editor`] is stored inside the Lua VM's `app_data`
    /// and is accessible to all userdata methods via `lua.app_data_ref()`
    /// / `lua.app_data_mut()`.
    pub fn new(state: Editor) -> mlua::Result<Self> {
        let lua = Lua::new();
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

        iota.set(
            "create_buffer",
            lua.create_function(|lua, text: Option<String>| {
                let mut state = lua
                    .app_data_mut::<Editor>()
                    .ok_or_else(|| mlua::Error::external("editor not initialized"))?;

                let id = match text {
                    Some(t) => state.create_buffer(Buffer::from(t.as_str())),
                    None => state.create_buffer(Buffer::new()),
                };

                Ok(BufferHandle::new(id))
            })?,
        )?;

        iota.set(
            // A missing/unreadable file is environmental: returns `nil, err`
            // (e.g. `err.code == "ENOENT"`) per DESIGN §9.
            "load_buffer",
            lua.create_async_function(|lua, path: String| async move {
                let path = Utf8PathBuf::from(path);
                match io::load_buffer(&path).await {
                    Ok(buffer) => {
                        let id = {
                            let mut state = lua
                                .app_data_mut::<Editor>()
                                .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
                            state.create_buffer(buffer)
                        };
                        Ok::<_, CoreError>(BufferHandle::new(id)).into_outcome(&lua)
                    }
                    Err(err) => Err::<BufferHandle, _>(err).into_outcome(&lua),
                }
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

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn path_in(dir: &tempfile::TempDir, name: &str) -> Utf8PathBuf {
        Utf8PathBuf::from_path_buf(dir.path().join(name)).unwrap()
    }

    #[tokio::test]
    async fn lua_load_buffer_reads_file() -> mlua::Result<()> {
        let dir = tempdir();
        let path = path_in(&dir, "hello.txt");
        fs_err::tokio::write(&path, b"hello from disk")
            .await
            .map_err(mlua::Error::external)?;

        let rt = runtime();
        rt.lua().globals().set("test_path", path.as_str())?;

        rt.lua()
            .load(
                r#"
                local buf = iota.load_buffer(test_path)
                assert(buf:text() == "hello from disk")
                assert(not buf:is_modified())
                assert(not buf:is_lossy_load())
                assert(buf:file_path() == test_path)
            "#,
            )
            .exec_async()
            .await
    }

    #[tokio::test]
    async fn lua_save_writes_file() -> mlua::Result<()> {
        let dir = tempdir();
        let path = path_in(&dir, "out.txt");

        let rt = runtime();
        rt.lua().globals().set("test_path", path.as_str())?;

        rt.lua()
            .load(
                r#"
                local buf = iota.create_buffer("first line\n")
                buf:set_file_path(test_path)
                buf:save()
                assert(not buf:is_modified())
            "#,
            )
            .exec_async()
            .await?;

        let on_disk = fs_err::tokio::read(&path)
            .await
            .map_err(mlua::Error::external)?;
        assert_eq!(on_disk, b"first line\n");
        Ok(())
    }

    #[tokio::test]
    async fn lua_save_without_path_returns_err_table() -> mlua::Result<()> {
        // Environmental failure: returns `nil, { code, message }` (§9), not a raise.
        let rt = runtime();
        rt.lua()
            .load(
                r#"
                local buf = iota.create_buffer("data")
                local ok, err = buf:save()
                assert(ok == nil, "expected save without path to fail")
                assert(type(err) == "table", "err should be a table")
                assert(err.code == "NO_FILE_PATH",
                    "expected NO_FILE_PATH, got " .. tostring(err.code))
                assert(string.find(err.message, "file path"),
                    "message should mention the path: " .. tostring(err.message))
            "#,
            )
            .exec_async()
            .await
    }

    #[tokio::test]
    async fn lua_load_then_save_round_trip() -> mlua::Result<()> {
        let dir = tempdir();
        let path = path_in(&dir, "round.txt");
        fs_err::tokio::write(&path, b"original")
            .await
            .map_err(mlua::Error::external)?;

        let rt = runtime();
        rt.lua().globals().set("test_path", path.as_str())?;

        rt.lua()
            .load(
                r#"
                local buf = iota.load_buffer(test_path)
                buf:insert(buf:len_bytes(), " + edit")
                assert(buf:is_modified())
                buf:save()
                assert(not buf:is_modified())
            "#,
            )
            .exec_async()
            .await?;

        let on_disk = fs_err::tokio::read(&path)
            .await
            .map_err(mlua::Error::external)?;
        assert_eq!(on_disk, b"original + edit");
        Ok(())
    }

    #[tokio::test]
    async fn lua_save_refuses_lossy_load_until_acknowledged() -> mlua::Result<()> {
        let dir = tempdir();
        let path = path_in(&dir, "lossy.txt");
        fs_err::tokio::write(&path, b"abc\xFFdef")
            .await
            .map_err(mlua::Error::external)?;

        let rt = runtime();
        rt.lua().globals().set("test_path", path.as_str())?;

        rt.lua()
            .load(
                r#"
                local buf = iota.load_buffer(test_path)
                assert(buf:is_lossy_load())
                local ok, err = buf:save()
                assert(ok == nil, "expected save to refuse lossy load")
                assert(err.code == "LOSSY_LOAD",
                    "expected LOSSY_LOAD, got " .. tostring(err.code))

                buf:acknowledge_lossy_load()
                assert(not buf:is_lossy_load())
                assert(buf:save() == true, "save should succeed after acknowledging")
            "#,
            )
            .exec_async()
            .await
    }

    #[tokio::test]
    async fn lua_load_missing_file_returns_err_table() -> mlua::Result<()> {
        let rt = runtime();
        rt.lua()
            .load(
                r#"
                local buf, err = iota.load_buffer("/no/such/iota/file.txt")
                assert(buf == nil, "expected load of missing file to fail")
                assert(type(err) == "table", "err should be a table")
                assert(err.code == "ENOENT",
                    "expected ENOENT, got " .. tostring(err.code))
            "#,
            )
            .exec_async()
            .await
    }
}
