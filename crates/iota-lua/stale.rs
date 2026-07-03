//! The `E_STALE` guard for demoted commands (DESIGN §4.2).
//!
//! Raw byte offsets in Lua are plain integers and cannot carry per-position
//! version tags, so staleness is enforced per resumed command: when a demoted
//! command parks, the [`Dispatcher`](crate::command::Dispatcher) records every
//! buffer's version; while the command runs after a resume, a [`StaleGuard`]
//! holding those versions sits in the Lua `app_data`, and every positional
//! API call (an offset, range, or line-index argument) compares the target
//! buffer's current version against it. A mismatch raises `E_STALE`.
//!
//! Re-synchronization ("bless") happens on exactly three events, each of
//! which demonstrates the command has engaged with the buffer's *current*
//! state: a mutation that passed its own positional check (the buffer was
//! provably clean, so the post-edit version is the command's own doing),
//! reading a live position (`mark:position()`, `view:cursors()`), and the
//! explicit `buffer:sync()` escape hatch. Mark-based mutations that take no
//! positional arguments (`view:insert` and friends) succeed on a stale
//! buffer — marks remap, that is the point — but deliberately do *not*
//! bless: the command's captured raw offsets are still stale.
//!
//! Commands that never yield never see a guard; the interactive path pays
//! one absent-`app_data` lookup per positional call.

use std::collections::HashMap;

use iota_core::{buffer::BufferId, editor::Editor};
use mlua::Lua;

/// Buffer versions the active resumed command has acknowledged.
///
/// Present in `lua.app_data` only while a demoted command's resumed segment
/// runs on the main thread. Buffers absent from the map were created after
/// the command last parked and are treated as fresh.
#[derive(Debug)]
pub(crate) struct StaleGuard {
    known: HashMap<BufferId, u64>,
}

impl StaleGuard {
    pub(crate) fn new(known: HashMap<BufferId, u64>) -> Self {
        Self { known }
    }
}

/// Every buffer's current version — the observation set recorded when a
/// command parks for the first time. The first segment of a command runs
/// synchronously on the main thread, so nothing can have edited behind it:
/// at first park, everything it captured is valid at the current versions.
pub(crate) fn current_versions(lua: &Lua) -> HashMap<BufferId, u64> {
    match lua.app_data_ref::<Editor>() {
        Some(editor) => editor
            .buffer_ids()
            .filter_map(|id| editor.buffer(id).map(|buffer| (id, buffer.version())))
            .collect(),
        None => HashMap::new(),
    }
}

/// The observation set to record when a command parks again after a resume:
/// carry forward what the resumed segment acknowledged (foreign edits the
/// command never acknowledged stay stale across any number of park/resume
/// cycles), and treat buffers created since the last park as fresh.
pub(crate) fn park_observations(lua: &Lua) -> HashMap<BufferId, u64> {
    let carried = lua.app_data_ref::<StaleGuard>().map(|g| g.known.clone());
    let current = current_versions(lua);
    match carried {
        Some(mut known) => {
            for (id, version) in current {
                known.entry(id).or_insert(version);
            }
            known
        }
        None => current,
    }
}

/// Raise `E_STALE` if `buffer_id`'s version has advanced past what the
/// active resumed command acknowledged. No active guard (an interactive
/// command, or code outside command dispatch) means no check.
pub(crate) fn check(lua: &Lua, buffer_id: BufferId, current_version: u64) -> mlua::Result<()> {
    if let Some(guard) = lua.app_data_ref::<StaleGuard>()
        && let Some(&known) = guard.known.get(&buffer_id)
        && known != current_version
    {
        return Err(mlua::Error::external(format!(
            "E_STALE: buffer is at version {current_version} but this \
             command last acknowledged version {known} (edited while \
             suspended, or by this command's own mark-based edits); \
             re-derive positions from marks or view:cursors(), or call \
             buffer:sync() to accept the current state"
        )));
    }
    Ok(())
}

/// Accept `buffer_id`'s current version on behalf of the active resumed
/// command. No-op when no guard is active.
pub(crate) fn bless(lua: &Lua, buffer_id: BufferId, current_version: u64) {
    if let Some(mut guard) = lua.app_data_mut::<StaleGuard>() {
        guard.known.insert(buffer_id, current_version);
    }
}
