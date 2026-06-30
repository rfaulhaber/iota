//! Boundary error conventions between `iota-core` and Lua (DESIGN §9).
//!
//! Two kinds of failure cross the boundary differently:
//!
//! - **Programmer errors** (out-of-bounds offsets, non-boundary positions,
//!   stale handles) indicate a bug in the calling code and **raise** — use
//!   [`LuaResultExt::to_lua`].
//! - **Environmental failures** (file missing, no path, lossy-load guard)
//!   are conditions correct code can hit, so they return `nil, err` where `err`
//!   is a table `{ code, message }` — use [`LuaOutcomeExt::into_outcome`].
//!
//! Classification lives here, not in the core: "environmental vs programmer" is
//! a property of the Lua API surface, not of the error type.

use iota_core::error::Error as CoreError;
use mlua::{IntoLua, IntoLuaMulti, Lua, MultiValue, Value};

/// Convert a core result into a value, **raising** on any error.
///
/// For operations whose failures are always programmer errors (edits and
/// position conversions: bad offsets, non-boundary positions, invalid ranges).
pub(crate) trait LuaResultExt<T> {
    fn to_lua(self) -> mlua::Result<T>;
}

impl<T> LuaResultExt<T> for Result<T, CoreError> {
    fn to_lua(self) -> mlua::Result<T> {
        self.map_err(mlua::Error::external)
    }
}

/// Convert a core result following the §9 convention: programmer errors raise;
/// environmental failures become `nil, { code, message }`.
///
/// For operations that can fail environmentally (file I/O, save/load). On
/// success the value is returned as the sole result, so `local v = f()` and
/// `local v, err = f()` both read naturally.
pub(crate) trait LuaOutcomeExt<T> {
    fn into_outcome(self, lua: &Lua) -> mlua::Result<MultiValue>;
}

impl<T: IntoLua> LuaOutcomeExt<T> for Result<T, CoreError> {
    fn into_outcome(self, lua: &Lua) -> mlua::Result<MultiValue> {
        match self {
            Ok(value) => value.into_lua_multi(lua),
            Err(err) => match environmental_code(&err) {
                Some(code) => {
                    let table = lua.create_table()?;
                    table.set("code", code)?;
                    table.set("message", err.to_string())?;
                    (Value::Nil, table).into_lua_multi(lua)
                }
                // Programmer error: raise rather than return.
                None => Err(mlua::Error::external(err)),
            },
        }
    }
}

/// The stable error code for an environmental failure, or `None` if the error
/// is a programmer error that should raise.
fn environmental_code(err: &CoreError) -> Option<&'static str> {
    match err {
        CoreError::NoFilePath => Some("NO_FILE_PATH"),
        CoreError::LossyLoadNotAcknowledged => Some("LOSSY_LOAD"),
        CoreError::Io(io) => Some(io_error_code(io.kind())),
        // Offsets, boundaries, ranges, indices, stale handles: programmer bugs.
        CoreError::OffsetOutOfBounds { .. }
        | CoreError::NotCharBoundary { .. }
        | CoreError::LineIndexOutOfBounds { .. }
        | CoreError::ColumnOutOfBounds { .. }
        | CoreError::InvalidRange { .. }
        | CoreError::CursorIndexOutOfBounds { .. }
        | CoreError::LastCursor
        | CoreError::BufferNotFound
        | CoreError::ViewNotFound => None,
    }
}

/// Map a `std::io::ErrorKind` to an errno-style code (DESIGN §9's example uses
/// `ENOENT`). Unmapped kinds collapse to `EIO`.
fn io_error_code(kind: std::io::ErrorKind) -> &'static str {
    match kind {
        std::io::ErrorKind::NotFound => "ENOENT",
        std::io::ErrorKind::PermissionDenied => "EACCES",
        std::io::ErrorKind::AlreadyExists => "EEXIST",
        _ => "EIO",
    }
}
