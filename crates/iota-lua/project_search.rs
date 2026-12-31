//! Project-wide search: the background walker job and its streaming handle
//! (`docs/search.org`).
//!
//! `workspace:search_async(spec)` compiles the query on the main thread,
//! snapshots every open file-backed buffer (so results reflect what the user
//! sees, not what disk holds), and spawns one scheduler job that walks the
//! workspace root serially (gitignore-aware via the `ignore` crate), scanning
//! each file and pushing display-ready entries into a shared accumulator. The
//! consuming Lua command drains the accumulator through the returned handle's
//! `take()`, parking on the `search_wait` effect whenever it runs dry; the
//! job fires the parked command's waiter directly after each push, the same
//! job-side resumption the `sleep`/`io` effects use (a completed background
//! job needs no server relay; only wire-answered effects do).
//!
//! Entries carry `(path, line, col, line_text, ranges)`. They are snapshots,
//! *not* live positions: a jump re-resolves at jump time and tolerates drift
//! (grep-buffer semantics). Nothing can go stale, so `E_STALE` does not
//! apply and the handle is version-less.
//!
//! Contract: the open-buffer overlay is keyed by canonical path. A disk entry
//! and an open buffer only match when both resolve to the same form, so the walk
//! starts from the canonical form of the root it is given. Entries name files
//! relative to the root, which reads the same under either form. The walk bounds entries across the whole walk
//! ([`PROJECT_ENTRY_CAP`]), matches within one file (`MATCH_CAP`), bytes
//! materialized for one file ([`PROJECT_FILE_BYTE_CAP`]), text materialized
//! per entry ([`ENTRY_TEXT_CAP`]), and cancellation latency (checked between
//! files, between chunks of one file's read, and between matches within one
//! file). It does not bound the total bytes read across the whole walk.

use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;

use camino::{Utf8Path, Utf8PathBuf};
use iota_core::editor::Editor;
use iota_core::error::Error as CoreError;
use iota_core::search::{MATCH_CAP, SearchQuery, SearchSpec};
use iota_core::textstore::TextStore;
use mlua::{IntoLuaMulti, Lua, UserData, Value};
use parking_lot::Mutex;

use crate::scheduler::{JobId, Scheduler};

/// Total entry (matching-line) cap across the whole walk, like the engine's
/// per-buffer [`MATCH_CAP`]. It bounds the enumeration for a degenerate query
/// (a single letter over a monorepo), so the results buffer cannot grow
/// without limit. A capped walk stops early and reports `clipped`, so a
/// partial result is never silent.
pub const PROJECT_ENTRY_CAP: usize = 100_000;

/// A file whose first bytes contain a NUL is binary and skipped.
const BINARY_SNIFF_BYTES: usize = 8 * 1024;

/// Cancellation granularity for a chunked file read: the probe is checked
/// between chunks, not only between files, so a scan of one huge file can't
/// hold up a cancel.
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// Per-file cap on what one search materializes in memory. The walk runs
/// entirely off the interactive thread (`spawn_blocking`), so this bounds
/// the *worker's* memory (a searched file becomes one `String`). The
/// interactive thread never sees the file. A file whose
/// metadata length exceeds the cap, or whose read crosses it (a file growing
/// under the walk), is skipped and the search is marked `clipped`, the same
/// incomplete-results signal as the entry and match caps. The open-buffer
/// overlay is exempt: it is already resident, not memory the walk adds.
pub const PROJECT_FILE_BYTE_CAP: u64 = 32 * 1024 * 1024;

/// Bound on how much of a matching line one [`Entry`] carries into `text`:
/// a single minified-JS line with one match must not hand multiple
/// megabytes to Lua for one result. Clipped at a char boundary; a match
/// entirely past the clip point is dropped from `ranges` rather than kept
/// with no text to point at. This truncates the preview only and does not set
/// the walk's `clipped` signal: nothing was missed, only shortened.
const ENTRY_TEXT_CAP: usize = 1024;

/// Walk-tunable limits, split out of the constants above so tests exercise a
/// byte cap in the kilobytes instead of multi-megabyte fixtures.
struct Limits {
    file_byte_cap: u64,
    read_chunk_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            file_byte_cap: PROJECT_FILE_BYTE_CAP,
            read_chunk_bytes: READ_CHUNK_BYTES,
        }
    }
}

impl Limits {
    /// The one non-default construction path (tests exercising a smaller
    /// byte cap or chunk size), so a `read_chunk_bytes` of 0, which would read
    /// every file as empty, cannot get through.
    #[cfg(test)]
    fn new(file_byte_cap: u64, read_chunk_bytes: usize) -> Self {
        Self {
            file_byte_cap,
            read_chunk_bytes: read_chunk_bytes.max(1),
        }
    }
}

/// The read loop's cancellation arm: distinguishes "the read was
/// interrupted" from an ordinary skip ([`FileRead::Skip`]/[`FileRead::OverCap`])
/// so the walk breaks instead of moving on to the next file.
struct Cancelled;

/// Outcome of reading one file's searchable text.
enum FileRead {
    /// The text to search — from the open-buffer overlay or the file's own
    /// bytes.
    Text(String),
    /// Not eligible for search (binary, unreadable, vanished mid-walk): an
    /// ordinary skip, not a signal of incomplete results.
    Skip,
    /// Over [`Limits::file_byte_cap`], up front or discovered mid-read. It is
    /// skipped and, unlike `Skip`, this narrows the results: the walk reports
    /// `clipped`.
    OverCap,
}

/// One matching line, display-ready. `line`/`col` are 1-based (`col` in
/// chars, what `position_to_offset` clamps over on the jump); `text` is the
/// matching line, clipped at a char boundary to [`ENTRY_TEXT_CAP`] bytes;
/// `ranges` are byte offsets *within* `text` for each match on the line, for
/// a future results-buffer paint, holding only the matches that land
/// entirely inside the clipped text.
pub(crate) struct Entry {
    pub path: String,
    pub line: usize,
    pub col: usize,
    pub text: String,
    pub ranges: Vec<(usize, usize)>,
}

