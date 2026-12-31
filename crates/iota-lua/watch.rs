//! The file watcher (docs/workspaces_sessions.org WS-16, §5.1).
//!
//! A `notify` subsystem on the `lsp` wake-source pattern: an OS thread owns
//! the platform watcher and reports what it found through a channel and the
//! doorbell, and [`drain`] on the main thread judges each report against the
//! buffer and fires the `file-changed` hook. What to do about a change is
//! Lua policy (`runtime/core/recovery.lua`, WS-17); this module only decides
//! *whether* the file changed.
//!
//! Parent directories are watched, not the files: an atomic-rename writer
//! replaces the inode, and a watch on the file follows the old one. Events
//! are hints. The owner thread coalesces them for the debounce, stats the
//! files, and reports each file's [`FileIdentity`]. Comparing that with the
//! identity the buffer recorded decides whether to announce a change, and the
//! same comparison keeps the editor's own saves from being announced
//! (`judge`).
//!
//! Watches are taken, and events routed, under the filesystem's own spelling
//! of each directory (`keys_for`). inotify hands back one watch descriptor
//! for every spelling of a directory, and `notify` reports its events under
//! whichever spelling it was given last, so a symlink beside its target — or
//! a relative path beside an absolute one through a link — has to be one
//! watch under one name. A symlinked file is routed under its target's
//! directory as well, where a write through the target lands. A watch dies
//! with the directory inode it was taken on, and a directory made again in
//! its place (a branch switch) raises nothing on the old one; so each look
//! at a file first re-keys it against the filesystem, and a file with no
//! live watch — its directory missing, or the watch refused — is retried on
//! a slow tick until it has one.
//!
//! `notify`'s `watch()` is a blocking round trip to its event-loop thread,
//! and the interactive path may not block on a channel, so the main thread
//! only ever enqueues [`Command`]s. The thread is started on the first one:
//! most sessions in tests never open a file, and each inotify instance counts
//! against a per-user limit. The thread body takes channels and the doorbell
//! and never the `Lua` (workspaces_sessions.org §10's boundary rule).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use crossbeam_channel::{Receiver, Sender, select, unbounded};
use iota_core::buffer::{BufferId, DiskState};
use iota_core::editor::Editor;
use iota_core::io::FileIdentity;
use mlua::Lua;
use notify::event::ModifyKind;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;

use crate::buffer::BufferHandle;
use crate::io_effects::{self, PendingWrite};

/// How long events coalesce before the files are stat'ed. An editor save is a
/// burst of create/rename/attribute events; 150 ms (the LSP sync debounce)
/// folds one into a single look at the file.
pub const WATCH_DEBOUNCE: Duration = Duration::from_millis(150);

/// How often a file with no live watch is looked for again: its directory
/// does not exist (not made yet, or removed under it) or the watch was
/// refused. Each look is a canonicalize or two per such file.
pub const WATCH_RETRY: Duration = Duration::from_secs(1);

/// Consecutive re-checks for a path with one of our own writes settling
/// (about three seconds at the default debounce). Past it the path is judged
/// like any other, so a write whose commit never runs cannot keep it
/// deferred for good.
const MAX_REARMS: u32 = 20;

/// The doorbell rung when the owner thread has results (as in `lsp`).
type Waker = Arc<dyn Fn() + Send + Sync>;

/// Main thread to owner thread. A file is named by its resolved path, the
/// spelling its reports come back under.
enum Command {
    /// A buffer's file needs watching.
    Watch(Utf8PathBuf),
    /// The matching release.
    Unwatch(Utf8PathBuf),
    /// Look at this file again after the debounce.
    Recheck(Utf8PathBuf),
    /// Look at this file now and report it as a baseline: a buffer with no
    /// recorded identity for its file started watching it, so whatever is
    /// there at that moment is not announced.
    Baseline(Utf8PathBuf),
}

/// Owner thread to main thread: what the stat found at `path`, `None` for no
/// file.
struct Observed {
    path: Utf8PathBuf,
    identity: Option<FileIdentity>,
    /// Answers a [`Command::Baseline`] rather than an event or a re-check.
    baseline: bool,
}

/// What the main thread knows about one open, pathed buffer.
struct Tracked {
    /// The buffer's `file_path()` as stored, which is how a staged write
    /// names it.
    raw: Utf8PathBuf,
    /// `raw` made absolute and lexically normalized: the spelling the owner
    /// thread knows the file by and reports it under.
    resolved: Utf8PathBuf,
    /// The disk state already announced through the hook, so that the hook
    /// fires once for it: the identity the buffer believed then, and the one
    /// observed (`None` for a removal). The believed identity is part of it
    /// because after a save or a reload changes that identity, the same disk
    /// state has to be announced again.
    notified: Option<(Option<FileIdentity>, Option<FileIdentity>)>,
}

/// The main thread's half, kept in app-data.
struct WatchState {
    tracked: HashMap<BufferId, Tracked>,
    /// `None` until the first watch is requested (see the module docs).
    commands: Option<Sender<Command>>,
    results_tx: Sender<Observed>,
    results: Receiver<Observed>,
    /// Shared with the owner thread so a `set_waker` after it started still
    /// takes effect.
    waker: Arc<Mutex<Waker>>,
    debounce: Duration,
    retry: Duration,
    /// Consecutive re-checks per resolved path, for [`MAX_REARMS`].
    rearms: HashMap<Utf8PathBuf, u32>,
}

/// Install the watcher with the default debounce. The server calls this once
/// at startup; absent it, [`note_paths`] and [`drain`] do nothing.
pub fn install(lua: &Lua) {
    install_with_debounce(lua, WATCH_DEBOUNCE);
}

/// [`install`] with an explicit debounce; tests use a short one.
pub fn install_with_debounce(lua: &Lua, debounce: Duration) {
    install_with_timings(lua, debounce, WATCH_RETRY);
}

/// [`install`] with an explicit debounce and retry interval.
pub fn install_with_timings(lua: &Lua, debounce: Duration, retry: Duration) {
    let (results_tx, results) = unbounded();
    let waker: Waker = Arc::new(|| {});
    lua.set_app_data(WatchState {
        tracked: HashMap::new(),
        commands: None,
        results_tx,
        results,
        waker: Arc::new(Mutex::new(waker)),
        debounce,
        retry,
        rearms: HashMap::new(),
    });
}

/// Set the doorbell rung when the watcher has results. No-op default; the
/// server installs one that enqueues its wake event.
pub fn set_waker(lua: &Lua, waker: Arc<dyn Fn() + Send + Sync>) {
    if let Some(state) = lua.app_data_ref::<WatchState>() {
        *state.waker.lock() = waker;
    }
}

impl WatchState {
    /// Hand `command` to the owner thread, starting the thread on first use.
    /// Never blocks.
    fn send(&mut self, command: Command) {
        if self.commands.is_none() {
            let (tx, rx) = unbounded();
            let results = self.results_tx.clone();
            let waker = Arc::clone(&self.waker);
            let debounce = self.debounce;
            let retry = self.retry;
            let spawned = std::thread::Builder::new()
                .name("iota-watch".to_owned())
                .spawn(move || owner_thread(&rx, &results, &waker, debounce, retry));
            match spawned {
                Ok(_) => self.commands = Some(tx),
                Err(err) => {
                    log::warn!("cannot start the file watcher: {err}");
                    return;
                }
            }
        }
        if let Some(commands) = &self.commands {
            // A closed channel means the thread is gone; nothing to tell it.
            let _ = commands.send(command);
        }
    }

    fn acquire(&mut self, resolved: &Utf8Path) {
        if split(resolved).is_some() {
            self.send(Command::Watch(resolved.to_owned()));
        }
    }

    fn release(&mut self, tracked: &Tracked) {
        self.rearms.remove(&tracked.resolved);
        if split(&tracked.resolved).is_some() {
            self.send(Command::Unwatch(tracked.resolved.clone()));
        }
    }
}

/// A path's directory and final component. `None` for a path with no parent
/// or no final component, which names no file to watch.
fn split(path: &Utf8Path) -> Option<(&Utf8Path, &str)> {
    Some((path.parent()?, path.file_name()?))
}

