//! Background whole-buffer search scans (`docs/search.org` §7, Slice SR-5).
//!
//! A search-session keystroke on a buffer past [`SEARCH_SYNC_MAX`] paints a
//! sync window around the anchor and calls `view:search_scan`, which
//! snapshots the store and spawns a scheduler job that materializes and
//! scans off the interactive thread; [`install_next`] drains completed scans
//! on the main thread and installs each into the Lua session through
//! `iota.search.__install`. It is structured like
//! [`syntax_jobs`](crate::syntax_jobs), with two differences. There is no
//! catch-up replay: a stale result is discarded and the scan respawned from a
//! fresh snapshot (S-3: re-searching is µs; the design rejects per-range
//! remap). And a superseded job observes its cancellation token between
//! matches instead of running to completion (S-12: typing is what cancels a
//! scan).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crossbeam_channel::{Receiver, Sender, unbounded};
use iota_core::buffer::{Buffer, BufferId};
use iota_core::editor::Editor;
use iota_core::search::{MATCH_CAP, Matches, SearchQuery, SearchSpec};
use iota_core::textstore::TextStore;
use iota_core::view::ViewId;
use mlua::Lua;
use parking_lot::Mutex;

use crate::scheduler::{JobId, Scheduler};
use crate::view::ViewHandle;

/// Buffers at or under this byte size search synchronously on every
/// search-state keystroke; larger ones scan a [`SEARCH_SYNC_MAX`]-sized
/// window around the anchor and background the whole-buffer scan. Measured
/// 2026-07-13 (`measure_search`, release, p50): copy + worst-pattern scan at
/// 512 KiB is ≈ 40 µs sparse, and the term that dominates dense corpora
/// (per-match enumeration) is bounded by `MATCH_CAP` at ≈ 0.4 ms here,
/// inside the ~1 ms keystroke frame beside existing render work
/// (`docs/search.org` §7).
pub const SEARCH_SYNC_MAX: usize = 512 * 1024;

/// The doorbell rung after a scan completes. The server enqueues a wake event
/// through it so an otherwise-idle loop learns a result is ready; the default
/// is a no-op for embeddings that drain synchronously.
type Waker = Arc<dyn Fn() + Send + Sync>;

/// A completed background scan, carried from the scheduler job back to the
/// main thread. A canceled job sends nothing, because the scan that
/// superseded it owns the pending slot, so every message here was, at spawn
/// time, the newest scan.
struct ScanDone {
    view: ViewId,
    buffer: BufferId,
    generation: u64,
    /// Buffer version the snapshot was taken at; a mismatch with the live
    /// buffer at drain time discards the ranges (they are raw offsets).
    version: u64,
    matches: Matches,
}

/// One in-flight scan per view: the generation that must match at install,
/// the job to cancel on supersession, and what a respawn needs to rebuild
/// the query. `client` is the connection that started the session (G3-2's
/// `ctx.client`), returned at install so the server routes the async count
/// echo to the client that typed.
struct Pending {
    generation: u64,
    job: JobId,
    spec: SearchSpec,
    client: Option<u64>,
}

/// App-data: the scheduler handle, the result channel, the doorbell, and the
/// per-view pending map.
struct SearchJobs {
    scheduler: Arc<Scheduler>,
    tx: Sender<ScanDone>,
    rx: Receiver<ScanDone>,
    waker: Mutex<Waker>,
    pending: Mutex<HashMap<ViewId, Pending>>,
    next_generation: AtomicU64,
}

/// A landed scan, as [`install_next`] reports it to the server: which buffer
/// to force-render (the overlay epoch bumped under it) and which connection
/// owns the install's UI effects.
pub struct SearchInstall {
    pub view: ViewId,
    pub buffer: BufferId,
    pub client: Option<u64>,
}

/// Install the background-scan machinery with the default
/// [`SEARCH_SYNC_MAX`] threshold. The server calls this once at startup;
/// tests use [`install_with_threshold`]. Absent it, the search session never
/// sees `iota.search.__sync_max` and searches every buffer synchronously.
pub fn install(lua: &Lua, scheduler: Arc<Scheduler>) -> mlua::Result<()> {
    install_with_threshold(lua, scheduler, SEARCH_SYNC_MAX)
}