/// Fired to resume the command parked on this search's `search_wait` effect.
/// Constructed in `command.rs` around the dispatcher's resume gate; calling
/// it delivers the resumption and rings the doorbell.
type Waiter = Box<dyn FnOnce() + Send>;

/// One live project search, keyed by token.
struct Search {
    /// The walker job, canceled by [`cancel`] / [`clear`] / a parked
    /// command's own cancellation (the effect arm hands this id to the
    /// dispatcher as the parked command's job).
    job: Option<JobId>,
    entries: Vec<Entry>,
    done: bool,
    /// Set once any of the walk's three caps trip ([`PROJECT_ENTRY_CAP`],
    /// the per-file `MATCH_CAP`, or a file skipped over
    /// [`PROJECT_FILE_BYTE_CAP`]), meaning the results may be incomplete.
    /// Never cleared once set.
    clipped: bool,
    waiter: Option<Waiter>,
}

#[derive(Default)]
struct Inner {
    next_token: u64,
    searches: HashMap<u64, Search>,
}

/// App-data: the scheduler and the accumulator map. `inner` is shared with
/// the walker jobs (the `io_effects` pattern: main thread stages and drains,
/// jobs mutate off-thread through a cheap clone).
struct ProjectSearches {
    scheduler: Arc<Scheduler>,
    inner: Arc<Mutex<Inner>>,
}

/// Install the project-search machinery. The server calls this once at
/// startup beside `search_jobs::install`; without it `search_async` raises.
pub fn install(lua: &Lua, scheduler: Arc<Scheduler>) {
    lua.set_app_data(ProjectSearches {
        scheduler,
        inner: Arc::new(Mutex::new(Inner::default())),
    });
}

fn not_installed() -> mlua::Error {
    mlua::Error::external("project search machinery is not installed")
}

/// Spawn the walker for `spec` under `root`. Compilation runs here, on the
/// main thread (µs-scale validation, so a typo'd pattern reports as the
/// ordinary `Err`), and open file-backed buffers are snapshotted here so the
/// walk searches what the user sees. Returns the handle token; raises when
/// the machinery is not installed.
pub(crate) fn spawn(
    lua: &Lua,
    root: Utf8PathBuf,
    spec: &SearchSpec,
) -> mlua::Result<Result<u64, CoreError>> {
    spawn_with_limits(lua, root, spec, Limits::default())
}

/// [`spawn`] with explicit [`Limits`]: tests use a tiny byte cap instead of
/// multi-megabyte fixtures.
fn spawn_with_limits(
    lua: &Lua,
    root: Utf8PathBuf,
    spec: &SearchSpec,
    limits: Limits,
) -> mlua::Result<Result<u64, CoreError>> {
    let query = match SearchQuery::compile(spec) {
        Ok(query) => query,
        Err(err) => return Ok(Err(err)),
    };
    let overlay = snapshot_open_buffers(lua)?;
    let (token, inner) = {
        let jobs = lua
            .app_data_ref::<ProjectSearches>()
            .ok_or_else(not_installed)?;
        let mut inner = jobs.inner.lock();
        let token = inner.next_token;
        inner.next_token += 1;
        // Registered before the job spawns so an eager worker's first push
        // finds its slot.
        inner.searches.insert(
            token,
            Search {
                job: None,
                entries: Vec::new(),
                done: false,
                clipped: false,
                waiter: None,
            },
        );
        (token, Arc::clone(&jobs.inner))
    };
    let job = {
        let jobs = lua
            .app_data_ref::<ProjectSearches>()
            .ok_or_else(not_installed)?;
        let inner = Arc::clone(&inner);
        jobs.scheduler.spawn(move |cancel| async move {
            let walk_inner = Arc::clone(&inner);
            let walked = tokio::task::spawn_blocking(move || {
                // Canonicalizing is a filesystem call; it runs here, beside
                // the walk itself, and not on the calling thread.
                let overlay = canonicalize_overlay(overlay);
                let root = canonical(&root).unwrap_or(root);
                walk_project(&root, &query, overlay, &walk_inner, token, &limits, || {
                    cancel.is_cancelled()
                })
            })
            .await;
            // Done lands regardless of how the walk ended, so a parked
            // consumer always wakes to its final (possibly empty) take.
            finish(&inner, token, walked.unwrap_or(false));
            Ok(())
        })
    };
    let mut inner = inner.lock();
    if let Some(search) = inner.searches.get_mut(&token) {
        search.job = Some(job);
    }
    Ok(Ok(token))
}

/// Snapshot every open buffer with a file path, under the `Editor` borrow, with
/// paths as recorded on the buffers, not yet canonical. Canonicalizing is a
/// filesystem call, deferred to [`canonicalize_overlay`] inside the walker's
/// `spawn_blocking` closure so it never runs on the calling thread.
fn snapshot_open_buffers(lua: &Lua) -> mlua::Result<Vec<(Utf8PathBuf, Box<dyn TextStore>)>> {
    let editor = lua
        .app_data_ref::<Editor>()
        .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
    let mut overlay = Vec::new();
    for id in editor.buffer_ids() {
        let Some(buffer) = editor.buffer(id) else {
            continue;
        };
        let Some(path) = buffer.file_path() else {
            continue;
        };
        overlay.push((path.to_owned(), buffer.snapshot_store()));
    }
    Ok(overlay)
}

fn canonical(path: &Utf8Path) -> Option<Utf8PathBuf> {
    Utf8PathBuf::from_path_buf(fs_err::canonicalize(path).ok()?).ok()
}

