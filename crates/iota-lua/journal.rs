//! The crash-recovery journal (`docs/workspaces_sessions.org` WS-19..WS-21,
//! §6.1): a content snapshot of every modified buffer under
//! `<state>/journal/`, written on an idle-driven Rust timer and removed on
//! every transition to clean.
//!
//! The AL1-1 wake-source pattern shared with `lsp` and `watch`: `install`,
//! `set_waker`, a per-segment `note_edits` sweep, and a `drain` on the
//! doorbell. `flush` runs as the serve loop ends (hot exit), and a command that
//! is about to end it flushes first and waits for the writes, so that when it
//! tells the user what was kept, it has checked that on disk (WS-21).
//!
//! A process owns the journals it wrote — named for its instance — and the
//! foreign ones it adopted by recovering them (WS-22); it writes and removes
//! only those, and only the others are ever listed for recovery. Writes and
//! removals are jobs on the scheduler, outside any command, so the `C-g`
//! sweep never touches them; each claims its file in the io staging's
//! in-flight set, which keeps one writer per file and makes the shutdown
//! drain wait for it. The jobs capture the staging handle, a channel and the
//! doorbell, never the `Lua`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use camino::{Utf8Path, Utf8PathBuf};
use crossbeam_channel::{Receiver, Sender, unbounded};
use iota_core::buffer::{Buffer, BufferId};
use iota_core::edit::EditOp;
use iota_core::editor::Editor;
use iota_core::io::{
    self as core_io, FileIdentity, JOURNAL_TEXT_CAP, Journal, JournalHeader, JournalKind,
};
use iota_core::textstore::TextStore;
use mlua::{Function, IntoLuaMulti, Lua, Table, UserDataRef, Value};
use slotmap::Key;
use tokio::sync::watch;

use crate::buffer::BufferHandle;
use crate::io_effects::{self, IoStaging};
use crate::paths::fnv1a_64;
use crate::scheduler::Scheduler;
use crate::ui::{self, UiEffect};
use crate::view::io_refusal;

/// How long every buffer must sit unchanged before the journal writes
/// (WS-20).
pub const JOURNAL_IDLE: Duration = Duration::from_secs(3);

/// The longest a change waits for its journal while changes keep coming.
pub const JOURNAL_CEILING: Duration = Duration::from_secs(30);

/// The doorbell rung by the tick timer and finished jobs (as in `lsp`).
type Waker = Arc<dyn Fn() + Send + Sync>;

/// Installs so far in this process, so two runtimes in one test binary
/// never share an instance.
static INSTALLS: AtomicU64 = AtomicU64::new(0);

/// How often the journals are looked at again while a buffer has unsaved text
/// and nothing changes.
const JOURNAL_RECHECK: Duration = Duration::from_secs(30);

/// The longest a quit waits for the journal's writes (WS-21).
const FLUSH_WAIT: Duration = Duration::from_secs(5);

/// The newest journal write spawned for a buffer.
#[derive(Clone, Copy)]
struct Written {
    /// The buffer version it snapshots.
    version: u64,
    /// The write has finished and the file held this version when it did.
    landed: bool,
}

/// What the journal knows of one open buffer.
struct Entry {
    /// The buffer version the last sweep saw.
    seen_version: u64,
    /// The path the last sweep saw. A save-as moves a buffer to another file
    /// without changing its version, and a journal is offered back by path.
    seen_path: Option<Utf8PathBuf>,
    /// The newest write to `file`. It is `None` when `file` is not known to
    /// hold any version of the buffer, and the buffer then goes to the next
    /// tick. Only a write sets it: a buffer the policy declined, or that cannot
    /// be journaled, is considered again, since the setting, the policy or the
    /// buffer's size may have changed without any edit.
    written: Option<Written>,
    /// The journal this process wrote or adopted for the buffer. Set when
    /// the write is spawned, so a sweep that finds the buffer clean before
    /// it lands still removes it.
    file: Option<Utf8PathBuf>,
    /// The version whose write failed last, and why; cleared by a write that
    /// lands.
    failed: Option<(u64, String)>,
    /// The size-cap report went out; it is made once per buffer.
    cap_reported: bool,
    /// The unjournalable path was logged; it is logged once per buffer.
    path_logged: bool,
}

impl Entry {
    fn new(version: u64, path: Option<&Utf8Path>) -> Self {
        Self {
            seen_version: version,
            seen_path: path.map(Utf8Path::to_owned),
            written: None,
            file: None,
            failed: None,
            cap_reported: false,
            path_logged: false,
        }
    }

    /// Keep the buffer's text out of the journal from here on. Returns the file
    /// it leaves behind, which would otherwise go on offering older text than
    /// the buffer's as its unsaved changes.
    fn give_up(&mut self) -> Option<Utf8PathBuf> {
        self.written = None;
        self.failed = None;
        self.file.take()
    }

    /// Whether a write of `version` has landed.
    fn landed_at(&self, version: u64) -> bool {
        self.written
            .is_some_and(|written| written.landed && written.version == version)
    }
}

/// What a journal job reports to the main thread.
enum Outcome {
    Write(WriteOutcome),
    /// The buffer's journal is no longer on disk: another server on the
    /// workspace recovered it and removed it, or somebody cleaned up.
    Vanished {
        buffer: BufferId,
        file: Utf8PathBuf,
    },
}

/// Counts a journal job for [`settled`] while it lives, however it ends.
struct JobGuard(Arc<watch::Sender<usize>>);