/// [`install`] with an explicit threshold: tests set a tiny one so small
/// fixtures exercise the background path. The threshold is published to Lua
/// as `iota.search.__sync_max`: the session needs it *before* the sync
/// search (to pick whole-buffer vs window execution), so it is a value the
/// tier decision reads, not a Rust-side gate.
pub fn install_with_threshold(
    lua: &Lua,
    scheduler: Arc<Scheduler>,
    threshold: usize,
) -> mlua::Result<()> {
    // The replace-gather staging (docs/search.org §8.1) is installed here
    // too: `__sync_max` present ⟺ staging present, so the Lua tier can never
    // route a replace to the background path without it.
    crate::replace_jobs::install(lua);
    let (tx, rx) = unbounded();
    let waker: Waker = Arc::new(|| {});
    lua.set_app_data(SearchJobs {
        scheduler,
        tx,
        rx,
        waker: Mutex::new(waker),
        pending: Mutex::new(HashMap::new()),
        next_generation: AtomicU64::new(1),
    });
    let iota: mlua::Table = lua.globals().get("iota")?;
    let search: mlua::Table = match iota.get::<Option<mlua::Table>>("search")? {
        Some(table) => table,
        // Core Lua not loaded yet (or ever, in embeddings): publish the
        // threshold anyway; search.lua's `iota.search = iota.search or {}`
        // preserves it regardless of load order.
        None => {
            let table = lua.create_table()?;
            iota.set("search", &table)?;
            table
        }
    };
    search.set("__sync_max", threshold)?;
    Ok(())
}

/// Set the doorbell rung after each scan completes. No-op default; the server
/// installs one that enqueues its wake event.
pub fn set_waker(lua: &Lua, waker: Arc<dyn Fn() + Send + Sync>) {
    if let Some(jobs) = lua.app_data_ref::<SearchJobs>() {
        *jobs.waker.lock() = waker;
    }
}

/// Spawn (or supersede) the whole-buffer background scan for `view`.
/// Compilation runs here, on the main thread: it is µs-scale and doubles as
/// validation, so a typo'd pattern reports as the ordinary `Err` instead of
/// failing silently on a worker. Raises when the machinery is not installed
/// (the session only takes this path after reading `__sync_max`) or the view
/// is gone; both are programmer errors.
pub(crate) fn scan(
    lua: &Lua,
    view: ViewId,
    spec: SearchSpec,
    client: Option<u64>,
) -> mlua::Result<Result<(), iota_core::error::Error>> {
    if lua.app_data_ref::<SearchJobs>().is_none() {
        return Err(mlua::Error::external(
            "background search machinery is not installed",
        ));
    }
    let query = match SearchQuery::compile(&spec) {
        Ok(query) => query,
        Err(err) => return Ok(Err(err)),
    };
    let snapshot = {
        let editor = lua
            .app_data_ref::<Editor>()
            .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
        let buffer_id = editor
            .view(view)
            .map(|v| v.buffer_id())
            .ok_or_else(|| mlua::Error::external("view is closed"))?;
        let buffer = editor
            .buffer(buffer_id)
            .ok_or_else(|| mlua::Error::external("view is closed"))?;
        (buffer_id, buffer.snapshot_store(), buffer.version())
    };
    let (buffer, store, version) = snapshot;
    spawn_scan(lua, view, buffer, spec, query, store, version, client);
    Ok(Ok(()))
}

/// Drop any in-flight scan for `view`: the search session ended, or a
/// keystroke fell back to the sync path. The job's token flips so a running
/// enumeration stops at its next between-match check.
pub(crate) fn cancel(lua: &Lua, view: ViewId) {
    forget_view(lua, view);
}

/// Release `view`'s pending scan, if any, when the view itself is destroyed
/// (the server's `forget_view_state` seam). [`cancel`] delegates here. A
/// destroyed view has no session left to fall back to the sync path, but the
/// slot it might be occupying is the one `cancel` clears.
pub fn forget_view(lua: &Lua, view: ViewId) {
    let Some(jobs) = lua.app_data_ref::<SearchJobs>() else {
        return;
    };
    if let Some(old) = jobs.pending.lock().remove(&view) {
        jobs.scheduler.cancel(old.job);
    }
}