/// Key the overlay by canonical path so walker paths (canonical root +
/// relative components) find it. A buffer whose path does not resolve
/// (deleted or never-saved file) drops out, since the walker would not visit
/// it either. Runs inside `spawn_blocking`, beside the walk.
fn canonicalize_overlay(
    snapshot: Vec<(Utf8PathBuf, Box<dyn TextStore>)>,
) -> HashMap<Utf8PathBuf, Box<dyn TextStore>> {
    snapshot
        .into_iter()
        .filter_map(|(path, store)| Some((canonical(&path)?, store)))
        .collect()
}

/// The serial walk: one file at a time, cancellation observed between
/// files, between chunks of one file's read, and between matches. Returns
/// whether any enumeration was clipped.
fn walk_project(
    root: &Utf8Path,
    query: &SearchQuery,
    mut overlay: HashMap<Utf8PathBuf, Box<dyn TextStore>>,
    inner: &Arc<Mutex<Inner>>,
    token: u64,
    limits: &Limits,
    mut cancelled: impl FnMut() -> bool,
) -> bool {
    let mut emitted = 0usize;
    let mut clipped = false;
    for dirent in ignore::WalkBuilder::new(root.as_std_path()).build() {
        if cancelled() {
            break;
        }
        let Ok(dirent) = dirent else { continue };
        if !dirent.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let Some(path) = Utf8Path::from_path(dirent.path()) else {
            continue;
        };
        // The walker's own dirent metadata, not a second stat; `None` when
        // unavailable defers the cap entirely to the read's own growth check.
        let len = dirent.metadata().map(|m| m.len()).ok();
        let text = match read_searchable(&mut overlay, path, len, limits, &mut cancelled) {
            Ok(FileRead::Text(text)) => text,
            Ok(FileRead::Skip) => continue,
            Ok(FileRead::OverCap) => {
                clipped = true;
                continue;
            }
            Err(Cancelled) => break,
        };
        let Some(matches) = query.find_all_cancellable(&text, 0, MATCH_CAP, &mut cancelled) else {
            break;
        };
        if matches.ranges.is_empty() {
            continue;
        }
        clipped |= matches.clipped;
        let display = path.strip_prefix(root).unwrap_or(path);
        // One canonical `/` on the wire regardless of host separator: the
        // entry path is visible to Lua (results rendering, the jump's
        // `root .. "/" .. rel` join), so Windows' native backslashes would
        // expose platform differences to every consumer. Components are parsed
        // under the platform's own rules, so a Unix filename containing a
        // literal backslash passes through untouched.
        let display: String = display
            .components()
            .map(|component| component.as_str())
            .collect::<Vec<_>>()
            .join("/");
        let mut entries = group_by_line(&display, &text, &matches.ranges);
        // A walk at the cap goes on until something is left out, which is what
        // `clipped` says.
        let full = emitted + entries.len() > PROJECT_ENTRY_CAP;
        entries.truncate(PROJECT_ENTRY_CAP - emitted);
        emitted += entries.len();
        push(inner, token, entries);
        if full {
            clipped = true;
            break;
        }
    }
    clipped
}

/// The text to scan for `path`: an open buffer's snapshot when one exists
/// (consumed, since the walk visits each path once; this path is exempt from
/// `limits.file_byte_cap` because it is already resident), otherwise the
/// file's bytes, read in `limits.read_chunk_bytes` chunks with `cancelled`
/// checked between each. The head is read and sniffed for a NUL *before* the
/// byte cap is consulted, so a checked-in binary well over the cap is an
/// ordinary skip, not a `clipped` walk, whatever its size. Once the sniff is
/// clean, `len` (the walker's own dirent metadata, `None` when unavailable)
/// can mark the file `OverCap` up front. A read that grows past the cap is
/// also caught as it goes, for a file that grows during the walk or whose
/// length was unknown. Otherwise the bytes are decoded lossily, as the load
/// pipeline does (search sees what an open would).
fn read_searchable(
    overlay: &mut HashMap<Utf8PathBuf, Box<dyn TextStore>>,
    path: &Utf8Path,
    len: Option<u64>,
    limits: &Limits,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<FileRead, Cancelled> {
    if let Some(store) = overlay.remove(path) {
        return Ok(FileRead::Text(store.slice(0..store.len_bytes())));
    }
    let Ok(mut file) = fs_err::File::open(path) else {
        return Ok(FileRead::Skip);
    };
    // Sized for the common case so a multi-megabyte file doesn't grow the
    // buffer by repeated doubling, and capped at the byte cap so a file well
    // over it doesn't reserve more than the walk will ever keep.
    let capacity = len.map_or(0, |len| len.min(limits.file_byte_cap)) as usize;
    let mut bytes = Vec::with_capacity(capacity);
    let mut chunk = vec![0u8; limits.read_chunk_bytes];
    loop {
        if bytes.len() >= BINARY_SNIFF_BYTES {
            break;
        }
        if cancelled() {
            return Err(Cancelled);
        }
        let n = match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return Ok(FileRead::Skip),
        };
        bytes.extend_from_slice(&chunk[..n]);
    }
    if bytes.contains(&0) {
        return Ok(FileRead::Skip);
    }
    if len.is_some_and(|len| len > limits.file_byte_cap) {
        return Ok(FileRead::OverCap);
    }
    loop {
        if cancelled() {
            return Err(Cancelled);
        }
        let n = match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return Ok(FileRead::Skip),
        };
        if bytes.len() as u64 + n as u64 > limits.file_byte_cap {
            return Ok(FileRead::OverCap);
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
    match String::from_utf8(bytes) {
        Ok(text) => Ok(FileRead::Text(text)),
        Err(err) => Ok(FileRead::Text(
            String::from_utf8_lossy(err.as_bytes()).into_owned(),
        )),
    }
}

/// The largest char-boundary offset at or before `start + ENTRY_TEXT_CAP`,
/// clamped to `end` — where [`Entry::text`] gets clipped.
fn clip_at_cap(text: &str, start: usize, end: usize) -> usize {
    let mut clip = start.saturating_add(ENTRY_TEXT_CAP).min(end);
    while clip > start && !text.is_char_boundary(clip) {
        clip -= 1;
    }
    clip
}

/// Fold sorted match ranges into one [`Entry`] per line. A match spanning
/// lines belongs to the line it starts on, its in-line range clamped there.
/// `text` itself is clipped to [`ENTRY_TEXT_CAP`]; a match that lands past
/// the clip is dropped from `ranges` rather than kept with nothing to
/// highlight.
fn group_by_line(path: &str, text: &str, ranges: &[std::ops::Range<usize>]) -> Vec<Entry> {
    // Lines as the buffer the jump opens will count them: LF, CRLF or a lone
    // CR ends one (`iota_core::textstore::TextStore`).
    let bytes = text.as_bytes();
    let mut starts = vec![0usize];
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' || (b == b'\r' && bytes.get(i + 1) != Some(&b'\n')) {
            starts.push(i + 1);
        }
    }
    let mut out: Vec<Entry> = Vec::new();
    let mut current_line = usize::MAX;
    let mut current_clip = 0usize;
    for range in ranges {
        let line = starts.partition_point(|&s| s <= range.start) - 1;
        let line_start = starts[line];
        let line_end = starts.get(line + 1).map_or(text.len(), |&next| {
            line_start + text[line_start..next].trim_end_matches(['\n', '\r']).len()
        });
        let rel = (
            range.start - line_start,
            range.end.min(line_end).max(range.start) - line_start,
        );
        if line == current_line {
            if rel.1 <= current_clip
                && let Some(entry) = out.last_mut()
            {
                entry.ranges.push(rel);
            }
            continue;
        }
        current_line = line;
        let clip = clip_at_cap(text, line_start, line_end);
        current_clip = clip - line_start;
        out.push(Entry {
            path: path.to_owned(),
            line: line + 1,
            col: text[line_start..range.start].chars().count() + 1,
            text: text[line_start..clip].to_owned(),
            ranges: if rel.1 <= current_clip {
                vec![rel]
            } else {
                Vec::new()
            },
        });
    }
    out
}

