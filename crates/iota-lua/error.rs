//! Boundary error conventions between `iota-core` and Lua (DESIGN §9).
//!
//! Two kinds of failure cross the boundary differently:
//!
//! - **Programmer errors** (out-of-bounds offsets, non-boundary positions,
//!   stale handles) indicate a bug in the calling code and **raise** — use
//!   [`LuaResultExt::to_lua`].
//! - **Environmental failures** (file missing, no path, lossy-load guard) are
//!   conditions correct code can hit, so they return `nil, { code, message }`.
//!   These are built at their call sites (e.g. the file-IO primitives in
//!   `view.rs`, `docs/async-loop.org` §8), where the stable `code` vocabulary
//!   is defined, rather than derived from the core error type here.

use iota_core::error::Error as CoreError;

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
