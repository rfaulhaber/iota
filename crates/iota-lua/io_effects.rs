//! File-IO effects for the dispatcher's yield vocabulary
//! (`docs/async-loop.org`).
//!
//! A save or open is *staged* here so Lua only ever sees an opaque token, never
//! the bytes: a save's content — ordinarily a rope snapshot, encoded by the job
//! rather than the caller — moves *into* the background job at spawn, and an
//! open's decoded text is stashed *back* by the job for an apply primitive to
//! consume on the main thread. The resumption channel carries control only:
//! payloads cross the thread boundary once, inside Rust.
//!
//! The map lives in the Lua VM's `app_data` as [`IoStaging`]; its inner state is
//! behind an [`Arc`]`<`[`Mutex`]`>` so a spawned job can update it off-thread
//! through a cheap clone. A [`Condvar`] lets [`drain_writes`] block a shutting-
//! down serve loop until every in-flight atomic write has landed.
//!
//! Concurrency contract: the staging map is *read and mutated on the main
//! thread* by the staging/consume primitives, and *mutated off-thread* only by
//! the job-side helpers ([`finish_write`], [`finish_put`], [`stash_loaded`],
//! [`stash_listed`], [`stash_text`], [`stash_journals`], [`stash_journal`],
//! [`drop_entry`], [`release_path`]). Only writes are tracked for in-flight
//! draining; reads are droppable on shutdown.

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

use crate::journal::{JournalQuery, JournalRow, RecoveredJournal};

/// A save's not-yet-written content, staged at `stage_save` time.
///
/// `Snapshot` is the common case: the interactive segment takes a cheap rope
/// clone rather than paying for `buffer.text()` + `encode` on the keystroke
/// path, and the job materializes and encodes it off-thread, right before
/// `write_atomic`. `Bytes` serves a caller that already holds encoded content.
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
        /// Whether the commit binds the buffer to `path`.
        binding: Binding,
        version: u64,
        content: Option<PendingContent>,
        /// What the write must find at `path` (docs/async-loop.org).
        expected: Expected,
        /// The identity of the file the write landed, for `commit_save` to
        /// record; `None` until the job finishes.
        landed: Option<FileIdentity>,
        /// The command that would commit it was canceled while the job ran.
        swept: bool,
    },
    /// An open whose read has not completed: the job reads `path`, then replaces
    /// this with [`Staged::Loaded`].
    PendingRead { path: Utf8PathBuf },
    /// A completed open, ready for `apply_load` to install on the main thread.
    Loaded(LoadedFile),
    /// A directory listing that has not completed: the job reads `path`, then
    /// replaces this with [`Staged::Listed`] (the completion path source).
    PendingList { path: Utf8PathBuf },
    /// A completed listing, ready for `__take_list` on the main thread.
    Listed(Vec<DirEntryInfo>),
    /// A whole-file text read for `iota.fs.read` that has not completed; the
    /// job replaces this with [`Staged::Text`].
    PendingText { path: Utf8PathBuf },
    /// A completed text read, ready for `__take_text` on the main thread.
    Text(String),
    /// A whole-file write for `iota.fs.write`: `bytes` is `Some` until the job
    /// takes it at spawn. Unlike [`Staged::Write`] no commit step follows, so
    /// the job removes the entry itself when it lands.
    Put {
        path: Utf8PathBuf,
        bytes: Option<Vec<u8>>,
        /// Rename a file already at `path` to a `.bak` name first.
        backup: bool,
    },
    /// A file removal for `iota.fs.remove` that has not completed.
    PendingRemove { path: Utf8PathBuf },
    /// A listing of the foreign crash-recovery journals that has not
    /// completed; the job replaces this with [`Staged::Journals`].
    PendingJournals(JournalQuery),
    /// A completed journal listing, ready for `iota.recovery.__take_list`.
    Journals(Vec<JournalRow>),
    /// A journal read for a recovery that has not completed; the job
    /// replaces this with [`Staged::Journal`].
    PendingJournal {
        file: Utf8PathBuf,
        path: Option<Utf8PathBuf>,
    },
    /// A completed journal read: `__matches` compares it without consuming
    /// it, `__apply` consumes it.
    Journal(Box<RecoveredJournal>),
}

/// What the staging map knows of a write to a path, for the file watcher to
/// tell the editor's own save from an outside change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingWrite {
    /// The write has not finished; whatever is on disk may be mid-replace.
    InFlight,
    /// The write landed this file but `commit_save` has not run yet. The
    /// in-flight marker is already clear, and the buffer does not know the
    /// identity until the resumed segment records it.
    Landed(FileIdentity),
}

/// The most `iota.fs.read` will hand Lua. The primitive exists for the
/// editor's own state files, kilobytes each; a larger read is an error, not a
/// truncation, so a misuse surfaces instead of silently losing a tail.
pub(crate) const TEXT_READ_CAP: u64 = 4 * 1024 * 1024;

/// One directory entry as the path source consumes it: the bare name and
/// whether it is itself a directory (labels get a trailing `/`).
pub(crate) struct DirEntryInfo {
    pub name: String,
    pub dir: bool,
}

/// The decoded result of an open, staged back by the read job.
pub(crate) struct LoadedFile {
    pub path: Utf8PathBuf,
    pub text: String,
    pub encoding: Encoding,
    pub lossy: bool,
    /// The file as the read found it; `None` for a new file.
    pub identity: Option<FileIdentity>,
    /// The file did not exist; the buffer binds to `path` empty so the first
    /// save creates it.
    pub new_file: bool,
}

/// How a save's target relates to its buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Binding {
    /// The buffer's own file.
    Own,
    /// A save-as: the buffer, bound to `from` at the stage, takes the new
    /// path only once the write has landed and is committed. Until then a
    /// refusal, a failure or a cancel has nothing to undo.
    Adopt { from: Option<Utf8PathBuf> },
}

/// A save to stage ([`stage_save`]).
pub(crate) struct SaveRequest {
    pub buffer: BufferId,
    pub path: Utf8PathBuf,
    pub binding: Binding,
    /// The buffer's version at the snapshot in `content`.
    pub version: u64,
    pub content: PendingContent,
    pub expected: Expected,
}

/// What `commit_save` needs off the consumed [`Staged::Write`] entry.
pub(crate) struct StagedWrite {
    pub buffer: BufferId,
    pub path: Utf8PathBuf,
    pub binding: Binding,
    pub version: u64,
    /// What the write landed, to record on the buffer.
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
    /// List `path`'s entries, staging the result back.
    List { path: Utf8PathBuf },
    /// Read `path` whole as UTF-8 text, staging it back.
    Text { path: Utf8PathBuf },
    /// Write `bytes` to `path` atomically, creating parents; `bytes` was taken
    /// from the entry.
    Put {
        path: Utf8PathBuf,
        bytes: Vec<u8>,
        backup: bool,
    },
    /// Remove the file at `path`.
    Remove { path: Utf8PathBuf },
    /// List the foreign journals `query` describes, staging the rows back.
    Journals { query: JournalQuery },
    /// Read the journal `file` whole and look at the file `path` as it is
    /// now, staging both back.
    Journal {
        file: Utf8PathBuf,
        path: Option<Utf8PathBuf>,
    },
    /// No live entry for the token (a stale or double-spawned effect); the
    /// caller resumes the command with an error rather than spawning.
    Unknown,
}