impl JobGuard {
    fn new(jobs: &Arc<watch::Sender<usize>>) -> Self {
        jobs.send_modify(|count| *count += 1);
        Self(Arc::clone(jobs))
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

/// A finished journal write, for the drain.
struct WriteOutcome {
    buffer: BufferId,
    /// The buffer version the write snapshots.
    version: u64,
    file: Utf8PathBuf,
    /// The buffer's previous journal, removed once this one has landed so
    /// the text is on disk somewhere throughout.
    replaces: Option<Utf8PathBuf>,
    result: Result<(), String>,
}

struct JournalState {
    scheduler: Arc<Scheduler>,
    waker: Waker,
    /// This process's part of every journal name it writes.
    instance: String,
    idle: Duration,
    ceiling: Duration,
    /// How long a command's flush waits for its writes.
    flush_wait: Duration,
    cap: usize,
    entries: HashMap<BufferId, Entry>,
    /// The first change since the last tick, which the ceiling counts from.
    first_pending: Option<Instant>,
    /// When the next tick is due; `None` with nothing pending.
    deadline: Option<Instant>,
    /// When to look at the journals again with nothing changed: while any
    /// buffer has unsaved text, its journal may have vanished, its write may
    /// have failed, or the policy may answer differently.
    recheck_at: Option<Instant>,
    /// When the one outstanding timer rings.
    timer_at: Option<Instant>,
    /// Journals this process gave up, waiting for a removal job.
    orphans: Vec<Utf8PathBuf>,
    /// Foreign journals this process recovered: its own from then on.
    adopted: HashSet<Utf8PathBuf>,
    outcomes_tx: Sender<Outcome>,
    outcomes: Receiver<Outcome>,
    /// How many write and removal jobs are running.
    jobs: Arc<watch::Sender<usize>>,
    /// The zero of the clock a command's flush counts its wait on.
    epoch: Instant,
    /// A write failure was reported; later ones are only logged.
    failure_reported: bool,
}

impl JournalState {
    /// Move the deadline for a change at `now`: idle after the latest,
    /// capped at the ceiling after the first. The timer outstanding for an
    /// earlier deadline stays, and re-arms when it rings early.
    fn note_change(&mut self, now: Instant) {
        let first = *self.first_pending.get_or_insert(now);
        let deadline = (now + self.idle).min(first + self.ceiling);
        self.deadline = Some(deadline);
        self.arm_timer();
    }

    /// Have a timer ring by the earlier of the tick and the recheck.
    fn arm_timer(&mut self) {
        let next = match (self.deadline, self.recheck_at) {
            (Some(a), Some(b)) => a.min(b),
            (Some(at), None) | (None, Some(at)) => at,
            (None, None) => return,
        };
        if self.timer_at.is_none_or(|at| at > next) {
            self.start_timer(next);
        }
    }

    fn start_timer(&mut self, at: Instant) {
        self.timer_at = Some(at);
        let waker = Arc::clone(&self.waker);
        self.scheduler.spawn(move |_cancel| async move {
            tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
            waker();
            Ok(())
        });
    }

    /// Give up `file`, unless a buffer still names it as its journal.
    fn orphan(&mut self, file: Utf8PathBuf) {
        let named = self
            .entries
            .values()
            .any(|entry| entry.file.as_ref() == Some(&file));
        if !named && !self.orphans.contains(&file) {
            self.orphans.push(file);
        }
    }
}

/// Install the journal state and the `iota.recovery.__*` engine bindings.
pub fn install(lua: &Lua, scheduler: Arc<Scheduler>) -> mlua::Result<()> {
    let started = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let install = INSTALLS.fetch_add(1, Ordering::Relaxed);
    let (outcomes_tx, outcomes) = unbounded();
    let waker: Waker = Arc::new(|| {});
    lua.set_app_data(JournalState {
        scheduler,
        waker,
        instance: format!("{started:x}p{:x}i{install:x}", std::process::id()),
        idle: JOURNAL_IDLE,
        ceiling: JOURNAL_CEILING,
        flush_wait: FLUSH_WAIT,
        cap: JOURNAL_TEXT_CAP,
        entries: HashMap::new(),
        first_pending: None,
        deadline: None,
        recheck_at: None,
        timer_at: None,
        orphans: Vec::new(),
        adopted: HashSet::new(),
        outcomes_tx,
        outcomes,
        jobs: Arc::new(watch::Sender::new(0)),
        epoch: Instant::now(),
        failure_reported: false,
    });
    register_bindings(lua)
}

/// Set the doorbell the tick timer and finished journal jobs ring.
pub fn set_waker(lua: &Lua, waker: Arc<dyn Fn() + Send + Sync>) {
    if let Some(mut state) = lua.app_data_mut::<JournalState>() {
        state.waker = waker;
        // A timer started before now rings the old doorbell, and a deadline
        // counted on it would wait for an unrelated wake.
        state.timer_at = None;
        state.arm_timer();
    }
}

/// Shorten the idle wait and the ceiling, for tests.
pub fn set_timing(lua: &Lua, idle: Duration, ceiling: Duration) {
    if let Some(mut state) = lua.app_data_mut::<JournalState>() {
        state.idle = idle;
        state.ceiling = ceiling;
    }
}

/// Shorten how long a quit waits for the journal's writes, for tests.
pub fn set_flush_wait(lua: &Lua, wait: Duration) {
    if let Some(mut state) = lua.app_data_mut::<JournalState>() {
        state.flush_wait = wait;
    }
}

/// Lower the size cap, for tests.
pub fn set_cap(lua: &Lua, bytes: usize) {
    if let Some(mut state) = lua.app_data_mut::<JournalState>() {
        state.cap = bytes;
    }
}

/// This process's instance, the part of a journal name that makes it its
/// own.
pub fn instance(lua: &Lua) -> Option<String> {
    lua.app_data_ref::<JournalState>()
        .map(|state| state.instance.clone())
}

/// Where a journal of buffer `n`, bound to the file at `path`, by
/// `instance` lives in `dir`. The buffer is part of the name because two
/// buffers can be bound to one file, and each keeps its own text.
pub fn file_journal_name(dir: &Utf8Path, path: &str, instance: &str, n: u64) -> Utf8PathBuf {
    let key = path_key(io_effects::resolve_path(path).as_str());
    dir.join(format!("{key}-{instance}-{n:x}.journal"))
}

/// Where a journal of scratch buffer `n` of the workspace rooted at `root`
/// by `instance` lives in `dir`.
pub fn scratch_journal_name(
    dir: &Utf8Path,
    root: Option<&str>,
    instance: &str,
    n: u64,
) -> Utf8PathBuf {
    let root = root.map(io_effects::resolve_path);
    let key = path_key(root.as_ref().map_or("", |root| root.as_str()));
    dir.join(format!("scratch-{key}-{instance}-{n:x}.journal"))
}

/// The `iota.paths.key` of `text`.
fn path_key(text: &str) -> String {
    format!("{:016x}", fnv1a_64(text.as_bytes()))
}

/// `<iota.paths.state>/journal`, or `None` in a runtime without a state
/// directory, which journals nothing.
fn journal_dir(lua: &Lua) -> Option<Utf8PathBuf> {
    let state: Option<String> = lua
        .globals()
        .get::<Table>("iota")
        .and_then(|iota| iota.get::<Table>("paths"))
        .and_then(|paths| paths.get("state"))
        .ok()?;
    state.map(|state| io_effects::resolve_path(&state).join("journal"))
}

/// Whether `buffer` has something a journal would keep: unsaved changes,
/// in a file or in a scratch buffer that is not empty.
fn journal_wanted(buffer: &Buffer) -> bool {
    buffer.is_modified() && (buffer.file_path().is_some() || !buffer.is_empty())
}

// ── The main-thread entry points ─────────────────────────────────────

/// The per-segment sweep: note changed buffers, move the deadline, and
/// remove the journals of buffers that became clean or closed. One version
/// compare per open buffer in the steady state; a transition to clean is
/// found here whatever caused it (a save, a reload, a kill), with no call at
/// each site.
pub fn note_edits(lua: &Lua) {
    let changed = sweep(lua);
    if changed && let Some(mut state) = lua.app_data_mut::<JournalState>() {
        state.note_change(Instant::now());
    }
    remove_orphans(lua);
}

/// [`note_edits`]'s scan: whether any buffer changed. A buffer first seen
/// counts as a change when it is already modified.
fn sweep(lua: &Lua) -> bool {
    let Some(mut state) = lua.app_data_mut::<JournalState>() else {
        return false;
    };
    let Some(editor) = lua.app_data_ref::<Editor>() else {
        return false;
    };
    let state = &mut *state;
    let mut changed = false;
    let mut live = 0;
    let mut given_up = Vec::new();
    for id in editor.buffer_ids() {
        let Some(buffer) = editor.buffer(id) else {
            continue;
        };
        live += 1;
        let version = buffer.version();
        let Some(entry) = state.entries.get_mut(&id) else {
            changed |= buffer.is_modified();
            state
                .entries
                .insert(id, Entry::new(version, buffer.file_path()));
            continue;
        };
        if entry.seen_version != version {
            entry.seen_version = version;
            changed = true;
        }
        if entry.seen_path.as_deref() != buffer.file_path() {
            entry.seen_path = buffer.file_path().map(Utf8Path::to_owned);
            entry.written = None;
            changed |= buffer.is_modified();
        }
        if entry.file.is_some() && !journal_wanted(buffer) {
            given_up.extend(entry.file.take());
            entry.written = None;
        }
    }
    // Every open buffer has an entry by now, so any extra entries belong to
    // closed ones.
    if state.entries.len() > live {
        state.entries.retain(|&id, entry| {
            if editor.buffer(id).is_some() {
                return true;
            }
            given_up.extend(entry.file.take());
            false
        });
    }
    for file in given_up {
        state.orphan(file);
    }
    changed
}

/// On the doorbell: settle finished writes, at the deadline journal what
/// changed and fire `journal-tick`, and at the recheck look at the journals
/// again without firing it. Returns whether Lua ran or a report was queued, so
/// the caller drains the segment's tail ownerless.
pub fn drain(lua: &Lua) -> bool {
    let reported = take_outcomes(lua);
    let (ticking, rechecking) = {
        let Some(mut state) = lua.app_data_mut::<JournalState>() else {
            return reported;
        };
        let now = Instant::now();
        if state.timer_at.is_some_and(|at| at <= now) {
            state.timer_at = None;
        }
        let due = |at: Option<Instant>| at.is_some_and(|at| at <= now);
        let verdict = (due(state.deadline), due(state.recheck_at));
        if verdict == (false, false) {
            state.arm_timer();
        }
        verdict
    };
    if !ticking && !rechecking {
        remove_orphans(lua);
        return reported;
    }
    let waiting = journal_changed(lua, true);
    find_vanished(lua);
    remove_orphans(lua);
    let unsaved = lua.app_data_ref::<Editor>().is_some_and(|editor| {
        editor
            .buffer_ids()
            .any(|id| editor.buffer(id).is_some_and(journal_wanted))
    });
    if let Some(mut state) = lua.app_data_mut::<JournalState>() {
        let now = Instant::now();
        if waiting {
            // A write held back by one in flight on its file stays due, and is
            // retried on the doorbell that job rings when it lands. Its first
            // change still counts, so typing meanwhile cannot push the retry
            // past the ceiling.
            state.deadline = Some(now);
        } else if ticking {
            state.first_pending = None;
            state.deadline = None;
        }
        state.recheck_at = unsaved.then(|| now + JOURNAL_RECHECK);
        if !waiting {
            state.arm_timer();
        }
    }
    if ticking {
        fire_journal_tick(lua);
    }
    true
}

/// As the serve loop ends: journal every modified buffer whose text no journal
/// holds and remove clean buffers' journals. Run it twice with the writes
/// drained between: a write the first round spawns retires the journal it
/// replaces only once it has landed, and a file whose earlier write was still
/// in flight is only journaled then.
pub fn flush(lua: &Lua) {
    take_outcomes(lua);
    sweep(lua);
    forget_vanished(lua);
    journal_changed(lua, true);
    remove_orphans(lua);
}

/// After the last [`flush`] has been waited for: log, as errors, the buffers
/// whose writes failed or never landed, since no session is left to tell.
/// Returns how many there are. A buffer the policy or the cap keeps out of the
/// journal is not among them.
pub fn report_unkept(lua: &Lua) -> usize {
    take_outcomes(lua);
    let (Some(state), Some(editor)) = (
        lua.app_data_ref::<JournalState>(),
        lua.app_data_ref::<Editor>(),
    ) else {
        return 0;
    };
    let mut unkept = 0;
    for (&id, entry) in &state.entries {
        let Some(buffer) = editor.buffer(id).filter(|buffer| journal_wanted(buffer)) else {
            continue;
        };
        let version = buffer.version();
        let why = match (&entry.failed, entry.written) {
            (_, Some(written)) if written.landed && written.version == version => continue,
            (Some((_, why)), _) => why.as_str(),
            (None, Some(_)) => "the write did not finish",
            (None, None) => continue,
        };
        unkept += 1;
        let name = label(buffer);
        log::error!("journal: the unsaved changes to {name} were not kept: {why}");
    }
    unkept
}

/// What a report calls the buffer, as `iota.buffer.name` does.
fn label(buffer: &Buffer) -> &str {
    let path = buffer.file_path().map(Utf8Path::as_str);
    buffer.display_name().or(path).unwrap_or("[No Name]")
}

/// Settle finished jobs: a write that landed retires the journal it replaces;
/// one that failed sends its buffer back to the next tick; a journal that
/// vanished makes that tick due. The first failure in the process is reported
/// to the buffer's sessions, the rest only logged. Returns whether a report was
/// queued.
fn take_outcomes(lua: &Lua) -> bool {
    let mut report = None;
    {
        let Some(mut state) = lua.app_data_mut::<JournalState>() else {
            return false;
        };
        let state = &mut *state;
        while let Ok(outcome) = state.outcomes.try_recv() {
            let WriteOutcome {
                buffer,
                version,
                file,
                replaces,
                result,
            } = match outcome {
                Outcome::Write(outcome) => outcome,
                Outcome::Vanished { buffer, file } => {
                    // A write spawned since the look puts the file back.
                    if let Some(entry) = state.entries.get_mut(&buffer)
                        && entry.file.as_ref() == Some(&file)
                        && entry.written.is_some_and(|written| written.landed)
                    {
                        entry.written = None;
                        state.note_change(Instant::now());
                    }
                    continue;
                }
            };
            let current = state
                .entries
                .get_mut(&buffer)
                .filter(|entry| entry.file.as_ref() == Some(&file));
            let failed = match (result, current) {
                // The buffer still names this file: it goes back to the next
                // tick, keeping the journal this write was to replace.
                (Err(err), Some(entry)) => {
                    entry.written = None;
                    entry.failed = Some((version, err.clone()));
                    if let Some(previous) = replaces {
                        entry.file = Some(previous);
                        state.orphan(file.clone());
                    }
                    err
                }
                // Landed, or the buffer no longer names this file: the
                // journal it replaced is done with.
                (result, current) => {
                    if let Some(entry) = current {
                        entry.failed = None;
                        if let Some(written) = &mut entry.written
                            && written.version == version
                        {
                            written.landed = true;
                        }
                    }
                    if let Some(previous) = replaces {
                        state.orphan(previous);
                    }
                    match result {
                        Ok(()) => continue,
                        Err(err) => err,
                    }
                }
            };
            if state.failure_reported {
                log::debug!("journal: cannot write {file}: {failed}");
            } else {
                state.failure_reported = true;
                log::warn!("journal: cannot write {file}: {failed}");
                report = Some(UiEffect::BufferMessage {
                    buffer,
                    text: format!("journal: cannot write {file}: {failed}"),
                });
            }
        }
    }
    match report {
        Some(effect) => {
            if let Err(err) = ui::push(lua, effect) {
                log::warn!("journal: cannot report a failed write: {err}");
            }
            true
        }
        None => false,
    }
}

/// The unsaved buffers whose journal is believed to hold their text as it is,
/// with that journal.
fn held(state: &JournalState, editor: &Editor) -> Vec<(BufferId, Utf8PathBuf)> {
    state
        .entries
        .iter()
        .filter_map(|(&id, entry)| {
            let buffer = editor.buffer(id).filter(|buffer| journal_wanted(buffer))?;
            let file = entry.file.as_ref()?;
            entry
                .landed_at(buffer.version())
                .then(|| (id, file.clone()))
        })
        .collect()
}

/// Check, off the main thread, whether the journals written before are still
/// there. Nothing claims the files: a buffer edited meanwhile may write its
/// own at the same time, and [`take_outcomes`] tells that case apart.
fn find_vanished(lua: &Lua) {
    let (Some(state), Some(editor)) = (
        lua.app_data_ref::<JournalState>(),
        lua.app_data_ref::<Editor>(),
    ) else {
        return;
    };
    let files = held(&state, &editor);
    if files.is_empty() {
        return;
    }
    let outcomes = state.outcomes_tx.clone();
    let waker = Arc::clone(&state.waker);
    state.scheduler.spawn(move |_cancel| async move {
        let mut found = false;
        for (buffer, file) in files {
            let gone = fs_err::tokio::metadata(file.as_std_path())
                .await
                .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound);
            if gone {
                found = true;
                let _ = outcomes.send(Outcome::Vanished { buffer, file });
            }
        }
        if found {
            waker();
        }
        Ok(())
    });
}

/// [`find_vanished`] for a caller about to rely on the journals: looked up on
/// the spot, and a buffer whose journal is gone is journaled by the
/// [`journal_changed`] that follows.
fn forget_vanished(lua: &Lua) {
    let (Some(mut state), Some(editor)) = (
        lua.app_data_mut::<JournalState>(),
        lua.app_data_ref::<Editor>(),
    ) else {
        return;
    };
    for (id, file) in held(&state, &editor) {
        if !on_disk(&file)
            && let Some(entry) = state.entries.get_mut(&id)
        {
            entry.written = None;
        }
    }
}

fn on_disk(file: &Utf8Path) -> bool {
    fs_err::metadata(file.as_std_path()).is_ok_and(|metadata| metadata.is_file())
}

/// Resolve once no journal job is running, or after `limit`.
pub(crate) fn settled(
    lua: &Lua,
    limit: Duration,
) -> impl Future<Output = ()> + Send + 'static + use<> {
    let jobs = lua
        .app_data_ref::<JournalState>()
        .map(|state| state.jobs.subscribe());
    async move {
        // A write held back by a job that is not the journal's own has none to
        // wait for; the pause keeps its caller's retries apart.
        const PAUSE: Duration = Duration::from_millis(20);
        let Some(mut jobs) = jobs else { return };
        if *jobs.borrow() == 0 {
            tokio::time::sleep(PAUSE.min(limit)).await;
            return;
        }
        let _ = tokio::time::timeout(limit, jobs.wait_for(|count| *count == 0)).await;
    }
}

/// Journal every unsaved buffer the policy allows, unless its journal already
/// holds its current text or is being written with it. The snapshots are taken
/// under one borrow of the editor and written by a job per file. The policy is
/// also asked about buffers whose journal is up to date, since its answer may
/// have changed. Without `retry`, a version whose write has failed is not
/// tried again. Returns whether a write had to wait for another in flight on
/// its file; that buffer stays unjournaled.
fn journal_changed(lua: &Lua, retry: bool) -> bool {
    let Some(dir) = journal_dir(lua) else {
        return false;
    };
    let candidates: Vec<BufferId> = {
        let Some(editor) = lua.app_data_ref::<Editor>() else {
            return false;
        };
        editor
            .buffer_ids()
            .filter(|id| editor.buffer(*id).is_some_and(journal_wanted))
            .collect()
    };
    if candidates.is_empty() {
        return false;
    }
    // The policy is Lua, so it is asked with nothing borrowed.
    let verdicts: Vec<(BufferId, bool)> = candidates
        .into_iter()
        .map(|id| (id, journal_policy(lua, id)))
        .collect();
    let Ok(staging) = io_effects::handle(lua) else {
        return false;
    };
    let (waiting, reports) = spawn_writes(lua, &staging, &dir, &verdicts, retry);
    for effect in reports {
        if let Err(err) = ui::push(lua, effect) {
            log::warn!("journal: cannot report a buffer over the cap: {err}");
        }
    }
    waiting
}

/// `iota.recovery.__journal_policy(buf)`: absent, or failing, means yes,
/// because losing a journal to a broken predicate is the worse mistake.
fn journal_policy(lua: &Lua, id: BufferId) -> bool {
    let policy = lua
        .globals()
        .get::<Table>("iota")
        .and_then(|iota| iota.get::<Table>("recovery"))
        .and_then(|recovery| recovery.get::<Option<Function>>("__journal_policy"));
    let Ok(Some(policy)) = policy else {
        return true;
    };
    match policy.call::<bool>(BufferHandle::new(id)) {
        Ok(allowed) => allowed,
        Err(err) => {
            log::warn!("journal: the journal policy failed: {err}");
            true
        }
    }
}