/// Register the new scan as `view`'s pending one, canceling the scan it
/// supersedes, and run it: materialize from the snapshot on the worker,
/// enumerate with between-match token checks, send, ring the doorbell.
#[allow(clippy::too_many_arguments)]
fn spawn_scan(
    lua: &Lua,
    view: ViewId,
    buffer: BufferId,
    spec: SearchSpec,
    query: SearchQuery,
    store: Box<dyn TextStore>,
    version: u64,
    client: Option<u64>,
) {
    let Some(jobs) = lua.app_data_ref::<SearchJobs>() else {
        return;
    };
    let generation = jobs.next_generation.fetch_add(1, Ordering::Relaxed);
    let tx = jobs.tx.clone();
    let waker = jobs.waker.lock().clone();
    let mut pending = jobs.pending.lock();
    if let Some(old) = pending.remove(&view) {
        jobs.scheduler.cancel(old.job);
    }
    let job = jobs.scheduler.spawn(move |cancel| async move {
        let text = store.slice(0..store.len_bytes());
        let scanned = query.find_all_cancellable(&text, 0, MATCH_CAP, || cancel.is_cancelled());
        // A canceled scan sends nothing: its supersessor owns the slot, and
        // the generation gate would drop the result anyway.
        if let Some(matches) = scanned {
            let _ = tx.send(ScanDone {
                view,
                buffer,
                generation,
                version,
                matches,
            });
            waker();
        }
        Ok(())
    });
    pending.insert(
        view,
        Pending {
            generation,
            job,
            spec,
            client,
        },
    );
}

/// Drain until one scan actually lands, install it into the Lua session, and
/// report it for the server's force-render, or `None` when the channel has
/// nothing left that survives the gates. One result at a time so the server
/// attributes each install's UI effects to its own owner (AL1-4), as with
/// `pump_one`.
pub fn install_next(lua: &Lua) -> Option<SearchInstall> {
    loop {
        let done = {
            let jobs = lua.app_data_ref::<SearchJobs>()?;
            jobs.rx.try_recv().ok()?
        };
        if let Some(install) = install_one(lua, done) {
            return Some(install);
        }
    }
}

fn install_one(lua: &Lua, done: ScanDone) -> Option<SearchInstall> {
    // Generation gate: a newer keystroke's scan or a cancel owns the view
    // now. Discarding here is how supersession cancels a scan.
    let client = {
        let jobs = lua.app_data_ref::<SearchJobs>()?;
        let pending = jobs.pending.lock();
        let entry = pending.get(&done.view)?;
        if entry.generation != done.generation {
            return None;
        }
        entry.client
    };

    // Liveness + version gate, borrow scoped: the Lua callback below runs
    // policy and must never execute under an app-data borrow.
    enum Fate {
        Install,
        Respawn,
        Dead,
    }
    let fate = {
        let editor = lua.app_data_ref::<Editor>()?;
        match editor.view(done.view) {
            // The view closed, or was re-pointed at another buffer: the
            // session this scan served no longer exists.
            None => Fate::Dead,
            Some(view) if view.buffer_id() != done.buffer => Fate::Dead,
            Some(_) => match editor.buffer(done.buffer).map(Buffer::version) {
                None => Fate::Dead,
                Some(version) if version != done.version => Fate::Respawn,
                Some(_) => Fate::Install,
            },
        }
    };
    match fate {
        Fate::Dead => {
            cancel(lua, done.view);
            None
        }
        // Edits landed mid-scan. No catch-up replay for match sets (S-3):
        // discard and rescan from a fresh snapshot under a new generation.
        Fate::Respawn => {
            respawn(lua, done.view, done.buffer);
            None
        }
        Fate::Install => {
            if let Some(jobs) = lua.app_data_ref::<SearchJobs>() {
                jobs.pending.lock().remove(&done.view);
            }
            deliver(lua, &done);
            Some(SearchInstall {
                view: done.view,
                buffer: done.buffer,
                client,
            })
        }
    }
}

fn respawn(lua: &Lua, view: ViewId, buffer: BufferId) {
    let entry = {
        let Some(jobs) = lua.app_data_ref::<SearchJobs>() else {
            return;
        };
        let Some(entry) = jobs.pending.lock().remove(&view) else {
            return;
        };
        entry
    };
    // The spec compiled when the superseded scan spawned; recompilation
    // cannot fail, but a failure here would only drop the respawn.
    let Ok(query) = SearchQuery::compile(&entry.spec) else {
        return;
    };
    let snapshot = {
        let editor = lua.app_data_ref::<Editor>();
        editor
            .as_deref()
            .and_then(|e| e.buffer(buffer))
            .map(|buf| (buf.snapshot_store(), buf.version()))
    };
    if let Some((store, version)) = snapshot {
        spawn_scan(
            lua,
            view,
            buffer,
            entry.spec,
            query,
            store,
            version,
            entry.client,
        );
    }
}