#[derive(Default)]
struct Inner {
    next_token: u64,
    entries: HashMap<u64, Staged>,
    /// Paths with a write in flight — one writer per path, and the set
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
/// `list_dir` shim wraps. The server calls this once at startup (beside
/// `ui::install` / `client_request::install`); without it the `stage_*`
/// primitives raise, since no dispatched save/open can stage. A runtime
/// without the `iota` global (bare embeddings) gets the staging map only —
/// the shim then soft-fails as `unavailable`.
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
    // `iota.io.resolve(path)`: the absolute, normalized form of a path, which
    // the "is this file already open" check compares. It never parks and never
    // turns a missing file into an error; a relative path joins the server's
    // working directory exactly as a read would resolve it. Symlinks are left
    // as written, except one that a `..` follows (`resolve_path`).
    io.set(
        "resolve",
        lua.create_function(|_lua, path: String| Ok(resolve_path(&path).into_string()))?,
    )?;
    // `iota.io.canonical(path)`: the filesystem's own spelling — symlinks
    // followed, the Windows verbatim prefix dropped — or nil when the path
    // does not exist or is not UTF-8. One synchronous `realpath`: it is used
    // to key a session file per workspace root (docs/workspaces_sessions.org)
    // and is not run per keystroke.
    io.set(
        "canonical",
        lua.create_function(|_lua, path: String| Ok(canonical_path(&path)))?,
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
    // `iota.io.__discard(token)`: drop a staged read the caller decided not to
    // apply (a reload that found its buffer closed or edited meanwhile).
    io.set(
        "__discard",
        lua.create_function(|lua, token: u64| {
            discard(lua, token);
            Ok(())
        })?,
    )?;
    // The `iota.fs.*` privates: whole-file text read, atomic write and removal
    // for the editor's own state files, staged like every other io effect so
    // the same spawn arm, sweep and shutdown drain cover them.
    let fs: Table = match iota.get::<Option<Table>>("fs")? {
        Some(table) => table,
        None => {
            let table = lua.create_table()?;
            iota.set("fs", &table)?;
            table
        }
    };
    fs.set(
        "__stage_text",
        lua.create_function(|lua, path: String| stage_text(lua, resolve_path(&path)))?,
    )?;
    fs.set(
        "__stage_put",
        lua.create_function(
            |lua, (path, text, backup): (String, mlua::String, Option<bool>)| {
                stage_put(
                    lua,
                    resolve_path(&path),
                    text.as_bytes().to_vec(),
                    backup.unwrap_or(false),
                )
            },
        )?,
    )?;
    fs.set(
        "__stage_remove",
        lua.create_function(|lua, path: String| stage_remove(lua, resolve_path(&path)))?,
    )?;
    fs.set(
        "__take_text",
        lua.create_function(|lua, token: u64| match consume_text(lua, token) {
            Some(text) => Ok(Value::String(lua.create_string(text)?)),
            None => Ok(Value::Nil),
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

/// The state of a staged write to `path`, if any. `path` is compared as
/// stored — the spelling [`stage_save`] was given, which for a plain save is
/// the buffer's own `file_path()`. A save-as is named by its target, so the
/// buffer it comes from, still watching its old file, does not match. A write
/// still running outranks a landed one, since it may
/// yet replace the file again.
pub(crate) fn pending_write(lua: &Lua, path: &Utf8Path) -> Option<PendingWrite> {
    let staging = lua.app_data_ref::<IoStaging>()?;
    let inner = staging.inner.lock();
    let mut landed = None;
    for staged in inner.entries.values() {
        match staged {
            Staged::Write {
                path: staged_path,
                landed: Some(identity),
                ..
            } if staged_path == path => landed = Some(*identity),
            Staged::Write {
                path: staged_path, ..
            }
            | Staged::Put {
                path: staged_path, ..
            } if staged_path == path && inner.writes_in_flight.contains(path) => {
                return Some(PendingWrite::InFlight);
            }
            _ => {}
        }
    }
    landed.map(PendingWrite::Landed)
}

/// [`stage_save`] of a buffer to its own file, for tests.
#[cfg(test)]
pub(crate) fn stage_write(
    lua: &Lua,
    buffer: BufferId,
    path: Utf8PathBuf,
    version: u64,
    content: PendingContent,
    expected: Expected,
) -> mlua::Result<Option<u64>> {
    stage_save(
        lua,
        SaveRequest {
            buffer,
            path,
            binding: Binding::Own,
            version,
            content,
            expected,
        },
    )
}

/// Register a save and mark its path in flight. Returns the token, or `None`
/// if a write to the path is already pending — one writer per path.
pub(crate) fn stage_save(lua: &Lua, request: SaveRequest) -> mlua::Result<Option<u64>> {
    let SaveRequest {
        buffer,
        path,
        binding,
        version,
        content,
        expected,
    } = request;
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
            binding,
            version,
            content: Some(content),
            expected,
            landed: None,
            swept: false,
        },
    );
    Ok(Some(token))
}

/// The absolute, normalized form of `path`: joined to the working directory
/// when relative, `.` dropped, `..` folded into its parent (a `..` at the root
/// stays at the root). The only filesystem lookup checks whether the component
/// before a `..` is a symlink, since the kernel takes the parent of the
/// directory it points to and folding it as text would name another file. A
/// path with no `..` touches no filesystem.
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
                if let Some(target) = followed_link(&out) {
                    out = target;
                }
                out.pop();
            }
            other => out.push(other.as_str()),
        }
    }
    out
}

/// The directory the symlink at `path` leads to; `None` for anything else, a
/// link that leads nowhere included.
#[cfg(unix)]
fn followed_link(path: &Utf8Path) -> Option<Utf8PathBuf> {
    let link = fs_err::symlink_metadata(path.as_std_path()).ok()?;
    if !link.file_type().is_symlink() {
        return None;
    }
    let target = fs_err::canonicalize(path.as_std_path()).ok()?;
    Utf8PathBuf::from_path_buf(target).ok()
}

/// Win32 folds `..` as text before it opens anything.
#[cfg(not(unix))]
fn followed_link(_path: &Utf8Path) -> Option<Utf8PathBuf> {
    None
}