// ── The main-thread entry points ─────────────────────────────────────

/// Reconcile the watched set with the open buffers' paths: watch new and
/// re-pointed files, release closed and pathless ones. Called after every
/// Lua segment (alongside `lsp::note_edits`); a buffer whose path is already
/// tracked costs one string compare.
///
/// The watch is taken a segment after the load recorded the file's identity,
/// so a change landing in between raises no event. A buffer that recorded an
/// identity therefore gets one look at its file once the watch is in place.
/// One that recorded none (rebound to a path, never read from it) gets a
/// baseline instead: any file there would read as a change the moment it
/// was looked at, and a look can come without a change, since FSEvents
/// delivers events from just before a watch began and a rescan looks at
/// everything.
pub fn note_paths(lua: &Lua) {
    let Some(mut state) = lua.app_data_mut::<WatchState>() else {
        return;
    };
    let Some(editor) = lua.app_data_ref::<Editor>() else {
        return;
    };
    let state = &mut *state;

    let mut forgotten = Vec::new();
    for &id in state.tracked.keys() {
        if editor
            .buffer(id)
            .and_then(|buffer| buffer.file_path())
            .is_none()
        {
            forgotten.push(id);
        }
    }
    for id in forgotten {
        if let Some(tracked) = state.tracked.remove(&id) {
            state.release(&tracked);
        }
    }

    for id in editor.buffer_ids() {
        let Some(buffer) = editor.buffer(id) else {
            continue;
        };
        let Some(path) = buffer.file_path() else {
            continue;
        };
        if state
            .tracked
            .get(&id)
            .is_some_and(|tracked| tracked.raw.as_path() == path)
        {
            continue;
        }
        if let Some(old) = state.tracked.remove(&id) {
            state.release(&old);
        }
        let resolved = io_effects::resolve_path(path.as_str());
        state.acquire(&resolved);
        if buffer.disk_identity().is_some() {
            state.send(Command::Recheck(resolved.clone()));
        } else if split(&resolved).is_some() {
            state.send(Command::Baseline(resolved.clone()));
        }
        state.tracked.insert(
            id,
            Tracked {
                raw: path.to_owned(),
                resolved,
                notified: None,
            },
        );
    }
}

/// Judge what the owner thread has reported since the last call, and fire
/// `file-changed` `{ buffer, path, kind = "modified" | "removed" }` — once
/// per disk state per buffer — for each buffer whose file no longer matches
/// what it read or wrote. The buffer's [`DiskState`] is already set when the
/// hook runs. Returns the buffers the hook fired for. Main thread only, and
/// outside any borrow of the editor: handlers run Lua.
pub fn drain(lua: &Lua) -> Vec<BufferId> {
    let announced = judge_reports(lua);
    for change in &announced {
        fire_file_changed(lua, change);
    }
    announced.into_iter().map(|change| change.buffer).collect()
}

/// A buffer that just drifted from its file.
struct Drift {
    buffer: BufferId,
    path: Utf8PathBuf,
    state: DiskState,
}

fn judge_reports(lua: &Lua) -> Vec<Drift> {
    let Some(mut state) = lua.app_data_mut::<WatchState>() else {
        return Vec::new();
    };
    // Later reports for a path supersede earlier ones.
    let mut observed: HashMap<Utf8PathBuf, Option<FileIdentity>> = HashMap::new();
    let mut baselines = Vec::new();
    for report in state.results.try_iter() {
        if report.baseline {
            baselines.push(report);
        } else {
            observed.insert(report.path, report.identity);
        }
    }
    if observed.is_empty() && baselines.is_empty() {
        return Vec::new();
    }
    let Some(mut editor) = lua.app_data_mut::<Editor>() else {
        return Vec::new();
    };
    let state = &mut *state;

    // A baseline answers a watch taken before any report about the file
    // could follow it, so it is applied first: the disk state it saw counts
    // as announced. A buffer that has read or written the file since has an
    // identity of its own and ignores it.
    for report in baselines {
        let Some(identity) = report.identity else {
            continue;
        };
        for (&id, tracked) in state.tracked.iter_mut() {
            if tracked.resolved == report.path
                && tracked.notified.is_none()
                && editor
                    .buffer(id)
                    .is_some_and(|buffer| buffer.disk_identity().is_none())
            {
                tracked.notified = Some((None, Some(identity)));
            }
        }
    }

    let mut announced = Vec::new();
    let mut rearm = HashSet::new();
    for (&id, tracked) in state.tracked.iter_mut() {
        let Some(&seen) = observed.get(&tracked.resolved) else {
            continue;
        };
        let Some(buffer) = editor.buffer_mut(id) else {
            continue;
        };
        let believed = buffer.disk_identity();
        let verdict = judge(&Evidence {
            write: io_effects::pending_write(lua, &tracked.raw),
            observed: seen,
            believed,
            notified: tracked.notified,
            rearms: state.rearms.get(&tracked.resolved).copied().unwrap_or(0),
        });
        if verdict == Verdict::Rearm {
            rearm.insert(tracked.resolved.clone());
            continue;
        }
        state.rearms.remove(&tracked.resolved);
        match verdict {
            Verdict::InSync => {
                if buffer.disk_state() != DiskState::InSync {
                    buffer.set_disk_state(DiskState::InSync);
                }
                tracked.notified = None;
            }
            Verdict::Drifted(kind) => {
                buffer.set_disk_state(kind);
                tracked.notified = Some((believed, seen));
                announced.push(Drift {
                    buffer: id,
                    path: tracked.raw.clone(),
                    state: kind,
                });
            }
            Verdict::Rearm | Verdict::OwnWrite | Verdict::Announced => {}
        }
    }
    for path in rearm {
        *state.rearms.entry(path.clone()).or_insert(0) += 1;
        state.send(Command::Recheck(path));
    }
    announced
}

/// Everything [`judge`] weighs for one buffer and one observation of its
/// file.
#[derive(Debug, Clone, Copy)]
struct Evidence {
    /// What the io staging knows of a write to the buffer's path.
    write: Option<PendingWrite>,
    /// What the stat found; `None` for no file.
    observed: Option<FileIdentity>,
    /// What the buffer last read or wrote there.
    believed: Option<FileIdentity>,
    /// What was last announced, if anything: the belief then, and what was
    /// seen.
    notified: Option<(Option<FileIdentity>, Option<FileIdentity>)>,
    /// Consecutive re-checks so far for this path.
    rearms: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// One of our own writes may still be settling: look again shortly.
    Rearm,
    /// The file is the one a landed save wrote; its commit will record the
    /// identity.
    OwnWrite,
    /// The file is what the buffer believes it is.
    InSync,
    /// The file differs from the buffer's belief, and that state has already
    /// been announced.
    Announced,
    /// The file differs from the buffer's belief in a way not yet announced.
    Drifted(DiskState),
}

/// The self-trigger guard and the once-per-state rule (WS-16).
///
/// A save renames a temp file over the target, so the watcher sees the
/// buffer's own write. While the write runs, or after it landed but before
/// `commit_save` recorded its identity, the buffer's belief is stale.
/// Comparing against the landed identity too covers the second window, since
/// `finish_write` clears the in-flight marker before the resumed segment
/// records it.
///
/// An announcement counts only while the buffer's belief is the one it was
/// made against. The belief can change without the watcher ever seeing the
/// file match it (a save judged in that landed window, then committed). The
/// disk state the file drifts to after that is announced even when it was
/// announced before.
fn judge(evidence: &Evidence) -> Verdict {
    match evidence.write {
        Some(PendingWrite::Landed(landed)) if evidence.observed == Some(landed) => {
            return Verdict::OwnWrite;
        }
        Some(_) if evidence.rearms < MAX_REARMS => return Verdict::Rearm,
        _ => {}
    }
    if evidence.observed == evidence.believed {
        return Verdict::InSync;
    }
    if evidence.notified == Some((evidence.believed, evidence.observed)) {
        return Verdict::Announced;
    }
    Verdict::Drifted(if evidence.observed.is_none() {
        DiskState::Removed
    } else {
        DiskState::Changed
    })
}

