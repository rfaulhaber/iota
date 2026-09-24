//! File-IO effects for the dispatcher's yield vocabulary (`docs/async-loop.org`
//! §8).
//!
//! A save or open is *staged* here so Lua only ever sees an opaque token, never
//! the bytes (AL2-1): a save's content — ordinarily a rope snapshot, encoded by
//! the job rather than the caller — moves *into* the background job at spawn,
//! and an open's decoded text is stashed *back* by the job for an apply
//! primitive to consume on the main thread. The resumption channel stays a
//! control channel — payloads cross the thread boundary once, inside Rust.
//!
//! The map lives in the Lua VM's `app_data` as [`IoStaging`]; its inner state is
//! behind an [`Arc`]`<`[`Mutex`]`>` so a spawned job can update it off-thread
//! through a cheap clone. A [`Condvar`] lets [`drain_writes`] block a shutting-
//! down serve loop until every in-flight atomic write has landed (AL2-5).
//!
//! Concurrency contract: the staging map is *read and mutated on the main
//! thread* by the staging/consume primitives, and *mutated off-thread* only by
//! the job-side [`finish_write`] / [`stash_loaded`] / [`drop_entry`] helpers.
//! Only writes are tracked for in-flight draining; reads are droppable on
//! shutdown.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use iota_core::buffer::BufferId;
use iota_core::encoding::Encoding;
use iota_core::io::{Expected, FileIdentity};
use iota_core::textstore::TextStore;
use mlua::{Lua, Table, Value};
use parking_lot::{Condvar, Mutex};

/// A save's not-yet-written content, staged at `stage_save` time.
///
/// `Snapshot` is the common case (AL2-3): the interactive segment takes a
/// cheap rope clone rather than paying for `buffer.text()` + `encode` on the
/// keystroke path, and the job materializes and encodes it off-thread, right
/// before `write_atomic`. `Bytes` serves a caller that already holds encoded
/// content.
pub(crate) enum PendingContent {
    #[allow(dead_code)]
    Bytes(Vec<u8>),
    Snapshot {
        store: Box<dyn TextStore>,
        encoding: Encoding,
    },
}

/// One staged file operation, keyed by token in [`Inner::entries`].
enum Staged {
    /// A pending or in-flight save. `content` is `Some` until the job takes it
    /// at spawn; the entry itself outlives the write so `commit_save` can read
    /// `buffer`/`version`/`path` on the resumed segment.
    Write {
        buffer: BufferId,
        path: Utf8PathBuf,
        version: u64,
        content: Option<PendingContent>,
        /// What the write must find at `path` (docs/async-loop.org §8.5).
        expected: Expected,
        /// The identity of the file the write landed, for `commit_save` to
        /// record; `None` until the job finishes.
        landed: Option<FileIdentity>,
    },
    /// An open whose read has not completed: the job reads `path`, then replaces
    /// this with [`Staged::Loaded`].
    PendingRead { path: Utf8PathBuf },
    /// A completed open, ready for `apply_load` to install on the main thread.
    Loaded(LoadedFile),
    /// A directory listing that has not completed: the job reads `path`, then
    /// replaces this with [`Staged::Listed`] (the CS-4 path source).
    PendingList { path: Utf8PathBuf },
    /// A completed listing, ready for `__take_list` on the main thread.
    Listed(Vec<DirEntryInfo>),
}

/// One directory entry as the path source consumes it: the bare name and
/// whether it is itself a directory (labels get a trailing `/`).
pub(crate) struct DirEntryInfo {
    pub name: String,
    pub dir: bool,
}

/// The decoded result of an open, staged back by the read job (AL2-4).
pub(crate) struct LoadedFile {
    pub path: Utf8PathBuf,
    pub text: String,
    pub encoding: Encoding,
    pub lossy: bool,
    /// The file as the read found it (F1-2); `None` for a new file.
    pub identity: Option<FileIdentity>,
    /// The file did not exist; the buffer binds to `path` empty so the first
    /// save creates it (the G5-2 rule).
    pub new_file: bool,
}

/// What `commit_save` needs off the consumed [`Staged::Write`] entry.
pub(crate) struct StagedWrite {
    pub buffer: BufferId,
    pub path: Utf8PathBuf,
    pub version: u64,
    /// What the write landed, to record on the buffer (F1-1).
    pub identity: Option<FileIdentity>,
}

