//! The per-buffer syntax-state store (docs/treesitter.md §2).
//!
//! One [`Syntax`] per attached buffer, held in Lua app data and initialized
//! lazily on first attach. Accessors *remove* the entry and hand ownership to
//! the caller, who puts it back when done — so the store's borrow and the
//! `Editor` borrow (needed to sync against the buffer) never overlap.

use std::collections::HashMap;
use std::sync::Arc;

use iota_core::buffer::BufferId;
use iota_treesitter::{CompiledQuery, QueryCache, Syntax};
use mlua::{Lua, Table};

#[derive(Debug, Default)]
struct SyntaxStore {
    map: HashMap<BufferId, Syntax>,
}

/// Take ownership of `id`'s syntax state, if any.
pub(crate) fn take(lua: &Lua, id: BufferId) -> Option<Syntax> {
    lua.app_data_mut::<SyntaxStore>()?.map.remove(&id)
}

/// Store (or return) `id`'s syntax state.
pub(crate) fn put(lua: &Lua, id: BufferId, syntax: Syntax) {
    if let Some(mut store) = lua.app_data_mut::<SyntaxStore>() {
        store.map.insert(id, syntax);
        return;
    }
    let mut store = SyntaxStore::default();
    store.map.insert(id, syntax);
    lua.set_app_data(store);
}

/// Drop `id`'s syntax state (language detach).
pub(crate) fn remove(lua: &Lua, id: BufferId) {
    if let Some(mut store) = lua.app_data_mut::<SyntaxStore>() {
        store.map.remove(&id);
    }
}

/// The attached language's name without disturbing the state.
pub(crate) fn language_of(lua: &Lua, id: BufferId) -> Option<String> {
    let store = lua.app_data_ref::<SyntaxStore>()?;
    store.map.get(&id).map(|s| s.language_name().to_owned())
}

/// Fetch (compiling on first sight) the query for `(language, source)` from
/// the VM-wide [`QueryCache`] — compile once per pair, docs/treesitter.md §5.
/// A malformed source or unknown language is a programmer error and raises.
pub(crate) fn cached_query(
    lua: &Lua,
    language: &str,
    source: &str,
) -> mlua::Result<Arc<CompiledQuery>> {
    if let Some(mut cache) = lua.app_data_mut::<QueryCache>() {
        return cache
            .get_or_compile(language, source)
            .map_err(mlua::Error::external);
    }
    let mut cache = QueryCache::default();
    let query = cache
        .get_or_compile(language, source)
        .map_err(mlua::Error::external);
    lua.set_app_data(cache);
    query
}

/// Register the `iota.syntax` table: engine-side accessors the Lua policy
/// layer (runtime/core/syntax.lua) builds on.
pub(crate) fn install(lua: &Lua) -> mlua::Result<()> {
    let iota: Table = lua.globals().get("iota")?;
    let syntax = lua.create_table()?;
    // The bundled highlights query source for a compiled-in language; `nil`
    // when the language is unknown or ships none (feature-testable, like an
    // unattached buffer).
    syntax.set(
        "highlights_query",
        lua.create_function(|_, name: String| {
            Ok(iota_treesitter::highlights_query(&name).map(str::to_owned))
        })?,
    )?;
    // Same contract for the bundled indents queries (docs/treesitter.md §8).
    syntax.set(
        "indents_query",
        lua.create_function(|_, name: String| {
            Ok(iota_treesitter::indents_query(&name).map(str::to_owned))
        })?,
    )?;
    iota.set("syntax", syntax)?;
    Ok(())
}