/// Run the `file-changed` hook, as `lsp::fire_diagnostics_hook` does for
/// diagnostics. It is fine for the hook policy to be absent (headless
/// embeddings).
fn fire_file_changed(lua: &Lua, change: &Drift) {
    let run = lua
        .globals()
        .get::<mlua::Table>("iota")
        .and_then(|iota| iota.get::<mlua::Table>("hook"))
        .and_then(|hook| hook.get::<mlua::Function>("run"));
    let Ok(run) = run else {
        return;
    };
    let kind = match change.state {
        DiskState::Removed => "removed",
        DiskState::Changed | DiskState::InSync => "modified",
    };
    let fired = lua.create_table().and_then(|payload| {
        payload.set(
            "buffer",
            lua.create_userdata(BufferHandle::new(change.buffer))?,
        )?;
        payload.set("path", change.path.as_str())?;
        payload.set("kind", kind)?;
        run.call::<()>(("file-changed", payload))
    });
    if let Err(err) = fired {
        log::warn!("file-changed hook failed: {err}");
    }
}

// ── The owner thread ─────────────────────────────────────────────────

/// Where events about a file arrive: a directory as the filesystem spells it
/// (`resolve_dir`), and a name in it.
type Key = (Utf8PathBuf, String);

/// A file the main thread asked to watch.
#[derive(Default)]
struct FileEntry {
    /// Buffers naming the file.
    refs: usize,
    /// The routes it is reached by, as `keys_for` last found them.
    keys: Vec<Key>,
}

/// A watched directory.
#[derive(Default)]
struct Route {
    /// Names in the directory to the files they report for. One name can be
    /// two files: the same file through two spellings of its directory.
    names: HashMap<String, HashSet<Utf8PathBuf>>,
    /// Whether the kernel watch is in place. A refused one leaves the route
    /// in the table, with its files waiting in the retry set.
    watching: bool,
    /// Whether a refusal was logged already, so a retry does not repeat it.
    refused: bool,
}

/// What the owner thread watches: files by the path the main thread sent,
/// routes by the directory's filesystem spelling. A directory's watch is
/// taken when its route is made and dropped when the route empties.
#[derive(Default)]
struct Table {
    files: HashMap<Utf8PathBuf, FileEntry>,
    routes: HashMap<Utf8PathBuf, Route>,
    /// Files without a live watch on every key — unanchored (no directory)
    /// or routed through a refused watch — re-keyed on the retry tick.
    retry: HashSet<Utf8PathBuf>,
}

impl Table {
    /// Route events at `key` to `file`. True when that made the route, whose
    /// watch is then still to be taken.
    fn route(&mut self, (dir, name): &Key, file: &Utf8Path) -> bool {
        let made = !self.routes.contains_key(dir);
        self.routes
            .entry(dir.clone())
            .or_default()
            .names
            .entry(name.clone())
            .or_default()
            .insert(file.to_owned());
        made
    }

    /// Stop routing events at `key` to `file`. Returns the route, removed
    /// from the table, when that emptied it, so that its watch can be
    /// dropped.
    fn unroute(&mut self, (dir, name): &Key, file: &Utf8Path) -> Option<Route> {
        let route = self.routes.get_mut(dir)?;
        if let Some(files) = route.names.get_mut(name) {
            files.remove(file);
            if files.is_empty() {
                route.names.remove(name);
            }
        }
        if route.names.is_empty() {
            self.routes.remove(dir)
        } else {
            None
        }
    }