/// Whether two resolved paths are one directory entry: the same name in the
/// same directory, whichever symlinks lead there. The entry itself is not
/// followed and need not exist.
pub(crate) fn same_entry(a: &Utf8Path, b: &Utf8Path) -> bool {
    if a.file_name().is_none() || a.file_name() != b.file_name() {
        return false;
    }
    let directory = |path: &Utf8Path| fs_err::canonicalize(path.parent()?.as_std_path()).ok();
    match (directory(a), directory(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// The filesystem's spelling of `path`: resolved, then every
/// symlink followed. `None` when the path does not exist or is not UTF-8.
/// Windows reports a `\\?\` verbatim path, which Win32 never normalizes and
/// which nothing else in the tree uses, so the prefix comes off (the
/// `iota-lsp` URI code's rule).
pub(crate) fn canonical_path(path: &str) -> Option<String> {
    let canonical = fs_err::canonicalize(resolve_path(path).as_std_path()).ok()?;
    let text = Utf8PathBuf::from_path_buf(canonical).ok()?.into_string();
    Some(strip_verbatim(text))
}

fn strip_verbatim(text: String) -> String {
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return rest.to_owned();
    }
    text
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

/// Register intent to list directory `path` (the completion path source).
pub(crate) fn stage_list(lua: &Lua, path: Utf8PathBuf) -> mlua::Result<u64> {
    let staging = lua.app_data_ref::<IoStaging>().ok_or_else(not_installed)?;
    let mut inner = staging.inner.lock();
    let token = inner.next_token;
    inner.next_token += 1;
    inner.entries.insert(token, Staged::PendingList { path });
    Ok(token)
}

/// Register intent to read `path` whole as text.
pub(crate) fn stage_text(lua: &Lua, path: Utf8PathBuf) -> mlua::Result<u64> {
    let staging = lua.app_data_ref::<IoStaging>().ok_or_else(not_installed)?;
    let mut inner = staging.inner.lock();
    let token = inner.next_token;
    inner.next_token += 1;
    inner.entries.insert(token, Staged::PendingText { path });
    Ok(token)
}

/// Register a whole-file write. Shares the one-writer-per-path rule and the
/// in-flight set with buffer saves: `None` when a write to `path` is already
/// pending, whichever kind it is. With `backup`, a file already there is set
/// aside under a `.bak` name rather than replaced.
pub(crate) fn stage_put(
    lua: &Lua,
    path: Utf8PathBuf,
    bytes: Vec<u8>,
    backup: bool,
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
        Staged::Put {
            path,
            bytes: Some(bytes),
            backup,
        },
    );
    Ok(Some(token))
}

/// Register a file removal. `None` while a write to `path` is in flight: a
/// remove that ran before that write's rename would leave the file it meant
/// to delete.
pub(crate) fn stage_remove(lua: &Lua, path: Utf8PathBuf) -> mlua::Result<Option<u64>> {
    let staging = lua.app_data_ref::<IoStaging>().ok_or_else(not_installed)?;
    let mut inner = staging.inner.lock();
    if inner.writes_in_flight.contains(&path) {
        return Ok(None);
    }
    let token = inner.next_token;
    inner.next_token += 1;
    inner.entries.insert(token, Staged::PendingRemove { path });
    Ok(Some(token))
}

/// Register intent to list the foreign crash-recovery journals.
pub(crate) fn stage_journals(lua: &Lua, query: JournalQuery) -> mlua::Result<u64> {
    let staging = lua.app_data_ref::<IoStaging>().ok_or_else(not_installed)?;
    let mut inner = staging.inner.lock();
    let token = inner.next_token;
    inner.next_token += 1;
    inner.entries.insert(token, Staged::PendingJournals(query));
    Ok(token)
}

/// Register intent to read the journal `file` for a recovery of `path`.
pub(crate) fn stage_journal(
    lua: &Lua,
    file: Utf8PathBuf,
    path: Option<Utf8PathBuf>,
) -> mlua::Result<u64> {
    let staging = lua.app_data_ref::<IoStaging>().ok_or_else(not_installed)?;
    let mut inner = staging.inner.lock();
    let token = inner.next_token;
    inner.next_token += 1;
    inner
        .entries
        .insert(token, Staged::PendingJournal { file, path });
    Ok(token)
}

/// Claim `path` for a write or removal that no staged entry describes: the
/// crash-recovery journal's own jobs, which run outside any command. The
/// claim joins the one-writer-per-path set, so a save, an `iota.fs` job or
/// another journal job on the same file waits its turn and the shutdown drain
/// waits for it. `false` when a write to `path` is already in flight. The C-g
/// sweep never touches a claim: only [`release_path`], from the job, clears
/// it.
pub(crate) fn claim_path(staging: &IoStaging, path: &Utf8Path) -> bool {
    let mut inner = staging.inner.lock();
    if inner.writes_in_flight.contains(path) {
        return false;
    }
    inner.writes_in_flight.insert(path.to_owned());
    true
}

/// Job side: release a [`claim_path`] claim, waking drainers if that empties
/// the in-flight set. Off-thread.
pub(crate) fn release_path(staging: &IoStaging, path: &Utf8Path) {
    let drained = {
        let mut inner = staging.inner.lock();
        inner.writes_in_flight.remove(path);
        inner.writes_in_flight.is_empty()
    };
    if drained {
        staging.drained.notify_all();
    }
}

/// Resolve a yielded token into the job to spawn. A write's or put's payload
/// is *taken* (a write's entry stays for `commit_save`; a put's goes when it
/// lands); a read, listing, text read, removal or journal read yields what its
/// job needs.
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
        Some(Staged::PendingText { path }) => IoJobStart::Text { path: path.clone() },
        Some(Staged::Put {
            path,
            bytes,
            backup,
        }) => match bytes.take() {
            Some(bytes) => IoJobStart::Put {
                path: path.clone(),
                bytes,
                backup: *backup,
            },
            None => IoJobStart::Unknown,
        },
        Some(Staged::PendingRemove { path }) => IoJobStart::Remove { path: path.clone() },
        Some(Staged::PendingJournals(query)) => IoJobStart::Journals {
            query: query.clone(),
        },
        Some(Staged::PendingJournal { file, path }) => IoJobStart::Journal {
            file: file.clone(),
            path: path.clone(),
        },
        Some(
            Staged::Loaded(_)
            | Staged::Listed(_)
            | Staged::Text(_)
            | Staged::Journals(_)
            | Staged::Journal(_),
        )
        | None => IoJobStart::Unknown,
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
            binding,
            version,
            landed,
            ..
        }) => Some(StagedWrite {
            buffer,
            path,
            binding,
            version,
            identity: landed,
        }),
        // Not a write: restore it, so a token of the wrong kind never drops a
        // pending read.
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