/// Job side: append a batch and wake any parked consumer. The waiter fires
/// outside the lock: it sends on the dispatcher's resume channel and rings
/// the doorbell, neither of which may run under the accumulator lock.
fn push(inner: &Arc<Mutex<Inner>>, token: u64, batch: Vec<Entry>) {
    let waiter = {
        let mut inner = inner.lock();
        let Some(search) = inner.searches.get_mut(&token) else {
            return;
        };
        search.entries.extend(batch);
        search.waiter.take()
    };
    if let Some(waiter) = waiter {
        waiter();
    }
}

/// Job side: mark the search complete (walk finished, capped, or canceled
/// mid-scan) and wake any parked consumer for its final take.
fn finish(inner: &Arc<Mutex<Inner>>, token: u64, clipped: bool) {
    let waiter = {
        let mut inner = inner.lock();
        let Some(search) = inner.searches.get_mut(&token) else {
            return;
        };
        search.done = true;
        search.clipped |= clipped;
        search.waiter.take()
    };
    if let Some(waiter) = waiter {
        waiter();
    }
}

/// Drain the accumulator: `(entries, done, clipped)` with `entries` `None`
/// when nothing is queued. A finished search retires its slot on the take
/// that drains it; an unknown token reports done so no consumer can hang on
/// a retired (or never-spawned) search. `clipped` covers all three caps
/// (entries, per-file matches, and the per-file byte cap,
/// [`PROJECT_FILE_BYTE_CAP`]), so it says only that the results are
/// incomplete, never which cap tripped.
pub(crate) fn take(lua: &Lua, token: u64) -> (Option<Vec<Entry>>, bool, bool) {
    let Some(jobs) = lua.app_data_ref::<ProjectSearches>() else {
        return (None, true, false);
    };
    let mut inner = jobs.inner.lock();
    let Some(search) = inner.searches.get_mut(&token) else {
        return (None, true, false);
    };
    let entries = match search.entries.is_empty() {
        true => None,
        false => Some(std::mem::take(&mut search.entries)),
    };
    let (done, clipped) = (search.done, search.clipped);
    if done {
        inner.searches.remove(&token);
    }
    (entries, done, clipped)
}

/// Park `waiter` until the search has something to take. When data or
/// completion is already there, or the token is unknown, the waiter fires
/// immediately (outside the lock) so the just-yielded command resumes on the
/// next pump instead of hanging. Returns the walker's job id so the parked
/// command's cancellation also cancels the walk. Raises when the machinery is
/// not installed: a `search_wait` yield can only come from a handle this
/// module created.
pub(crate) fn register_waiter(
    lua: &Lua,
    token: u64,
    waiter: Waiter,
) -> mlua::Result<Option<JobId>> {
    let jobs = lua
        .app_data_ref::<ProjectSearches>()
        .ok_or_else(not_installed)?;
    let (fire, job) = {
        let mut inner = jobs.inner.lock();
        match inner.searches.get_mut(&token) {
            None => (Some(waiter), None),
            Some(search) if !search.entries.is_empty() || search.done => (Some(waiter), search.job),
            Some(search) => {
                // A displaced waiter belongs to a canceled command; firing it
                // is harmless (the pump drops stale resumptions) and never
                // strands a live one.
                let displaced = search.waiter.replace(waiter);
                (displaced, search.job)
            }
        }
    };
    if let Some(fire) = fire {
        fire();
    }
    Ok(job)
}