    /// The files an event at `path` concerns. An event on a watched
    /// directory itself concerns every file routed through it; otherwise
    /// events are matched by directory and file name.
    fn routed(&self, path: &Utf8Path) -> Vec<Utf8PathBuf> {
        if let Some(route) = self.routes.get(path) {
            return route.names.values().flatten().cloned().collect();
        }
        let Some((dir, name)) = split(path) else {
            return Vec::new();
        };
        self.routes
            .get(dir)
            .and_then(|route| route.names.get(name))
            .map(|files| files.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// Where events about `file` arrive: its directory as the filesystem spells
/// it, with its name; and for a symlinked file its target's directory and
/// name too, since a write through the target changes nothing in the link's
/// directory. Empty while the directory does not exist: the file is
/// unanchored.
fn keys_for(file: &Utf8Path) -> Vec<Key> {
    let Some((parent, name)) = split(file) else {
        return Vec::new();
    };
    let Some(dir) = resolve_dir(parent) else {
        return Vec::new();
    };
    let mut keys = vec![(dir, name.to_owned())];
    let target = fs_err::canonicalize(file)
        .ok()
        .and_then(|path| Utf8PathBuf::from_path_buf(path).ok());
    if let Some(target) = target
        && let Some((dir, name)) = split(&target)
    {
        let key = (dir.to_owned(), name.to_owned());
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// A directory as the filesystem spells it, which is the spelling the
/// backends report its events under. On Windows that carries the `\\?\`
/// prefix, which is harmless: the same spelling is watched and routed. A
/// directory that exists but will not canonicalize (some network
/// filesystems) is taken as given. Returns `None` when there is no directory.
fn resolve_dir(dir: &Utf8Path) -> Option<Utf8PathBuf> {
    fs_err::canonicalize(dir)
        .ok()
        .and_then(|path| Utf8PathBuf::from_path_buf(path).ok())
        .or_else(|| dir.is_dir().then(|| dir.to_owned()))
}

struct Owner {
    /// `None` when the platform watcher could not start; the thread then
    /// serves commands inertly.
    watcher: Option<RecommendedWatcher>,
    table: Table,
    pending: HashSet<Utf8PathBuf>,
    /// Set by the first path queued into an empty set and not pushed back by
    /// later ones, so a steady stream is still looked at every debounce.
    deadline: Option<Instant>,
    debounce: Duration,
    /// When the retry set is next re-keyed; `None` while it is empty.
    retry_at: Option<Instant>,
    retry: Duration,
}

fn owner_thread(
    commands: &Receiver<Command>,
    results: &Sender<Observed>,
    waker: &Mutex<Waker>,
    debounce: Duration,
    retry: Duration,
) {
    let (event_tx, events) = unbounded::<notify::Result<notify::Event>>();
    let handler_tx = event_tx.clone();
    let watcher = match RecommendedWatcher::new(
        move |event: notify::Result<notify::Event>| {
            let _ = handler_tx.send(event);
        },
        notify::Config::default(),
    ) {
        Ok(watcher) => Some(watcher),
        Err(err) => {
            log::warn!("file watching is unavailable: {err}");
            None
        }
    };
    // Keeps `events` open when the watcher never started or its backend
    // stopped: a disconnected receiver is always ready and would spin the
    // select below.
    let _keepalive = event_tx;
    let mut owner = Owner {
        watcher,
        table: Table::default(),
        pending: HashSet::new(),
        deadline: None,
        debounce,
        retry_at: None,
        retry,
    };
    loop {
        let tick = match owner.deadline {
            Some(at) => crossbeam_channel::at(at),
            None => crossbeam_channel::never(),
        };
        let retry_tick = match owner.retry_deadline() {
            Some(at) => crossbeam_channel::at(at),
            None => crossbeam_channel::never(),
        };
        select! {
            recv(commands) -> command => match command {
                Ok(command) => {
                    if let Some(report) = owner.command(command) {
                        let _ = results.send(report);
                        let ring = waker.lock().clone();
                        ring();
                    }
                }
                // The Lua state is gone; dropping `owner` drops the watcher.
                Err(_) => return,
            },
            recv(events) -> event => {
                if let Ok(event) = event {
                    owner.event(event);
                }
            },
            recv(tick) -> _ => {
                let reports = owner.settle();
                if !reports.is_empty() {
                    for report in reports {
                        let _ = results.send(report);
                    }
                    let ring = waker.lock().clone();
                    ring();
                }
            },
            recv(retry_tick) -> _ => owner.rewatch(),
        }
    }
}

impl Owner {
    /// Apply `command`; a baseline is answered at once.
    fn command(&mut self, command: Command) -> Option<Observed> {
        match command {
            Command::Watch(file) => {
                let entry = self.table.files.entry(file.clone()).or_default();
                entry.refs += 1;
                if entry.refs == 1 {
                    self.rekey(&file);
                }
            }
            Command::Unwatch(file) => self.unwatch(&file),
            Command::Recheck(file) => {
                if self.table.files.contains_key(&file) {
                    self.queue(file);
                }
            }
            Command::Baseline(file) => {
                if self.table.files.contains_key(&file) {
                    let identity = look(&file)?;
                    return Some(Observed {
                        path: file,
                        identity,
                        baseline: true,
                    });
                }
            }
        }
        None
    }

    /// Release a reference on `file`. The last one forgets the file and
    /// drops the watches only it held.
    fn unwatch(&mut self, file: &Utf8Path) {
        let Some(entry) = self.table.files.get_mut(file) else {
            return;
        };
        entry.refs -= 1;
        if entry.refs > 0 {
            return;
        }
        let keys = std::mem::take(&mut entry.keys);
        self.table.files.remove(file);
        for key in &keys {
            if let Some(route) = self.table.unroute(key, file)
                && route.watching
            {
                self.stop(&key.0);
            }
        }
        self.table.retry.remove(file);
        self.pending.remove(file);
    }

    /// Point `file`'s routes at where events about it arrive now, making and
    /// emptying routes (and so taking and dropping watches) as that moves,
    /// retaking any watch refused before, and keep its place in the retry
    /// set current.
    fn rekey(&mut self, file: &Utf8Path) {
        let Some(entry) = self.table.files.get_mut(file) else {
            return;
        };
        let old = std::mem::take(&mut entry.keys);
        let keys = keys_for(file);
        // New routes first, so a directory both key sets share is never
        // unwatched only to be watched again.
        for key in keys.iter().filter(|key| !old.contains(key)) {
            self.table.route(key, file);
        }
        for key in old.iter().filter(|key| !keys.contains(key)) {
            if let Some(route) = self.table.unroute(key, file)
                && route.watching
            {
                self.stop(&key.0);
            }
        }
        let mut live = !keys.is_empty();
        for (dir, _) in &keys {
            live &= self.start(dir);
        }
        if live {
            self.table.retry.remove(file);
        } else {
            self.table.retry.insert(file.to_owned());
        }
        if let Some(entry) = self.table.files.get_mut(file) {
            entry.keys = keys;
        }
    }

    /// Take the non-recursive watch on `dir`'s route unless it is in place;
    /// true when it is. A refusal (the directory went away since it
    /// resolved, the inotify limit) leaves the route unwatched for the retry
    /// tick to try again.
    fn start(&mut self, dir: &Utf8Path) -> bool {
        let Some(route) = self.table.routes.get_mut(dir) else {
            return false;
        };
        if route.watching {
            return true;
        }
        let Some(watcher) = &mut self.watcher else {
            // No backend: nothing to take, and nothing a retry would change.
            route.watching = true;
            return true;
        };
        match watcher.watch(dir.as_std_path(), RecursiveMode::NonRecursive) {
            Ok(()) => route.watching = true,
            Err(err) if route.refused => log::debug!("still cannot watch {dir}: {err}"),
            Err(err) => {
                log::warn!("cannot watch {dir}: {err}");
                route.refused = true;
            }
        }
        route.watching
    }

    fn stop(&mut self, dir: &Utf8Path) {
        if let Some(watcher) = &mut self.watcher
            && let Err(err) = watcher.unwatch(dir.as_std_path())
        {
            log::debug!("cannot unwatch {dir}: {err}");
        }
    }

    fn event(&mut self, event: notify::Result<notify::Event>) {
        let event = match event {
            Ok(event) => event,
            Err(err) => {
                // An error in the stream may have lost events; looking at
                // everything is cheap and losing a change is not.
                log::debug!("file watcher error: {err}");
                self.queue_all();
                return;
            }
        };
        // Our own reads open and close files; only changes matter.
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        if event.need_rescan() {
            self.queue_all();
            return;
        }
        // A watched directory that went away, or moved, leaves a watch that
        // is dead or that follows the old inode elsewhere.
        let gone = matches!(
            event.kind,
            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        );
        for path in &event.paths {
            let Some(path) = Utf8Path::from_path(path) else {
                continue;
            };
            if gone && self.table.routes.contains_key(path) {
                self.lose(path);
                continue;
            }
            for file in self.table.routed(path) {
                self.queue(file);
            }
        }
    }

    /// Drop the route of a watched directory that went away or moved, at
    /// the event rather than at the look: a directory made again in its
    /// place by then has the same spelling, and re-keying would keep the
    /// dead watch. Its files lose the key, wait in the retry set, and are
    /// looked at, which reports the removal or re-keys them onto the new
    /// directory.
    fn lose(&mut self, dir: &Utf8Path) {
        let Some(route) = self.table.routes.remove(dir) else {
            return;
        };
        if route.watching
            && let Some(watcher) = &mut self.watcher
        {
            // Refused when the backend has already dropped the watch of a
            // deleted directory itself.
            let _ = watcher.unwatch(dir.as_std_path());
        }
        for (name, files) in route.names {
            for file in files {
                if let Some(entry) = self.table.files.get_mut(&file) {
                    entry
                        .keys
                        .retain(|(kept, kept_name)| kept != dir || *kept_name != name);
                }
                self.table.retry.insert(file.clone());
                self.queue(file);
            }
        }
    }

    fn queue_all(&mut self) {
        let files: Vec<Utf8PathBuf> = self.table.files.keys().cloned().collect();
        for file in files {
            self.queue(file);
        }
    }

    fn queue(&mut self, file: Utf8PathBuf) {
        if self.pending.is_empty() {
            self.deadline = Some(Instant::now() + self.debounce);
        }
        self.pending.insert(file);
    }

    /// Re-key and stat every queued file. The re-key comes first, so the
    /// table follows what the events were about — a retargeted symlink, a
    /// directory made again, a file that appeared — before the stat. The stat
    /// follows symlinks, as the load path does, so the identities compare
    /// equal to the ones buffers record.
    fn settle(&mut self) -> Vec<Observed> {
        self.deadline = None;
        let queued: Vec<Utf8PathBuf> = self.pending.drain().collect();
        queued
            .into_iter()
            .filter_map(|path| {
                self.rekey(&path);
                let identity = look(&path)?;
                Some(Observed {
                    path,
                    identity,
                    baseline: false,
                })
            })
            .collect()
    }

    /// When the retry set is next re-keyed: a retry interval after it was
    /// last, or after it gained its first file.
    fn retry_deadline(&mut self) -> Option<Instant> {
        if self.table.retry.is_empty() {
            self.retry_at = None;
        } else if self.retry_at.is_none() {
            self.retry_at = Some(Instant::now() + self.retry);
        }
        self.retry_at
    }

    /// Re-key every file waiting for a watch. One that has its watches now
    /// is queued, since it may have appeared or changed while unwatched.
    fn rewatch(&mut self) {
        self.retry_at = None;
        let waiting: Vec<Utf8PathBuf> = self.table.retry.iter().cloned().collect();
        for file in waiting {
            self.rekey(&file);
            if !self.table.retry.contains(&file) {
                self.queue(file);
            }
        }
    }
}

/// Stat `path`, following symlinks as the load path does so the identity
/// compares equal to the one a buffer records: `Some(None)` for no file,
/// `None` when the stat failed otherwise and there is nothing to report.
fn look(path: &Utf8Path) -> Option<Option<FileIdentity>> {
    match fs_err::metadata(path) {
        Ok(metadata) => Some(Some(FileIdentity::from_metadata(&metadata))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(None),
        Err(err) => {
            log::debug!("cannot stat {path}: {err}");
            None
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use iota_core::io::Expected;
    use iota_core::view::ViewId;

    use super::*;
    use crate::command::Dispatcher;
    use crate::io_effects::PendingContent;
    use crate::keymap::InputRouter;
    use crate::runtime::LuaRuntime;
    use crate::test_support::{TEST_CLIENT, cmd, setup, view_text};

    /// The owner thread never reaches Lua: its body takes the command
    /// channel, the result channel and the doorbell, and nothing else
    /// (docs/workspaces_sessions.org §10). Every `&Lua`-taking entry point
    /// of this module runs on the main thread. `Lua` is `Send` under mlua's
    /// `send` feature, so the compiler would let a parameter through; this
    /// coercion would not.
    #[test]
    fn the_owner_thread_takes_only_channels_and_the_waker() {
        let _: fn(&Receiver<Command>, &Sender<Observed>, &Mutex<Waker>, Duration, Duration) =
            owner_thread;
    }

    /// Two distinct identities on every platform: the files differ in
    /// length, since off Unix there is no inode and two writes inside one
    /// timestamp tick share an mtime.
    fn identities() -> (FileIdentity, FileIdentity) {
        let dir = tempfile::tempdir().unwrap();
        let identity = |name: &str| {
            let path = dir.path().join(name);
            fs_err::write(&path, name).unwrap();
            FileIdentity::from_metadata(&fs_err::metadata(&path).unwrap())
        };
        (identity("a"), identity("bb"))
    }

    fn evidence() -> Evidence {
        let (believed, _) = identities();
        Evidence {
            write: None,
            observed: Some(believed),
            believed: Some(believed),
            notified: None,
            rearms: 0,
        }
    }

    #[test]
    fn judge_reads_the_evidence() {
        let (old, new) = identities();
        let base = Evidence {
            observed: Some(new),
            believed: Some(old),
            ..evidence()
        };
        let cases: Vec<(&str, Evidence, Verdict)> = vec![
            ("unchanged", evidence(), Verdict::InSync),
            (
                "the file changed",
                base,
                Verdict::Drifted(DiskState::Changed),
            ),
            (
                "the file went away",
                Evidence {
                    observed: None,
                    ..base
                },
                Verdict::Drifted(DiskState::Removed),
            ),
            (
                "a file appeared where none was expected",
                Evidence {
                    believed: None,
                    ..base
                },
                Verdict::Drifted(DiskState::Changed),
            ),
            (
                "no file expected and none there",
                Evidence {
                    observed: None,
                    believed: None,
                    ..base
                },
                Verdict::InSync,
            ),
            (
                "the same change is not announced twice",
                Evidence {
                    notified: Some((Some(old), Some(new))),
                    ..base
                },
                Verdict::Announced,
            ),
            (
                "a removal is not announced twice",
                Evidence {
                    observed: None,
                    notified: Some((Some(old), None)),
                    ..base
                },
                Verdict::Announced,
            ),
            (
                "a further change is announced again",
                Evidence {
                    notified: Some((Some(old), None)),
                    ..base
                },
                Verdict::Drifted(DiskState::Changed),
            ),
            (
                "an announcement made against an older belief does not count",
                Evidence {
                    observed: None,
                    believed: Some(new),
                    notified: Some((Some(old), None)),
                    ..base
                },
                Verdict::Drifted(DiskState::Removed),
            ),
            (
                "a write in flight defers the judgement",
                Evidence {
                    write: Some(PendingWrite::InFlight),
                    ..base
                },
                Verdict::Rearm,
            ),
            (
                "a landed write is our own",
                Evidence {
                    write: Some(PendingWrite::Landed(new)),
                    ..base
                },
                Verdict::OwnWrite,
            ),
            (
                "a file other than the one a save landed defers the judgement",
                Evidence {
                    write: Some(PendingWrite::Landed(old)),
                    ..base
                },
                Verdict::Rearm,
            ),
            (
                "a write that never settles is judged like any other",
                Evidence {
                    write: Some(PendingWrite::InFlight),
                    rearms: MAX_REARMS,
                    ..base
                },
                Verdict::Drifted(DiskState::Changed),
            ),
            (
                "the cap does not turn our own landed write into a change",
                Evidence {
                    write: Some(PendingWrite::Landed(new)),
                    rearms: MAX_REARMS,
                    ..base
                },
                Verdict::OwnWrite,
            ),
            (
                "the file is back as the buffer knew it",
                Evidence {
                    observed: Some(old),
                    notified: Some((Some(old), None)),
                    ..base
                },
                Verdict::InSync,
            ),
        ];
        for (name, evidence, want) in cases {
            assert_eq!(judge(&evidence), want, "{name}");
        }
    }

    #[test]
    fn the_table_routes_events_by_directory_and_name() {
        let mut table = Table::default();
        let key = |dir: &str, name: &str| (Utf8PathBuf::from(dir), name.to_owned());
        let a = Utf8PathBuf::from("/real/a");
        let alias = Utf8PathBuf::from("/link/a");
        let b = Utf8PathBuf::from("/real/b");
        assert!(
            table.route(&key("/real", "a"), &a),
            "the first name makes the route"
        );
        assert!(
            !table.route(&key("/real", "a"), &alias),
            "one name through two spellings"
        );
        assert!(!table.route(&key("/real", "b"), &b));

        let routed = |table: &Table, path: &str| {
            let mut files = table.routed(Utf8Path::new(path));
            files.sort();
            files
        };
        assert_eq!(routed(&table, "/real/a"), vec![alias.clone(), a.clone()]);
        assert_eq!(routed(&table, "/real/b"), vec![b.clone()]);
        assert!(routed(&table, "/real/other").is_empty());
        assert!(
            routed(&table, "/link/a").is_empty(),
            "events arrive under the resolved spelling"
        );
        assert_eq!(
            routed(&table, "/real"),
            vec![alias.clone(), a.clone(), b.clone()],
            "the directory itself"
        );

        assert!(
            table.unroute(&key("/real", "a"), &alias).is_none(),
            "`a` is still routed"
        );
        assert_eq!(routed(&table, "/real/a"), vec![a.clone()]);
        assert!(
            table.unroute(&key("/real", "a"), &a).is_none(),
            "`b` remains"
        );
        assert!(routed(&table, "/real/a").is_empty());
        assert!(table.unroute(&key("/real", "missing"), &a).is_none());
        assert!(table.unroute(&key("/elsewhere", "b"), &b).is_none());
        assert!(
            table.unroute(&key("/real", "b"), &b).is_some(),
            "the last name empties the route"
        );
        assert!(table.routes.is_empty());
        assert!(routed(&table, "/real").is_empty());
    }

    /// A symlinked directory resolves to its target; a symlinked file is
    /// reached through its own directory and its target's.
    #[cfg(unix)]
    #[test]
    fn keys_are_the_filesystem_s_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(fs_err::canonicalize(dir.path()).unwrap()).unwrap();
        let real = root.join("real");
        fs_err::create_dir(&real).unwrap();
        fs_err::os::unix::fs::symlink(&real, root.join("link")).unwrap();
        fs_err::write(real.join("target.txt"), "").unwrap();
        fs_err::os::unix::fs::symlink(real.join("target.txt"), root.join("file.txt")).unwrap();
        let key = |dir: &Utf8Path, name: &str| (dir.to_owned(), name.to_owned());

        assert_eq!(
            keys_for(&root.join("link/new.txt")),
            vec![key(&real, "new.txt")],
            "a file not there yet, through a linked directory"
        );
        assert_eq!(
            keys_for(&real.join("target.txt")),
            vec![key(&real, "target.txt")]
        );
        assert_eq!(
            keys_for(&root.join("file.txt")),
            vec![key(&root, "file.txt"), key(&real, "target.txt")]
        );
        assert!(
            keys_for(&root.join("missing/a.txt")).is_empty(),
            "no directory: unanchored"
        );
    }

    struct Fixture {
        rt: LuaRuntime,
        d: Dispatcher,
        r: InputRouter,
        v: ViewId,
        dir: tempfile::TempDir,
        /// How many times the doorbell rang.
        rings: Arc<AtomicUsize>,
    }

    /// A full runtime whose watcher debounces for 20 ms and retries files
    /// with no watch every 50 ms. The default policy is removed so it does
    /// not reload the buffers under test: these tests check the hook, not
    /// what the policy does in response. `seen` collects `kind path`.
    fn fixture() -> Fixture {
        let (rt, d, r, v) = setup();
        install_with_timings(
            rt.lua(),
            Duration::from_millis(20),
            Duration::from_millis(50),
        );
        let rings = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&rings);
        set_waker(
            rt.lua(),
            Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        );
        rt.exec(
            r#"
            pcall(iota.hook.remove, "file-changed", "recovery.autoread")
            seen = {}
            iota.hook.add("file-changed", function(ev)
              seen[#seen + 1] = ev.kind .. " " .. ev.path
            end)
            "#,
        )
        .unwrap();
        Fixture {
            rt,
            d,
            r,
            v,
            dir: tempfile::tempdir().unwrap(),
            rings,
        }
    }

    /// Pump the dispatcher until every parked command has resumed.
    async fn drive_io(rt: &LuaRuntime, d: &mut Dispatcher) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while d.parked_count() > 0 {
            d.pump(rt.lua()).unwrap();
            if d.parked_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(Instant::now() < deadline, "io command never completed");
        }
    }

    impl Fixture {
        fn path(&self, name: &str) -> String {
            format!("{}/{name}", self.dir.path().display())
        }

        fn write(&self, name: &str, text: &str) -> String {
            let path = self.path(name);
            fs_err::write(&path, text).unwrap();
            path
        }

        /// Open a new file into the startup view as the global `BUF`, and
        /// report the paths the way the server's segment tail does. Returns
        /// the path as the buffer stores it, with its watch established.
        async fn open(&mut self, name: &str, text: &str) -> String {
            let path = self.write(name, text);
            cmd(&mut self.r, &self.rt, &mut self.d, self.v, "edit", &[&path]);
            drive_io(&self.rt, &mut self.d).await;
            note_paths(self.rt.lua());
            self.rt.lua().globals().set("PATH", path).unwrap();
            self.rt.exec("BUF = iota.buffer.find(PATH)").unwrap();
            let stored: String = self.rt.eval("return BUF:file_path()").unwrap();
            self.watched(&stored).await;
            stored
        }

        /// Wait until the owner thread has taken the watch on `path`'s
        /// directory: it handles commands in order, so the report of a
        /// `Recheck` sent now proves the earlier `Watch` is in place, and the
        /// test's writes start from a settled baseline.
        async fn watched(&self, path: &str) {
            let rung = self.rings.load(Ordering::SeqCst);
            self.rt
                .lua()
                .app_data_mut::<WatchState>()
                .unwrap()
                .send(Command::Recheck(io_effects::resolve_path(path)));
            self.until("the watch to be established", |f| {
                f.rings.load(Ordering::SeqCst) > rung
            })
            .await;
        }

        fn disk_state(&self) -> String {
            self.rt.eval("return BUF:disk_state()").unwrap()
        }

        fn seen(&self) -> Vec<String> {
            self.rt.eval("return seen").unwrap()
        }

        fn buffer_id(&self) -> BufferId {
            let editor = self.rt.lua().app_data_ref::<Editor>().unwrap();
            editor
                .buffer_ids()
                .find(|&id| editor.buffer(id).unwrap().file_path().is_some())
                .unwrap()
        }

        fn rearms(&self) -> u32 {
            let state = self.rt.lua().app_data_ref::<WatchState>().unwrap();
            state.rearms.values().copied().max().unwrap_or(0)
        }

        fn tracked(&self) -> usize {
            let state = self.rt.lua().app_data_ref::<WatchState>().unwrap();
            state.tracked.len()
        }

        /// Drain until `done` holds, and return the buffers the hook fired
        /// for meanwhile.
        async fn until(&self, what: &str, done: impl Fn(&Fixture) -> bool) -> Vec<BufferId> {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut fired = Vec::new();
            loop {
                fired.extend(drain(self.rt.lua()));
                if done(self) {
                    return fired;
                }
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        /// Keep draining for a while, for the assertions that something does
        /// not happen: the watcher reports within a debounce or two, so
        /// "nothing fired" here means within a window of several debounces.
        async fn grace(&self) {
            let until = Instant::now() + Duration::from_millis(150);
            while Instant::now() < until {
                drain(self.rt.lua());
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        /// Type into `BUF` and save it, and let the write land without
        /// resuming the command: the watcher looks at the file and `drain`
        /// judges it in the window where the write has landed and
        /// `commit_save` has not run. [`drive_io`] commits.
        async fn save_before_commit(&mut self, path: &str) {
            self.r
                .feed_text(self.rt.lua(), &mut self.d, TEST_CLIENT, self.v, "typed ")
                .unwrap();
            cmd(&mut self.r, &self.rt, &mut self.d, self.v, "save", &[]);
            self.until("the write to land", |f| {
                io_effects::pending_writes(f.rt.lua()) == 0
            })
            .await;
            // A look taken now reports the landed file, whether or not the
            // save's own events were settled before it landed.
            self.watched(path).await;
            self.until("the landed write to be judged", |f| f.rearms() == 0)
                .await;
            self.grace().await;
            assert_eq!(self.d.parked_count(), 1, "the save is not committed");
        }
    }

    #[tokio::test]
    async fn no_thread_starts_until_a_file_is_watched() {
        let mut f = fixture();
        note_paths(f.rt.lua());
        {
            let state = f.rt.lua().app_data_ref::<WatchState>().unwrap();
            assert!(state.commands.is_none(), "a scratch buffer needs no watch");
        }
        f.open("a.txt", "one\n").await;
        let state = f.rt.lua().app_data_ref::<WatchState>().unwrap();
        assert!(state.commands.is_some());
    }

    #[tokio::test]
    async fn an_external_write_fires_modified_once_and_flags_the_buffer() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        assert_eq!(f.disk_state(), "in_sync");

        fs_err::write(&path, "two words\n").unwrap();
        let fired = f.until("the hook", |f| !f.seen().is_empty()).await;

        assert_eq!(fired, vec![f.buffer_id()]);
        assert_eq!(f.seen(), vec![format!("modified {path}")]);
        assert_eq!(f.disk_state(), "changed");
        assert_eq!(view_text(&f.rt, f.v), "one\n", "the watcher never edits");

        // A second event for the same identity: a permission change touches
        // the directory entry's metadata but not what the identity records.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let rung = f.rings.load(Ordering::SeqCst);
            fs_err::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            f.until("the second report", |f| {
                f.rings.load(Ordering::SeqCst) > rung
            })
            .await;
            drain(f.rt.lua());
            assert_eq!(f.seen().len(), 1, "once per disk state: {:?}", f.seen());
            assert_eq!(f.disk_state(), "changed");
        }
    }

    /// A change landing after the load recorded the file but before the
    /// watch exists raises no event; the one look `note_paths` takes when it
    /// starts watching a loaded file still sees it.
    #[tokio::test]
    async fn a_change_before_the_watch_is_seen() {
        let mut f = fixture();
        let path = f.write("a.txt", "one\n");
        cmd(&mut f.r, &f.rt, &mut f.d, f.v, "edit", &[&path]);
        drive_io(&f.rt, &mut f.d).await;
        f.rt.lua().globals().set("PATH", path.as_str()).unwrap();
        f.rt.exec("BUF = iota.buffer.find(PATH)").unwrap();

        fs_err::write(&path, "two words\n").unwrap();
        note_paths(f.rt.lua());
        f.until("the hook", |f| !f.seen().is_empty()).await;

        assert_eq!(f.seen(), vec![format!("modified {path}")]);
        assert_eq!(f.disk_state(), "changed");
    }

    /// A buffer rebound to a path it never read gets no first look: whatever
    /// is there would read as a change the moment it was watched.
    #[tokio::test]
    async fn a_rebound_buffer_is_not_judged_until_its_file_moves() {
        let f = fixture();
        let path = f.write("a.txt", "on disk\n");
        f.rt.lua().globals().set("PATH", path.as_str()).unwrap();
        f.rt.exec("BUF = iota.create_buffer('scratch'); BUF:set_file_path(PATH)")
            .unwrap();
        note_paths(f.rt.lua());
        f.grace().await;
        assert!(f.seen().is_empty(), "{:?}", f.seen());
    }

    /// The rebound buffer's baseline holds when the file is looked at with
    /// no change behind the look — a rescan, or FSEvents reporting a write
    /// from just before the watch began — and a real change still reads as
    /// one.
    #[tokio::test]
    async fn a_look_at_a_rebound_buffers_unchanged_file_is_not_news() {
        let f = fixture();
        let path = f.write("a.txt", "on disk\n");
        f.rt.lua().globals().set("PATH", path.as_str()).unwrap();
        f.rt.exec("BUF = iota.create_buffer('scratch'); BUF:set_file_path(PATH)")
            .unwrap();
        note_paths(f.rt.lua());
        f.watched(&path).await;
        f.grace().await;
        assert!(f.seen().is_empty(), "{:?}", f.seen());

        fs_err::write(&path, "changed since the rebind\n").unwrap();
        f.until("the hook", |f| !f.seen().is_empty()).await;
        assert_eq!(f.seen(), vec![format!("modified {path}")]);
    }

    /// Twice: a watch on the file itself would follow the inode the first
    /// replacement retired, and miss the second.
    #[tokio::test]
    async fn every_rename_replacement_is_seen() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;

        for (round, text) in [(1, "replaced by a rename\n"), (2, "and again\n")] {
            let temp = f.write("a.txt.tmp", text);
            fs_err::rename(&temp, &path).unwrap();
            f.until("the hook", |f| f.seen().len() == round).await;
        }

        assert_eq!(f.seen(), vec![format!("modified {path}"); 2]);
        assert_eq!(f.disk_state(), "changed");
    }

    #[tokio::test]
    async fn removal_fires_removed_and_the_file_returning_clears_the_flag() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        let aside = f.path("aside.txt");

        fs_err::rename(&path, &aside).unwrap();
        f.until("the removal", |f| !f.seen().is_empty()).await;
        assert_eq!(f.seen(), vec![format!("removed {path}")]);
        assert_eq!(f.disk_state(), "removed");

        // The very file that was there: same identity, so the buffer is back
        // in sync and nothing is announced.
        fs_err::rename(&aside, &path).unwrap();
        f.until("the flag to clear", |f| f.disk_state() == "in_sync")
            .await;
        f.grace().await;
        assert_eq!(f.seen().len(), 1, "{:?}", f.seen());
        assert_eq!(view_text(&f.rt, f.v), "one\n");
    }

    #[tokio::test]
    async fn our_own_save_never_fires() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        let rung = f.rings.load(Ordering::SeqCst);
        f.r.feed_text(f.rt.lua(), &mut f.d, TEST_CLIENT, f.v, "typed ")
            .unwrap();

        cmd(&mut f.r, &f.rt, &mut f.d, f.v, "save", &[]);
        drive_io(&f.rt, &mut f.d).await;
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "typed one\n");

        // The save's rename is a watched event; wait for it to be reported
        // and judged, then keep looking for a late hook.
        f.until("the save to be reported", |f| {
            f.rings.load(Ordering::SeqCst) > rung && f.rearms() == 0
        })
        .await;
        f.grace().await;
        assert!(f.seen().is_empty(), "{:?}", f.seen());
        assert_eq!(f.disk_state(), "in_sync");
    }

    #[tokio::test]
    async fn a_write_in_flight_re_arms_and_a_landed_one_with_the_observed_identity_is_skipped() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        let raw = Utf8PathBuf::from(&path);
        let token = io_effects::stage_write(
            f.rt.lua(),
            f.buffer_id(),
            raw.clone(),
            0,
            PendingContent::Bytes(Vec::new()),
            Expected::Any,
        )
        .unwrap()
        .unwrap();

        // Something else lands on the path while our write is pending: the
        // watcher keeps looking, and does not announce it.
        fs_err::write(&path, "two words\n").unwrap();
        f.until("a re-check", |f| f.rearms() >= 2).await;
        assert!(f.seen().is_empty(), "{:?}", f.seen());

        // The write lands what is on disk; its commit has not run. That is
        // our own write, not a change.
        let landed = FileIdentity::from_metadata(&fs_err::metadata(&path).unwrap());
        io_effects::finish_write(
            &io_effects::handle(f.rt.lua()).unwrap(),
            token,
            &raw,
            Some(landed),
        );
        f.until("the write to be recognised", |f| f.rearms() == 0)
            .await;
        f.grace().await;
        assert!(f.seen().is_empty(), "{:?}", f.seen());
        assert_eq!(f.disk_state(), "in_sync");
        io_effects::consume_write(f.rt.lua(), token).unwrap();
    }

    #[tokio::test]
    async fn note_paths_follows_a_rebind_and_forgets_closed_and_pathless_buffers() {
        let mut f = fixture();
        let a = f.open("a.txt", "one\n").await;
        let b = f.path("b.txt");

        f.rt.lua().globals().set("OTHER", b.as_str()).unwrap();
        f.rt.exec("BUF:set_file_path(OTHER)").unwrap();
        note_paths(f.rt.lua());
        assert_eq!(f.tracked(), 1);
        f.watched(&b).await;

        fs_err::write(&a, "the old path changes\n").unwrap();
        fs_err::write(&b, "the new path is created\n").unwrap();
        f.until("the hook", |f| !f.seen().is_empty()).await;
        f.grace().await;
        assert_eq!(
            f.seen(),
            vec![format!("modified {b}")],
            "nothing for the old path"
        );

        f.rt.exec("BUF:set_file_path(nil)").unwrap();
        note_paths(f.rt.lua());
        assert_eq!(f.tracked(), 0, "a pathless buffer is not watched");

        let c = f.path("c.txt");
        let closed = {
            let mut editor = f.rt.lua().app_data_mut::<Editor>().unwrap();
            let id = editor.create_buffer_from_text("");
            editor
                .buffer_mut(id)
                .unwrap()
                .set_file_path(Some(Utf8PathBuf::from(&c)));
            id
        };
        note_paths(f.rt.lua());
        assert_eq!(f.tracked(), 1);
        f.watched(&c).await;
        f.rt.lua()
            .app_data_mut::<Editor>()
            .unwrap()
            .close_buffer(closed);
        note_paths(f.rt.lua());
        assert_eq!(f.tracked(), 0, "a closed buffer is forgotten");

        fs_err::write(&c, "written after the close\n").unwrap();
        f.grace().await;
        assert_eq!(f.seen().len(), 1, "{:?}", f.seen());
    }

    /// A watch dies with the directory it was taken on: a directory removed
    /// and later made again (a branch switch) is watched afresh once the
    /// retry tick finds it.
    #[tokio::test]
    async fn a_directory_removed_and_made_again_is_watched_again() {
        let mut f = fixture();
        fs_err::create_dir(f.path("sub")).unwrap();
        let path = f.open("sub/a.txt", "one\n").await;

        fs_err::remove_dir_all(f.path("sub")).unwrap();
        f.until("the removal", |f| !f.seen().is_empty()).await;
        assert_eq!(f.seen(), vec![format!("removed {path}")]);
        assert_eq!(f.disk_state(), "removed");

        fs_err::create_dir(f.path("sub")).unwrap();
        fs_err::write(&path, "two words\n").unwrap();
        f.until("the file's return", |f| f.seen().len() == 2).await;
        assert_eq!(f.seen()[1], format!("modified {path}"));
        assert_eq!(f.disk_state(), "changed");
    }

    /// A directory replaced faster than the debounce has the same spelling
    /// by the time its files are looked at, so its route goes at the event:
    /// otherwise the look would keep the old watch, dead (removed) or
    /// following the old directory (moved aside).
    ///
    /// Not on Windows: `ReadDirectoryChangesW` reports changes inside the
    /// watched directory and nothing about the directory itself, so no event
    /// names the route and the dead watch stays (KNOWN-ISSUES.org).
    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_directory_replaced_within_the_debounce_is_watched_afresh() {
        let mut f = fixture();
        let sub = f.path("sub");
        fs_err::create_dir(&sub).unwrap();
        let path = f.open("sub/a.txt", "one\n").await;

        let rounds = [
            (None, "removed and made again\n"),
            (Some(f.path("aside")), "moved aside and made again\n"),
        ];
        for (round, (aside, text)) in rounds.into_iter().enumerate() {
            match aside {
                Some(aside) => fs_err::rename(&sub, aside).unwrap(),
                None => fs_err::remove_dir_all(&sub).unwrap(),
            }
            fs_err::create_dir(&sub).unwrap();
            fs_err::write(&path, text).unwrap();
            f.until("the new file", |f| f.seen().len() == 2 * round + 1)
                .await;
            // Only a watch on the new directory sees this one.
            fs_err::write(&path, "a later write\n".repeat(round + 1)).unwrap();
            f.until("the later write", |f| f.seen().len() == 2 * round + 2)
                .await;
        }
        assert_eq!(f.seen(), vec![format!("modified {path}"); 4]);
    }

    /// A buffer for a new file in a directory not made yet has nothing to
    /// watch; the retry tick watches it once the directory appears.
    #[tokio::test]
    async fn a_file_whose_directory_appears_later_is_watched_then() {
        let mut f = fixture();
        let path = f.path("later/a.txt");
        cmd(&mut f.r, &f.rt, &mut f.d, f.v, "edit", &[&path]);
        drive_io(&f.rt, &mut f.d).await;
        note_paths(f.rt.lua());
        f.rt.lua().globals().set("PATH", path.as_str()).unwrap();
        f.rt.exec("BUF = iota.buffer.find(PATH)").unwrap();
        f.watched(&path).await;
        assert!(f.seen().is_empty(), "{:?}", f.seen());

        fs_err::create_dir(f.path("later")).unwrap();
        fs_err::write(&path, "made elsewhere\n").unwrap();
        f.until("the hook", |f| !f.seen().is_empty()).await;
        assert_eq!(f.seen(), vec![format!("modified {path}")]);
        assert_eq!(f.disk_state(), "changed");
    }

    /// One directory through a symlink and through its target: one kernel
    /// watch, reported under one spelling, reaches the files named through
    /// either, and releasing one spelling keeps the other watched.
    #[cfg(unix)]
    #[tokio::test]
    async fn two_spellings_of_one_directory_share_its_watch() {
        let mut f = fixture();
        fs_err::create_dir(f.path("real")).unwrap();
        fs_err::os::unix::fs::symlink(f.path("real"), f.path("link")).unwrap();
        let a = f.open("real/a.txt", "a\n").await;
        let b = f.open("link/b.txt", "b\n").await;

        fs_err::write(&a, "a changed\n").unwrap();
        f.until("a's hook", |f| f.seen().len() == 1).await;
        fs_err::write(&b, "b changed\n").unwrap();
        f.until("b's hook", |f| f.seen().len() == 2).await;
        assert_eq!(
            f.seen(),
            vec![format!("modified {a}"), format!("modified {b}")]
        );

        f.rt.exec("BUF:close()").unwrap();
        note_paths(f.rt.lua());
        assert_eq!(f.tracked(), 1);
        f.watched(&a).await;
        fs_err::write(&a, "a changed again\n").unwrap();
        f.until("a's second hook", |f| f.seen().len() == 3).await;
        assert_eq!(f.seen()[2], format!("modified {a}"));
    }

    /// A symlinked file is watched at its target as well: a write through
    /// the target's directory changes nothing in the link's.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_write_to_a_symlinked_file_s_target_is_seen() {
        let mut f = fixture();
        fs_err::create_dir(f.path("elsewhere")).unwrap();
        let target = f.write("elsewhere/real.txt", "");
        fs_err::os::unix::fs::symlink(&target, f.path("link.txt")).unwrap();
        let path = f.open("link.txt", "one\n").await;

        fs_err::write(&target, "two words\n").unwrap();
        f.until("the hook", |f| !f.seen().is_empty()).await;
        assert_eq!(f.seen(), vec![format!("modified {path}")]);
        assert_eq!(f.disk_state(), "changed");
    }

    /// A symlink pointed somewhere else is followed: the look its event
    /// causes re-keys the file onto the new target's directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_retargeted_symlink_is_followed() {
        let mut f = fixture();
        fs_err::create_dir(f.path("one")).unwrap();
        fs_err::create_dir(f.path("two")).unwrap();
        let first = f.write("one/a.txt", "");
        let second = f.write("two/b.txt", "the second target\n");
        fs_err::os::unix::fs::symlink(&first, f.path("link.txt")).unwrap();
        let path = f.open("link.txt", "one\n").await;

        // A new link renamed over the old, as an atomic replace does.
        fs_err::os::unix::fs::symlink(&second, f.path("link.tmp")).unwrap();
        fs_err::rename(f.path("link.tmp"), &path).unwrap();
        f.until("the retarget", |f| !f.seen().is_empty()).await;

        fs_err::write(&second, "written through the new target\n").unwrap();
        f.until("the new target's write", |f| f.seen().len() == 2)
            .await;
        assert_eq!(f.seen(), vec![format!("modified {path}"); 2]);
    }

    /// The window the landed identity covers: the save's write has landed
    /// and is judged before `commit_save` records it, then committed.
    #[tokio::test]
    async fn our_own_save_judged_before_its_commit_never_fires() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;

        f.save_before_commit(&path).await;
        assert!(f.seen().is_empty(), "{:?}", f.seen());
        assert_eq!(f.disk_state(), "in_sync");

        drive_io(&f.rt, &mut f.d).await;
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "typed one\n");
        f.grace().await;
        assert!(f.seen().is_empty(), "{:?}", f.seen());
        assert_eq!(f.disk_state(), "in_sync");
    }

    /// A save-as moves the watch to the new file as it commits: neither its own
    /// write nor the file it left is announced, and the new file is watched
    /// from then on.
    #[tokio::test]
    async fn a_save_as_never_fires_and_moves_the_watch() {
        let mut f = fixture();
        let a = f.open("a.txt", "one\n").await;
        let b = f.path("b.txt");
        cmd(&mut f.r, &f.rt, &mut f.d, f.v, "save", &[&b]);
        note_paths(f.rt.lua());
        drive_io(&f.rt, &mut f.d).await;
        note_paths(f.rt.lua());
        f.watched(&b).await;
        f.grace().await;
        assert!(f.seen().is_empty(), "{:?}", f.seen());
        assert_eq!(f.disk_state(), "in_sync");

        fs_err::write(&a, "the old file moves on\n").unwrap();
        fs_err::write(&b, "someone else's\n").unwrap();
        f.until("the hook", |f| !f.seen().is_empty()).await;
        f.grace().await;
        assert_eq!(f.seen(), vec![format!("modified {b}")]);
    }

    /// Until it commits, a save-as leaves the buffer watching its own file.
    #[tokio::test]
    async fn a_failed_save_as_keeps_the_watch_on_the_old_file() {
        let mut f = fixture();
        let a = f.open("a.txt", "one\n").await;
        let nowhere = f.path("missing/b.txt");
        cmd(&mut f.r, &f.rt, &mut f.d, f.v, "save", &[&nowhere]);
        drive_io(&f.rt, &mut f.d).await;
        note_paths(f.rt.lua());

        fs_err::write(&a, "two words\n").unwrap();
        f.until("the hook", |f| !f.seen().is_empty()).await;

        assert_eq!(f.seen(), vec![format!("modified {a}")]);
    }

    /// An announcement counts only while the buffer's belief is the one it
    /// was made against: a save judged before its commit never brings the
    /// buffer back in sync through the watcher, yet the commit changes the
    /// belief, so the same removal happening again is announced.
    #[tokio::test]
    async fn a_removal_after_a_save_is_announced_again() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;

        fs_err::rename(&path, f.path("aside.txt")).unwrap();
        f.until("the removal", |f| !f.seen().is_empty()).await;
        assert_eq!(f.disk_state(), "removed");

        f.save_before_commit(&path).await;
        drive_io(&f.rt, &mut f.d).await;
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "typed one\n");
        assert_eq!(f.disk_state(), "in_sync", "the commit records the file");

        fs_err::rename(&path, f.path("aside again.txt")).unwrap();
        f.until("the second removal", |f| f.seen().len() == 2).await;
        assert_eq!(f.seen(), vec![format!("removed {path}"); 2]);
        assert_eq!(f.disk_state(), "removed");
    }
}