/// The job to spawn for a yielded `io` effect, resolved from its token.
pub(crate) enum IoJobStart {
    /// Materialize (if `content` is a snapshot) and encode, then
    /// `write_atomic(path, bytes)`; `content` was taken from the entry.
    Write {
        path: Utf8PathBuf,
        content: PendingContent,
        expected: Expected,
    },
    /// Read and decode `path`, staging the result back.
    Read { path: Utf8PathBuf },
    /// List `path`'s entries, staging the result back (CS-4).
    List { path: Utf8PathBuf },
    /// No live entry for the token (a stale or double-spawned effect); the
    /// caller resumes the command with an error rather than spawning.
    Unknown,
}

#[derive(Default)]
struct Inner {
    next_token: u64,
    entries: HashMap<u64, Staged>,
    /// Paths with a write in flight — one writer per path (AL2-3), and the set
    /// [`drain_writes`] waits to empty on shutdown.
    writes_in_flight: HashSet<Utf8PathBuf>,
}

/// The staging map plus the drain condvar, stored in `app_data` and cloned
/// (cheaply, both fields are [`Arc`]) into each background job.
#[derive(Clone)]
pub(crate) struct IoStaging {
    inner: Arc<Mutex<Inner>>,
    /// Notified when [`Inner::writes_in_flight`] becomes empty.
    drained: Arc<Condvar>,
}

impl Default for IoStaging {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::default())),
            drained: Arc::new(Condvar::new()),
        }
    }
}

/// Install the staging map into `lua`, plus the `iota.io.__*` privates the
/// `list_dir` shim wraps (CS-4). The server calls this once at startup
/// (beside `ui::install` / `client_request::install`); without it the
/// `stage_*` primitives raise, since no dispatched save/open can stage. A
/// runtime without the `iota` global (bare embeddings) gets the staging map
/// only — the shim then soft-fails as `unavailable`.
pub fn install(lua: &Lua) -> mlua::Result<()> {
    lua.set_app_data(IoStaging::default());
    let Ok(iota) = lua.globals().get::<Table>("iota") else {
        return Ok(());
    };
    let io: Table = match iota.get::<Option<Table>>("io")? {
        Some(table) => table,
        None => {
            let table = lua.create_table()?;
            iota.set("io", &table)?;
            table
        }
    };
    io.set(
        "__stage_list",
        lua.create_function(|lua, path: String| stage_list(lua, Utf8PathBuf::from(path)))?,
    )?;
    // `iota.io.resolve(path)`: the absolute, lexically normalized form of a
    // path — what "is this file already open" compares (item 79). Purely
    // lexical: no filesystem access, symlinks untouched, so it never parks and
    // never turns a missing file into an error; a relative path joins the
    // server's working directory exactly as a read would resolve it.
    io.set(
        "resolve",
        lua.create_function(|_lua, path: String| Ok(resolve_path(&path).into_string()))?,
    )?;
    io.set(
        "__take_list",
        lua.create_function(|lua, token: u64| {
            let Some(entries) = consume_listed(lua, token) else {
                return Ok(Value::Nil);
            };
            let list = lua.create_table()?;
            for (i, entry) in entries.into_iter().enumerate() {
                let row = lua.create_table()?;
                row.set("name", entry.name)?;
                row.set("dir", entry.dir)?;
                list.set(i + 1, row)?;
            }
            Ok(Value::Table(list))
        })?,
    )?;
    Ok(())
}

fn not_installed() -> mlua::Error {
    mlua::Error::external("io staging not installed (call io_effects::install)")
}

/// Clone the staging handle for a job to carry across the thread boundary.
pub(crate) fn handle(lua: &Lua) -> mlua::Result<IoStaging> {
    match lua.app_data_ref::<IoStaging>() {
        Some(staging) => Ok((*staging).clone()),
        None => Err(not_installed()),
    }
}

/// Register a save: record the staged `content`, the buffer `version` at
/// snapshot time, what the write must find at `path`, and mark `path` in
/// flight. Returns the token, or `None` if a write to `path` is already
/// pending — one writer per path (AL2-3).
pub(crate) fn stage_write(
    lua: &Lua,
    buffer: BufferId,
    path: Utf8PathBuf,
    version: u64,
    content: PendingContent,
    expected: Expected,
) -> mlua::Result<Option<u64>> {
    let staging = lua.app_data_ref::<IoStaging>().ok_or_else(not_installed)?;
    let mut inner = staging.inner.lock();
    if inner.writes_in_flight.contains(&path) {
        return Ok(None);
    }
    let token = inner.next_token;
    inner.next_token += 1;
    inner.writes_in_flight.insert(path.clone());
    inner.entries.insert(
        token,
        Staged::Write {
            buffer,
            path,
            version,
            content: Some(content),
            expected,
            landed: None,
        },
    );
    Ok(Some(token))
}

