//! The per-buffer syntax-state store (docs/treesitter.md §2).
//!
//! One [`Syntax`] per attached buffer, held in Lua app data and initialized
//! lazily on first attach. Accessors *remove* the entry and hand ownership to
//! the caller, who puts it back when done — so the store's borrow and the
//! `Editor` borrow (needed to sync against the buffer) never overlap.

use std::collections::HashMap;

use iota_core::buffer::BufferId;
use iota_treesitter::Syntax;
use mlua::Lua;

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
