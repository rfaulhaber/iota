use iota_core::{buffer::Buffer, editor::EditorState};
use mlua::{FromLuaMulti, Lua};

use crate::buffer::BufferHandle;

/// Wraps a [`Lua`] VM with the editor's shared state and registered API.
///
/// The runtime owns the Lua VM, stores the [`EditorState`] in `app_data`,
/// and exposes the `iota` global table for Lua scripts.
pub struct LuaRuntime {
    lua: Lua,
}

impl LuaRuntime {
    /// Create a new Lua runtime, registering the editor API.
    ///
    /// The provided [`EditorState`] is stored inside the Lua VM's `app_data`
    /// and is accessible to all userdata methods via `lua.app_data_ref()`
    /// / `lua.app_data_mut()`.
    pub fn new(state: EditorState) -> mlua::Result<Self> {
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
                    .app_data_mut::<EditorState>()
                    .ok_or_else(|| mlua::Error::external("editor not initialized"))?;

                let id = match text {
                    Some(t) => state.create_buffer(Buffer::from(t.as_str())),
                    None => state.create_buffer(Buffer::new()),
                };

                Ok(BufferHandle::new(id))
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
        LuaRuntime::new(EditorState::new()).unwrap()
    }

    #[test]
    fn create_empty_buffer() -> mlua::Result<()> {
        let rt = runtime();
        rt.exec(
            r#"
            local buf = iota.create_buffer()
            assert(buf:is_empty(), "new buffer should be empty")
            assert(buf:len_chars() == 0)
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
            assert(buf:len_chars() == 11)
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
            assert(buf:char_to_line(0) == 0)
            assert(buf:char_to_line(6) == 1)

            local line, col = buf:char_to_line_col(8)
            assert(line == 1, "expected line 1, got " .. line)
            assert(col == 2, "expected col 2, got " .. col)

            assert(buf:line_col_to_char(1, 0) == 6)
            assert(buf:line_to_char(1) == 6)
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
}
