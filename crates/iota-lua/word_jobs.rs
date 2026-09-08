//! Staging for the parked buffer-word scan (`docs/completion.org` §6,
//! Slice CS-7).
//!
//! The buffer-word source is tiered by S-2's rule. Under
//! [`COMPLETION_WORD_SYNC_MAX`] it scans inside the trigger segment and the
//! panel opens with its words already in it; over the threshold it *stages*
//! the scan here — an O(1) store snapshot plus the scan's own options — and
//! yields a `word_scan` effect. The dispatcher moves the payload into a
//! scheduler job that traverses the snapshot off the interactive thread and
//! stashes the words back under the same token; the source's resumed segment
//! consumes them and returns them as its batch, which installs through the
//! ordinary generation gate.
//!
//! Structurally [`replace_jobs`](crate::replace_jobs) with one simplification:
//! words are position-independent, so there is no version guard to carry.
//! A scan whose session died or moved on is refused one seam further along,
//! at `__install`, and a scan whose command was cancelled drops its entry and
//! never resumes.

use std::collections::HashMap;
use std::sync::Arc;

use iota_core::textstore::TextStore;
use mlua::Lua;
use parking_lot::Mutex;

/// Buffers at or under this byte size have their words scanned synchronously
/// inside the trigger segment; larger ones park on a background scan.
///
/// Sized from the per-byte *pass* cost alone, because a byte size is the
/// only thing the source can test *before* scanning — but the scan itself
/// stops at whichever comes first, the end of the buffer or
/// `WORD_CANDIDATE_LIMIT` distinct words, and repetitive text never reaches
/// the limit and so pays for its whole length, which makes it the shape
/// this is sized against. Measured 2026-09-08 (`measure_completion`
/// gate (d), release, p50): 4.5 µs/KiB over 64 → 1024 KiB, so 64 KiB of
/// repeated words costs ≈ 0.35 ms.
///
/// The pass is rarely the larger cost, and this threshold does not bound
/// the other one. Every distinct word the scan keeps still crosses the
/// boundary (JSON → Lua → Rust) at ≈ 2 µs each, so a buffer well under this
/// threshold but dense enough to approach `WORD_CANDIDATE_LIMIT` pays up to
/// ≈ 8 ms of crossing on top of a near-nothing pass (gate (d): 2.1 ms at
/// 1 000 distinct words in 10 KiB, 7.9 ms at 10 000 in 107 KiB) —
/// frame-class, not keystroke-class, and bounded by `WORD_CANDIDATE_LIMIT`,
/// not by this threshold; lowering `COMPLETION_WORD_SYNC_MAX` would not
/// touch it. Bringing the automatic trigger inside the ~1 ms keystroke
/// class it shares with its insertion segment is a named follow-up — it
/// means bounding or moving that crossing, not resizing this threshold.
pub const COMPLETION_WORD_SYNC_MAX: usize = 64 * 1024;

/// What the scan job needs, moved out of the entry at spawn (the
/// `replace_jobs::GatherPayload` shape).
pub(crate) struct ScanPayload {
    pub store: Box<dyn TextStore>,
    pub min_len: usize,
    pub exclude: Option<String>,
    pub limit: usize,
}

/// One staged scan, keyed by token.
struct Entry {
    /// `Some` until the effect arm hands it to the job.
    payload: Option<ScanPayload>,
    /// `Some` once the job lands: the words and whether the limit cut the
    /// scan short.
    result: Option<(Vec<String>, bool)>,
}

#[derive(Default)]
struct Inner {
    next_token: u64,
    entries: HashMap<u64, Entry>,
}

/// The staging map, stored in `app_data` and cloned (cheaply, an [`Arc`])
/// into each scan job.
#[derive(Clone, Default)]
pub(crate) struct WordStaging {
    inner: Arc<Mutex<Inner>>,
}

/// Install the staging map with the default [`COMPLETION_WORD_SYNC_MAX`]
/// threshold. Called from `keymap::install` beside the completion engine's
/// own bindings; tests use [`install_with_threshold`].
pub fn install(lua: &Lua) -> mlua::Result<()> {
    install_with_threshold(lua, COMPLETION_WORD_SYNC_MAX)
}

