//! The per-buffer syntax-state store (docs/treesitter.org §2).
//!
//! One [`Syntax`] per attached buffer, held in Lua app data and initialized
//! lazily on first attach. Accessors *remove* the entry and hand ownership to
//! the caller, who puts it back when done — so the store's borrow and the
//! `Editor` borrow (needed to sync against the buffer) never overlap.
//!
//! A slot may instead be **pending**: a background attach parse
//! (`docs/async-loop.org` AL1-6/7) is in flight and no tree exists yet. Pending
//! lives in a side map disjoint from the ready map, so every accessor that
//! hands out a [`Syntax`] treats it as absent — queries answer their detached
//! shapes and highlighting renders unstyled — until [`install_ready_syntax`]
//! lands the tree.

use std::collections::HashMap;
use std::sync::Arc;

use iota_core::buffer::BufferId;
use iota_treesitter::{CompiledQuery, QueryCache, Syntax};
use mlua::{Lua, Table};

#[derive(Debug, Default)]
struct SyntaxStore {
    map: HashMap<BufferId, Syntax>,
    /// Buffers with a background attach parse in flight. Disjoint from `map`:
    /// a buffer is ready (a tree in `map`) or pending, never both.
    pending: HashMap<BufferId, Pending>,
    /// Monotonic per-attach-request counter. A fresh value stamps every attach
    /// so a completed parse is matched against — or discarded by — whichever
    /// marker is current at install time.
    next_generation: u64,
}

/// A background attach the store is waiting on: the requested language and the
/// generation stamped when it was requested.
#[derive(Debug, Clone)]
struct Pending {
    name: String,
    generation: u64,
}

fn with_store<R>(lua: &Lua, f: impl FnOnce(&mut SyntaxStore) -> R) -> R {
    if let Some(mut store) = lua.app_data_mut::<SyntaxStore>() {
        return f(&mut store);
    }
    let mut store = SyntaxStore::default();
    let result = f(&mut store);
    lua.set_app_data(store);
    result
}

/// Take ownership of `id`'s ready syntax state, if any. A pending buffer has
/// no tree and reads as absent, so queries fall through to their detached
/// shapes.
pub(crate) fn take(lua: &Lua, id: BufferId) -> Option<Syntax> {
    lua.app_data_mut::<SyntaxStore>()?.map.remove(&id)
}

/// Install `id`'s ready syntax state, superseding any pending parse. Used to
/// restore a tree taken for a query (no pending exists then) and by the inline
/// attach path (an explicit re-attach supersedes an in-flight background one) —
/// so a buffer never holds both a tree and a live parse.
pub(crate) fn put(lua: &Lua, id: BufferId, syntax: Syntax) {
    with_store(lua, |store| {
        store.pending.remove(&id);
        store.map.insert(id, syntax);
    });
}

/// Drop `id`'s syntax state, ready or pending (language detach).
pub(crate) fn remove(lua: &Lua, id: BufferId) {
    if let Some(mut store) = lua.app_data_mut::<SyntaxStore>() {
        store.map.remove(&id);
        store.pending.remove(&id);
    }
}

/// The attached language's name, or — while a background parse runs — the
/// requested one. Pending reports the request's intent so `buffer:language()`
/// is stable across the parse (`docs/async-loop.org` §4).
pub(crate) fn language_of(lua: &Lua, id: BufferId) -> Option<String> {
    let store = lua.app_data_ref::<SyntaxStore>()?;
    if let Some(syntax) = store.map.get(&id) {
        return Some(syntax.language_name().to_owned());
    }
    store.pending.get(&id).map(|p| p.name.clone())
}

/// Begin a background attach: mint a fresh generation, drop any ready tree
/// (queries go detached while the parse runs), and record the pending marker.
/// A second attach while pending mints a *newer* generation, so the earlier
/// parse's result is discarded on arrival by the generation check. There is no
/// job to abort — and aborting would not help: the tree-sitter parse has no
/// await points to observe cancellation at, so discarding the stale result is
/// the only cancellation available (`docs/async-loop.org` AL1-7).
pub(crate) fn begin_pending(lua: &Lua, id: BufferId, name: &str) -> u64 {
    with_store(lua, |store| {
        let generation = store.next_generation;
        store.next_generation += 1;
        store.map.remove(&id);
        store.pending.insert(
            id,
            Pending {
                name: name.to_owned(),
                generation,
            },
        );
        generation
    })
}

/// The generation of `id`'s current pending marker, if any. `install_ready`
/// discards a completed parse whose generation this no longer matches — a
/// detach or re-attach won the race.
pub(crate) fn pending_generation(lua: &Lua, id: BufferId) -> Option<u64> {
    lua.app_data_ref::<SyntaxStore>()?
        .pending
        .get(&id)
        .map(|p| p.generation)
}

/// Remove `id`'s pending marker iff it still carries `generation` — for a
/// failed parse or a vanished buffer. A mismatch means a newer attach owns the
/// marker and it must be left intact.
pub(crate) fn clear_pending(lua: &Lua, id: BufferId, generation: u64) {
    with_store(lua, |store| {
        if store
            .pending
            .get(&id)
            .is_some_and(|p| p.generation == generation)
        {
            store.pending.remove(&id);
        }
    });
}

/// Atomically install a background-parsed tree if `id` is still pending on
/// `generation`: the marker clears and the tree becomes the buffer's ready
/// syntax. Returns `false` — dropping `syntax` — if a detach or re-attach
/// superseded this parse.
pub(crate) fn install_ready_syntax(
    lua: &Lua,
    id: BufferId,
    generation: u64,
    syntax: Syntax,
) -> bool {
    with_store(lua, |store| {
        if store
            .pending
            .get(&id)
            .is_some_and(|p| p.generation == generation)
        {
            store.pending.remove(&id);
            store.map.insert(id, syntax);
            true
        } else {
            false
        }
    })
}

/// Keep `id` pending but mint a fresh generation for a respawned parse (the
/// catch-up log overflowed mid-parse). Returns the new generation, or `None`
/// if a detach or re-attach superseded the marker first.
pub(crate) fn repending(lua: &Lua, id: BufferId, generation: u64) -> Option<u64> {
    with_store(lua, |store| {
        if store
            .pending
            .get(&id)
            .is_none_or(|p| p.generation != generation)
        {
            return None;
        }
        let next = store.next_generation;
        store.next_generation += 1;
        if let Some(p) = store.pending.get_mut(&id) {
            p.generation = next;
        }
        Some(next)
    })
}

/// Fetch (compiling on first sight) the query for `(language, source)` from
/// the VM-wide [`QueryCache`] — compile once per pair, docs/treesitter.org §5.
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
    // The style registry first: every later intern (a language attach, an
    // overlay, a rendered selection) then finds it, so none of them creates
    // it lazily under a live app-data borrow.
    crate::highlight::install(lua);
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
    // Same contract for the bundled indents queries (docs/treesitter.org §8).
    syntax.set(
        "indents_query",
        lua.create_function(|_, name: String| {
            Ok(iota_treesitter::indents_query(&name).map(str::to_owned))
        })?,
    )?;
    iota.set("syntax", syntax)?;
    Ok(())
}
