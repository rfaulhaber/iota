//! Staging for the gather-async / apply-sync `replace_all` (`docs/search.org`
//! §8.1, Slice SR-7).
//!
//! A `replace_all` on a buffer over `SEARCH_SYNC_MAX` must not materialize
//! and scan the whole rope on the interactive path. Instead the command
//! *stages* the gather here (compiled query, O(1) store snapshot, version)
//! and yields a `replace_gather` effect; the dispatcher moves the payload
//! into a scheduler job that builds the op batch off-thread and stashes it
//! back under the same token; `buffer:commit_replace` consumes it on the
//! resumed segment and applies under a version guard. Lua only ever sees the
//! opaque token, as with `io_effects` (AL2-1), so ops and snapshots never
//! cross the boundary.

use std::collections::HashMap;
use std::sync::Arc;

use iota_core::buffer::BufferId;
use iota_core::edit::EditOp;
use iota_core::error::Error as CoreError;
use iota_core::search::SearchQuery;
use iota_core::textstore::TextStore;
use mlua::Lua;
use parking_lot::Mutex;

/// What the gather job needs, moved out of the entry at spawn (the
/// `Staged::Write` bytes-take pattern).
pub(crate) struct GatherPayload {
    pub query: SearchQuery,
    pub store: Box<dyn TextStore>,
    pub replacement: String,
}

/// One staged gather, keyed by token. `buffer` and `version` stay behind for
/// `commit_replace`'s guard while the payload and result move through the job.
struct Entry {
    buffer: BufferId,
    /// Buffer version the snapshot was taken at; `commit_replace` refuses the
    /// ops when the live buffer has moved past it (raw offsets, S-3).
    version: u64,
    /// `Some` until the effect arm hands it to the job.
    payload: Option<GatherPayload>,
    /// `Some` once the job lands: the op batch + count, or the `MATCH_CAP`
    /// refusal.
    result: Option<Result<(Vec<EditOp>, usize), CoreError>>,
}

#[derive(Default)]
struct Inner {
    next_token: u64,
    entries: HashMap<u64, Entry>,
}

/// The staging map, stored in `app_data` and cloned (cheaply, an [`Arc`])
/// into each gather job.
#[derive(Clone, Default)]
pub(crate) struct ReplaceStaging {
    inner: Arc<Mutex<Inner>>,
}

/// Install the staging map. Called by `search_jobs::install_with_threshold`:
/// staging exists exactly when `iota.search.__sync_max` does, so the Lua
/// tier can never route a replace here without the machinery behind it.
pub(crate) fn install(lua: &Lua) {
    lua.set_app_data(ReplaceStaging::default());
}

fn not_installed() -> mlua::Error {
    mlua::Error::external("replace staging not installed (search_jobs::install)")
}

/// Clone the staging handle for a job to carry across the thread boundary.
pub(crate) fn handle(lua: &Lua) -> mlua::Result<ReplaceStaging> {
    match lua.app_data_ref::<ReplaceStaging>() {
        Some(staging) => Ok((*staging).clone()),
        None => Err(not_installed()),
    }
}

/// Stage a gather: the compiled query, the snapshot it will run over, and
/// the version guard `commit_replace` will check. Returns the token.
pub(crate) fn stage(
    lua: &Lua,
    buffer: BufferId,
    version: u64,
    query: SearchQuery,
    store: Box<dyn TextStore>,
    replacement: String,
) -> mlua::Result<u64> {
    let staging = lua
        .app_data_ref::<ReplaceStaging>()
        .ok_or_else(not_installed)?;
    let mut inner = staging.inner.lock();
    let token = inner.next_token;
    inner.next_token += 1;
    inner.entries.insert(
        token,
        Entry {
            buffer,
            version,
            payload: Some(GatherPayload {
                query,
                store,
                replacement,
            }),
            result: None,
        },
    );
    Ok(token)
}

/// Take the job payload for a yielded `replace_gather` token. `None` when the
/// token names no pending payload (stale, or spawned twice). The caller
/// resumes the command so it cannot hang, and `commit_replace` reports the
/// missing result.
pub(crate) fn begin_job(lua: &Lua, token: u64) -> Option<GatherPayload> {
    let staging = lua.app_data_ref::<ReplaceStaging>()?;
    let mut inner = staging.inner.lock();
    inner.entries.get_mut(&token)?.payload.take()
}