/// The absolute, lexically normalized form of `path`: joined to the working
/// directory when relative, `.` dropped, `..` folded into its parent (a `..`
/// at the root stays at the root). No filesystem access.
pub(crate) fn resolve_path(path: &str) -> Utf8PathBuf {
    let given = Utf8PathBuf::from(path);
    let absolute = if given.is_absolute() {
        given
    } else {
        std::env::current_dir()
            .ok()
            .and_then(|cwd| Utf8PathBuf::from_path_buf(cwd).ok())
            .map(|cwd| cwd.join(&given))
            .unwrap_or(given)
    };
    let mut out = Utf8PathBuf::new();
    for component in absolute.components() {
        match component {
            camino::Utf8Component::CurDir => {}
            camino::Utf8Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_str()),
        }
    }
    out
}

/// Register intent to open `path`. The read runs later, off-thread.
pub(crate) fn stage_read(lua: &Lua, path: Utf8PathBuf) -> mlua::Result<u64> {
    let staging = lua.app_data_ref::<IoStaging>().ok_or_else(not_installed)?;
    let mut inner = staging.inner.lock();
    let token = inner.next_token;
    inner.next_token += 1;
    inner.entries.insert(token, Staged::PendingRead { path });
    Ok(token)
}

/// Register intent to list directory `path` (the CS-4 path source).
pub(crate) fn stage_list(lua: &Lua, path: Utf8PathBuf) -> mlua::Result<u64> {
    let staging = lua.app_data_ref::<IoStaging>().ok_or_else(not_installed)?;
    let mut inner = staging.inner.lock();
    let token = inner.next_token;
    inner.next_token += 1;
    inner.entries.insert(token, Staged::PendingList { path });
    Ok(token)
}

/// Resolve a yielded token into the job to spawn (AL2-1). A write's content is
/// *taken* (the entry stays for `commit_save`); a read yields its path.
pub(crate) fn begin_job(lua: &Lua, token: u64) -> IoJobStart {
    let Some(staging) = lua.app_data_ref::<IoStaging>() else {
        return IoJobStart::Unknown;
    };
    let mut inner = staging.inner.lock();
    match inner.entries.get_mut(&token) {
        Some(Staged::Write {
            path,
            content,
            expected,
            ..
        }) => match content.take() {
            Some(content) => IoJobStart::Write {
                path: path.clone(),
                content,
                expected: *expected,
            },
            // Content already taken: a token spawned twice. Defensive only.
            None => IoJobStart::Unknown,
        },
        Some(Staged::PendingRead { path }) => IoJobStart::Read { path: path.clone() },
        Some(Staged::PendingList { path }) => IoJobStart::List { path: path.clone() },
        Some(Staged::Loaded(_) | Staged::Listed(_)) | None => IoJobStart::Unknown,
    }
}

/// Consume a completed write on the resumed segment. `None` when the token
/// names no write entry (stale token, or already committed).
pub(crate) fn consume_write(lua: &Lua, token: u64) -> Option<StagedWrite> {
    let staging = lua.app_data_ref::<IoStaging>()?;
    let mut inner = staging.inner.lock();
    match inner.entries.remove(&token) {
        Some(Staged::Write {
            buffer,
            path,
            version,
            landed,
            ..
        }) => Some(StagedWrite {
            buffer,
            path,
            version,
            identity: landed,
        }),
        // Not a write — restore it so a mis-token never drops a pending read.
        Some(other) => {
            inner.entries.insert(token, other);
            None
        }
        None => None,
    }
}

/// Consume a loaded file on the resumed segment. `None` when the token names no
/// loaded entry (stale token, or the read failed).
pub(crate) fn consume_loaded(lua: &Lua, token: u64) -> Option<LoadedFile> {
    let staging = lua.app_data_ref::<IoStaging>()?;
    let mut inner = staging.inner.lock();
    match inner.entries.remove(&token) {
        Some(Staged::Loaded(loaded)) => Some(loaded),
        Some(other) => {
            inner.entries.insert(token, other);
            None
        }
        None => None,
    }
}