/// Stop a search: cancel the walker, drop the accumulator, and wake any
/// parked consumer (whose next take reports done on the now-unknown token).
/// Undrained entries are dropped with the slot: cancel stops the search and
/// does not flush it.
pub(crate) fn cancel(lua: &Lua, token: u64) {
    let Some(jobs) = lua.app_data_ref::<ProjectSearches>() else {
        return;
    };
    let waiter = {
        let mut inner = jobs.inner.lock();
        let Some(search) = inner.searches.remove(&token) else {
            return;
        };
        if let Some(job) = search.job {
            jobs.scheduler.cancel(job);
        }
        search.waiter
    };
    if let Some(waiter) = waiter {
        waiter();
    }
}

/// Drop every live search: the C-g sweep's project-search leg, mirroring
/// `io_effects::clear`. Waiters are dropped unfired: the sweep runs after
/// `cancel_all` has already dropped the parked commands, so there is nothing
/// left to resume.
pub fn clear(lua: &Lua) {
    let Some(jobs) = lua.app_data_ref::<ProjectSearches>() else {
        return;
    };
    let mut inner = jobs.inner.lock();
    for (_, search) in inner.searches.drain() {
        if let Some(job) = search.job {
            jobs.scheduler.cancel(job);
        }
    }
}

/// The version-less streaming handle `workspace:search_async` returns.
/// Results are snapshots by design, so nothing here can go stale.
pub struct ProjectSearchHandle {
    token: u64,
}

impl ProjectSearchHandle {
    pub(crate) fn new(token: u64) -> Self {
        Self { token }
    }
}

impl UserData for ProjectSearchHandle {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        // The `search_wait` effect names the search it parks on by token.
        methods.add_method("token", |_, this, ()| Ok(this.token));

        // Drain accumulated entries: `entries|nil, done, clipped`. One
        // boundary crossing per batch, never per result.
        methods.add_method("take", |lua, this, ()| {
            let (entries, done, clipped) = take(lua, this.token);
            let entries = match entries {
                None => Value::Nil,
                Some(batch) => {
                    let list = lua.create_table_with_capacity(batch.len(), 0)?;
                    for (i, entry) in batch.into_iter().enumerate() {
                        let t = lua.create_table()?;
                        t.set("path", entry.path)?;
                        t.set("line", entry.line)?;
                        t.set("col", entry.col)?;
                        t.set("text", entry.text)?;
                        let ranges = lua.create_table_with_capacity(entry.ranges.len(), 0)?;
                        for (j, (from, to)) in entry.ranges.into_iter().enumerate() {
                            let r = lua.create_table()?;
                            r.set("from", from)?;
                            r.set("to", to)?;
                            ranges.set(j + 1, r)?;
                        }
                        t.set("ranges", ranges)?;
                        list.set(i + 1, t)?;
                    }
                    Value::Table(list)
                }
            };
            (entries, done, clipped).into_lua_multi(lua)
        });

        // Stop the walk and retire the search (the results-mode `q`).
        methods.add_method("cancel", |lua, this, ()| {
            cancel(lua, this.token);
            Ok(())
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::time::{Duration, Instant};

    use tokio::runtime::Handle;

    use super::*;
    use crate::runtime::LuaRuntime;

    /// A runtime with the machinery installed, plus the scheduler backing it.
    /// Tests that must observe job lifecycle (cancellation leaving no
    /// orphaned job) need their own handle to it, since `install` takes the
    /// one it is given.
    fn setup() -> (LuaRuntime, Arc<Scheduler>) {
        let runtime = LuaRuntime::new(Editor::new()).unwrap();
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        install(runtime.lua(), Arc::clone(&scheduler));
        (runtime, scheduler)
    }

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// The tempdir's root, canonicalized: the walker's dirents and the
    /// open-buffer overlay's keys must agree on the same canonical form
    /// (`canonicalize_overlay` canonicalizes its keys) or a same-file match
    /// silently misses.
    fn canon_root(dir: &tempfile::TempDir) -> Utf8PathBuf {
        Utf8PathBuf::from_path_buf(fs_err::canonicalize(dir.path()).unwrap()).unwrap()
    }

    fn write_file(root: &Utf8Path, rel: &str, content: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs_err::create_dir_all(parent).unwrap();
        }
        fs_err::write(&path, content).unwrap();
    }

    /// Drain a search to completion, polling `take` on async sleeps — never a
    /// blocking recv, since this runs on the default current-thread test
    /// runtime (the `search_jobs::drain_until_installed` pattern).
    async fn drain_all(lua: &Lua, token: u64) -> (Vec<Entry>, bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut all = Vec::new();
        loop {
            let (entries, done, clipped) = take(lua, token);
            if let Some(batch) = entries {
                all.extend(batch);
            }
            if done {
                return (all, clipped);
            }
            assert!(Instant::now() < deadline, "search never finished");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    #[tokio::test]
    async fn walks_fixtures_including_a_subdirectory() {
        let (rt, _scheduler) = setup();
        let dir = tempdir();
        let root = canon_root(&dir);
        write_file(&root, "a.txt", "no match here\nneedle line\nafter");
        write_file(&root, "sub/b.txt", "needle again");
        write_file(&root, "c.txt", "nothing to see");

        let spec = SearchSpec {
            pattern: "needle".to_owned(),
            ..Default::default()
        };
        let token = spawn(rt.lua(), root, &spec).unwrap().unwrap();
        let (entries, clipped) = drain_all(rt.lua(), token).await;
        assert!(!clipped);
        assert_eq!(entries.len(), 2, "only the two matching files");

        let a = entries.iter().find(|e| e.path == "a.txt").unwrap();
        assert_eq!(a.line, 2);
        assert_eq!(a.col, 1);
        assert_eq!(a.text, "needle line");
        assert_eq!(a.ranges, vec![(0, 6)]);

        let b = entries.iter().find(|e| e.path == "sub/b.txt").unwrap();
        assert_eq!(b.line, 1);
        assert_eq!(b.col, 1);
        assert_eq!(b.text, "needle again");
        assert_eq!(b.ranges, vec![(0, 6)]);

        // The draining take retired the slot; a further one reports done on
        // the now-unknown token.
        let (more, done, clipped) = take(rt.lua(), token);
        assert!(more.is_none());
        assert!(done);
        assert!(!clipped);
    }

    #[tokio::test]
    async fn an_ignored_file_never_appears() {
        let (rt, _scheduler) = setup();
        let dir = tempdir();
        let root = canon_root(&dir);
        write_file(&root, ".ignore", "ignored.txt\n");
        write_file(&root, "ignored.txt", "needle\n");
        write_file(&root, "visible.txt", "needle\n");

        let spec = SearchSpec {
            pattern: "needle".to_owned(),
            ..Default::default()
        };
        let token = spawn(rt.lua(), root, &spec).unwrap().unwrap();
        let (entries, _clipped) = drain_all(rt.lua(), token).await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "visible.txt");
    }

    #[tokio::test]
    async fn a_binary_file_is_skipped() {
        let (rt, _scheduler) = setup();
        let dir = tempdir();
        let root = canon_root(&dir);
        let mut binary = vec![0u8; 16];
        binary.extend_from_slice(b"needle");
        fs_err::write(root.join("binary.dat"), &binary).unwrap();
        write_file(&root, "normal.txt", "needle here");

        let spec = SearchSpec {
            pattern: "needle".to_owned(),
            ..Default::default()
        };
        let token = spawn(rt.lua(), root, &spec).unwrap().unwrap();
        let (entries, _clipped) = drain_all(rt.lua(), token).await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "normal.txt");
    }

    #[tokio::test]
    async fn an_open_buffer_shadows_its_file_on_disk() {
        let (rt, _scheduler) = setup();
        let dir = tempdir();
        let root = canon_root(&dir);
        let disk_path = root.join("live.txt");
        fs_err::write(&disk_path, "disk cat").unwrap();
        let canonical =
            Utf8PathBuf::from_path_buf(fs_err::canonicalize(&disk_path).unwrap()).unwrap();

        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            let buffer_id = editor.create_buffer_from_text("buffer cat cat");
            editor
                .buffer_mut(buffer_id)
                .unwrap()
                .set_file_path(Some(canonical));
        }

        let spec = SearchSpec {
            pattern: "cat".to_owned(),
            ..Default::default()
        };
        let token = spawn(rt.lua(), root, &spec).unwrap().unwrap();
        let (entries, clipped) = drain_all(rt.lua(), token).await;
        assert!(!clipped);
        assert_eq!(entries.len(), 1, "one matching line, from the open buffer");
        assert_eq!(
            entries[0].text, "buffer cat cat",
            "buffer content, not disk"
        );
        assert_eq!(entries[0].ranges.len(), 2, "both 'cat's in the buffer text");
    }