/// Hand the ranges to the Lua session through `iota.search.__install`, in
/// the `buffer:find_all` result shape (`{from, to}` entries plus a `clipped`
/// field) so the session shares its refresh code. The version gate passed on
/// this same tick, so the offsets are valid for the buffer as it stands.
fn deliver(lua: &Lua, done: &ScanDone) {
    let func = {
        let Ok(iota) = lua.globals().get::<mlua::Table>("iota") else {
            return;
        };
        let Ok(search) = iota.get::<mlua::Table>("search") else {
            return;
        };
        let Ok(func) = search.get::<mlua::Function>("__install") else {
            return;
        };
        func
    };
    let landed = (|| -> mlua::Result<()> {
        let list = lua.create_table()?;
        for (i, range) in done.matches.ranges.iter().enumerate() {
            let entry = lua.create_table()?;
            entry.set("from", range.start)?;
            entry.set("to", range.end)?;
            list.set(i + 1, entry)?;
        }
        list.set("clipped", done.matches.clipped)?;
        func.call::<()>((ViewHandle::new(done.view), list))
    })();
    if let Err(err) = landed {
        log::warn!("search scan install failed: {err}");
    }
}

/// Whether `view` has a scan in flight, for test observability only.
#[cfg(test)]
pub(crate) fn has_pending(lua: &Lua, view: ViewId) -> bool {
    lua.app_data_ref::<SearchJobs>()
        .is_some_and(|jobs| jobs.pending.lock().contains_key(&view))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::time::{Duration, Instant};

    use tokio::runtime::Handle;

    use super::*;
    use crate::buffer::BufferHandle;
    use crate::runtime::LuaRuntime;

    /// A threshold small enough that tiny fixtures take the background path.
    /// The scan API itself never reads it (Lua does), but installing with it
    /// mirrors how the session tests configure the machinery.
    const TINY: usize = 8;

    /// A runtime with the scan machinery, `v`/`buf` handle globals, and a
    /// recording `iota.search.__install` (the real one lives in
    /// `runtime/core/search.lua`, which unit tests don't load).
    fn setup(text: &str) -> (LuaRuntime, ViewId, BufferId) {
        let mut editor = Editor::new();
        let buffer = editor.create_buffer_from_text(text);
        let view = editor.open_view(buffer).unwrap();
        let runtime = LuaRuntime::new(editor).unwrap();
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        install_with_threshold(runtime.lua(), scheduler, TINY).unwrap();
        runtime
            .lua()
            .globals()
            .set("v", ViewHandle::new(view))
            .unwrap();
        runtime
            .lua()
            .globals()
            .set("buf", BufferHandle::new(buffer))
            .unwrap();
        runtime
            .exec(
                r#"
                INSTALLS = {}
                iota.search.__install = function(view, matches)
                  INSTALLS[#INSTALLS + 1] = { id = view:id(), matches = matches }
                end
                "#,
            )
            .unwrap();
        (runtime, view, buffer)
    }

    /// Drive the runtime (letting scan jobs run during the awaits) until one
    /// scan installs, or fail on a deadline.
    async fn drain_until_installed(runtime: &LuaRuntime) -> SearchInstall {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(install) = install_next(runtime.lua()) {
                return install;
            }
            assert!(Instant::now() < deadline, "scan never installed");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// Let any in-flight jobs finish and assert nothing installs.
    async fn assert_nothing_installs(runtime: &LuaRuntime) {
        for _ in 0..50 {
            assert!(install_next(runtime.lua()).is_none());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    fn recorded_ranges(runtime: &LuaRuntime) -> Vec<(usize, usize)> {
        runtime
            .eval::<Vec<mlua::Table>>(
                r#"
                local out = {}
                for _, m in ipairs(INSTALLS[#INSTALLS].matches) do
                  out[#out + 1] = m
                end
                return out
                "#,
            )
            .unwrap()
            .into_iter()
            .map(|t| (t.get("from").unwrap(), t.get("to").unwrap()))
            .collect()
    }

    #[tokio::test]
    async fn scan_lands_through_the_lua_install() {
        let (runtime, view, buffer) = setup("cat dog cat");
        runtime
            .exec(r#"assert(v:search_scan({ pattern = "cat" }, 7))"#)
            .unwrap();
        assert!(has_pending(runtime.lua(), view));

        let install = drain_until_installed(&runtime).await;
        assert_eq!(install.view, view);
        assert_eq!(install.buffer, buffer);
        assert_eq!(install.client, Some(7), "the typist rides to the server");
        assert!(!has_pending(runtime.lua(), view), "the slot retired");
        assert_eq!(recorded_ranges(&runtime), vec![(0, 3), (8, 11)]);
        let count: usize = runtime.eval("return #INSTALLS").unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn a_newer_scan_supersedes_the_older() {
        let (runtime, _view, _buffer) = setup("cat dog");
        runtime
            .exec(r#"assert(v:search_scan({ pattern = "cat" }, 0))"#)
            .unwrap();
        runtime
            .exec(r#"assert(v:search_scan({ pattern = "dog" }, 0))"#)
            .unwrap();

        drain_until_installed(&runtime).await;
        // Only the dog scan owns the generation; a cat result, if its job
        // outran the cancel, is discarded at the gate.
        assert_eq!(recorded_ranges(&runtime), vec![(4, 7)]);
        let count: usize = runtime.eval("return #INSTALLS").unwrap();
        assert_eq!(count, 1, "the superseded scan must not install");
        assert_nothing_installs(&runtime).await;
    }

    #[tokio::test]
    async fn a_stale_version_respawns_from_a_fresh_snapshot() {
        let (runtime, _view, _buffer) = setup("cat");
        runtime
            .exec(r#"assert(v:search_scan({ pattern = "cat" }, 0))"#)
            .unwrap();
        // Edit while the scan is in flight: its snapshot version goes stale,
        // so the drain discards the ranges and rescans, with no catch-up
        // replay.
        runtime.exec(r#"buf:insert(0, "cat ")"#).unwrap();

        drain_until_installed(&runtime).await;
        assert_eq!(
            recorded_ranges(&runtime),
            vec![(0, 3), (4, 7)],
            "the installed ranges reflect the post-edit text"
        );
    }

    #[tokio::test]
    async fn cancel_drops_the_scan() {
        let (runtime, view, _buffer) = setup("cat dog cat");
        runtime
            .exec(r#"assert(v:search_scan({ pattern = "cat" }, 0))"#)
            .unwrap();
        runtime.exec(r#"v:search_scan_cancel()"#).unwrap();
        assert!(!has_pending(runtime.lua(), view));
        assert_nothing_installs(&runtime).await;
        let count: usize = runtime.eval("return #INSTALLS").unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn a_closed_view_discards_and_retires_the_slot() {
        let (runtime, view, _buffer) = setup("cat dog cat");
        runtime
            .exec(r#"assert(v:search_scan({ pattern = "cat" }, 0))"#)
            .unwrap();
        {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            editor.close_view(view).unwrap();
        }
        assert_nothing_installs(&runtime).await;
        assert!(!has_pending(runtime.lua(), view), "orphan slot cleared");
    }

    #[tokio::test]
    async fn forget_view_retires_the_slot_without_draining() {
        let (runtime, view, _buffer) = setup("cat dog cat");
        runtime
            .exec(r#"assert(v:search_scan({ pattern = "cat" }, 0))"#)
            .unwrap();
        assert!(has_pending(runtime.lua(), view));
        {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            editor.close_view(view).unwrap();
        }
        forget_view(runtime.lua(), view);
        assert!(
            !has_pending(runtime.lua(), view),
            "retired immediately, not on the next drain"
        );
        assert!(install_next(runtime.lua()).is_none());
    }

    #[tokio::test]
    async fn a_bad_pattern_reports_without_spawning() {
        let (runtime, view, _buffer) = setup("cat");
        let code: String = runtime
            .eval(
                r#"
                local ok, err = v:search_scan({ pattern = "(", regex = true }, 0)
                assert(ok == nil)
                return err.code
                "#,
            )
            .unwrap();
        assert_eq!(code, "bad_pattern");
        assert!(!has_pending(runtime.lua(), view));
    }

    #[tokio::test]
    async fn install_publishes_the_threshold_to_lua() {
        let (runtime, _view, _buffer) = setup("");
        let max: usize = runtime.eval("return iota.search.__sync_max").unwrap();
        assert_eq!(max, TINY);
    }
}