/// Consume a completed listing on the resumed segment. `None` when the token
/// names no listed entry (stale token, swept, or the listing failed).
pub(crate) fn consume_listed(lua: &Lua, token: u64) -> Option<Vec<DirEntryInfo>> {
    let staging = lua.app_data_ref::<IoStaging>()?;
    let mut inner = staging.inner.lock();
    match inner.entries.remove(&token) {
        Some(Staged::Listed(entries)) => Some(entries),
        Some(other) => {
            inner.entries.insert(token, other);
            None
        }
        None => None,
    }
}

/// Job side: stash a listing's result. If the placeholder is gone (a C-g
/// sweep cleared it, AL2-7), the result is dropped. Off-thread.
pub(crate) fn stash_listed(staging: &IoStaging, token: u64, entries: Vec<DirEntryInfo>) {
    let mut inner = staging.inner.lock();
    if matches!(inner.entries.get(&token), Some(Staged::PendingList { .. })) {
        inner.entries.insert(token, Staged::Listed(entries));
    }
}

/// Job side: record a write's completion — `landed` is the identity of the
/// written file, or `None` on error, when the entry is removed (no
/// `commit_save` will run). Either way the in-flight marker clears and, if
/// that empties the set, drainers are woken (AL2-5). Off-thread: takes an
/// owned handle, never `lua`.
pub(crate) fn finish_write(
    staging: &IoStaging,
    token: u64,
    path: &Utf8Path,
    landed: Option<FileIdentity>,
) {
    let drained = {
        let mut inner = staging.inner.lock();
        match landed {
            Some(identity) => {
                if let Some(Staged::Write { landed, .. }) = inner.entries.get_mut(&token) {
                    *landed = Some(identity);
                }
            }
            None => {
                inner.entries.remove(&token);
            }
        }
        inner.writes_in_flight.remove(path);
        inner.writes_in_flight.is_empty()
    };
    // Notify after releasing the lock: the state change that the waiter's
    // predicate observes already happened under the lock, so no wakeup is lost.
    if drained {
        staging.drained.notify_all();
    }
}

/// Job side: stash a read's decoded result. If the placeholder is gone (a C-g
/// sweep cleared it, AL2-7), the result is dropped. Off-thread.
pub(crate) fn stash_loaded(staging: &IoStaging, token: u64, loaded: LoadedFile) {
    let mut inner = staging.inner.lock();
    if matches!(inner.entries.get(&token), Some(Staged::PendingRead { .. })) {
        inner.entries.insert(token, Staged::Loaded(loaded));
    }
}

/// Job side: drop a token's entry (a failed read stages nothing). Off-thread.
pub(crate) fn drop_entry(staging: &IoStaging, token: u64) {
    staging.inner.lock().entries.remove(&token);
}

