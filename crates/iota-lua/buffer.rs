use iota_core::{buffer::BufferId, editor::EditorState, encoding, error::Error as CoreError, io};
use mlua::UserData;

use super::error::LuaResultExt;

#[derive(Debug)]
pub struct BufferHandle {
    id: BufferId,
}

impl BufferHandle {
    pub(crate) fn new(id: BufferId) -> Self {
        Self { id }
    }

    pub(crate) fn id(&self) -> BufferId {
        self.id
    }

    /// Borrow the buffer immutably and pass it to `f`.
    fn with_buffer<T>(
        &self,
        lua: &mlua::Lua,
        f: impl FnOnce(&iota_core::buffer::Buffer) -> mlua::Result<T>,
    ) -> mlua::Result<T> {
        let state = lua
            .app_data_ref::<EditorState>()
            .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
        let buf = state
            .buffer(self.id)
            .ok_or_else(|| mlua::Error::external("buffer closed"))?;
        f(buf)
    }

    /// Borrow the buffer mutably and pass it to `f`.
    fn with_buffer_mut<T>(
        &self,
        lua: &mlua::Lua,
        f: impl FnOnce(&mut iota_core::buffer::Buffer) -> mlua::Result<T>,
    ) -> mlua::Result<T> {
        let mut state = lua
            .app_data_mut::<EditorState>()
            .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
        let buf = state
            .buffer_mut(self.id)
            .ok_or_else(|| mlua::Error::external("buffer closed"))?;
        f(buf)
    }
}

impl UserData for BufferHandle {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("insert", |lua, this, (offset, text): (usize, String)| {
            this.with_buffer_mut(lua, |buf| Ok(buf.insert(offset, &text).to_lua()?))
        });

        methods.add_method("delete", |lua, this, (start, end): (usize, usize)| {
            this.with_buffer_mut(lua, |buf| Ok(buf.delete(start, end).to_lua()?))
        });

        methods.add_method("text", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.text()))
        });

        methods.add_method("slice", |lua, this, (start, end): (usize, usize)| {
            this.with_buffer(lua, |buf| Ok(buf.slice(start, end).to_lua()?))
        });

        methods.add_method("char_at", |lua, this, offset: usize| {
            this.with_buffer(lua, |buf| Ok(buf.char_at(offset).to_lua()?.to_string()))
        });

        methods.add_method("line", |lua, this, idx: usize| {
            this.with_buffer(lua, |buf| Ok(buf.line(idx).to_lua()?))
        });

        methods.add_method("len_chars", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.len_chars()))
        });

        methods.add_method("len_bytes", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.len_bytes()))
        });

        methods.add_method("len_lines", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.len_lines()))
        });

        methods.add_method("is_empty", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.is_empty()))
        });

        methods.add_method("line_content_len", |lua, this, idx: usize| {
            this.with_buffer(lua, |buf| Ok(buf.line_content_len(idx).to_lua()?))
        });

        methods.add_method("char_to_line", |lua, this, offset: usize| {
            this.with_buffer(lua, |buf| Ok(buf.char_to_line(offset).to_lua()?))
        });

        methods.add_method("char_to_line_col", |lua, this, offset: usize| {
            this.with_buffer(lua, |buf| Ok(buf.char_to_line_col(offset).to_lua()?))
        });

        methods.add_method(
            "line_col_to_char",
            |lua, this, (line, col): (usize, usize)| {
                this.with_buffer(lua, |buf| Ok(buf.line_col_to_char(line, col).to_lua()?))
            },
        );

        methods.add_method("line_to_char", |lua, this, idx: usize| {
            this.with_buffer(lua, |buf| Ok(buf.line_to_char(idx).to_lua()?))
        });

        methods.add_method("file_path", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.file_path().map(|p| p.to_string())))
        });

        methods.add_method("set_file_path", |lua, this, path: Option<String>| {
            this.with_buffer_mut(lua, |buf| {
                buf.set_file_path(path.map(camino::Utf8PathBuf::from));
                Ok(())
            })
        });

        methods.add_method("is_modified", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.is_modified()))
        });

        methods.add_method("acknowledge_lossy_load", |lua, this, ()| {
            this.with_buffer_mut(lua, |buf| {
                buf.acknowledge_lossy_load();
                Ok(())
            })
        });

        methods.add_method("is_lossy_load", |lua, this, ()| {
            this.with_buffer(lua, |buf| Ok(buf.is_lossy_load()))
        });

        methods.add_async_method("save", |lua, this, ()| {
            let id = this.id();
            async move {
                let (path, bytes) = {
                    let state = lua
                        .app_data_ref::<EditorState>()
                        .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
                    let buf = state
                        .buffer(id)
                        .ok_or_else(|| mlua::Error::external("buffer closed"))?;
                    if buf.is_lossy_load() {
                        return Err(mlua::Error::external(CoreError::LossyLoadNotAcknowledged));
                    }
                    let path = buf
                        .file_path()
                        .ok_or_else(|| mlua::Error::external(CoreError::NoFilePath))?
                        .to_owned();
                    let bytes = encoding::encode(&buf.text(), buf.encoding());
                    (path, bytes)
                };

                io::write_atomic(&path, bytes)
                    .await
                    .map_err(mlua::Error::external)?;

                let mut state = lua
                    .app_data_mut::<EditorState>()
                    .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
                if let Some(buf) = state.buffer_mut(id) {
                    buf.set_modified(false);
                }
                Ok(())
            }
        });
    }
}