/// Job side: stash the gather's outcome. If the entry is gone (a cancel
/// sweep cleared it), the result is dropped. Off-thread: takes an owned
/// handle, never `lua`.
pub(crate) fn stash_result(
    staging: &ReplaceStaging,
    token: u64,
    result: Result<(Vec<EditOp>, usize), CoreError>,
) {
    let mut inner = staging.inner.lock();
    if let Some(entry) = inner.entries.get_mut(&token) {
        entry.result = Some(result);
    }
}

/// Job side: drop a token's entry (a canceled gather stashes nothing).
pub(crate) fn drop_entry(staging: &ReplaceStaging, token: u64) {
    staging.inner.lock().entries.remove(&token);
}

/// A landed gather, consumed by `commit_replace` on the resumed segment.
pub(crate) struct GatherOutcome {
    pub buffer: BufferId,
    /// The version guard: the ops are valid only while the live buffer is
    /// still at this version.
    pub version: u64,
    pub result: Result<(Vec<EditOp>, usize), CoreError>,
}

/// Consume a landed gather. `None` when the token names no completed entry.
pub(crate) fn take_result(lua: &Lua, token: u64) -> Option<GatherOutcome> {
    let staging = lua.app_data_ref::<ReplaceStaging>()?;
    let mut inner = staging.inner.lock();
    match inner.entries.get(&token) {
        Some(entry) if entry.result.is_some() => {
            let entry = inner.entries.remove(&token)?;
            Some(GatherOutcome {
                buffer: entry.buffer,
                version: entry.version,
                result: entry.result?,
            })
        }
        _ => None,
    }
}

/// Drop every staged gather. This is the C-g sweep hook (the
/// `io_effects::clear` / `project_search::clear` asymmetry): a command
/// canceled while parked leaks its entry until this runs. Gathers are pure
/// reads, so everything is droppable. Unused until global cancellation is
/// wired (the AL-1 gap).
pub fn clear(lua: &Lua) {
    if let Some(staging) = lua.app_data_ref::<ReplaceStaging>() {
        staging.inner.lock().entries.clear();
    }
}

/// Number of staged entries, for test observability only.
#[cfg(test)]
pub(crate) fn staged_count(lua: &Lua) -> usize {
    lua.app_data_ref::<ReplaceStaging>()
        .map_or(0, |staging| staging.inner.lock().entries.len())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use iota_core::search::{SearchQuery, SearchSpec};
    use iota_core::textstore::{RopeyStore, TextStore};

    use super::*;

    fn lua_with_staging() -> Lua {
        let lua = Lua::new();
        install(&lua);
        lua
    }

    fn stage_one(lua: &Lua, text: &str) -> u64 {
        let query = SearchQuery::compile(&SearchSpec {
            pattern: "a".to_owned(),
            ..SearchSpec::default()
        })
        .unwrap();
        let store: Box<dyn TextStore> = Box::new(RopeyStore::from_text(text));
        stage(lua, BufferId::default(), 0, query, store, "b".to_owned()).unwrap()
    }

    #[test]
    fn payload_is_taken_once() {
        let lua = lua_with_staging();
        let token = stage_one(&lua, "aaa");
        assert!(begin_job(&lua, token).is_some());
        assert!(begin_job(&lua, token).is_none(), "double spawn is refused");
    }

    #[test]
    fn result_lands_and_is_consumed_once() {
        let lua = lua_with_staging();
        let token = stage_one(&lua, "aaa");
        let payload = begin_job(&lua, token).unwrap();
        let staging = handle(&lua).unwrap();
        stash_result(&staging, token, Ok((Vec::new(), 3)));

        let gathered = take_result(&lua, token).unwrap();
        assert_eq!(gathered.version, 0);
        assert_eq!(gathered.result.unwrap().1, 3);
        assert!(take_result(&lua, token).is_none(), "consumed once");
        drop(payload);
    }

    #[test]
    fn take_before_the_job_lands_is_none_and_keeps_the_entry() {
        let lua = lua_with_staging();
        let token = stage_one(&lua, "aaa");
        assert!(take_result(&lua, token).is_none());
        assert_eq!(staged_count(&lua), 1, "pending entry survives a mis-take");
    }

    #[test]
    fn clear_sweeps_entries_and_a_late_stash_is_dropped() {
        let lua = lua_with_staging();
        let token = stage_one(&lua, "aaa");
        let staging = handle(&lua).unwrap();
        clear(&lua);
        assert_eq!(staged_count(&lua), 0);
        // The job outran the sweep: its stash must not recreate the entry.
        stash_result(&staging, token, Ok((Vec::new(), 1)));
        assert!(take_result(&lua, token).is_none());
        assert_eq!(staged_count(&lua), 0);
    }
}