/// Job side: read `path`'s entries, sorted by name for a stable panel
/// order. Unreadable names are skipped; an unreadable file type reads as
/// not-a-directory rather than failing the listing.
pub(crate) async fn read_dir_entries(path: &Utf8Path) -> Result<Vec<DirEntryInfo>, String> {
    let mut reader = tokio::fs::read_dir(path.as_std_path())
        .await
        .map_err(|e| e.to_string())?;
    let mut entries = Vec::new();
    while let Some(entry) = reader.next_entry().await.map_err(|e| e.to_string())? {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let dir = entry
            .file_type()
            .await
            .map(|kind| kind.is_dir())
            .unwrap_or(false);
        entries.push(DirEntryInfo { name, dir });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

/// Number of writes currently in flight — for tests and shutdown accounting.
pub fn pending_writes(lua: &Lua) -> usize {
    match lua.app_data_ref::<IoStaging>() {
        Some(staging) => staging.inner.lock().writes_in_flight.len(),
        None => 0,
    }
}

/// Block until every in-flight write has landed, or `timeout` elapses (AL2-5).
/// `true` if drained, `false` on timeout. The serve loop calls this at every
/// return point so a `quit`/`shutdown` cannot silently drop a save that a
/// runtime shutdown would otherwise abort mid-rename. No [`IoStaging`] installed
/// (headless embeddings) drains trivially.
pub fn drain_writes(lua: &Lua, timeout: Duration) -> bool {
    let staging = match lua.app_data_ref::<IoStaging>() {
        Some(staging) => (*staging).clone(),
        None => return true,
    };
    let deadline = Instant::now() + timeout;
    let mut inner = staging.inner.lock();
    while !inner.writes_in_flight.is_empty() {
        if staging.drained.wait_until(&mut inner, deadline).timed_out() {
            return inner.writes_in_flight.is_empty();
        }
    }
    true
}

/// The C-g sweep's IO leg (`docs/async-loop.org` §9, CG1-5): drop every staged
/// read and stash, and evict any [`Staged::Write`] whose path is no longer in
/// flight — its write landed but the committing command is gone, so the
/// metadata would otherwise leak (the §8.4 orphan). A write still in flight is
/// untouchable by design: its payload already moved into the running job,
/// which completes and clears its own marker regardless (AL2-5), so a shutdown
/// [`drain_writes`] still accounts for it; the entry it leaves behind is one
/// bounded orphan for the next sweep.
pub fn clear(lua: &Lua) {
    if let Some(staging) = lua.app_data_ref::<IoStaging>() {
        let mut inner = staging.inner.lock();
        let Inner {
            entries,
            writes_in_flight,
            ..
        } = &mut *inner;
        entries.retain(
            |_, staged| matches!(staged, Staged::Write { path, .. } if writes_in_flight.contains(path)),
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn lua_with_staging() -> Lua {
        let lua = Lua::new();
        install(&lua).unwrap();
        lua
    }

    fn some_identity() -> FileIdentity {
        let dir = tempfile::tempdir().unwrap();
        FileIdentity::from_metadata(&fs_err::metadata(dir.path()).unwrap())
    }

    #[test]
    fn a_landed_write_hands_its_identity_to_the_commit() {
        // F1-1: the job records what it wrote on the entry, and the resumed
        // `commit_save` reads it back off the consumed write.
        let lua = lua_with_staging();
        let token = stage_write(
            &lua,
            BufferId::default(),
            Utf8PathBuf::from("/w"),
            0,
            PendingContent::Bytes(vec![1]),
            Expected::NoFile,
        )
        .unwrap()
        .unwrap();
        let IoJobStart::Write { expected, .. } = begin_job(&lua, token) else {
            panic!("expected a write job");
        };
        assert_eq!(expected, Expected::NoFile, "the job sees what to expect");
        let landed = some_identity();

        finish_write(
            &handle(&lua).unwrap(),
            token,
            Utf8Path::new("/w"),
            Some(landed),
        );

        let staged = consume_write(&lua, token).unwrap();
        assert_eq!(staged.identity, Some(landed));
    }

    #[test]
    fn drain_returns_immediately_when_idle() {
        let lua = lua_with_staging();
        assert!(drain_writes(&lua, Duration::from_secs(5)));
    }

    #[test]
    fn drain_of_uninstalled_lua_is_trivially_true() {
        let lua = Lua::new();
        assert!(drain_writes(&lua, Duration::from_millis(1)));
    }

    #[test]
    fn drain_times_out_when_a_write_never_clears() {
        let lua = lua_with_staging();
        handle(&lua)
            .unwrap()
            .inner
            .lock()
            .writes_in_flight
            .insert(Utf8PathBuf::from("/stuck"));
        // The condvar wait itself does the timed sleep; no runtime blocking.
        assert!(!drain_writes(&lua, Duration::from_millis(20)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_waits_for_a_straggler_then_returns_true() {
        let lua = lua_with_staging();
        let staging = handle(&lua).unwrap();
        staging
            .inner
            .lock()
            .writes_in_flight
            .insert(Utf8PathBuf::from("/pending"));

        // Clear the marker from another worker after a real delay, so `drain`
        // must actually park on the condvar and be woken.
        let background = staging.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            finish_write(
                &background,
                0,
                Utf8Path::new("/pending"),
                Some(some_identity()),
            );
        });

        // `drain_writes` blocks this worker; the spawned task runs on the other.
        assert!(drain_writes(&lua, Duration::from_secs(2)));
        assert_eq!(pending_writes(&lua), 0);
    }

    #[tokio::test]
    async fn list_staging_round_trips_directory_entries() {
        let lua = lua_with_staging();
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        fs_err::write(root.join("beta.txt").as_std_path(), "").unwrap();
        fs_err::write(root.join("alpha.txt").as_std_path(), "").unwrap();
        fs_err::create_dir(root.join("subdir").as_std_path()).unwrap();

        let token = stage_list(&lua, root.clone()).unwrap();
        let IoJobStart::List { path } = begin_job(&lua, token) else {
            panic!("expected a list job");
        };
        let entries = read_dir_entries(&path).await.unwrap();
        stash_listed(&handle(&lua).unwrap(), token, entries);

        let listed = consume_listed(&lua, token).unwrap();
        let names: Vec<(&str, bool)> = listed
            .iter()
            .map(|entry| (entry.name.as_str(), entry.dir))
            .collect();
        // Sorted by name, directories flagged.
        assert_eq!(
            names,
            [("alpha.txt", false), ("beta.txt", false), ("subdir", true)]
        );
        // Consumed once: a second take finds nothing.
        assert!(consume_listed(&lua, token).is_none());
    }

    #[test]
    fn clear_sweeps_a_pending_list() {
        // The C-g sweep (AL2-7): a swept placeholder drops the eventual
        // stash, and the consume on a resumed-then-cancelled path is None.
        let lua = lua_with_staging();
        let token = stage_list(&lua, Utf8PathBuf::from("/d")).unwrap();
        clear(&lua);
        stash_listed(
            &handle(&lua).unwrap(),
            token,
            vec![DirEntryInfo {
                name: "late".to_owned(),
                dir: false,
            }],
        );
        assert!(consume_listed(&lua, token).is_none());
    }

    #[test]
    fn clear_sweeps_pending_reads_but_keeps_in_flight_writes() {
        let lua = lua_with_staging();
        let read_token = stage_read(&lua, Utf8PathBuf::from("/r")).unwrap();
        let write_token = stage_write(
            &lua,
            BufferId::default(),
            Utf8PathBuf::from("/w"),
            0,
            PendingContent::Bytes(vec![1, 2, 3]),
            Expected::Any,
        )
        .unwrap()
        .unwrap();

        clear(&lua);

        // The read is swept; the write and its in-flight marker survive so a
        // shutdown drain still waits for it.
        assert!(consume_loaded(&lua, read_token).is_none());
        assert_eq!(pending_writes(&lua), 1);
        assert!(consume_write(&lua, write_token).is_some());
    }

    #[test]
    fn clear_evicts_a_landed_but_uncommitted_write() {
        // §9 CG1-5: the write landed (its in-flight marker cleared) but the
        // committing command was cancelled — the leftover metadata is the §8.4
        // orphan and must go, or every cancelled save leaks an entry forever.
        let lua = lua_with_staging();
        let token = stage_write(
            &lua,
            BufferId::default(),
            Utf8PathBuf::from("/w"),
            0,
            PendingContent::Bytes(vec![1]),
            Expected::Any,
        )
        .unwrap()
        .unwrap();
        finish_write(
            &handle(&lua).unwrap(),
            token,
            Utf8Path::new("/w"),
            Some(some_identity()),
        );

        clear(&lua);

        assert!(
            consume_write(&lua, token).is_none(),
            "landed-but-uncommitted write metadata must be evicted"
        );
    }

    #[test]
    fn second_write_to_the_same_path_is_refused() {
        let lua = lua_with_staging();
        let first = stage_write(
            &lua,
            BufferId::default(),
            Utf8PathBuf::from("/w"),
            0,
            PendingContent::Bytes(vec![]),
            Expected::Any,
        )
        .unwrap();
        assert!(first.is_some());
        let second = stage_write(
            &lua,
            BufferId::default(),
            Utf8PathBuf::from("/w"),
            0,
            PendingContent::Bytes(vec![]),
            Expected::Any,
        )
        .unwrap();
        assert!(second.is_none(), "one writer per path");

        // After the first write completes, the path is free to stage again.
        let staging = handle(&lua).unwrap();
        finish_write(
            &staging,
            first.unwrap(),
            Utf8Path::new("/w"),
            Some(some_identity()),
        );
        let third = stage_write(
            &lua,
            BufferId::default(),
            Utf8PathBuf::from("/w"),
            0,
            PendingContent::Bytes(vec![]),
            Expected::Any,
        )
        .unwrap();
        assert!(third.is_some(), "path reusable once the write lands");
    }

    #[test]
    fn begin_job_returns_pre_encoded_bytes_unchanged() {
        // A caller with no buffer-shaped source to snapshot stages already-
        // encoded bytes directly; the job must see them back untouched rather
        // than requiring every staged write to be a snapshot.
        let lua = lua_with_staging();
        let token = stage_write(
            &lua,
            BufferId::default(),
            Utf8PathBuf::from("/w"),
            0,
            PendingContent::Bytes(vec![1, 2, 3]),
            Expected::Any,
        )
        .unwrap()
        .unwrap();

        let IoJobStart::Write { content, .. } = begin_job(&lua, token) else {
            panic!("expected a write job");
        };
        let PendingContent::Bytes(bytes) = content else {
            panic!("expected the Bytes variant to pass through unencoded");
        };
        assert_eq!(bytes, vec![1, 2, 3]);
    }
}