/// Drop a read-side entry (a read, listing, text read, journal listing or
/// journal read, pending or completed) that its owner decided not to apply.
/// Writes, puts and removals are never dropped here: their jobs and commits
/// own them. A token with no entry, or a job still running, is fine: the
/// job's stash finds no placeholder and discards its result.
pub(crate) fn discard(lua: &Lua, token: u64) {
    let Some(staging) = lua.app_data_ref::<IoStaging>() else {
        return;
    };
    let mut inner = staging.inner.lock();
    if matches!(
        inner.entries.get(&token),
        Some(
            Staged::PendingRead { .. }
                | Staged::Loaded(_)
                | Staged::PendingList { .. }
                | Staged::Listed(_)
                | Staged::PendingText { .. }
                | Staged::Text(_)
                | Staged::PendingJournals(_)
                | Staged::Journals(_)
                | Staged::PendingJournal { .. }
                | Staged::Journal(_)
        )
    ) {
        inner.entries.remove(&token);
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
/// sweep cleared it), the result is dropped. Off-thread.
pub(crate) fn stash_listed(staging: &IoStaging, token: u64, entries: Vec<DirEntryInfo>) {
    let mut inner = staging.inner.lock();
    if matches!(inner.entries.get(&token), Some(Staged::PendingList { .. })) {
        inner.entries.insert(token, Staged::Listed(entries));
    }
}

/// Consume a completed text read on the resumed segment. `None` when the
/// token names no text entry (stale token, swept, or the read failed).
pub(crate) fn consume_text(lua: &Lua, token: u64) -> Option<String> {
    let staging = lua.app_data_ref::<IoStaging>()?;
    let mut inner = staging.inner.lock();
    match inner.entries.remove(&token) {
        Some(Staged::Text(text)) => Some(text),
        Some(other) => {
            inner.entries.insert(token, other);
            None
        }
        None => None,
    }
}

/// Job side: stash a text read's result, dropped if the placeholder was
/// swept. Off-thread.
pub(crate) fn stash_text(staging: &IoStaging, token: u64, text: String) {
    let mut inner = staging.inner.lock();
    if matches!(inner.entries.get(&token), Some(Staged::PendingText { .. })) {
        inner.entries.insert(token, Staged::Text(text));
    }
}

/// Consume a completed journal listing on the resumed segment. `None` when
/// the token names no listing (stale token, swept, or the listing failed).
pub(crate) fn consume_journals(lua: &Lua, token: u64) -> Option<Vec<JournalRow>> {
    let staging = lua.app_data_ref::<IoStaging>()?;
    let mut inner = staging.inner.lock();
    match inner.entries.remove(&token) {
        Some(Staged::Journals(rows)) => Some(rows),
        Some(other) => {
            inner.entries.insert(token, other);
            None
        }
        None => None,
    }
}

/// Job side: stash a journal listing, dropped if the placeholder was swept.
/// Off-thread.
pub(crate) fn stash_journals(staging: &IoStaging, token: u64, rows: Vec<JournalRow>) {
    let mut inner = staging.inner.lock();
    if matches!(inner.entries.get(&token), Some(Staged::PendingJournals(_))) {
        inner.entries.insert(token, Staged::Journals(rows));
    }
}

/// Look at a completed journal read without consuming it. `None` when the
/// token names no journal read.
pub(crate) fn with_journal<T>(
    lua: &Lua,
    token: u64,
    f: impl FnOnce(&RecoveredJournal) -> T,
) -> Option<T> {
    let staging = lua.app_data_ref::<IoStaging>()?;
    let inner = staging.inner.lock();
    match inner.entries.get(&token) {
        Some(Staged::Journal(recovered)) => Some(f(recovered)),
        _ => None,
    }
}

/// Consume a completed journal read. `None` when the token names none
/// (stale token, swept, discarded, or the read failed).
pub(crate) fn consume_journal(lua: &Lua, token: u64) -> Option<RecoveredJournal> {
    let staging = lua.app_data_ref::<IoStaging>()?;
    let mut inner = staging.inner.lock();
    match inner.entries.remove(&token) {
        Some(Staged::Journal(recovered)) => Some(*recovered),
        Some(other) => {
            inner.entries.insert(token, other);
            None
        }
        None => None,
    }
}

/// Job side: stash a journal read, dropped if the placeholder was swept.
/// Off-thread.
pub(crate) fn stash_journal(staging: &IoStaging, token: u64, recovered: RecoveredJournal) {
    let mut inner = staging.inner.lock();
    if matches!(
        inner.entries.get(&token),
        Some(Staged::PendingJournal { .. })
    ) {
        inner
            .entries
            .insert(token, Staged::Journal(Box::new(recovered)));
    }
}

/// Job side: a whole-file write finished, landed or not. The entry goes (no
/// commit reads it) and the in-flight marker clears, waking drainers if that
/// empties the set. Off-thread.
pub(crate) fn finish_put(staging: &IoStaging, token: u64, path: &Utf8Path) {
    let drained = {
        let mut inner = staging.inner.lock();
        inner.entries.remove(&token);
        inner.writes_in_flight.remove(path);
        inner.writes_in_flight.is_empty()
    };
    if drained {
        staging.drained.notify_all();
    }
}

/// Why a text read failed: a missing file is the one case a caller
/// distinguishes (having no session yet is not an error); the rest is a
/// message.
#[derive(Debug)]
pub(crate) struct ReadTextError {
    pub not_found: bool,
    pub message: String,
}

/// Job side: read `path` whole as UTF-8. Only a regular file is read — a
/// FIFO or a device would block or never end — and the read itself stops at
/// [`TEXT_READ_CAP`], so a file that grows under the read is refused too.
pub(crate) async fn read_text(path: &Utf8Path) -> Result<String, ReadTextError> {
    let failure = |message: String| ReadTextError {
        not_found: false,
        message,
    };
    let metadata = fs_err::tokio::metadata(path.as_std_path())
        .await
        .map_err(|e| ReadTextError {
            not_found: e.kind() == std::io::ErrorKind::NotFound,
            message: e.to_string(),
        })?;
    if !metadata.is_file() {
        return Err(failure(format!("{path} is not a regular file")));
    }
    if metadata.len() > TEXT_READ_CAP {
        return Err(failure(format!(
            "{path} is {} bytes, over the {TEXT_READ_CAP}-byte read cap",
            metadata.len()
        )));
    }
    let owned = path.to_owned();
    let bytes = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
        use std::io::Read;
        let file = fs_err::File::open(owned.as_std_path())?;
        let mut bytes = Vec::new();
        file.take(TEXT_READ_CAP + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    })
    .await
    .map_err(|e| failure(e.to_string()))?
    .map_err(|e| failure(e.to_string()))?;
    if bytes.len() as u64 > TEXT_READ_CAP {
        return Err(failure(format!(
            "{path} grew past the {TEXT_READ_CAP}-byte read cap"
        )));
    }
    String::from_utf8(bytes).map_err(|_| failure(format!("{path} is not UTF-8")))
}

/// Job side: write `bytes` to `path` atomically, creating the parent
/// directories first. A state file is the user's own history and text, so
/// on Unix the directories are made `0o700` (the XDG rule for a state home)
/// and the file is `0o600` from its temp file on, so it never has wider
/// permissions.
/// With `backup`, a file already there moves to a `.bak` name first; if it
/// cannot, nothing is written.
pub(crate) async fn put_bytes(path: &Utf8Path, bytes: Vec<u8>, backup: bool) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_str().is_empty()) {
        let parent = parent.to_owned();
        tokio::task::spawn_blocking(move || iota_core::io::create_private_dirs(&parent))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
    }
    if backup {
        iota_core::io::set_aside(path)
            .await
            .map_err(|e| e.to_string())?;
    }
    iota_core::io::write_atomic_private(path, bytes)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Job side: remove `path`. A file that is already gone counts as removed —