/// [`install`] with an explicit threshold — tests set a tiny one so small
/// fixtures exercise the parked path. The threshold is published to Lua as
/// `iota.completion.__word_sync_max` (the `iota.search.__sync_max`
/// convention): the source needs it *before* it scans, to pick the tier, so
/// it is a value the policy reads rather than a Rust-side gate.
pub fn install_with_threshold(lua: &Lua, threshold: usize) -> mlua::Result<()> {
    lua.set_app_data(WordStaging::default());
    let iota: mlua::Table = lua.globals().get("iota")?;
    let completion: mlua::Table = match iota.get::<Option<mlua::Table>>("completion")? {
        Some(table) => table,
        // Engine bindings not installed yet (or ever, in embeddings): the
        // table is created here and `iota.completion = iota.completion or {}`
        // in completion.lua preserves it regardless of load order.
        None => {
            let table = lua.create_table()?;
            iota.set("completion", &table)?;
            table
        }
    };
    completion.set("__word_sync_max", threshold)?;
    Ok(())
}

fn not_installed() -> mlua::Error {
    mlua::Error::external("word staging not installed (word_jobs::install)")
}

/// Clone the staging handle for a job to carry across the thread boundary.
pub(crate) fn handle(lua: &Lua) -> mlua::Result<WordStaging> {
    match lua.app_data_ref::<WordStaging>() {
        Some(staging) => Ok((*staging).clone()),
        None => Err(not_installed()),
    }
}

/// Stage a scan over `store`. Returns the token the source yields with.
pub(crate) fn stage(
    lua: &Lua,
    store: Box<dyn TextStore>,
    min_len: usize,
    exclude: Option<String>,
    limit: usize,
) -> mlua::Result<u64> {
    let staging = lua
        .app_data_ref::<WordStaging>()
        .ok_or_else(not_installed)?;
    let mut inner = staging.inner.lock();
    let token = inner.next_token;
    inner.next_token += 1;
    inner.entries.insert(
        token,
        Entry {
            payload: Some(ScanPayload {
                store,
                min_len,
                exclude,
                limit,
            }),
            result: None,
        },
    );
    Ok(token)
}

/// Take the job payload for a yielded `word_scan` token. `None` when the
/// token names no pending payload (stale, or spawned twice) — the caller
/// resumes the source so it cannot hang, and `__take_words` reports the
/// missing result as a cancellation.
pub(crate) fn begin_job(lua: &Lua, token: u64) -> Option<ScanPayload> {
    let staging = lua.app_data_ref::<WordStaging>()?;
    let mut inner = staging.inner.lock();
    inner.entries.get_mut(&token)?.payload.take()
}

/// Job side: stash the scan's words. If the entry is gone (a cancel sweep
/// cleared it), the result is dropped. Off-thread: takes an owned handle,
/// never `lua`.
pub(crate) fn stash_result(staging: &WordStaging, token: u64, result: (Vec<String>, bool)) {
    let mut inner = staging.inner.lock();
    if let Some(entry) = inner.entries.get_mut(&token) {
        entry.result = Some(result);
    }
}

/// Job side: drop a token's entry (a cancelled scan stashes nothing).
pub(crate) fn drop_entry(staging: &WordStaging, token: u64) {
    staging.inner.lock().entries.remove(&token);
}

/// Consume a landed scan on the resumed segment. `None` when the token names
/// no completed entry — swept by C-g, or cancelled with its command.
pub(crate) fn take_result(lua: &Lua, token: u64) -> Option<(Vec<String>, bool)> {
    let staging = lua.app_data_ref::<WordStaging>()?;
    let mut inner = staging.inner.lock();
    match inner.entries.get(&token) {
        Some(entry) if entry.result.is_some() => inner.entries.remove(&token)?.result,
        _ => None,
    }
}