/// The spawning half of [`journal_changed`], under one borrow of the editor
/// and the state. Returns whether a write waited, and the size-cap reports
/// to queue once the borrows are gone.
fn spawn_writes(
    lua: &Lua,
    staging: &IoStaging,
    dir: &Utf8Path,
    verdicts: &[(BufferId, bool)],
    retry: bool,
) -> (bool, Vec<UiEffect>) {
    let mut waiting = false;
    let mut reports = Vec::new();
    let Some(mut state) = lua.app_data_mut::<JournalState>() else {
        return (waiting, reports);
    };
    let Some(editor) = lua.app_data_ref::<Editor>() else {
        return (waiting, reports);
    };
    let state = &mut *state;
    for &(id, allowed) in verdicts {
        let Some(buffer) = editor.buffer(id) else {
            continue;
        };
        if !journal_wanted(buffer) {
            continue;
        }
        let version = buffer.version();
        let entry = state
            .entries
            .entry(id)
            .or_insert_with(|| Entry::new(version, buffer.file_path()));
        if !allowed {
            if let Some(file) = entry.give_up() {
                state.orphan(file);
            }
            continue;
        }
        let kind = journal_kind(&editor, id, buffer);
        if let Some(place) = unwritable_place(&kind) {
            if !entry.path_logged {
                entry.path_logged = true;
                log::warn!("journal: {place:?} holds a tab or a newline; not journaled");
            }
            if let Some(file) = entry.give_up() {
                state.orphan(file);
            }
            continue;
        }
        if buffer.len_bytes() > state.cap {
            if !entry.cap_reported {
                entry.cap_reported = true;
                let name = label(buffer);
                reports.push(UiEffect::BufferMessage {
                    buffer: id,
                    text: format!(
                        "{name} is over the {} journal cap; not journaled",
                        cap_label(state.cap)
                    ),
                });
            }
            if let Some(file) = entry.give_up() {
                state.orphan(file);
            }
            continue;
        }
        let file = journal_file(dir, &kind, &state.instance, id);
        let written = entry.file.as_ref() == Some(&file)
            && entry
                .written
                .is_some_and(|written| written.version == version);
        let failed = entry
            .failed
            .as_ref()
            .is_some_and(|(failed, _)| *failed == version);
        if written || (failed && !retry) {
            continue;
        }
        if !io_effects::claim_path(staging, &file) {
            waiting = true;
            continue;
        }
        entry.written = Some(Written {
            version,
            landed: false,
        });
        let replaces = entry
            .file
            .replace(file.clone())
            .filter(|previous| *previous != file);
        // A removal still queued for this file would land after the write.
        state.orphans.retain(|orphan| *orphan != file);
        let header = JournalHeader {
            kind,
            encoding: buffer.encoding(),
            lossy: buffer.is_lossy_load(),
            identity: buffer.disk_identity(),
        };
        spawn_write(
            state,
            staging.clone(),
            WriteJob {
                buffer: id,
                version,
                file,
                replaces,
                header,
                store: buffer.snapshot_store(),
            },
        );
    }
    (waiting, reports)
}

/// What a buffer's journal records it as: a file by its resolved path, or a
/// scratch buffer of its workspace's resolved root.
fn journal_kind(editor: &Editor, id: BufferId, buffer: &Buffer) -> JournalKind {
    match buffer.file_path() {
        Some(path) => JournalKind::File(io_effects::resolve_path(path.as_str())),
        None => JournalKind::Scratch {
            root: editor
                .workspace_of(id)
                .and_then(|workspace| editor.workspace(workspace))
                .and_then(|workspace| workspace.root())
                .map(|root| io_effects::resolve_path(root.as_str())),
        },
    }
}

/// The path or root that a one-line header cannot hold, if `kind` has one.
fn unwritable_place(kind: &JournalKind) -> Option<&Utf8Path> {
    let place = match kind {
        JournalKind::File(path) => Some(path),
        JournalKind::Scratch { root } => root.as_ref(),
    };
    place
        .map(Utf8PathBuf::as_path)
        .filter(|place| place.as_str().contains(['\t', '\n']))
}

/// This process's journal of buffer `id`, recorded as `kind`.
fn journal_file(dir: &Utf8Path, kind: &JournalKind, instance: &str, id: BufferId) -> Utf8PathBuf {
    let n = id.data().as_ffi();
    match kind {
        JournalKind::File(path) => file_journal_name(dir, path.as_str(), instance, n),
        JournalKind::Scratch { root } => {
            scratch_journal_name(dir, root.as_ref().map(|root| root.as_str()), instance, n)
        }
    }
}

/// `16 MiB` for a whole number of MiB, else bytes.
fn cap_label(bytes: usize) -> String {
    const MIB: usize = 1024 * 1024;
    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else {
        format!("{bytes}-byte")
    }
}

/// One journal write, with its snapshot taken on the main thread.
struct WriteJob {
    buffer: BufferId,
    version: u64,
    file: Utf8PathBuf,
    replaces: Option<Utf8PathBuf>,
    header: JournalHeader,
    store: Box<dyn TextStore>,
}

fn spawn_write(state: &JournalState, staging: IoStaging, job: WriteJob) {
    let outcomes = state.outcomes_tx.clone();
    let waker = Arc::clone(&state.waker);
    let guard = JobGuard::new(&state.jobs);
    state.scheduler.spawn(move |_cancel| async move {
        let WriteJob {
            buffer,
            version,
            file,
            replaces,
            header,
            store,
        } = job;
        // Materializing the snapshot scales with the buffer, so it happens
        // here rather than on the keystroke path (as in the AL2-3 save).
        let text = store.slice(0..store.len_bytes());
        let result = core_io::write_journal(&file, &header, text)
            .await
            .map_err(|err| err.to_string());
        let _ = outcomes.send(Outcome::Write(WriteOutcome {
            buffer,
            version,
            file: file.clone(),
            replaces,
            result,
        }));
        io_effects::release_path(&staging, &file);
        // Before the doorbell, and after the outcome and the claim: whoever
        // waited for the last job then finds both settled.
        drop(guard);
        waker();
        Ok(())
    });
}

/// Spawn a removal for every orphan whose file no job holds; the rest stay
/// queued for the doorbell the holding job rings.
fn remove_orphans(lua: &Lua) {
    let Some(mut state) = lua.app_data_mut::<JournalState>() else {
        return;
    };
    if state.orphans.is_empty() {
        return;
    }
    let Ok(staging) = io_effects::handle(lua) else {
        return;
    };
    let state = &mut *state;
    let scheduler = &state.scheduler;
    let waker = &state.waker;
    let jobs = &state.jobs;
    state.orphans.retain(|file| {
        if !io_effects::claim_path(&staging, file) {
            return true;
        }
        let staging = staging.clone();
        let waker = Arc::clone(waker);
        let guard = JobGuard::new(jobs);
        let file = file.clone();
        scheduler.spawn(move |_cancel| async move {
            if let Err(err) = io_effects::remove_path(&file).await {
                log::warn!("journal: cannot remove {file}: {err}");
            }
            io_effects::release_path(&staging, &file);
            drop(guard);
            waker();
            Ok(())
        });
        false
    });
}

/// Run the `journal-tick` hook outside any coroutine, the way
/// `watch::fire_file_changed` runs its hook. It is fine for the hook policy to
/// be absent (headless embeddings).
fn fire_journal_tick(lua: &Lua) {
    let run = lua
        .globals()
        .get::<Table>("iota")
        .and_then(|iota| iota.get::<Table>("hook"))
        .and_then(|hook| hook.get::<Function>("run"));
    let Ok(run) = run else {
        return;
    };
    let fired = lua
        .create_table()
        .and_then(|payload| run.call::<()>(("journal-tick", payload)));
    if let Err(err) = fired {
        log::warn!("journal-tick hook failed: {err}");
    }
}

// ── Recovery (WS-22) ─────────────────────────────────────────────────

/// What a listing job needs: where to look, which file's journals, and
/// which journals are this process's own.
#[derive(Clone)]
pub(crate) struct JournalQuery {
    pub dir: Utf8PathBuf,
    /// Only the journals of the file with this key.
    pub key: Option<String>,
    pub instance: String,
    pub adopted: HashSet<Utf8PathBuf>,
}

impl JournalQuery {
    /// Whether the file named `name` is a foreign journal the query wants,
    /// by its name alone.
    fn wants(&self, name: &str) -> bool {
        let Some(stem) = name.strip_suffix(".journal") else {
            return false;
        };
        let parts: Vec<&str> = stem.split('-').collect();
        let instance = match parts.as_slice() {
            ["scratch", _key, instance, _n] | [_key, instance, _n] => Some(*instance),
            _ => None,
        };
        if instance == Some(self.instance.as_str()) {
            return false;
        }
        match &self.key {
            Some(key) => parts.len() == 3 && parts[0] == key,
            None => true,
        }
    }
}

/// How the file a journal recovers compares with the identity its header
/// recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DiskMatch {
    Same,
    Changed,
    Missing,
}

/// One foreign journal, for `__take_list`.
pub(crate) struct JournalRow {
    pub file: Utf8PathBuf,
    pub header: JournalHeader,
    pub modified: SystemTime,
    /// The text's size in bytes.
    pub size: u64,
    /// `None` for a scratch journal, which has no file.
    pub disk: Option<DiskMatch>,
}

/// A journal read for a recovery, with the file it recovers as it is now.
pub(crate) struct RecoveredJournal {
    pub file: Utf8PathBuf,
    pub journal: Journal,
    /// The resolved path the recovery was staged for, if any.
    pub path: Option<Utf8PathBuf>,
    /// That file's identity at the read; `None` when there is no file.
    pub identity: Option<FileIdentity>,
}

/// Job side: the foreign journals `query` describes, newest first. A missing
/// directory lists empty; a journal that cannot be read is skipped.
pub(crate) async fn list_journals(query: JournalQuery) -> Result<Vec<JournalRow>, String> {
    let mut reader = match tokio::fs::read_dir(query.dir.as_std_path()).await {
        Ok(reader) => reader,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.to_string()),
    };
    let mut rows = Vec::new();
    while let Some(entry) = reader.next_entry().await.map_err(|e| e.to_string())? {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !query.wants(&name) {
            continue;
        }
        let file = query.dir.join(&name);
        if query.adopted.contains(&file) {
            continue;
        }
        match read_row(&file).await {
            Ok(row) => rows.push(row),
            Err(err) => log::warn!("journal: skipping {file}: {err}"),
        }
    }
    rows.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.file.cmp(&b.file))
    });
    Ok(rows)
}

async fn read_row(file: &Utf8Path) -> Result<JournalRow, String> {
    let metadata = fs_err::tokio::metadata(file.as_std_path())
        .await
        .map_err(|e| e.to_string())?;
    if !metadata.is_file() {
        return Err("not a regular file".to_owned());
    }
    let header = core_io::read_journal_header(file)
        .await
        .map_err(|e| e.to_string())?;
    let disk = match &header.kind {
        JournalKind::File(path) => Some(match identity_now(path).await {
            Ok(None) => DiskMatch::Missing,
            Ok(now) if now == header.identity => DiskMatch::Same,
            Ok(_) | Err(_) => DiskMatch::Changed,
        }),
        JournalKind::Scratch { .. } => None,
    };
    Ok(JournalRow {
        file: file.to_owned(),
        size: metadata.len().saturating_sub(header.to_line().len() as u64),
        modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        header,
        disk,
    })
}