/// cleanup is idempotent.
pub(crate) async fn remove_path(path: &Utf8Path) -> Result<(), String> {
    match fs_err::tokio::remove_file(path.as_std_path()).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

/// Job side: record a write's completion — `landed` is the identity of the
/// written file, or `None` on error, when the entry is removed (no
/// `commit_save` will run). Either way the in-flight marker clears and, if
/// that empties the set, drainers are woken. Off-thread: takes an owned handle,
/// never `lua`.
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
/// sweep cleared it), the result is dropped. Off-thread.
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

/// Block until every in-flight write has landed, or `timeout` elapses.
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

/// Record on their buffers what canceled saves have landed since the sweep, so
/// that the next save does not take the editor's own write for another
/// program's. Called before a save reads what its buffer believes is on disk.
pub(crate) fn settle_swept(lua: &Lua) {
    let Some(staging) = lua.app_data_ref::<IoStaging>() else {
        return;
    };
    let landed = take_landed(&mut staging.inner.lock(), true);
    drop(staging);
    record_all(lua, &landed);
}

/// Remove the landed writes nobody has committed, or only those whose command
/// was `swept`, and return the ones that are saves to the buffer's own file. A
/// save-as canceled before its commit leaves the buffer on the file it had,
/// which the write says nothing about.
fn take_landed(inner: &mut Inner, swept_only: bool) -> Vec<StagedWrite> {
    let mut landed_orphans = Vec::new();
    inner.entries.retain(|_, staged| match staged {
        Staged::Write {
            buffer,
            path,
            binding,
            version,
            landed: Some(identity),
            swept,
            ..
        } if *swept || !swept_only => {
            if *binding == Binding::Own {
                landed_orphans.push(StagedWrite {
                    buffer: *buffer,
                    path: path.clone(),
                    binding: Binding::Own,
                    version: *version,
                    identity: Some(*identity),
                });
            }
            false
        }
        _ => true,
    });
    landed_orphans
}

fn record_all(lua: &Lua, landed: &[StagedWrite]) {
    if !landed.is_empty()
        && let Some(mut editor) = lua.app_data_mut::<iota_core::editor::Editor>()
    {
        for write in landed {
            if let Some(buffer) = editor.buffer_mut(write.buffer) {
                crate::view::record_landed(buffer, write);
            }
        }
    }
}

/// The C-g sweep's IO leg (`docs/async-loop.org`): drop every staged read and
/// stash, and evict any [`Staged::Write`] whose path is no longer in flight.
/// Its write landed but the committing command is gone, so the metadata would
/// otherwise leak as an orphan. A write whose job is running is left alone,
/// because its payload already moved into the job, which completes and clears
/// its own marker regardless, so a shutdown [`drain_writes`] still accounts for
/// it; the entry it leaves behind goes with the next save or sweep. A
/// write or put that was staged but never spawned — its payload still here,
/// because the yield after staging never reached the dispatcher — has no job
/// to clear its marker, so the sweep frees the path itself.
///
/// An evicted write that landed still wrote the file, so its identity is
/// recorded on the buffer as `commit_save` would have, because otherwise the
/// watcher would take the editor's own write for another program's. Only the
/// `modified` flag, which the canceled command never got to clear, stays. A
/// save-as is the exception: canceled before its commit, it leaves the buffer
/// on the file it had, which the write says nothing about.
pub fn clear(lua: &Lua) {
    let Some(staging) = lua.app_data_ref::<IoStaging>() else {
        return;
    };
    let landed;
    let drained = {
        let mut inner = staging.inner.lock();
        landed = take_landed(&mut inner, false);
        let Inner {
            entries,
            writes_in_flight,
            ..
        } = &mut *inner;
        let mut never_spawned = Vec::new();
        entries.retain(|_, staged| match staged {
            Staged::Write {
                path,
                content,
                swept,
                ..
            } if writes_in_flight.contains(path) => {
                if content.is_none() {
                    *swept = true;
                    true
                } else {
                    never_spawned.push(path.clone());
                    false
                }
            }
            Staged::Put { path, bytes, .. } if writes_in_flight.contains(path) => {
                if bytes.is_none() {
                    true
                } else {
                    never_spawned.push(path.clone());
                    false
                }
            }
            _ => false,
        });
        for path in never_spawned {
            writes_in_flight.remove(&path);
        }
        writes_in_flight.is_empty()
    };
    if drained {
        staging.drained.notify_all();
    }
    drop(staging);
    record_all(lua, &landed);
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
    fn canonical_strips_the_windows_verbatim_prefixes() {
        assert_eq!(strip_verbatim(r"\\?\C:\x\y".to_owned()), r"C:\x\y");
        assert_eq!(
            strip_verbatim(r"\\?\UNC\server\share\y".to_owned()),
            r"\\server\share\y"
        );
        assert_eq!(strip_verbatim("/x/y".to_owned()), "/x/y");
    }

    #[test]
    fn canonical_is_none_for_a_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        assert_eq!(canonical_path(missing.to_str().unwrap()), None);
    }

    #[cfg(unix)]
    #[test]
    fn canonical_follows_a_symlink_to_its_referent() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs_err::create_dir(&real).unwrap();
        let alias = dir.path().join("alias");
        fs_err::os::unix::fs::symlink(&real, &alias).unwrap();
        let via_alias = canonical_path(alias.to_str().unwrap()).unwrap();
        let via_real = canonical_path(real.to_str().unwrap()).unwrap();
        assert_eq!(via_alias, via_real);
        assert!(via_real.ends_with("/real"), "{via_real}");
    }

    #[test]
    fn a_path_is_resolved_whether_or_not_it_exists() {
        // On Windows a path without a drive is relative to the current one.
        let root = if cfg!(windows) { "C:/" } else { "/" };
        let resolve = |path: &str| resolve_path(&format!("{root}{path}"));
        assert_eq!(
            resolve("no/such/./dir/../x.txt"),
            format!("{root}no/such/x.txt")
        );
        assert_eq!(resolve("../x.txt"), format!("{root}x.txt"));
        assert!(resolve_path("x.txt").is_absolute());
    }

    #[cfg(unix)]
    #[test]
    fn a_parent_step_out_of_a_symlinked_directory_leaves_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(fs_err::canonicalize(dir.path()).unwrap()).unwrap();
        fs_err::create_dir_all(root.join("elsewhere/dir")).unwrap();
        fs_err::os::unix::fs::symlink("elsewhere/dir", root.join("link")).unwrap();
        let resolve = |path: &str| resolve_path(root.join(path).as_str());

        assert_eq!(resolve("link/../x.txt"), root.join("elsewhere/x.txt"));
        assert_eq!(resolve("link/../../x.txt"), root.join("x.txt"));
        assert_eq!(
            resolve("elsewhere/dir/../x.txt"),
            root.join("elsewhere/x.txt")
        );
        // A symlink with no `..` after it stays as written, so the name a file
        // was opened under is kept where it is not misleading.
        assert_eq!(resolve("link/x.txt"), root.join("link/x.txt"));
        assert_eq!(resolve("link/.//x.txt"), root.join("link/x.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn one_entry_has_many_spellings_and_a_symlinked_file_is_another() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(fs_err::canonicalize(dir.path()).unwrap()).unwrap();
        fs_err::create_dir(root.join("real")).unwrap();
        fs_err::write(root.join("real/x.txt"), "x").unwrap();
        fs_err::os::unix::fs::symlink("real", root.join("alias")).unwrap();
        fs_err::os::unix::fs::symlink("x.txt", root.join("real/ln.txt")).unwrap();
        let same = |a: &str, b: &str| same_entry(&root.join(a), &root.join(b));

        assert!(same("alias/x.txt", "real/x.txt"));
        assert!(same("alias/new.txt", "real/new.txt"), "not there yet");
        assert!(!same("real/ln.txt", "real/x.txt"));
        assert!(!same("gone/x.txt", "real/x.txt"));
    }

    #[test]
    fn a_landed_write_hands_its_identity_to_the_commit() {
        // The job records what it wrote on the entry, and the resumed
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
        // The C-g sweep: a swept placeholder drops the eventual stash, and the
        // consume on a resumed-then-canceled path is None.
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
        // Spawned: the job holds the payload and will clear the marker itself.
        assert!(matches!(
            begin_job(&lua, write_token),
            IoJobStart::Write { .. }
        ));

        clear(&lua);

        // The read is swept; the write and its in-flight marker survive so a
        // shutdown drain still waits for it.
        assert!(consume_loaded(&lua, read_token).is_none());
        assert_eq!(pending_writes(&lua), 1);
        assert!(consume_write(&lua, write_token).is_some());
    }

    #[test]
    fn clear_evicts_a_landed_but_uncommitted_write() {
        // The write landed (its in-flight marker cleared) but the committing
        // command was canceled. The leftover metadata is an orphan and must
        // go, or every canceled save leaks an entry forever.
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

    /// The evicted write still landed: the buffer records what it wrote, so
    /// the watcher does not take the file for another program's, while
    /// `modified`, which the canceled commit would have cleared, stays.
    #[test]
    fn clear_records_what_an_evicted_write_landed() {
        let lua = lua_with_staging();
        let mut editor = iota_core::editor::Editor::new();
        let buffer = editor.create_buffer_from_text("text");
        if let Some(buf) = editor.buffer_mut(buffer) {
            buf.set_file_path(Some(Utf8PathBuf::from("/w")));
            buf.set_modified(true);
        }
        lua.set_app_data(editor);
        let token = stage_write(
            &lua,
            buffer,
            Utf8PathBuf::from("/w"),
            0,
            PendingContent::Bytes(vec![1]),
            Expected::Any,
        )
        .unwrap()
        .unwrap();
        let landed = some_identity();
        finish_write(
            &handle(&lua).unwrap(),
            token,
            Utf8Path::new("/w"),
            Some(landed),
        );

        clear(&lua);

        let editor = lua.app_data_ref::<iota_core::editor::Editor>().unwrap();
        let buf = editor.buffer(buffer).unwrap();
        assert_eq!(buf.disk_identity(), Some(landed));
        assert!(buf.is_modified());
    }

    /// A save canceled while its write runs lands later, and nothing records it
    /// then: the next save does, before it says what it expects on disk.
    #[test]
    fn a_write_that_lands_after_the_sweep_is_recorded_before_the_next_save() {
        let lua = lua_with_staging();
        let mut editor = iota_core::editor::Editor::new();
        let buffer = editor.create_buffer_from_text("text");
        if let Some(buf) = editor.buffer_mut(buffer) {
            buf.set_file_path(Some(Utf8PathBuf::from("/w")));
        }
        lua.set_app_data(editor);
        let stage = || {
            stage_write(
                &lua,
                buffer,
                Utf8PathBuf::from("/w"),
                0,
                PendingContent::Bytes(vec![1]),
                Expected::Any,
            )
            .unwrap()
            .unwrap()
        };
        let recorded = || {
            let editor = lua.app_data_ref::<iota_core::editor::Editor>().unwrap();
            editor.buffer(buffer).unwrap().disk_identity()
        };
        let landed = some_identity();
        let land = |token| {
            let staging = handle(&lua).unwrap();
            finish_write(&staging, token, Utf8Path::new("/w"), Some(landed));
        };

        let token = stage();
        begin_job(&lua, token);
        clear(&lua);
        settle_swept(&lua);
        assert_eq!(recorded(), None, "still running");
        land(token);
        settle_swept(&lua);
        assert_eq!(recorded(), Some(landed));
        assert!(consume_write(&lua, token).is_none());

        // One whose command is still parked is that command's to commit.
        let token = stage();
        begin_job(&lua, token);
        land(token);
        settle_swept(&lua);
        assert!(consume_write(&lua, token).is_some());
    }

    fn stage_bytes_write(lua: &Lua, path: &str) -> u64 {
        stage_write(
            lua,
            BufferId::default(),
            Utf8PathBuf::from(path),
            0,
            PendingContent::Bytes(vec![1]),
            Expected::Any,
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn pending_write_reports_in_flight_landed_and_nothing() {
        let lua = lua_with_staging();
        let staging = handle(&lua).unwrap();
        assert_eq!(pending_write(&lua, Utf8Path::new("/w")), None);

        let token = stage_bytes_write(&lua, "/w");
        assert_eq!(
            pending_write(&lua, Utf8Path::new("/w")),
            Some(PendingWrite::InFlight)
        );
        assert_eq!(
            pending_write(&lua, Utf8Path::new("/other")),
            None,
            "only the staged path is reported"
        );

        // The marker clears when the write lands, but the entry stays for the
        // commit: the identity is all the watcher has to go on until then.
        let landed = some_identity();
        finish_write(&staging, token, Utf8Path::new("/w"), Some(landed));
        assert_eq!(
            pending_write(&lua, Utf8Path::new("/w")),
            Some(PendingWrite::Landed(landed))
        );

        consume_write(&lua, token).unwrap();
        assert_eq!(pending_write(&lua, Utf8Path::new("/w")), None);
    }

    #[test]
    fn a_failed_write_leaves_nothing_pending() {
        let lua = lua_with_staging();
        let token = stage_bytes_write(&lua, "/w");

        finish_write(&handle(&lua).unwrap(), token, Utf8Path::new("/w"), None);

        assert_eq!(pending_write(&lua, Utf8Path::new("/w")), None);
    }

    #[test]
    fn pending_write_sees_a_put_in_flight() {
        let lua = lua_with_staging();
        let token = stage_put(&lua, Utf8PathBuf::from("/p"), vec![1], false)
            .unwrap()
            .unwrap();
        assert_eq!(
            pending_write(&lua, Utf8Path::new("/p")),
            Some(PendingWrite::InFlight)
        );

        finish_put(&handle(&lua).unwrap(), token, Utf8Path::new("/p"));

        assert_eq!(pending_write(&lua, Utf8Path::new("/p")), None);
    }

    #[test]
    fn a_running_write_outranks_an_earlier_landed_one() {
        // A save that landed but has not committed, then a second save to the
        // same path: the newer write may still replace the file. The entries
        // sit in a map whose order each instance seeds at random, so the
        // scenario repeats over fresh maps until both orders have come up.
        for _ in 0..32 {
            let lua = lua_with_staging();
            let first = stage_bytes_write(&lua, "/w");
            finish_write(
                &handle(&lua).unwrap(),
                first,
                Utf8Path::new("/w"),
                Some(some_identity()),
            );
            stage_bytes_write(&lua, "/w");

            assert_eq!(
                pending_write(&lua, Utf8Path::new("/w")),
                Some(PendingWrite::InFlight)
            );
        }
    }

    #[test]
    fn discard_drops_a_loaded_entry_and_ignores_a_write() {
        let lua = Lua::new();
        lua.globals()
            .set("iota", lua.create_table().unwrap())
            .unwrap();
        install(&lua).unwrap();

        let read = stage_read(&lua, Utf8PathBuf::from("/r")).unwrap();
        stash_loaded(
            &handle(&lua).unwrap(),
            read,
            LoadedFile {
                path: Utf8PathBuf::from("/r"),
                text: "x".to_owned(),
                encoding: Encoding::Utf8,
                lossy: false,
                identity: None,
                new_file: false,
            },
        );
        let write = stage_bytes_write(&lua, "/w");
        let put = stage_put(&lua, Utf8PathBuf::from("/p"), vec![1], false)
            .unwrap()
            .unwrap();
        let remove = stage_remove(&lua, Utf8PathBuf::from("/x"))
            .unwrap()
            .unwrap();

        for token in [read, write, put, remove] {
            lua.load(format!("iota.io.__discard({token})"))
                .exec()
                .unwrap();
        }

        assert!(
            consume_loaded(&lua, read).is_none(),
            "a staged read is dropped"
        );
        assert!(
            consume_write(&lua, write).is_some(),
            "a write is not the discarder's to drop"
        );
        assert!(matches!(begin_job(&lua, put), IoJobStart::Put { .. }));
        assert!(matches!(begin_job(&lua, remove), IoJobStart::Remove { .. }));
    }

    #[test]
    fn a_discarded_pending_read_drops_its_late_result() {
        let lua = lua_with_staging();
        let token = stage_read(&lua, Utf8PathBuf::from("/r")).unwrap();

        discard(&lua, token);
        stash_loaded(
            &handle(&lua).unwrap(),
            token,
            LoadedFile {
                path: Utf8PathBuf::from("/r"),
                text: "late".to_owned(),
                encoding: Encoding::Utf8,
                lossy: false,
                identity: None,
                new_file: false,
            },
        );

        assert!(consume_loaded(&lua, token).is_none());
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

    // ── the `iota.fs` jobs (docs/workspaces_sessions.org) ──────────────

    #[test]
    fn a_put_shares_the_one_writer_per_path_rule_with_saves() {
        let lua = lua_with_staging();
        let put = stage_put(&lua, Utf8PathBuf::from("/p"), vec![1], false)
            .unwrap()
            .unwrap();
        // A save to the same path while the put is in flight is refused, and
        // so is a second put.
        assert!(
            stage_write(
                &lua,
                BufferId::default(),
                Utf8PathBuf::from("/p"),
                0,
                PendingContent::Bytes(vec![2]),
                Expected::Any,
            )
            .unwrap()
            .is_none()
        );
        assert!(
            stage_put(&lua, Utf8PathBuf::from("/p"), vec![3], false)
                .unwrap()
                .is_none()
        );
        assert_eq!(pending_writes(&lua), 1);
        let IoJobStart::Put { path, bytes, .. } = begin_job(&lua, put) else {
            panic!("expected a put job");
        };
        assert_eq!(path, Utf8PathBuf::from("/p"));
        assert_eq!(bytes, vec![1]);
        // Taken once: a second spawn of the token finds nothing to write.
        assert!(matches!(begin_job(&lua, put), IoJobStart::Unknown));
        finish_put(&handle(&lua).unwrap(), put, Utf8Path::new("/p"));
        assert_eq!(pending_writes(&lua), 0);
        // The entry left with the marker; the path is writable again.
        assert!(
            stage_put(&lua, Utf8PathBuf::from("/p"), vec![4], false)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn clear_sweeps_pending_fs_jobs_but_keeps_an_in_flight_put() {
        let lua = lua_with_staging();
        let text = stage_text(&lua, Utf8PathBuf::from("/t")).unwrap();
        let put = stage_put(&lua, Utf8PathBuf::from("/p"), vec![1], false)
            .unwrap()
            .unwrap();
        let remove = stage_remove(&lua, Utf8PathBuf::from("/r"))
            .unwrap()
            .unwrap();
        // A remove of a path with a write in flight is refused.
        assert!(
            stage_remove(&lua, Utf8PathBuf::from("/p"))
                .unwrap()
                .is_none()
        );
        // The put is spawned before the sweep, so its job owns the marker.
        assert!(matches!(begin_job(&lua, put), IoJobStart::Put { .. }));

        clear(&lua);

        assert!(matches!(begin_job(&lua, text), IoJobStart::Unknown));
        assert!(matches!(begin_job(&lua, remove), IoJobStart::Unknown));
        assert_eq!(pending_writes(&lua), 1);
        assert!(
            stage_put(&lua, Utf8PathBuf::from("/p"), vec![2], false)
                .unwrap()
                .is_none()
        );
        // A late stash for the swept read is dropped and does not recreate
        // the entry.
        stash_text(&handle(&lua).unwrap(), text, "late".to_owned());
        assert!(consume_text(&lua, text).is_none());
    }

    #[test]
    fn a_stashed_text_is_consumed_once() {
        let lua = lua_with_staging();
        let token = stage_text(&lua, Utf8PathBuf::from("/t")).unwrap();
        stash_text(&handle(&lua).unwrap(), token, "hello".to_owned());
        assert_eq!(consume_text(&lua, token).as_deref(), Some("hello"));
        assert!(consume_text(&lua, token).is_none());
    }

    #[test]
    fn clear_frees_a_staged_but_never_spawned_write() {
        let lua = lua_with_staging();
        // Both kinds staged; the put is spawned (payload taken), the write is
        // not — its yield never reached the dispatcher.
        let put = stage_put(&lua, Utf8PathBuf::from("/p"), vec![1], false)
            .unwrap()
            .unwrap();
        assert!(matches!(begin_job(&lua, put), IoJobStart::Put { .. }));
        let _write = stage_write(
            &lua,
            BufferId::default(),
            Utf8PathBuf::from("/w"),
            0,
            PendingContent::Bytes(vec![2]),
            Expected::Any,
        )
        .unwrap()
        .unwrap();
        assert_eq!(pending_writes(&lua), 2);

        clear(&lua);

        // The running put keeps its marker for the drain; the never-spawned
        // write's marker is freed so the path is writable again.
        assert_eq!(pending_writes(&lua), 1);
        assert!(
            stage_write(
                &lua,
                BufferId::default(),
                Utf8PathBuf::from("/w"),
                0,
                PendingContent::Bytes(vec![3]),
                Expected::Any,
            )
            .unwrap()
            .is_some()
        );
        assert!(
            stage_put(&lua, Utf8PathBuf::from("/p"), vec![4], false)
                .unwrap()
                .is_none()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_text_refuses_a_device() {
        let err = read_text(Utf8Path::new("/dev/zero")).await.unwrap_err();
        assert!(
            err.message.contains("not a regular file"),
            "{}",
            err.message
        );
        assert!(!err.not_found);
    }

    #[tokio::test]
    async fn read_text_refuses_over_the_cap_and_non_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let small = root.join("small.txt");
        fs_err::write(small.as_std_path(), "héllo").unwrap();
        assert_eq!(read_text(&small).await.unwrap(), "héllo");

        let bad = root.join("bad.bin");
        fs_err::write(bad.as_std_path(), [0xff, 0xfe]).unwrap();
        assert!(
            read_text(&bad)
                .await
                .unwrap_err()
                .message
                .contains("not UTF-8")
        );

        // A sparse file past the cap is refused before a byte is read.
        let big = root.join("big.txt");
        let file = fs_err::File::create(big.as_std_path()).unwrap();
        file.set_len(TEXT_READ_CAP + 1).unwrap();
        assert!(
            read_text(&big)
                .await
                .unwrap_err()
                .message
                .contains("read cap")
        );

        let missing = read_text(&root.join("missing")).await.unwrap_err();
        assert!(missing.not_found);
    }

    #[tokio::test]
    async fn put_creates_parents_and_remove_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let target = root.join("a").join("b").join("state.lua");
        put_bytes(&target, b"return {}\n".to_vec(), false)
            .await
            .unwrap();
        assert_eq!(
            fs_err::read_to_string(target.as_std_path()).unwrap(),
            "return {}\n"
        );
        put_bytes(&target, b"return { 1 }\n".to_vec(), true)
            .await
            .unwrap();
        assert_eq!(
            fs_err::read_to_string(target.as_std_path()).unwrap(),
            "return { 1 }\n"
        );
        assert_eq!(
            fs_err::read_to_string(format!("{target}.bak")).unwrap(),
            "return {}\n",
            "a backup keeps the file it replaces"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs_err::metadata(target.as_std_path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "state files are owner-only");
            for dir in [root.join("a"), root.join("a").join("b")] {
                let mode = fs_err::metadata(dir.as_std_path())
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o700, "state directories are owner-only");
            }
        }
        remove_path(&target).await.unwrap();
        assert!(!target.exists());
        remove_path(&target).await.unwrap();
    }

    /// A journal job claims its file with no staged entry. The C-g sweep must
    /// not free the path under it: only the job's release does, and until
    /// then another writer waits and shutdown waits for it.
    #[test]
    fn the_cancel_sweep_leaves_a_claim_to_its_job() {
        let lua = lua_with_staging();
        let staging = handle(&lua).unwrap();
        let path = Utf8Path::new("/state/journal/k-i.journal");
        assert!(claim_path(&staging, path));
        assert!(!claim_path(&staging, path), "one writer per path");
        assert!(
            stage_put(&lua, path.to_owned(), vec![1], false)
                .unwrap()
                .is_none(),
            "a put waits its turn too"
        );

        clear(&lua);

        assert_eq!(pending_writes(&lua), 1);
        assert!(!drain_writes(&lua, Duration::from_millis(10)));
        release_path(&staging, path);
        assert_eq!(pending_writes(&lua), 0);
        assert!(drain_writes(&lua, Duration::ZERO));
        assert!(claim_path(&staging, path));
    }

    #[test]
    fn journal_reads_are_discarded_and_swept_like_other_reads() {
        let lua = lua_with_staging();
        let staging = handle(&lua).unwrap();
        let query = crate::journal::JournalQuery {
            dir: Utf8PathBuf::from("/state/journal"),
            key: None,
            instance: "abcp1i0".to_owned(),
            adopted: HashSet::new(),
        };
        let listing = stage_journals(&lua, query.clone()).unwrap();
        let read =
            stage_journal(&lua, Utf8PathBuf::from("/state/journal/x.journal"), None).unwrap();

        discard(&lua, read);
        assert!(matches!(begin_job(&lua, read), IoJobStart::Unknown));
        assert!(matches!(
            begin_job(&lua, listing),
            IoJobStart::Journals { .. }
        ));
        stash_journals(&staging, listing, Vec::new());
        discard(&lua, listing);
        assert!(consume_journals(&lua, listing).is_none());

        let listed = stage_journals(&lua, query).unwrap();
        stash_journals(&staging, listed, Vec::new());
        let pending = stage_journal(&lua, Utf8PathBuf::from("/j"), None).unwrap();
        clear(&lua);
        assert!(consume_journals(&lua, listed).is_none());
        assert!(matches!(begin_job(&lua, pending), IoJobStart::Unknown));
    }
}