/// Drop every staged scan — the C-g sweep hook, beside `replace_jobs::clear`.
/// A source cancelled while parked leaks its entry until this runs. Scans are
/// pure reads over their own snapshots, so everything is droppable.
pub fn clear(lua: &Lua) {
    if let Some(staging) = lua.app_data_ref::<WordStaging>() {
        staging.inner.lock().entries.clear();
    }
}

/// Number of staged entries — test observability only.
#[cfg(test)]
pub(crate) fn staged_count(lua: &Lua) -> usize {
    lua.app_data_ref::<WordStaging>()
        .map_or(0, |staging| staging.inner.lock().entries.len())
}

/// Whether any scan is staged — the leak assertion behind the session tests.
#[cfg(test)]
pub(crate) fn has_pending(lua: &Lua) -> bool {
    staged_count(lua) > 0
}

/// Staged scans whose words have landed — how the CP-11 harness waits out
/// the worker so it times only the main-thread half of the resume.
#[cfg(test)]
pub(crate) fn results_ready(lua: &Lua) -> usize {
    lua.app_data_ref::<WordStaging>().map_or(0, |staging| {
        staging
            .inner
            .lock()
            .entries
            .values()
            .filter(|entry| entry.result.is_some())
            .count()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use iota_core::completion::WORD_CANDIDATE_LIMIT;
    use iota_core::textstore::RopeyStore;

    use super::*;

    /// A threshold small enough that tiny fixtures take the parked path.
    /// The staging API never reads it — Lua does — but installing with it
    /// mirrors how the session tests configure the machinery.
    const TINY: usize = 8;

    fn lua_with_staging() -> Lua {
        let lua = Lua::new();
        lua.globals()
            .set("iota", lua.create_table().unwrap())
            .unwrap();
        install_with_threshold(&lua, TINY).unwrap();
        lua
    }

    fn stage_one(lua: &Lua, text: &str) -> u64 {
        let store: Box<dyn TextStore> = Box::new(RopeyStore::from_text(text));
        stage(lua, store, 3, None, WORD_CANDIDATE_LIMIT).unwrap()
    }

    #[test]
    fn install_publishes_the_threshold_to_lua() {
        let lua = lua_with_staging();
        let max: usize = lua
            .load("return iota.completion.__word_sync_max")
            .eval()
            .unwrap();
        assert_eq!(max, TINY);
    }

    #[test]
    fn payload_is_taken_once() {
        let lua = lua_with_staging();
        let token = stage_one(&lua, "alpha bravo");
        assert!(begin_job(&lua, token).is_some());
        assert!(begin_job(&lua, token).is_none(), "double spawn is refused");
    }

    #[test]
    fn words_land_and_are_consumed_once() {
        let lua = lua_with_staging();
        let token = stage_one(&lua, "alpha bravo");
        let payload = begin_job(&lua, token).unwrap();
        let staging = handle(&lua).unwrap();
        stash_result(&staging, token, (vec!["alpha".to_owned()], true));

        let (words, clipped) = take_result(&lua, token).unwrap();
        assert_eq!(words, ["alpha"]);
        assert!(clipped);
        assert!(take_result(&lua, token).is_none(), "consumed once");
        assert_eq!(staged_count(&lua), 0);
        drop(payload);
    }

    #[test]
    fn take_before_the_job_lands_is_none_and_keeps_the_entry() {
        let lua = lua_with_staging();
        let token = stage_one(&lua, "alpha bravo");
        assert!(take_result(&lua, token).is_none());
        assert_eq!(staged_count(&lua), 1, "pending entry survives a mis-take");
        assert!(has_pending(&lua));
    }

    #[test]
    fn clear_sweeps_entries_and_a_late_stash_is_dropped() {
        let lua = lua_with_staging();
        let token = stage_one(&lua, "alpha bravo");
        let staging = handle(&lua).unwrap();
        clear(&lua);
        assert!(!has_pending(&lua));
        // The job outran the sweep: its stash must not resurrect the entry.
        stash_result(&staging, token, (vec!["alpha".to_owned()], false));
        assert!(take_result(&lua, token).is_none());
        assert_eq!(staged_count(&lua), 0);
    }
}