    #[tokio::test]
    async fn cancel_retires_the_slot_and_stops_the_walker() {
        let (rt, scheduler) = setup();
        let dir = tempdir();
        let root = canon_root(&dir);
        write_file(&root, "a.txt", "needle\n");

        let spec = SearchSpec {
            pattern: "needle".to_owned(),
            ..Default::default()
        };
        let token = spawn(rt.lua(), root, &spec).unwrap().unwrap();

        cancel(rt.lua(), token);
        let (entries, done, clipped) = take(rt.lua(), token);
        assert!(entries.is_none());
        assert!(done, "an unknown (cancelled) token reads as done");
        assert!(!clipped);

        // The walker observes cancellation and its job slot clears, with no
        // hang on a command that will never be resumed.
        let deadline = Instant::now() + Duration::from_secs(5);
        while scheduler.active_job_count() > 0 {
            assert!(
                Instant::now() < deadline,
                "the cancelled walker job never stopped"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    #[tokio::test]
    async fn waiter_parks_then_fires_on_push_and_immediately_once_data_is_ready() {
        let (rt, _scheduler) = setup();
        let dir = tempdir();
        let root = canon_root(&dir);
        write_file(&root, "a.txt", "cat\n");

        let spec = SearchSpec {
            pattern: "cat".to_owned(),
            ..Default::default()
        };
        let token = spawn(rt.lua(), root, &spec).unwrap().unwrap();

        // Registered before the walker (spawned but not yet polled on this
        // single-threaded runtime) has pushed anything: it must park, not fire.
        let (tx, rx) = crossbeam_channel::unbounded::<()>();
        let job = register_waiter(
            rt.lua(),
            token,
            Box::new(move || {
                let _ = tx.send(());
            }),
        )
        .unwrap();
        assert!(
            job.is_some(),
            "the walker's job id comes back so cancellation can reach it"
        );
        assert!(
            rx.try_recv().is_err(),
            "no data yet: the waiter must not fire synchronously"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if rx.try_recv().is_ok() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "waiter never fired after the walker's push"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        // Entries now sit accumulated (undrained); a fresh waiter sees them
        // and fires immediately instead of parking.
        let (tx2, rx2) = crossbeam_channel::unbounded::<()>();
        register_waiter(
            rt.lua(),
            token,
            Box::new(move || {
                let _ = tx2.send(());
            }),
        )
        .unwrap();
        assert!(
            rx2.try_recv().is_ok(),
            "data already accumulated: the waiter must fire immediately"
        );
    }

    #[tokio::test]
    async fn clear_drops_a_live_search_without_firing_its_waiter() {
        let (rt, _scheduler) = setup();
        let dir = tempdir();
        let root = canon_root(&dir);
        write_file(&root, "a.txt", "cat\n");

        let spec = SearchSpec {
            pattern: "cat".to_owned(),
            ..Default::default()
        };
        let token = spawn(rt.lua(), root, &spec).unwrap().unwrap();

        let (tx, rx) = crossbeam_channel::unbounded::<()>();
        register_waiter(
            rt.lua(),
            token,
            Box::new(move || {
                let _ = tx.send(());
            }),
        )
        .unwrap();

        clear(rt.lua());

        let (entries, done, clipped) = take(rt.lua(), token);
        assert!(entries.is_none());
        assert!(done);
        assert!(!clipped);

        // `clear` runs after commands are already canceled elsewhere; there
        // is nothing left to resume, so the waiter is dropped, not fired.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            rx.try_recv().is_err(),
            "clear must not fire the dropped waiter"
        );
    }

    #[tokio::test]
    async fn a_file_over_the_match_cap_is_clipped() {
        let (rt, _scheduler) = setup();
        let dir = tempdir();
        let root = canon_root(&dir);
        let content = "cat\n".repeat(MATCH_CAP + 1);
        write_file(&root, "many.txt", &content);

        let spec = SearchSpec {
            pattern: "cat".to_owned(),
            ..Default::default()
        };
        let token = spawn(rt.lua(), root, &spec).unwrap().unwrap();
        let (entries, clipped) = drain_all(rt.lua(), token).await;
        assert!(clipped, "over the per-file MATCH_CAP must report clipped");
        assert_eq!(entries.len(), MATCH_CAP, "enumeration stops at the cap");
    }

    #[tokio::test]
    async fn an_entry_text_is_clipped_and_an_out_of_window_match_is_dropped() {
        let (rt, _scheduler) = setup();
        let dir = tempdir();
        let root = canon_root(&dir);
        let mut content = vec![b'x'; 5000];
        content[10..16].copy_from_slice(b"needle");
        content[4000..4006].copy_from_slice(b"needle");
        write_file(&root, "big_line.txt", &String::from_utf8(content).unwrap());

        let spec = SearchSpec {
            pattern: "needle".to_owned(),
            ..Default::default()
        };
        let token = spawn(rt.lua(), root, &spec).unwrap().unwrap();
        let (entries, clipped) = drain_all(rt.lua(), token).await;
        assert!(
            !clipped,
            "a clipped preview is not the same as an incomplete walk"
        );
        assert_eq!(entries.len(), 1, "one line, one entry");
        assert!(
            entries[0].text.len() <= ENTRY_TEXT_CAP,
            "text must not exceed the per-entry cap"
        );
        assert_eq!(
            entries[0].ranges,
            vec![(10, 16)],
            "only the match inside the clipped text survives"
        );
    }

    #[tokio::test]
    async fn an_oversized_file_is_skipped_and_clipped() {
        let (rt, _scheduler) = setup();
        let dir = tempdir();
        let root = canon_root(&dir);
        write_file(&root, "big.txt", &"cat\n".repeat(100));
        write_file(&root, "small.txt", "cat\n");

        let spec = SearchSpec {
            pattern: "cat".to_owned(),
            ..Default::default()
        };
        let limits = Limits::new(8, 4);
        let token = spawn_with_limits(rt.lua(), root, &spec, limits)
            .unwrap()
            .unwrap();
        let (entries, clipped) = drain_all(rt.lua(), token).await;
        assert!(clipped, "a file over the byte cap must report clipped");
        assert_eq!(entries.len(), 1, "only the file under the cap is searched");
        assert_eq!(entries[0].path, "small.txt");
    }

    #[tokio::test]
    async fn a_file_exactly_at_the_cap_is_searched() {
        let (rt, _scheduler) = setup();
        let dir = tempdir();
        let root = canon_root(&dir);
        let content = "cat";
        write_file(&root, "exact.txt", content);

        let spec = SearchSpec {
            pattern: "cat".to_owned(),
            ..Default::default()
        };
        let limits = Limits::new(content.len() as u64, 4);
        let token = spawn_with_limits(rt.lua(), root, &spec, limits)
            .unwrap()
            .unwrap();
        let (entries, clipped) = drain_all(rt.lua(), token).await;
        assert!(!clipped, "a file exactly at the cap must not be clipped");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "exact.txt");
    }

    #[tokio::test]
    async fn a_binary_file_over_the_cap_is_skipped_not_clipped() {
        let (rt, _scheduler) = setup();
        let dir = tempdir();
        let root = canon_root(&dir);
        let mut binary = vec![0u8; 4];
        binary.extend_from_slice(b"cat cat cat cat");
        fs_err::write(root.join("binary.dat"), &binary).unwrap();

        let spec = SearchSpec {
            pattern: "cat".to_owned(),
            ..Default::default()
        };
        let limits = Limits::new(8, 4);
        let token = spawn_with_limits(rt.lua(), root, &spec, limits)
            .unwrap()
            .unwrap();
        let (entries, clipped) = drain_all(rt.lua(), token).await;
        assert!(
            !clipped,
            "a binary file well over the byte cap is an ordinary skip, \
             not a clipped walk — the sniff runs before the cap ever does"
        );
        assert!(entries.is_empty());
    }

    #[test]
    fn read_searchable_stops_at_the_cancellation_probe() {
        let dir = tempdir();
        let root = canon_root(&dir);
        // Five 4-byte chunks under a 4-byte read_chunk_bytes.
        write_file(&root, "chunked.txt", "aaaabbbbccccddddeeee");
        let path = root.join("chunked.txt");
        let mut overlay = HashMap::new();
        let limits = Limits::new(u64::MAX, 4);

        let mut calls = 0usize;
        let mut cancelled = move || {
            calls += 1;
            calls > 2
        };
        let result = read_searchable(&mut overlay, &path, None, &limits, &mut cancelled);
        assert!(
            matches!(result, Err(Cancelled)),
            "the probe must be consulted between chunks, not only once per file"
        );
    }

    /// Builds the two-file fixture shared by the cancellation test below and
    /// its inverse control: each file is one line, spanning several 4-byte
    /// chunks under a matching `read_chunk_bytes`, with one match apiece.
    fn two_matching_files_fixture(root: &Utf8Path) -> (SearchQuery, Limits) {
        write_file(root, "a.txt", "needle line\n");
        write_file(root, "b.txt", "needle line\n");
        let query = SearchQuery::compile(&SearchSpec {
            pattern: "needle".to_owned(),
            ..Default::default()
        })
        .unwrap();
        (query, Limits::new(u64::MAX, 4))
    }

    #[test]
    fn a_walk_cancelled_mid_read_completes_with_no_entries() {
        let dir = tempdir();
        let root = canon_root(&dir);
        let (query, limits) = two_matching_files_fixture(&root);
        let inner = Arc::new(Mutex::new(Inner::default()));
        inner.lock().searches.insert(
            0,
            Search {
                job: None,
                entries: Vec::new(),
                done: false,
                clipped: false,
                waiter: None,
            },
        );

        // False through the walk's own per-file check and the first chunk
        // read of whichever file is visited first, true from the check
        // gating that file's second chunk onward: cancellation lands inside
        // `read_searchable`'s chunk loop, never reaching a match, and the
        // walk stops there rather than moving on to the second file.
        let mut calls = 0usize;
        let cancelled = move || {
            calls += 1;
            calls > 3
        };

        let clipped = walk_project(&root, &query, HashMap::new(), &inner, 0, &limits, cancelled);
        finish(&inner, 0, clipped);

        let mut guard = inner.lock();
        let search = guard.searches.get_mut(&0).unwrap();
        assert!(
            search.done,
            "the walk must report done even when cut short by cancellation"
        );
        assert!(
            search.entries.is_empty(),
            "cancellation mid-read of the first file must leave nothing for a \
             consumer to take — the second file, which would also have \
             matched, is never reached"
        );
    }

    /// The inverse control for the test above: the identical fixture, run
    /// to completion, must actually produce a match in both files, as proof
    /// that the canceled run above found nothing *because* of the
    /// cancellation, not because the fixture never matches.
    #[test]
    fn an_uncancelled_walk_of_the_same_fixture_matches_both_files() {
        let dir = tempdir();
        let root = canon_root(&dir);
        let (query, limits) = two_matching_files_fixture(&root);
        let inner = Arc::new(Mutex::new(Inner::default()));
        inner.lock().searches.insert(
            0,
            Search {
                job: None,
                entries: Vec::new(),
                done: false,
                clipped: false,
                waiter: None,
            },
        );

        let clipped = walk_project(&root, &query, HashMap::new(), &inner, 0, &limits, || false);
        finish(&inner, 0, clipped);

        let mut guard = inner.lock();
        let search = guard.searches.get_mut(&0).unwrap();
        assert!(search.done);
        assert_eq!(
            search.entries.len(),
            2,
            "without cancellation both files are walked and matched"
        );
    }

    #[tokio::test]
    async fn search_async_reports_no_root_without_a_workspace_root() {
        let (rt, _scheduler) = setup();
        let code: String = rt
            .eval(
                r#"
                local handle, err = iota.workspace.current():search_async({ pattern = "cat" })
                assert(handle == nil)
                return err.code
                "#,
            )
            .unwrap();
        assert_eq!(code, "no_root");
    }

    #[tokio::test]
    async fn search_async_reports_bad_pattern_through_lua() {
        let (rt, _scheduler) = setup();
        let dir = tempdir();
        let root = canon_root(&dir);
        rt.lua().globals().set("ROOT", root.as_str()).unwrap();
        let code: String = rt
            .eval(
                r#"
                iota.workspace.current():set_root(ROOT)
                local handle, err = iota.workspace.current():search_async({ pattern = "(", regex = true })
                assert(handle == nil)
                return err.code
                "#,
            )
            .unwrap();
        assert_eq!(code, "bad_pattern");
    }

    #[test]
    fn entries_name_the_line_the_opened_buffer_gives_the_match() {
        let text = "cat\u{c}cat\rcat\r\ncat\u{2028}cat\ncat\r";
        let buffer = iota_core::buffer::Buffer::from(text);
        let ranges: Vec<_> = text
            .match_indices("cat")
            .map(|(i, m)| i..i + m.len())
            .collect();
        let entries = group_by_line("f", text, &ranges);
        let mut expected: Vec<(usize, String)> = Vec::new();
        for range in &ranges {
            let line = buffer.byte_to_line(range.start).unwrap();
            let len = buffer.line_content_len_bytes(line).unwrap();
            let row = (line + 1, buffer.line(line).unwrap()[..len].to_owned());
            if expected.last() != Some(&row) {
                expected.push(row);
            }
        }
        let got: Vec<(usize, String)> = entries.iter().map(|e| (e.line, e.text.clone())).collect();
        assert_eq!(got, expected);
        assert_eq!(got.len(), 4);
    }

    /// Ten files of `MATCH_CAP` matching lines fill the entry cap exactly; the
    /// eleventh does not fit. The files are equal, so the walk order does
    /// not matter.
    async fn entry_cap_search(files: usize) -> (usize, bool) {
        let (rt, _scheduler) = setup();
        let dir = tempdir();
        let root = canon_root(&dir);
        let body = "needle\n".repeat(PROJECT_ENTRY_CAP / 10);
        for i in 0..files {
            write_file(&root, &format!("{i:02}.txt"), &body);
        }
        let spec = SearchSpec {
            pattern: "needle".to_owned(),
            ..Default::default()
        };
        let token = spawn(rt.lua(), root, &spec).unwrap().unwrap();
        let (entries, clipped) = drain_all(rt.lua(), token).await;
        (entries.len(), clipped)
    }

    #[tokio::test]
    async fn a_search_that_fills_the_entry_cap_is_clipped_only_if_more_matched() {
        assert_eq!(entry_cap_search(11).await, (PROJECT_ENTRY_CAP, true));
        assert_eq!(entry_cap_search(10).await, (PROJECT_ENTRY_CAP, false));
    }
}