/// The identity of the file at `path` now, `None` when there is none. A
/// symlink is followed, as in a load.
async fn identity_now(path: &Utf8Path) -> Result<Option<FileIdentity>, String> {
    match fs_err::tokio::metadata(path.as_std_path()).await {
        Ok(metadata) => Ok(Some(FileIdentity::from_metadata(&metadata))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

/// Job side: read the journal `file` whole, and the identity of the file at
/// `path` as it is now.
pub(crate) async fn read_recovery(
    file: Utf8PathBuf,
    path: Option<Utf8PathBuf>,
) -> Result<RecoveredJournal, String> {
    let journal = core_io::read_journal(&file)
        .await
        .map_err(|e| e.to_string())?;
    let identity = match &path {
        Some(path) => identity_now(path).await?,
        None => None,
    };
    Ok(RecoveredJournal {
        file,
        journal,
        path,
        identity,
    })
}

/// The recovered buffer's journal is `file` for now, and the next tick writes
/// the buffer's own in its place, retiring `file` once that has landed. The
/// text stays on disk throughout, even when `file` itself has gone since it
/// was read. The own journal records the file as it is today. The buffer's
/// previous journal, if another, is given up.
fn adopt(lua: &Lua, id: BufferId, file: Utf8PathBuf, version: u64) {
    if let Some(mut state) = lua.app_data_mut::<JournalState>() {
        let state = &mut *state;
        state.adopted.insert(file.clone());
        let entry = state
            .entries
            .entry(id)
            .or_insert_with(|| Entry::new(version, None));
        entry.seen_version = version;
        entry.written = None;
        if let Some(previous) = entry.file.replace(file.clone())
            && previous != file
        {
            state.orphan(previous);
        }
        state.note_change(Instant::now());
    }
    remove_orphans(lua);
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Whether an unsaved buffer's newest journal write has not landed yet.
fn writing(lua: &Lua) -> bool {
    lua.app_data_ref::<JournalState>().is_some_and(|state| {
        state
            .entries
            .values()
            .any(|entry| entry.written.is_some_and(|written| !written.landed))
    })
}

/// Whether a buffer other than `id` names `file` as its journal.
fn named_elsewhere(lua: &Lua, editor: &Editor, id: BufferId, file: &Utf8Path) -> bool {
    lua.app_data_ref::<JournalState>().is_some_and(|state| {
        state.entries.iter().any(|(&other, entry)| {
            other != id && entry.file.as_deref() == Some(file) && editor.buffer(other).is_some()
        })
    })
}

// ── Lua bindings ─────────────────────────────────────────────────────

fn register_bindings(lua: &Lua) -> mlua::Result<()> {
    let Ok(iota) = lua.globals().get::<Table>("iota") else {
        return Ok(());
    };
    let recovery: Table = match iota.get::<Option<Table>>("recovery")? {
        Some(table) => table,
        None => {
            let table = lua.create_table()?;
            iota.set("recovery", &table)?;
            table
        }
    };

    // Registers a change for the tick's deadline with no buffer behind it.
    // This is how the session's dirty flag reaches the tick (WS-20).
    recovery.set(
        "__arm",
        lua.create_function(|lua, ()| {
            if let Some(mut state) = lua.app_data_mut::<JournalState>() {
                state.note_change(Instant::now());
            }
            Ok(())
        })?,
    )?;

    // Whether the tick would write `buf`'s journal if the policy agreed. That
    // takes a state directory, unsaved text within the cap, a path or root a
    // header can hold, and no failure the last time it tried. A quit that
    // cannot wait for the writes goes by this.
    recovery.set(
        "__journalable",
        lua.create_function(|lua, buffer: UserDataRef<BufferHandle>| {
            if journal_dir(lua).is_none() {
                return Ok(false);
            }
            let Some(state) = lua.app_data_ref::<JournalState>() else {
                return Ok(false);
            };
            let editor = lua
                .app_data_ref::<Editor>()
                .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
            let id = buffer.id();
            let failed = state
                .entries
                .get(&id)
                .is_some_and(|entry| entry.failed.is_some());
            Ok(editor.buffer(id).is_some_and(|buf| {
                journal_wanted(buf)
                    && !failed
                    && buf.len_bytes() <= state.cap
                    && unwritable_place(&journal_kind(&editor, id, buf)).is_none()
            }))
        })?,
    )?;

    // Whether the journal directory accepts a file now, which is the other
    // thing a quit that cannot wait goes by. A full filesystem still accepts an
    // empty file, so this guarantees less than `__kept`.
    recovery.set(
        "__writable",
        lua.create_function(|lua, ()| {
            Ok(journal_dir(lua).is_some_and(|dir| core_io::can_write_private(&dir)))
        })?,
    )?;

    // One round of a flush a command waits for (WS-21): journal every unsaved
    // buffer the policy allows, as `flush` does at the exit. `limit` is when to
    // give up. It is nil on the first round, which also retries writes that
    // failed before, and later rounds pass back the limit returned. Returns
    // whether another round is needed once the `journal_wait` effect has
    // resumed, the limit, and how many milliseconds are left of it. When no
    // other round is needed, every buffer's journal is settled for the segment
    // the last one ran in.
    recovery.set(
        "__flush",
        lua.create_function(|lua, limit: Option<u64>| {
            take_outcomes(lua);
            let (now, wait) = match lua.app_data_ref::<JournalState>() {
                Some(state) => (millis(state.epoch.elapsed()), millis(state.flush_wait)),
                None => return Ok((false, 0, 0)),
            };
            let first = limit.is_none();
            let limit = limit.unwrap_or(now + wait);
            sweep(lua);
            forget_vanished(lua);
            let waiting = journal_changed(lua, first);
            remove_orphans(lua);
            let left = limit.saturating_sub(now);
            let again = left > 0 && (waiting || writing(lua));
            Ok((again, limit, left))
        })?,
    )?;

    // Whether a journal on disk holds `buf`'s text as it is now, where the next
    // start looks for one.
    recovery.set(
        "__kept",
        lua.create_function(|lua, buffer: UserDataRef<BufferHandle>| {
            take_outcomes(lua);
            let id = buffer.id();
            let dir = journal_dir(lua);
            let file = {
                let (Some(state), Some(editor)) = (
                    lua.app_data_ref::<JournalState>(),
                    lua.app_data_ref::<Editor>(),
                ) else {
                    return Ok(false);
                };
                let version = editor.buffer(id).map(Buffer::version);
                state
                    .entries
                    .get(&id)
                    .filter(|entry| version.is_some_and(|version| entry.landed_at(version)))
                    .and_then(|entry| entry.file.clone())
            };
            Ok(file.is_some_and(|file| file.parent() == dir.as_deref() && on_disk(&file)))
        })?,
    )?;

    // Stage a listing of the foreign journals (with `path`, only that
    // file's). Returns `nil, { code = "unavailable" }` without a state
    // directory.
    recovery.set(
        "__stage_list",
        lua.create_function(|lua, path: Option<String>| {
            let Some(dir) = journal_dir(lua) else {
                return io_refusal(lua, "unavailable", "no state directory".to_owned());
            };
            let query = {
                let Some(state) = lua.app_data_ref::<JournalState>() else {
                    return io_refusal(lua, "unavailable", "no journal".to_owned());
                };
                JournalQuery {
                    dir,
                    key: path.map(|path| path_key(io_effects::resolve_path(&path).as_str())),
                    instance: state.instance.clone(),
                    adopted: state.adopted.clone(),
                }
            };
            io_effects::stage_journals(lua, query)?.into_lua_multi(lua)
        })?,
    )?;

    recovery.set(
        "__take_list",
        lua.create_function(|lua, token: u64| {
            let Some(rows) = io_effects::consume_journals(lua, token) else {
                return Ok(Value::Nil);
            };
            let list = lua.create_table()?;
            for (i, row) in rows.into_iter().enumerate() {
                list.set(i + 1, row_table(lua, row)?)?;
            }
            Ok(Value::Table(list))
        })?,
    )?;

    recovery.set(
        "__stage_read",
        lua.create_function(|lua, (file, path): (String, Option<String>)| {
            io_effects::stage_journal(
                lua,
                io_effects::resolve_path(&file),
                path.map(|path| io_effects::resolve_path(&path)),
            )
        })?,
    )?;

    // Whether the read journal's text is the buffer's, byte for byte; the
    // read stays staged for `__apply` or `iota.io.__discard`.
    recovery.set(
        "__matches",
        lua.create_function(|lua, (buffer, token): (UserDataRef<BufferHandle>, u64)| {
            let same = {
                let editor = lua
                    .app_data_ref::<Editor>()
                    .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
                let Some(buf) = editor.buffer(buffer.id()) else {
                    return io_refusal(lua, "no_buffer", "buffer closed".to_owned());
                };
                io_effects::with_journal(lua, token, |recovered| {
                    let text = &recovered.journal.text;
                    buf.len_bytes() == text.len() && buf.matches_after(0, text)
                })
            };
            match same {
                Some(same) => same.into_lua_multi(lua),
                None => io_refusal(
                    lua,
                    "stale_token",
                    "no journal read for this token".to_owned(),
                ),
            }
        })?,
    )?;

    // Replace the buffer's content with the journal's as one undo node and
    // mark it modified. The buffer takes the header's encoding and lossy flag,
    // and the file's identity as the read found it, so the next save is
    // checked against today's disk. The journal is then adopted as the
    // buffer's own.
    recovery.set(
        "__apply",
        lua.create_function(|lua, (buffer, token): (UserDataRef<BufferHandle>, u64)| {
            let id = buffer.id();
            let Some(recovered) = io_effects::consume_journal(lua, token) else {
                return io_refusal(
                    lua,
                    "stale_token",
                    "no journal read for this token".to_owned(),
                );
            };
            let RecoveredJournal {
                file,
                journal: Journal { header, text },
                path,
                identity,
            } = recovered;
            let version = {
                let mut editor = lua
                    .app_data_mut::<Editor>()
                    .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
                let Some(buf) = editor.buffer(id) else {
                    return io_refusal(lua, "no_buffer", "buffer closed".to_owned());
                };
                // Two buffers on one journal: the first to write its own would
                // retire the file the other still counts on.
                if named_elsewhere(lua, &editor, id, &file) {
                    return io_refusal(lua, "adopted", format!("{file} was already recovered"));
                }
                let current = buf
                    .file_path()
                    .map(|current| io_effects::resolve_path(current.as_str()));
                if current != path {
                    let message = match &path {
                        Some(path) => format!("the buffer is no longer {path}"),
                        None => "the buffer has a file now".to_owned(),
                    };
                    return io_refusal(lua, "path_changed", message);
                }
                let replaced = editor.transact_buffer(id, |buf| {
                    let len = buf.len_bytes();
                    let mut ops = Vec::new();
                    if len > 0 {
                        ops.push(EditOp::Delete { range: 0..len });
                    }
                    if !text.is_empty() {
                        ops.push(EditOp::Insert { at: 0, text });
                    }
                    if !ops.is_empty() {
                        buf.apply(&ops)?;
                    }
                    buf.record_load(header.encoding, header.lossy);
                    Ok(())
                });
                if let Err(err) = replaced {
                    return io_refusal(lua, "io_apply", format!("recovery failed: {err}"));
                }
                let Some(buf) = editor.buffer_mut(id) else {
                    return io_refusal(lua, "no_buffer", "buffer closed".to_owned());
                };
                buf.set_modified(true);
                buf.set_disk_identity(identity);
                buf.version()
            };
            adopt(lua, id, file, version);
            true.into_lua_multi(lua)
        })?,
    )?;
    Ok(())
}

/// A listing row as Lua sees it (§6.2).
fn row_table(lua: &Lua, row: JournalRow) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("file", row.file.as_str())?;
    match &row.header.kind {
        JournalKind::File(path) => {
            table.set("kind", "file")?;
            table.set("path", path.as_str())?;
        }
        JournalKind::Scratch { root } => {
            table.set("kind", "scratch")?;
            table.set("root", root.as_ref().map(|root| root.as_str()))?;
        }
    }
    let at = match row.modified.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_secs()).map_or(i64::MIN, |secs| -secs),
    };
    table.set("at", at)?;
    table.set("size", row.size)?;
    table.set("encoding", row.header.encoding.name())?;
    table.set("lossy", row.header.lossy)?;
    if let Some(disk) = row.disk {
        table.set(
            "disk",
            match disk {
                DiskMatch::Same => "same",
                DiskMatch::Changed => "changed",
                DiskMatch::Missing => "missing",
            },
        )?;
    }
    Ok(table)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use iota_core::encoding::Encoding;
    use iota_core::view::ViewId;

    use super::*;
    use crate::command::Dispatcher;
    use crate::keymap::InputRouter;
    use crate::runtime::LuaRuntime;
    use crate::test_support::{cmd, setup, ui_effects, undo, view_text};

    struct Fixture {
        rt: LuaRuntime,
        d: Dispatcher,
        r: InputRouter,
        v: ViewId,
        /// The state directory `iota.paths.state` names.
        state: tempfile::TempDir,
        /// The directory for the files under test.
        files: tempfile::TempDir,
        /// How many times the journal's doorbell rang.
        rings: Arc<AtomicUsize>,
    }

    /// Test commands over the recovery privates, each parking on its job the
    /// way `recovery.lua`'s wrappers do: `t-list [path]` leaves the rows in
    /// `ROWS`, `t-read <file> [path]` the token in `TOKEN`, and either a
    /// refusal or a failed job in `ERR`. `t-reload` re-reads `BUF` from its
    /// file. The policy answers `not DECLINE`, and `TICKS` counts
    /// `journal-tick`.
    const COMMANDS: &str = r#"
        iota.command.define("t-list", function(ctx)
          ERR, ROWS = nil, nil
          local token, err = iota.recovery.__stage_list((ctx.args or {})[1])
          if not token then ERR = err.code return end
          local ok, why = coroutine.yield({ __effect = "io", token = token })
          if not ok then ERR = why return end
          ROWS = iota.recovery.__take_list(token)
        end)
        iota.command.define("t-read", function(ctx)
          ERR, TOKEN = nil, nil
          local args = ctx.args or {}
          local token = iota.recovery.__stage_read(args[1], args[2])
          local ok, why = coroutine.yield({ __effect = "io", token = token })
          if not ok then ERR = why return end
          TOKEN = token
        end)
        iota.command.define("t-reload", function()
          local token = BUF:stage_read(BUF:file_path())
          coroutine.yield({ __effect = "io", token = token })
          BUF:apply_load(token)
        end)
        iota.command.define("t-save", function()
          local token = BUF:stage_save()
          local ok, why, code = coroutine.yield({ __effect = "io", token = token })
          if ok then BUF:commit_save(token) end
          SAVED = ok and "saved" or code or why
        end)
        TICKS = 0
        iota.hook.add("journal-tick", function() TICKS = TICKS + 1 end)
        iota.recovery.__journal_policy = function() return not DECLINE end
    "#;

    /// A runtime whose journal ticks at the first drain after a change,
    /// with a state directory and the test commands.
    fn fixture() -> Fixture {
        let (rt, d, r, v) = setup();
        let scheduler = Arc::new(Scheduler::new(tokio::runtime::Handle::current()));
        install(rt.lua(), scheduler).unwrap();
        set_timing(rt.lua(), Duration::ZERO, Duration::ZERO);
        let rings = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&rings);
        set_waker(
            rt.lua(),
            Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        );
        let state = tempfile::tempdir().unwrap();
        rt.lua()
            .globals()
            .set("STATE", state.path().to_str().unwrap())
            .unwrap();
        rt.exec("iota.paths.state = STATE").unwrap();
        rt.exec(COMMANDS).unwrap();
        Fixture {
            rt,
            d,
            r,
            v,
            state,
            files: tempfile::tempdir().unwrap(),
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
        fn dir(&self) -> Utf8PathBuf {
            Utf8PathBuf::from(self.state.path().to_str().unwrap()).join("journal")
        }

        fn path(&self, name: &str) -> String {
            format!("{}/{name}", self.files.path().display())
        }

        fn instance(&self) -> String {
            instance(self.rt.lua()).unwrap()
        }

        /// The journal this process writes for `BUF` bound to `path`.
        fn own(&self, path: &str) -> Utf8PathBuf {
            let n = self.buffer_id().data().as_ffi();
            file_journal_name(&self.dir(), path, &self.instance(), n)
        }

        /// The files in the journal directory, sorted.
        fn journals(&self) -> Vec<Utf8PathBuf> {
            let Ok(entries) = fs_err::read_dir(self.dir().as_std_path()) else {
                return Vec::new();
            };
            let mut files: Vec<Utf8PathBuf> = entries
                .map(|entry| Utf8PathBuf::from_path_buf(entry.unwrap().path()).unwrap())
                .collect();
            files.sort();
            files
        }

        async fn run(&mut self, name: &str, args: &[&str]) {
            cmd(&mut self.r, &self.rt, &mut self.d, self.v, name, args);
            drive_io(&self.rt, &mut self.d).await;
        }

        /// Write `text` to the file `name` and open it into the startup view
        /// as the global `BUF`. Returns its path.
        async fn open(&mut self, name: &str, text: &str) -> String {
            let path = self.path(name);
            fs_err::write(&path, text).unwrap();
            self.run("edit", &[&path]).await;
            self.rt.lua().globals().set("PATH", path.as_str()).unwrap();
            self.rt.exec("BUF = iota.buffer.find(PATH)").unwrap();
            path
        }

        fn buffer_id(&self) -> BufferId {
            self.rt
                .eval::<UserDataRef<BufferHandle>>("return BUF")
                .unwrap()
                .id()
        }

        fn with_buffer<T>(&self, f: impl FnOnce(&mut Buffer) -> T) -> T {
            let mut editor = self.rt.lua().app_data_mut::<Editor>().unwrap();
            f(editor.buffer_mut(self.buffer_id()).unwrap())
        }

        fn ticks(&self) -> i64 {
            self.rt.eval("return TICKS").unwrap()
        }

        fn err(&self) -> String {
            self.rt.eval("return tostring(ERR)").unwrap()
        }

        fn rings(&self) -> usize {
            self.rings.load(Ordering::SeqCst)
        }

        /// Type `text` at the start of `BUF`, then sweep as a segment's tail
        /// does.
        fn type_text(&self, text: &str) {
            self.rt.lua().globals().set("TYPED", text).unwrap();
            self.rt.exec("BUF:insert(0, TYPED)").unwrap();
            note_edits(self.rt.lua());
        }

        /// Wait for every journal job to land, then take their outcomes.
        async fn settle(&self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while io_effects::pending_writes(self.rt.lua()) > 0 {
                assert!(Instant::now() < deadline, "a journal job never landed");
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            drain(self.rt.lua());
        }

        /// Type, tick, and let the writes land.
        async fn journal_typed(&self, text: &str) {
            self.type_text(text);
            assert!(drain(self.rt.lua()), "the tick was due");
            self.settle().await;
        }

        /// Let the tick the setup armed (a buffer open marks the session
        /// dirty) run at the zero timing, then switch to `idle` and
        /// `ceiling` with nothing pending. Returns the doorbell count to wait
        /// past.
        async fn quiesce(&self, idle: Duration, ceiling: Duration) -> usize {
            note_edits(self.rt.lua());
            drain(self.rt.lua());
            self.settle().await;
            // Every timer out so far has rung once the journal's jobs are
            // done, so none rings past the count returned.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let jobs = {
                    let state = self.rt.lua().app_data_ref::<JournalState>().unwrap();
                    state.scheduler.active_job_count()
                };
                if jobs == 0 {
                    break;
                }
                assert!(Instant::now() < deadline, "a journal job never finished");
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            set_timing(self.rt.lua(), idle, ceiling);
            self.rt.exec("TICKS = 0").unwrap();
            {
                let state = self.rt.lua().app_data_ref::<JournalState>().unwrap();
                assert_eq!(state.deadline, None);
                assert_eq!(state.first_pending, None);
            }
            self.rings()
        }

        /// Wait for the doorbell to ring past `seen`, without draining.
        async fn ring_after(&self, seen: usize) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.rings() <= seen {
                assert!(Instant::now() < deadline, "the doorbell never rang");
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    }

    /// Fabricate a journal by another process, of a BOM-encoded buffer.
    async fn foreign(
        file: &Utf8Path,
        kind: JournalKind,
        identity: Option<FileIdentity>,
        text: &str,
    ) {
        let header = JournalHeader {
            kind,
            encoding: Encoding::Utf8Bom,
            lossy: false,
            identity,
        };
        core_io::write_journal(file, &header, text).await.unwrap();
    }

    fn file_kind(path: &str) -> JournalKind {
        JournalKind::File(Utf8PathBuf::from(path))
    }

    fn identity_of(path: &str) -> FileIdentity {
        FileIdentity::from_metadata(&fs_err::metadata(path).unwrap())
    }

    async fn text_of(file: &Utf8Path) -> String {
        core_io::read_journal(file).await.unwrap().text
    }

    fn set_mtime(file: &Utf8Path, secs: u64) {
        fs_err::File::options()
            .write(true)
            .open(file.as_std_path())
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    }

    // ── The thread boundary (docs/workspaces_sessions.org §10) ───────

    /// The journal has no thread of its own; its off-main-thread work is
    /// the closures it hands the scheduler — the timer, a write, an orphan
    /// removal, the look for vanished files — and none of them may reach Lua: every `&Lua`-taking entry
    /// point of this module runs on the main thread. `Lua` is `Send` under
    /// mlua's `send` feature, so a captured handle would compile; each
    /// spawned body is scanned for one instead.
    #[test]
    fn spawned_bodies_never_name_lua() {
        const SOURCE: &str = include_str!("journal.rs");
        let production = SOURCE.split("#[cfg(test)]").next().unwrap();
        let mut bodies = 0;
        let mut rest = production;
        while let Some(at) = rest.find(".spawn(") {
            let body = &rest[at + ".spawn(".len()..];
            let mut depth = 1usize;
            let mut end = body.len();
            for (i, c) in body.char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            end = i;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let closure = &body[..end];
            assert!(
                !closure.to_ascii_lowercase().contains("lua"),
                "a spawned body names Lua:\n{closure}"
            );
            bodies += 1;
            rest = &body[end..];
        }
        assert_eq!(
            bodies, 4,
            "the spawn sites: the timer, a write, an orphan removal, the look for vanished files"
        );
    }

    // ── Cadence (WS-20) ──────────────────────────────────────────────

    #[tokio::test]
    async fn a_change_is_journaled_after_the_idle_wait_and_not_before() {
        let mut f = fixture();
        let idle = Duration::from_millis(40);
        let path = f.open("a.txt", "one\n").await;
        let rung = f.quiesce(idle, Duration::from_millis(150)).await;

        let typed = Instant::now();
        f.type_text("typed ");
        {
            let state = f.rt.lua().app_data_ref::<JournalState>().unwrap();
            assert!(state.timer_at.is_some(), "the sweep started the timer");
            assert_eq!(state.timer_at, state.deadline);
        }
        // A doorbell rung for something else before the idle wait is over.
        assert!(!drain(f.rt.lua()), "not due yet");
        assert_eq!(io_effects::pending_writes(f.rt.lua()), 0);

        // The sweep's own timer brings the tick, no sooner than the idle
        // wait.
        f.ring_after(rung).await;
        assert!(typed.elapsed() >= idle, "{:?}", typed.elapsed());
        assert_eq!(f.ticks(), 0);
        assert!(drain(f.rt.lua()));
        f.settle().await;

        assert_eq!(text_of(&f.own(&path)).await, "typed one\n");
        assert_eq!(f.ticks(), 1);
        assert!(!drain(f.rt.lua()), "nothing is pending after the tick");
        assert_eq!(f.ticks(), 1);
    }

    /// An idle wait longer than the ceiling makes the ceiling the only way
    /// the tick can come while changes keep coming, however the loop below
    /// is scheduled.
    #[tokio::test]
    async fn continuous_changes_are_journaled_by_the_ceiling() {
        let mut f = fixture();
        let ceiling = Duration::from_millis(150);
        let path = f.open("a.txt", "one\n").await;
        f.quiesce(Duration::from_millis(300), ceiling).await;
        let journal = f.own(&path);

        let first = Instant::now();
        let mut written = None;
        while first.elapsed() < Duration::from_secs(1) {
            f.type_text("x");
            drain(f.rt.lua());
            if io_effects::pending_writes(f.rt.lua()) > 0 || journal.exists() {
                written = Some(first.elapsed());
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let Some(written) = written else {
            panic!("not journaled while the changes kept coming");
        };
        assert!(written >= ceiling, "{written:?}");
        f.settle().await;
        assert!(text_of(&journal).await.starts_with('x'));
    }

    #[tokio::test]
    async fn a_ring_before_a_moved_deadline_re_arms_without_writing() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        let rung = f
            .quiesce(Duration::from_millis(300), Duration::from_secs(10))
            .await;
        f.type_text("a");
        tokio::time::sleep(Duration::from_millis(100)).await;
        f.type_text("b");
        assert_eq!(f.rings(), rung, "the first timer is still out");

        f.ring_after(rung).await;
        assert!(!drain(f.rt.lua()), "the deadline moved on");
        assert_eq!(io_effects::pending_writes(f.rt.lua()), 0);
        {
            let state = f.rt.lua().app_data_ref::<JournalState>().unwrap();
            assert!(state.timer_at.is_some(), "re-armed");
            assert_eq!(state.timer_at, state.deadline);
        }

        f.ring_after(rung + 1).await;
        assert!(drain(f.rt.lua()));
        f.settle().await;
        assert_eq!(text_of(&f.own(&path)).await, "baone\n");
    }

    /// A deadline armed before the server's doorbell is installed rings the
    /// new doorbell, not the placeholder the first timer was started with.
    #[tokio::test]
    async fn a_deadline_armed_before_the_doorbell_rings_the_new_one() {
        let f = fixture();
        f.quiesce(Duration::from_millis(20), Duration::from_secs(10))
            .await;
        set_waker(f.rt.lua(), Arc::new(|| {}));
        f.rt.exec("iota.recovery.__arm()").unwrap();

        let rings = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&rings);
        set_waker(
            f.rt.lua(),
            Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while rings.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "the new doorbell never rang");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(drain(f.rt.lua()));
    }

    #[tokio::test]
    async fn arm_moves_the_deadline_without_a_change() {
        let f = fixture();
        f.quiesce(Duration::ZERO, Duration::ZERO).await;
        assert!(!drain(f.rt.lua()));

        f.rt.exec("iota.recovery.__arm()").unwrap();

        assert!(drain(f.rt.lua()));
        assert_eq!(f.ticks(), 1);
        assert!(f.journals().is_empty(), "nothing to journal");
    }

    // ── What is written ──────────────────────────────────────────────

    #[tokio::test]
    async fn a_file_journal_carries_the_buffers_metadata() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        f.with_buffer(|buf| {
            buf.set_encoding(Encoding::Utf8Bom);
            buf.set_lossy_load(true);
        });

        f.journal_typed("typed ").await;

        let journal = core_io::read_journal(&f.own(&path)).await.unwrap();
        assert_eq!(journal.text, "typed one\n");
        assert_eq!(journal.header.kind, file_kind(&path));
        assert_eq!(journal.header.encoding, Encoding::Utf8Bom);
        assert!(journal.header.lossy);
        assert_eq!(journal.header.identity, Some(identity_of(&path)));
        assert_eq!(f.journals(), vec![f.own(&path)]);
    }

    #[tokio::test]
    async fn a_scratch_journal_names_its_workspace_root() {
        let f = fixture();
        let root = f.path("root");
        {
            let mut editor = f.rt.lua().app_data_mut::<Editor>().unwrap();
            let workspace = editor.default_workspace();
            editor
                .workspace_mut(workspace)
                .unwrap()
                .set_root(Some(Utf8PathBuf::from(&root)));
        }
        f.rt.exec("BUF = iota.create_buffer('')").unwrap();

        f.journal_typed("notes").await;

        let n = f.buffer_id().data().as_ffi();
        let journal = scratch_journal_name(&f.dir(), Some(&root), &f.instance(), n);
        assert_eq!(f.journals(), vec![journal.clone()]);
        let name = journal.file_name().unwrap();
        assert!(name.starts_with("scratch-"), "{name}");
        assert!(
            name.ends_with(&format!("-{}-{n:x}.journal", f.instance())),
            "{name}"
        );
        let read = core_io::read_journal(&journal).await.unwrap();
        assert_eq!(read.text, "notes");
        assert_eq!(
            read.header.kind,
            JournalKind::Scratch {
                root: Some(Utf8PathBuf::from(&root))
            }
        );
    }

    #[tokio::test]
    async fn an_empty_scratch_is_not_journaled() {
        let f = fixture();
        f.rt.exec("BUF = iota.create_buffer('')").unwrap();
        f.with_buffer(|buf| buf.set_modified(true));
        note_edits(f.rt.lua());

        assert!(drain(f.rt.lua()));

        assert_eq!(io_effects::pending_writes(f.rt.lua()), 0);
        assert!(f.journals().is_empty());
    }

    // ── Cleanup on every transition to clean (WS-21) ─────────────────

    #[tokio::test]
    async fn a_save_removes_the_journal() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        f.journal_typed("typed ").await;
        assert!(f.own(&path).exists());

        f.run("t-save", &[]).await;
        assert_eq!(f.rt.eval::<String>("return SAVED").unwrap(), "saved");
        note_edits(f.rt.lua());
        f.settle().await;

        assert!(f.journals().is_empty());
    }

    #[tokio::test]
    async fn clearing_modified_at_the_same_version_removes_the_journal() {
        let mut f = fixture();
        f.open("a.txt", "one\n").await;
        f.journal_typed("typed ").await;
        assert_eq!(f.journals().len(), 1);

        f.with_buffer(|buf| buf.set_modified(false));
        note_edits(f.rt.lua());
        f.settle().await;

        assert!(f.journals().is_empty());
    }

    #[tokio::test]
    async fn a_reload_removes_the_journal() {
        let mut f = fixture();
        f.open("a.txt", "one\n").await;
        f.journal_typed("typed ").await;
        assert_eq!(f.journals().len(), 1);

        f.run("t-reload", &[]).await;
        note_edits(f.rt.lua());
        f.settle().await;

        assert_eq!(view_text(&f.rt, f.v), "one\n");
        assert!(f.journals().is_empty());
    }

    #[tokio::test]
    async fn closing_a_modified_buffer_removes_its_journal() {
        let mut f = fixture();
        f.open("a.txt", "one\n").await;
        f.journal_typed("typed ").await;
        assert_eq!(f.journals().len(), 1);

        f.rt.exec("BUF:close()").unwrap();
        note_edits(f.rt.lua());
        f.settle().await;

        assert!(f.journals().is_empty());
        assert!(
            f.rt.lua()
                .app_data_ref::<JournalState>()
                .unwrap()
                .entries
                .len()
                < 3,
            "the closed buffer's entry is gone"
        );
    }

    #[tokio::test]
    async fn emptying_a_scratch_removes_its_journal() {
        let f = fixture();
        f.rt.exec("BUF = iota.create_buffer('')").unwrap();
        f.journal_typed("notes").await;
        assert_eq!(f.journals().len(), 1);

        f.rt.exec("BUF:delete(0, 5)").unwrap();
        note_edits(f.rt.lua());
        f.settle().await;

        assert!(f.with_buffer(|buf| buf.is_modified()));
        assert!(f.journals().is_empty());
    }

    #[tokio::test]
    async fn a_buffer_bound_to_another_path_writes_the_new_name_and_removes_the_old() {
        let mut f = fixture();
        let old = f.open("a.txt", "one\n").await;
        f.journal_typed("typed ").await;
        assert_eq!(f.journals(), vec![f.own(&old)]);

        let new = f.path("b.txt");
        f.rt.lua().globals().set("NEW", new.as_str()).unwrap();
        f.rt.exec("BUF:set_file_path(NEW)").unwrap();
        f.journal_typed("more ").await;
        f.settle().await;

        assert_eq!(f.journals(), vec![f.own(&new)]);
        let journal = core_io::read_journal(&f.own(&new)).await.unwrap();
        assert_eq!(journal.header.kind, file_kind(&new));
        assert_eq!(journal.text, "more typed one\n");
    }

    /// A save-as whose write an edit overtook leaves the buffer modified under
    /// a new path at an unchanged version. Its journal follows without waiting
    /// for the next edit, or a crash would offer the text for the old file.
    #[tokio::test]
    async fn a_path_change_alone_moves_the_journal() {
        let mut f = fixture();
        let old = f.open("a.txt", "one\n").await;
        f.journal_typed("typed ").await;
        assert_eq!(f.journals(), vec![f.own(&old)]);

        let new = f.path("b.txt");
        f.rt.lua().globals().set("NEW", new.as_str()).unwrap();
        f.rt.exec("BUF:set_file_path(NEW)").unwrap();
        note_edits(f.rt.lua());
        assert!(drain(f.rt.lua()), "the path change arms the tick");
        f.settle().await;
        f.settle().await;

        assert_eq!(f.journals(), vec![f.own(&new)]);
        let journal = core_io::read_journal(&f.own(&new)).await.unwrap();
        assert_eq!(journal.header.kind, file_kind(&new));
    }

    /// A buffer that goes clean while a job holds its journal file queues
    /// the removal; when it changes again before the removal could start,
    /// the new write supersedes it rather than being deleted after landing.
    #[tokio::test]
    async fn a_queued_removal_yields_to_a_newer_write_of_the_same_file() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        f.journal_typed("typed ").await;
        let journal = f.own(&path);
        let staging = io_effects::handle(f.rt.lua()).unwrap();
        assert!(io_effects::claim_path(&staging, &journal));

        f.with_buffer(|buf| buf.set_modified(false));
        note_edits(f.rt.lua());
        f.type_text("again ");
        assert!(drain(f.rt.lua()));
        assert_eq!(io_effects::pending_writes(f.rt.lua()), 1, "both wait");

        io_effects::release_path(&staging, &journal);
        assert!(drain(f.rt.lua()), "the held-back write is still due");
        f.settle().await;
        f.settle().await;

        assert_eq!(text_of(&journal).await, "again typed one\n");
    }

    /// A tick whose write waits for one in flight on its file stays due, and
    /// typing meanwhile does not push the retry past the first change's
    /// ceiling.
    #[tokio::test]
    async fn a_write_that_waited_keeps_the_ceiling_of_its_first_change() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        f.quiesce(Duration::from_secs(60), Duration::from_millis(30))
            .await;
        let staging = io_effects::handle(f.rt.lua()).unwrap();
        let journal = f.own(&path);
        assert!(io_effects::claim_path(&staging, &journal));

        f.type_text("a");
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(drain(f.rt.lua()), "due at the ceiling");
        assert_eq!(f.ticks(), 1);

        f.type_text("b");
        assert!(drain(f.rt.lua()), "still due: the ceiling has passed");
        assert_eq!(f.ticks(), 2);

        io_effects::release_path(&staging, &journal);
        assert!(drain(f.rt.lua()));
        f.settle().await;
        assert_eq!(text_of(&journal).await, "baone\n");
    }

    /// A write meant to replace a buffer's journal under a new name keeps
    /// the old one when it fails: the text stays on disk somewhere.
    #[tokio::test]
    async fn a_failed_write_keeps_the_journal_it_was_to_replace() {
        let mut f = fixture();
        let (path, adopted) = staged_recovery(&mut f).await;
        assert_eq!(apply(&f), "applied");
        // A directory where the own journal goes: the rename onto it fails.
        fs_err::create_dir_all(f.own(&path).as_std_path()).unwrap();

        f.journal_typed("typed ").await;
        f.settle().await;

        assert_eq!(text_of(&adopted).await, "recovered\n");
        assert_eq!(
            f.rt.lua().app_data_ref::<JournalState>().unwrap().entries[&f.buffer_id()].file,
            Some(adopted.clone())
        );

        fs_err::remove_dir(f.own(&path).as_std_path()).unwrap();
        f.rt.exec("iota.recovery.__arm()").unwrap();
        assert!(drain(f.rt.lua()));
        f.settle().await;
        f.settle().await;
        assert_eq!(f.journals(), vec![f.own(&path)]);
        assert_eq!(text_of(&f.own(&path)).await, "typed recovered\n");
    }

    // ── The cap, the policy, the tick, no state directory ────────────

    #[tokio::test]
    async fn a_buffer_over_the_cap_is_not_journaled_and_reported_once() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        f.journal_typed("x").await;
        assert_eq!(f.journals(), vec![f.own(&path)]);
        set_cap(f.rt.lua(), 8);
        ui_effects(&f.rt);

        f.type_text("a long line ");
        assert!(drain(f.rt.lua()));

        assert_eq!(io_effects::pending_writes(f.rt.lua()), 1, "only a removal");
        f.settle().await;
        assert!(f.journals().is_empty(), "the older text is not kept");
        assert_eq!(
            ui_effects(&f.rt),
            vec![UiEffect::BufferMessage {
                buffer: f.buffer_id(),
                text: format!("{path} is over the 8-byte journal cap; not journaled"),
            }]
        );

        f.type_text("more ");
        assert!(drain(f.rt.lua()));
        assert!(ui_effects(&f.rt).is_empty(), "reported once");
        assert!(f.journals().is_empty());
    }

    #[test]
    fn a_report_calls_a_buffer_what_iota_does() {
        let mut buffer = iota_core::buffer::Buffer::new();
        assert_eq!(label(&buffer), "[No Name]");
        buffer.set_file_path(Some(Utf8PathBuf::from("/tmp/a.txt")));
        assert_eq!(label(&buffer), "/tmp/a.txt");
        buffer.set_display_name(Some("notes".to_owned()));
        assert_eq!(label(&buffer), "notes");
    }

    #[tokio::test]
    async fn the_cap_report_uses_the_buffers_name() {
        let mut f = fixture();
        f.open("a.txt", "one\n").await;
        set_cap(f.rt.lua(), 8);
        f.rt.exec(r#"BUF:set_name("git: iota")"#).unwrap();
        ui_effects(&f.rt);
        f.type_text("a long line ");
        assert!(drain(f.rt.lua()));
        assert_eq!(
            ui_effects(&f.rt),
            vec![UiEffect::BufferMessage {
                buffer: f.buffer_id(),
                text: "git: iota is over the 8-byte journal cap; not journaled".to_owned(),
            }]
        );
    }

    #[test]
    fn the_cap_reads_in_mebibytes_when_whole() {
        assert_eq!(cap_label(JOURNAL_TEXT_CAP), "16 MiB");
        assert_eq!(cap_label(8), "8-byte");
    }

    #[tokio::test]
    async fn a_path_holding_a_tab_is_not_journaled() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        f.journal_typed("x").await;
        assert_eq!(f.journals(), vec![f.own(&path)]);
        let tabbed = f.path("a\tb.txt");
        f.rt.lua().globals().set("TABBED", tabbed.as_str()).unwrap();
        f.rt.exec("BUF:set_file_path(TABBED)").unwrap();
        ui_effects(&f.rt);

        f.type_text("typed ");
        assert!(drain(f.rt.lua()));

        assert_eq!(io_effects::pending_writes(f.rt.lua()), 1, "only a removal");
        f.settle().await;
        assert!(ui_effects(&f.rt).is_empty(), "no failure to report");
        assert!(f.journals().is_empty(), "the older text is not kept");
    }

    #[tokio::test]
    async fn journalable_answers_what_the_tick_would_write() {
        let mut f = fixture();
        let journalable = |f: &Fixture| -> bool {
            f.rt.eval("return iota.recovery.__journalable(BUF)")
                .unwrap()
        };
        f.open("a.txt", "one\n").await;
        assert!(!journalable(&f), "no unsaved text");

        f.type_text("x");
        assert!(journalable(&f));

        set_cap(f.rt.lua(), 4);
        assert!(!journalable(&f), "over the cap");
        set_cap(f.rt.lua(), 5);
        assert!(journalable(&f), "at the cap");

        f.rt.exec("iota.paths.state = nil").unwrap();
        assert!(!journalable(&f), "no state directory");
        f.rt.exec("iota.paths.state = STATE").unwrap();

        let tabbed = f.path("a\tb.txt");
        f.rt.lua().globals().set("TABBED", tabbed.as_str()).unwrap();
        f.rt.exec("BUF:set_file_path(TABBED)").unwrap();
        assert!(!journalable(&f), "a path a header cannot carry");

        f.rt.exec("BUF = iota.create_buffer('')").unwrap();
        f.with_buffer(|buf| buf.set_modified(true));
        assert!(!journalable(&f), "an empty scratch");
        f.type_text("notes");
        assert!(journalable(&f));
    }

    #[tokio::test]
    async fn a_declining_policy_writes_nothing_and_removes_the_own_journal() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        f.journal_typed("typed ").await;
        assert_eq!(f.journals(), vec![f.own(&path)]);

        f.rt.exec("DECLINE = true").unwrap();
        f.journal_typed("more ").await;
        assert!(f.journals().is_empty());

        // Asked again at the next change.
        f.rt.exec("DECLINE = false").unwrap();
        f.journal_typed("again ").await;
        assert_eq!(text_of(&f.own(&path)).await, "again more typed one\n");
    }

    #[tokio::test]
    async fn a_failing_policy_counts_as_yes() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        f.rt.exec("iota.recovery.__journal_policy = function() error('broken') end")
            .unwrap();

        f.journal_typed("typed ").await;

        assert_eq!(f.journals(), vec![f.own(&path)]);
    }

    #[tokio::test]
    async fn without_a_state_directory_nothing_is_written_and_the_tick_still_fires() {
        let mut f = fixture();
        f.rt.exec("iota.paths.state = nil").unwrap();
        f.open("a.txt", "one\n").await;

        f.type_text("typed ");
        assert!(drain(f.rt.lua()));

        assert_eq!(f.ticks(), 1);
        assert_eq!(io_effects::pending_writes(f.rt.lua()), 0);
        assert!(!f.dir().exists());
    }

    #[tokio::test]
    async fn a_failed_write_is_reported_once_and_retried_at_the_next_tick() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        // A file where the journal directory goes: every write fails.
        fs_err::write(f.dir().as_std_path(), "in the way").unwrap();
        ui_effects(&f.rt);

        f.journal_typed("typed ").await;
        let reports = ui_effects(&f.rt);
        assert_eq!(reports.len(), 1, "{reports:?}");
        let UiEffect::BufferMessage { buffer, text } = &reports[0] else {
            panic!("{reports:?}");
        };
        assert_eq!(*buffer, f.buffer_id());
        assert!(
            text.starts_with(&format!("journal: cannot write {}: ", f.own(&path))),
            "{text}"
        );

        let journalable = |f: &Fixture| -> bool {
            f.rt.eval("return iota.recovery.__journalable(BUF)")
                .unwrap()
        };
        assert!(!journalable(&f), "the last write failed");

        f.journal_typed("more ").await;
        assert!(ui_effects(&f.rt).is_empty(), "one report per process");

        // The failure left the buffer unjournaled, so a tick with no new
        // change writes it once the directory can be made.
        fs_err::remove_file(f.dir().as_std_path()).unwrap();
        f.rt.exec("iota.recovery.__arm()").unwrap();
        assert!(drain(f.rt.lua()));
        f.settle().await;
        assert_eq!(text_of(&f.own(&path)).await, "more typed one\n");
        assert!(journalable(&f), "a landed write clears the failure");
    }

    // ── Rechecks, and what counts as kept (WS-20/WS-21) ──────────────

    impl Fixture {
        /// Run a recheck, and let what it starts land: first the look for
        /// vanished files, then the writes that look asks for.
        async fn recheck(&self) {
            {
                let mut state = self.rt.lua().app_data_mut::<JournalState>().unwrap();
                assert!(state.recheck_at.is_some(), "no recheck is due");
                state.recheck_at = Some(Instant::now());
            }
            assert!(drain(self.rt.lua()));
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let jobs = {
                    let state = self.rt.lua().app_data_ref::<JournalState>().unwrap();
                    state.scheduler.active_job_count()
                };
                // The recheck's own timer is the one job that stays.
                if jobs <= 1 && io_effects::pending_writes(self.rt.lua()) == 0 {
                    break;
                }
                assert!(Instant::now() < deadline, "a journal job never finished");
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            drain(self.rt.lua());
            self.settle().await;
        }

        fn kept(&self) -> bool {
            self.rt.eval("return iota.recovery.__kept(BUF)").unwrap()
        }
    }

    #[tokio::test]
    async fn a_vanished_journal_is_written_again_with_no_edit() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        f.journal_typed("typed ").await;
        let own = f.own(&path);
        fs_err::remove_file(&own).unwrap();
        let ticks = f.ticks();
        f.recheck().await;
        f.settle().await;

        assert_eq!(text_of(&own).await, "typed one\n");
        assert!(f.ticks() > ticks, "the rewrite is a tick of its own");
        assert!(f.kept());
    }

    /// The recheck considers every buffer again: one that was declined or over
    /// the cap had nothing written at its version, and that can change with no
    /// edit.
    #[tokio::test]
    async fn a_recheck_journals_a_buffer_that_was_kept_out_before() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        f.rt.exec("DECLINE = true").unwrap();
        f.journal_typed("typed ").await;
        assert!(f.journals().is_empty());
        assert!(!f.kept());

        f.rt.exec("DECLINE = false").unwrap();
        let ticks = f.ticks();
        f.recheck().await;
        assert_eq!(text_of(&f.own(&path)).await, "typed one\n");
        assert!(f.kept());
        assert_eq!(f.ticks(), ticks, "a recheck is not a tick");

        set_cap(f.rt.lua(), 2);
        f.recheck().await;
        assert!(f.journals().is_empty(), "the cap came down");
        assert!(!f.kept());
        set_cap(f.rt.lua(), 1024);
        f.recheck().await;
        assert!(f.kept());

        f.rt.exec("DECLINE = true").unwrap();
        f.recheck().await;
        assert!(f.journals().is_empty(), "the policy changed its mind");
        assert!(!f.kept());
    }

    #[tokio::test]
    async fn the_recheck_runs_only_while_something_is_unsaved() {
        let mut f = fixture();
        f.open("a.txt", "one\n").await;
        f.journal_typed("typed ").await;
        let recheck_at = |f: &Fixture| {
            let state = f.rt.lua().app_data_ref::<JournalState>().unwrap();
            (state.recheck_at, state.timer_at)
        };
        let (due, timer) = recheck_at(&f);
        assert!(due.is_some());
        assert_eq!(due, timer, "and its timer is out");

        f.run("t-save", &[]).await;
        note_edits(f.rt.lua());
        f.rt.exec("iota.recovery.__arm()").unwrap();
        assert!(drain(f.rt.lua()));
        assert_eq!(recheck_at(&f).0, None);
    }

    /// A buffer bound to another path holds that file's unsaved changes.
    #[tokio::test]
    async fn a_new_path_is_journaled_under_its_own_name() {
        let mut f = fixture();
        f.open("a.txt", "one\n").await;
        f.journal_typed("typed ").await;
        let moved = f.path("b.txt");
        f.rt.lua().globals().set("MOVED", moved.as_str()).unwrap();
        f.rt.exec("BUF:set_file_path(MOVED)").unwrap();

        f.recheck().await;
        f.settle().await;

        assert_eq!(f.journals(), vec![f.own(&moved)]);
        assert!(f.kept());
    }

    #[tokio::test]
    async fn kept_means_a_file_on_disk_with_this_very_text() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        assert!(!f.kept(), "nothing written");

        f.type_text("typed ");
        assert!(drain(f.rt.lua()));
        assert!(!f.kept(), "spawned is not landed");
        f.settle().await;
        assert!(f.kept());

        f.type_text("more ");
        assert!(!f.kept(), "older text");
        assert!(drain(f.rt.lua()));
        f.settle().await;
        assert!(f.kept());

        f.rt.exec("iota.paths.state = '/elsewhere'").unwrap();
        assert!(!f.kept(), "the next start would not look here");
        f.rt.exec("iota.paths.state = STATE").unwrap();
        fs_err::remove_file(f.own(&path)).unwrap();
        assert!(!f.kept(), "removed behind our back");
    }

    /// The exit has no session left to tell, so what its flush could not write
    /// is counted for the log. Buffers that were never to be written are not
    /// counted.
    #[tokio::test]
    async fn the_exit_reports_the_text_its_flush_did_not_keep() {
        let mut f = fixture();
        let path = f.open("a.txt", "one\n").await;
        f.type_text("typed ");
        flush(f.rt.lua());
        f.settle().await;
        flush(f.rt.lua());
        assert_eq!(report_unkept(f.rt.lua()), 0, "kept");

        fs_err::remove_dir_all(f.dir()).unwrap();
        fs_err::write(f.dir(), "in the way").unwrap();
        flush(f.rt.lua());
        assert_eq!(report_unkept(f.rt.lua()), 1, "still being written");
        f.settle().await;
        assert_eq!(report_unkept(f.rt.lua()), 1, "failed");

        fs_err::remove_file(f.dir()).unwrap();
        flush(f.rt.lua());
        f.settle().await;
        assert_eq!(report_unkept(f.rt.lua()), 0, "the retry kept it");
        assert_eq!(text_of(&f.own(&path)).await, "typed one\n");

        f.rt.exec("DECLINE = true").unwrap();
        flush(f.rt.lua());
        f.settle().await;
        assert_eq!(report_unkept(f.rt.lua()), 0, "declined, not failed");
    }

    // ── Listing and recovery (WS-22) ─────────────────────────────────

    #[tokio::test]
    async fn the_listing_holds_the_foreign_journals_newest_first() {
        let mut f = fixture();
        // Our own journal, written.
        let own = f.open("own.txt", "own\n").await;
        f.journal_typed("typed ").await;
        // One we adopt.
        let adopted_path = f.open("adopted.txt", "adopted\n").await;
        let adopted = file_journal_name(&f.dir(), &adopted_path, "dead0p1", 1);
        foreign(&adopted, file_kind(&adopted_path), None, "recovered\n").await;
        f.run("t-read", &[adopted.as_str(), &adopted_path]).await;
        assert!(
            f.rt.eval::<bool>("return iota.recovery.__apply(BUF, TOKEN)")
                .unwrap()
        );

        let same = f.path("same.txt");
        fs_err::write(&same, "same\n").unwrap();
        let changed = f.path("changed.txt");
        fs_err::write(&changed, "before\n").unwrap();
        let changed_identity = identity_of(&changed);
        fs_err::write(&changed, "after a longer rewrite\n").unwrap();
        let unrecorded = f.path("unrecorded.txt");
        fs_err::write(&unrecorded, "here now\n").unwrap();
        let missing = f.path("missing.txt");
        let dir = f.dir();
        let journal = |path: &str| file_journal_name(&dir, path, "dead0p1", 1);
        foreign(
            &journal(&same),
            file_kind(&same),
            Some(identity_of(&same)),
            "s",
        )
        .await;
        foreign(
            &journal(&changed),
            file_kind(&changed),
            Some(changed_identity),
            "c",
        )
        .await;
        foreign(&journal(&unrecorded), file_kind(&unrecorded), None, "u").await;
        foreign(
            &journal(&missing),
            file_kind(&missing),
            Some(changed_identity),
            "m",
        )
        .await;
        let scratch = scratch_journal_name(&f.dir(), Some("/root"), "dead0p1", 7);
        foreign(
            &scratch,
            JournalKind::Scratch {
                root: Some(Utf8PathBuf::from("/root")),
            },
            None,
            "scratch text",
        )
        .await;
        // A second journal for `same`, by a third process, older.
        let older = file_journal_name(&f.dir(), &same, "beef0p2", 1);
        foreign(&older, file_kind(&same), Some(identity_of(&same)), "older").await;
        let malformed = file_journal_name(&f.dir(), &f.path("bad.txt"), "dead0p1", 1);
        fs_err::write(malformed.as_std_path(), "not a journal").unwrap();
        fs_err::write(f.dir().join("stray.txt").as_std_path(), "not a journal").unwrap();
        for (file, secs) in [
            (journal(&same), 600),
            (journal(&changed), 500),
            (journal(&unrecorded), 400),
            (journal(&missing), 300),
            (scratch.clone(), 200),
            (older.clone(), 100),
        ] {
            set_mtime(&file, secs);
        }

        f.run("t-list", &[]).await;

        assert_eq!(f.err(), "nil");
        let rows: Vec<Table> = f.rt.eval("return ROWS").unwrap();
        let files: Vec<String> = rows.iter().map(|row| row.get("file").unwrap()).collect();
        let expected: Vec<String> = [
            journal(&same),
            journal(&changed),
            journal(&unrecorded),
            journal(&missing),
            scratch.clone(),
            older.clone(),
        ]
        .iter()
        .map(|file| file.to_string())
        .collect();
        assert_eq!(
            files, expected,
            "own {own}, adopted, malformed and strays left out"
        );
        let field = |i: usize, name: &str| -> Value { rows[i].get(name).unwrap() };
        let disks: Vec<Value> = (0..6).map(|i| field(i, "disk")).collect();
        let text = |value: &Value| value.to_string().unwrap();
        assert_eq!(
            disks.iter().take(4).map(text).collect::<Vec<_>>(),
            ["same", "changed", "changed", "missing"]
        );
        assert!(disks[4].is_nil(), "a scratch row has no disk state");
        assert_eq!(text(&field(0, "kind")), "file");
        assert_eq!(text(&field(0, "path")), same);
        assert!(field(0, "root").is_nil());
        assert_eq!(field(0, "at").as_i64(), Some(600));
        assert_eq!(field(0, "size").as_i64(), Some(1));
        assert_eq!(text(&field(0, "encoding")), "utf-8-bom");
        assert_eq!(field(0, "lossy").as_boolean(), Some(false));
        assert_eq!(text(&field(4, "kind")), "scratch");
        assert_eq!(text(&field(4, "root")), "/root");
        assert!(field(4, "path").is_nil());
        assert_eq!(field(4, "size").as_i64(), Some(12));

        f.run("t-list", &[&same]).await;
        let rows: Vec<Table> = f.rt.eval("return ROWS").unwrap();
        let files: Vec<String> = rows.iter().map(|row| row.get("file").unwrap()).collect();
        assert_eq!(files, [journal(&same).to_string(), older.to_string()]);
    }

    #[tokio::test]
    async fn a_missing_journal_directory_lists_empty_and_no_state_is_unavailable() {
        let mut f = fixture();
        f.run("t-list", &[]).await;
        assert_eq!(f.rt.eval::<usize>("return #ROWS").unwrap(), 0);

        f.rt.exec("iota.paths.state = nil").unwrap();
        f.run("t-list", &[]).await;
        assert_eq!(f.err(), "unavailable");
    }

    /// Open `a.txt`, then fabricate a foreign journal of it holding
    /// `recovered\n` with the file's identity, and read it into `TOKEN`.
    async fn staged_recovery(f: &mut Fixture) -> (String, Utf8PathBuf) {
        let path = f.open("a.txt", "on disk\n").await;
        let journal = file_journal_name(&f.dir(), &path, "dead0p1", 1);
        foreign(
            &journal,
            file_kind(&path),
            Some(identity_of(&path)),
            "recovered\n",
        )
        .await;
        f.run("t-read", &[journal.as_str(), &path]).await;
        assert_eq!(f.err(), "nil");
        (path, journal)
    }

    fn apply(f: &Fixture) -> String {
        f.rt.eval(
            r#"
            local ok, err = iota.recovery.__apply(BUF, TOKEN)
            return ok and "applied" or err.code
            "#,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_recovery_is_one_undo_node_modified_with_the_headers_metadata() {
        let mut f = fixture();
        let (path, journal) = staged_recovery(&mut f).await;
        let header = JournalHeader {
            kind: file_kind(&path),
            encoding: Encoding::Utf8Bom,
            lossy: true,
            identity: None,
        };
        core_io::write_journal(&journal, &header, "recovered\n")
            .await
            .unwrap();
        f.run("t-read", &[journal.as_str(), &path]).await;

        assert_eq!(apply(&f), "applied");

        assert_eq!(view_text(&f.rt, f.v), "recovered\n");
        let (modified, encoding, lossy) =
            f.with_buffer(|buf| (buf.is_modified(), buf.encoding(), buf.is_lossy_load()));
        assert!(modified);
        assert_eq!(encoding, Encoding::Utf8Bom);
        assert!(lossy);
        assert!(undo(&f.rt, f.v));
        assert_eq!(view_text(&f.rt, f.v), "on disk\n", "one undo node");
        assert_eq!(apply(&f), "stale_token", "the apply consumed the read");
    }

    #[tokio::test]
    async fn matches_compares_the_text_without_consuming_the_read() {
        let mut f = fixture();
        let (path, journal) = staged_recovery(&mut f).await;
        let matches = |f: &Fixture| -> bool {
            f.rt.eval("return iota.recovery.__matches(BUF, TOKEN)")
                .unwrap()
        };
        assert!(!matches(&f));

        foreign(&journal, file_kind(&path), None, "on disk\n").await;
        f.run("t-read", &[journal.as_str(), &path]).await;
        assert!(matches(&f));
        assert!(matches(&f), "still staged");
        assert_eq!(apply(&f), "applied");
    }

    #[tokio::test]
    async fn a_recovered_buffer_saves_against_the_file_as_the_read_found_it() {
        let mut f = fixture();
        let (path, _) = staged_recovery(&mut f).await;
        // Written after the load recorded the file, before the read.
        fs_err::write(&path, "changed before the read\n").unwrap();
        f.run(
            "t-read",
            &[
                file_journal_name(&f.dir(), &path, "dead0p1", 1).as_str(),
                &path,
            ],
        )
        .await;
        assert_eq!(apply(&f), "applied");

        f.run("t-save", &[]).await;

        assert_eq!(f.rt.eval::<String>("return SAVED").unwrap(), "saved");
        assert_eq!(
            fs_err::read_to_string(&path).unwrap(),
            "\u{feff}recovered\n",
            "saved in the journal's encoding"
        );
    }

    #[tokio::test]
    async fn a_file_changed_after_the_read_refuses_the_save() {
        let mut f = fixture();
        let (path, _) = staged_recovery(&mut f).await;
        fs_err::write(&path, "changed after the read\n").unwrap();
        assert_eq!(apply(&f), "applied");

        f.run("t-save", &[]).await;

        assert_eq!(
            f.rt.eval::<String>("return SAVED").unwrap(),
            "changed_on_disk"
        );
        assert_eq!(
            fs_err::read_to_string(&path).unwrap(),
            "changed after the read\n"
        );
    }

    #[tokio::test]
    async fn a_missing_file_recovers_with_no_identity() {
        let mut f = fixture();
        let (path, _) = staged_recovery(&mut f).await;
        fs_err::remove_file(&path).unwrap();
        f.run(
            "t-read",
            &[
                file_journal_name(&f.dir(), &path, "dead0p1", 1).as_str(),
                &path,
            ],
        )
        .await;

        assert_eq!(apply(&f), "applied");

        assert_eq!(f.with_buffer(|buf| buf.disk_identity()), None);
        f.run("t-save", &[]).await;
        assert_eq!(f.rt.eval::<String>("return SAVED").unwrap(), "saved");
        assert_eq!(
            fs_err::read_to_string(&path).unwrap(),
            "\u{feff}recovered\n"
        );
    }

    #[tokio::test]
    async fn an_adopted_journal_is_kept_until_its_replacement_lands() {
        let mut f = fixture();
        let (path, journal) = staged_recovery(&mut f).await;
        fs_err::write(&path, "changed since the crash\n").unwrap();
        f.run("t-read", &[journal.as_str(), &path]).await;
        f.quiesce(Duration::ZERO, Duration::ZERO).await;
        assert_eq!(apply(&f), "applied");
        note_edits(f.rt.lua());

        // The recovery armed the tick: no change is needed for the buffer's
        // own journal, and the adopted one stays until that has landed.
        assert!(drain(f.rt.lua()));
        assert_eq!(io_effects::pending_writes(f.rt.lua()), 1);
        assert!(journal.exists());
        f.settle().await;
        f.settle().await;

        assert_eq!(f.journals(), vec![f.own(&path)]);
        let own = core_io::read_journal(&f.own(&path)).await.unwrap();
        assert_eq!(own.text, "recovered\n");
        assert_eq!(
            own.header.identity,
            Some(identity_of(&path)),
            "the file as it is today"
        );
    }

    /// A journal gone since it was read — discarded while its prompt waited —
    /// is written again from the recovered buffer at the next tick.
    #[tokio::test]
    async fn a_recovery_whose_journal_has_gone_is_journaled_again() {
        let mut f = fixture();
        let (path, journal) = staged_recovery(&mut f).await;
        fs_err::remove_file(journal.as_std_path()).unwrap();
        f.quiesce(Duration::ZERO, Duration::ZERO).await;
        assert_eq!(apply(&f), "applied");

        note_edits(f.rt.lua());
        assert!(drain(f.rt.lua()), "the recovery armed the tick");
        f.settle().await;
        f.settle().await;

        assert_eq!(f.journals(), vec![f.own(&path)]);
        assert_eq!(text_of(&f.own(&path)).await, "recovered\n");
    }

    /// A journal belongs to one buffer. Recovering it into a second while the
    /// first still counts on it is refused, and the second is untouched.
    #[tokio::test]
    async fn a_journal_another_buffer_recovered_is_refused() {
        let mut f = fixture();
        let (_, journal) = staged_recovery(&mut f).await;
        assert_eq!(apply(&f), "applied");
        f.rt.exec("FIRST = BUF; BUF = iota.create_buffer('')")
            .unwrap();
        f.run("t-read", &[journal.as_str()]).await;
        f.rt.exec("SECOND_READ = TOKEN").unwrap();
        f.run("t-read", &[journal.as_str()]).await;

        let refusal: String =
            f.rt.eval(
                r#"local ok, err = iota.recovery.__apply(BUF, TOKEN)
                   return ok and "applied" or (err.code .. ": " .. err.message)"#,
            )
            .unwrap();

        assert_eq!(refusal, format!("adopted: {journal} was already recovered"));
        assert_eq!(f.with_buffer(|buf| buf.text()), "");
        assert!(!f.with_buffer(|buf| buf.is_modified()));
        assert_eq!(apply(&f), "stale_token", "the refusal consumed the read");

        // A closed buffer no longer counts on the file, whether or not it has
        // been swept.
        f.rt.exec("FIRST:close(); TOKEN = SECOND_READ").unwrap();
        assert_eq!(apply(&f), "applied");
    }

    /// A journal whose replacement lands while another buffer has since
    /// recovered it stays until that buffer's own replacement lands too.
    #[tokio::test]
    async fn a_journal_a_buffer_still_names_is_not_retired() {
        let mut f = fixture();
        let (_, journal) = staged_recovery(&mut f).await;
        assert_eq!(apply(&f), "applied");
        note_edits(f.rt.lua());
        assert!(
            drain(f.rt.lua()),
            "the first buffer's own journal is spawned"
        );
        f.rt.exec("BUF = iota.create_buffer('')").unwrap();
        f.run("t-read", &[journal.as_str()]).await;
        assert_eq!(apply(&f), "applied", "nothing names it any more");

        assert!(drain(f.rt.lua()), "the second buffer's own journal too");
        let deadline = Instant::now() + Duration::from_secs(5);
        while io_effects::pending_writes(f.rt.lua()) > 0 || f.journals().len() < 3 {
            assert!(Instant::now() < deadline, "the writes never landed");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(journal.exists(), "the second buffer still counts on it");

        f.settle().await;
        f.settle().await;
        assert!(!journal.exists());
        assert_eq!(f.journals().len(), 2);
    }

    #[tokio::test]
    async fn an_adopted_journal_goes_at_the_next_clean_transition() {
        let mut f = fixture();
        let (_, journal) = staged_recovery(&mut f).await;
        assert_eq!(apply(&f), "applied");
        assert!(journal.exists());

        f.run("t-save", &[]).await;
        note_edits(f.rt.lua());
        f.settle().await;

        assert!(f.journals().is_empty());
    }

    #[tokio::test]
    async fn a_buffer_rebound_since_the_read_is_refused() {
        let mut f = fixture();
        let (_, journal) = staged_recovery(&mut f).await;
        let other = f.path("other.txt");
        f.rt.lua().globals().set("OTHER", other.as_str()).unwrap();
        f.rt.exec("BUF:set_file_path(OTHER)").unwrap();

        assert_eq!(apply(&f), "path_changed");
        assert_eq!(view_text(&f.rt, f.v), "on disk\n");

        // A read staged for no file cannot land in a buffer that has one.
        f.run("t-read", &[journal.as_str()]).await;
        assert_eq!(f.err(), "nil");
        assert_eq!(apply(&f), "path_changed");
    }

    #[tokio::test]
    async fn the_cancel_sweep_drops_a_staged_read() {
        let mut f = fixture();
        staged_recovery(&mut f).await;

        io_effects::clear(f.rt.lua());

        let code: String =
            f.rt.eval("return select(2, iota.recovery.__matches(BUF, TOKEN)).code")
                .unwrap();
        assert_eq!(code, "stale_token");
        assert_eq!(apply(&f), "stale_token");
    }

    #[tokio::test]
    async fn a_scratch_journal_recovers_into_a_scratch_buffer() {
        let mut f = fixture();
        let scratch = scratch_journal_name(&f.dir(), None, "dead0p1", 3);
        foreign(
            &scratch,
            JournalKind::Scratch { root: None },
            None,
            "scratch text",
        )
        .await;
        f.rt.exec("BUF = iota.create_buffer('')").unwrap();

        f.run("t-read", &[scratch.as_str()]).await;
        assert_eq!(apply(&f), "applied");

        assert_eq!(f.with_buffer(|buf| buf.text()), "scratch text");
        assert!(f.with_buffer(|buf| buf.is_modified()));
    }

    #[test]
    fn the_query_tells_own_and_foreign_names_apart() {
        let query = JournalQuery {
            dir: Utf8PathBuf::from("/j"),
            key: None,
            instance: "abcp1i0".to_owned(),
            adopted: HashSet::new(),
        };
        assert!(query.wants("0123456789abcdef-dead0p1-3.journal"));
        assert!(query.wants("scratch-0123456789abcdef-dead0p1-3.journal"));
        assert!(!query.wants("0123456789abcdef-abcp1i0-3.journal"));
        assert!(!query.wants("scratch-0123456789abcdef-abcp1i0-3.journal"));
        assert!(!query.wants(".tmpAbCd12"));
        assert!(!query.wants("notes.txt"));

        let keyed = JournalQuery {
            key: Some("0123456789abcdef".to_owned()),
            ..query
        };
        assert!(keyed.wants("0123456789abcdef-dead0p1-3.journal"));
        assert!(!keyed.wants("fedcba9876543210-dead0p1-3.journal"));
        assert!(!keyed.wants("scratch-0123456789abcdef-dead0p1-3.journal"));
    }

    #[tokio::test]
    async fn two_installs_in_one_process_have_distinct_instances() {
        let first = fixture();
        let second = fixture();
        assert_ne!(first.instance(), second.instance());
        assert!(!first.instance().contains('-'));
    }
}
