//! The command dispatcher: fresh coroutine per command, with yield demotion
//! (DESIGN §4.2).
//!
//! A command is a Lua function registered via `iota.command.define`. Dispatching
//! one runs it in a fresh coroutine resumed *synchronously on the main thread*:
//!
//! - If it returns without yielding, it was interactive and finished in this
//!   tick.
//! - If it yields, it is **demoted**: the coroutine is parked, the yielded
//!   *effect* descriptor is handed to the background [`Scheduler`], and the
//!   keystroke pipeline returns immediately. When the effect's Rust future
//!   completes, it sends a plain value back over a channel; [`pump`](Dispatcher::pump),
//!   called on the main thread between keystrokes, resumes the coroutine with it.
//!
//! As DESIGN §9 requires, Lua only ever runs on the main thread. Async
//! primitives are pure-Lua shims that `coroutine.yield` an effect
//! table; only the Rust future and an inert result value cross the thread
//! boundary, never the Lua state.
//!
//! Staleness safety follows the *gather async, apply sync* idiom: do all
//! yielding work first, then apply edits in a [`buffer:transact`] segment that
//! forbids yields (see `buffer.rs`). Marks remap across the intervening edits;
//! raw offsets are covered by the per-resumed-command `E_STALE` guard (see
//! `stale.rs`): parking records buffer versions, resuming installs them as the
//! [`StaleGuard`], and positional API calls raise on a version mismatch.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use iota_core::buffer::BufferId;
use iota_core::{encoding, io};
use mlua::{Function, IntoLuaMulti, Lua, MultiValue, Table, Thread, ThreadStatus, Value};
use parking_lot::Mutex;

use crate::client_request::{self, ClientRequestEffect};
use crate::io_effects::{self, IoJobStart};
use crate::journal;
use crate::replace_jobs;
use crate::scheduler::{JobId, Scheduler};
use crate::stale::{self, StaleGuard};
use crate::task::JobError;
use crate::word_jobs;

/// Identifies a parked (demoted) command awaiting resumption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CommandId(u64);

/// The result of dispatching (or resuming) a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatch {
    /// Ran to completion in the interactive domain (never yielded this turn).
    Completed,
    /// Yielded and was demoted to the background domain; resumes later.
    Demoted(CommandId),
}

/// The outcome of one [`pump_one`](Dispatcher::pump_one): which command resumed
/// and how that segment ended. A resumed command's Lua error is stored here and
/// not returned as `Err`, because the caller must learn `id` and `terminal`
/// even then, and `?` would lose that context.
#[derive(Debug)]
pub struct Pumped {
    /// The command that was resumed.
    pub id: CommandId,
    /// `true` if the command is no longer parked: it either finished this segment
    /// (its coroutine returned) or raised. `false` if it yielded again and
    /// re-parked.
    pub terminal: bool,
    /// The error a resumed command raised, if any. The command is [`terminal`]
    /// and its `id` is known regardless; [`pump`](Dispatcher::pump) turns this
    /// back into an `Err` for its callers.
    ///
    /// [`terminal`]: Pumped::terminal
    pub error: Option<mlua::Error>,
}

/// The Lua setup installed into the `iota` global: the command registry and the
/// async shims that turn a yield into an effect descriptor. Authored as a real
/// `.lua` file and embedded at compile time so the binary stays self-contained
/// (keymap-state-mode.org §13.x packaging).
const SETUP_LUA: &str = include_str!("../../runtime/core/command.lua");

/// A value handed back to a parked coroutine when its effect completes.
///
/// Resumption is *multi-value*: [`into_multi`](ResumeValue::into_multi) yields
/// what the coroutine receives from `coroutine.yield`. [`Outcome`] carries the
/// §9 environmental-failure convention across the park/resume boundary (AL2-2):
/// `Ok` resumes as `true` and `Err(m)` as `nil, m`, which is what every
/// `iota.*` environmental API returns.
///
/// [`Outcome`]: ResumeValue::Outcome
enum ResumeValue {
    /// Resume with `nil` (e.g. after a sleep).
    Unit,
    /// Resume with a string (e.g. the result of a fetch).
    Text(String),
    /// Resume with an environmental outcome: `Ok(())` → `true`; `Err(failure)`
    /// → `nil, message, code, seen`, the last two when the failure carries
    /// them. Used by the file-IO effects (AL2-2, F1-4).
    Outcome(Result<(), JobFailure>),
}

/// An environmental failure crossing the park/resume boundary (AL2-2): the
/// message every shim relays, plus a code for the failures Lua tells apart by
/// name. Those are `changed_on_disk` and `read_only` (docs/async-loop.org
/// §8.5, F1-4) and a state file's `not_found` (WS-15). `None` leaves the
/// shim's generic code in place.
struct JobFailure {
    code: Option<&'static str>,
    message: String,
    /// The file a save was refused over ([`FileIdentity::to_header`]), opaque
    /// to Lua, which hands it back once the user agrees to replace it.
    ///
    /// [`FileIdentity::to_header`]: iota_core::io::FileIdentity::to_header
    seen: Option<String>,
}

impl From<String> for JobFailure {
    fn from(message: String) -> Self {
        Self {
            code: None,
            message,
            seen: None,
        }
    }
}

impl JobFailure {
    /// A core I/O error, with a code for each refusal the `save` command asks
    /// about.
    fn from_io(err: &iota_core::error::Error) -> Self {
        let (code, found) = match err {
            iota_core::error::Error::ChangedOnDisk { found, .. } => {
                (Some("changed_on_disk"), *found)
            }
            iota_core::error::Error::ReadOnly { found, .. } => (Some("read_only"), Some(*found)),
            _ => (None, None),
        };
        Self {
            code,
            message: err.to_string(),
            seen: found.map(|file| file.to_header()),
        }
    }
}

impl ResumeValue {
    fn into_multi(self, lua: &Lua) -> mlua::Result<MultiValue> {
        match self {
            ResumeValue::Unit => Value::Nil.into_lua_multi(lua),
            ResumeValue::Text(text) => Value::String(lua.create_string(&text)?).into_lua_multi(lua),
            ResumeValue::Outcome(Ok(())) => true.into_lua_multi(lua),
            ResumeValue::Outcome(Err(JobFailure {
                code,
                message,
                seen,
            })) => (Value::Nil, message, code, seen).into_lua_multi(lua),
        }
    }
}

/// A completed effect, ready to resume its command on the main thread.
struct Resumption {
    id: CommandId,
    value: ResumeValue,
}

/// The doorbell the server installs (AL1-2): a completed background job (or a
/// [`resolve`](Dispatcher::resolve)) rings it so the resume becomes a wake source
/// of the serve loop's blocking point. It is absent by default: tests and
/// simple drivers pump directly, so no wake is needed.
type Waker = Arc<dyn Fn() + Send + Sync>;

/// The resumption channel paired with the doorbell current when it was taken.
/// Every path that queues a [`Resumption`] does so through [`send`](ResumeGate::send),
/// so no effect arm can deliver a resumption without ringing.
///
/// Contract: **ring after the send, never before.** A wake that raced ahead of
/// its value would let [`pump`](Dispatcher::pump) find an empty channel, and
/// the value would then wait until the next unrelated ring. In the enforced
/// order a spurious ring is harmless (pumping an empty channel is a no-op) and
/// N sends coalesce into as few wakes as the loop needs, because each wake
/// drains whatever is ready.
#[derive(Clone)]
struct ResumeGate {
    tx: Sender<Resumption>,
    waker: Option<Waker>,
}

impl ResumeGate {
    fn send(&self, resumption: Resumption) {
        let _ = self.tx.send(resumption);
        if let Some(waker) = &self.waker {
            waker();
        }
    }
}

/// A parked command: its coroutine, the background job feeding it (if any), and
/// the buffer versions it had acknowledged when it parked (DESIGN §4.2; these
/// become the [`StaleGuard`] for its next resumed segment).
///
/// `job` is `None` for a command parked on a *server-initiated request* (P4-21):
/// a prompt or clipboard read has no tokio job to cancel and is resolved by a
/// wire `Response`, not a background future.
struct Parked {
    thread: Thread,
    job: Option<JobId>,
    observed: HashMap<BufferId, u64>,
}

/// Routes input to Lua commands and manages their demotion/resumption.
pub struct Dispatcher {
    scheduler: Arc<Scheduler>,
    parked: HashMap<CommandId, Parked>,
    next_id: u64,
    resume_tx: Sender<Resumption>,
    resume_rx: Receiver<Resumption>,
    /// Rung after every resumption is queued (AL1-2). Behind a lock so the server
    /// can install it after construction and a spawned job can clone the current
    /// one at spawn time.
    waker: Mutex<Option<Waker>>,
    /// Commands that parked *for the first time* since the last drain (AL1-5).
    /// The server maps each to the segment's owner; re-parks never appear here,
    /// so ownership assigned at first park survives arbitrarily many resumes.
    newly_demoted: Mutex<Vec<CommandId>>,
}

impl Dispatcher {
    /// Create a dispatcher backed by `scheduler` for its background effects.
    pub fn new(scheduler: Arc<Scheduler>) -> Self {
        let (resume_tx, resume_rx) = unbounded();
        Self {
            scheduler,
            parked: HashMap::new(),
            next_id: 0,
            resume_tx,
            resume_rx,
            waker: Mutex::new(None),
            newly_demoted: Mutex::new(Vec::new()),
        }
    }

    /// Install the doorbell rung after each resumption is queued (AL1-2). The
    /// server passes a closure that enqueues a wake on its event loop; without one
    /// (tests, the blocking debug-client pump) resumptions still queue and
    /// [`pump`](Dispatcher::pump) still drains them; only the automatic wake is
    /// absent. A job captures the waker current when it was spawned.
    pub fn set_waker(&self, waker: Arc<dyn Fn() + Send + Sync>) {
        *self.waker.lock() = Some(waker);
    }

    /// Drain the ids of commands that parked for the first time since the last
    /// call (AL1-5). The server maps each to the segment that spawned it.
    pub fn take_newly_demoted(&self) -> Vec<CommandId> {
        std::mem::take(&mut self.newly_demoted.lock())
    }

    /// Install the `iota.command` / `iota.async` Lua surface. Call once, after
    /// the `iota` global exists.
    pub fn install(&self, lua: &Lua) -> mlua::Result<()> {
        crate::keymap::load_runtime_file(lua, "core/command.lua", SETUP_LUA)
    }

    /// Dispatch the registered command `name`: run it in a fresh coroutine,
    /// resumed once synchronously with no argument.
    pub fn dispatch(&mut self, lua: &Lua, name: &str) -> mlua::Result<Dispatch> {
        let function = command_function(lua, name)?;
        self.dispatch_function(lua, function, Value::Nil)
    }

    /// Dispatch an anonymous command `function`, passing `arg` as its single
    /// argument (the dispatch context, for keymap-resolved bindings; keymap
    /// design §8). Runs in a fresh coroutine resumed once synchronously; yield
    /// demotion applies exactly as for a named command.
    pub fn dispatch_function(
        &mut self,
        lua: &Lua,
        function: Function,
        arg: Value,
    ) -> mlua::Result<Dispatch> {
        let thread = lua.create_thread(function)?;
        let id = self.alloc_id();
        let dispatch = self.drive(lua, id, thread, arg)?;
        if let Dispatch::Demoted(id) = dispatch {
            // First park only: re-parks resume through `pump_one`, which drives
            // the coroutine directly and never reaches this point (AL1-5).
            self.newly_demoted.lock().push(id);
        }
        Ok(dispatch)
    }

    /// Resume every command whose effect has completed since the last call,
    /// without blocking. Call on the main thread between keystrokes. Stops and
    /// surfaces the first resumed command that raised, leaving any still-queued
    /// resumptions for the next call. Callers rely on this behavior.
    pub fn pump(&mut self, lua: &Lua) -> mlua::Result<()> {
        while let Some(pumped) = self.pump_one(lua)? {
            if let Some(error) = pumped.error {
                return Err(error);
            }
        }
        Ok(())
    }

    /// Resume at most one ready command and report what happened, without
    /// blocking. `Ok(None)` when nothing is ready. Resumptions for canceled
    /// commands are discarded transparently — they are not a resumed segment — so
    /// a returned [`Pumped`] always names a command that actually ran. Unlike
    /// [`pump`](Dispatcher::pump), a resumed command's Lua error is reported *in*
    /// the [`Pumped`] (its `error` field) rather than as `Err`, so the caller
    /// still learns the id and that the command is terminal; only
    /// infrastructure failures surface as `Err`.
    pub fn pump_one(&mut self, lua: &Lua) -> mlua::Result<Option<Pumped>> {
        loop {
            let Ok(resumption) = self.resume_rx.try_recv() else {
                return Ok(None);
            };
            if let Some(pumped) = self.resume_one(lua, resumption)? {
                return Ok(Some(pumped));
            }
        }
    }

    /// Block up to `timeout` for one effect to complete and resume its command.
    /// Returns `true` if one was processed. Intended for tests and simple
    /// drivers; production code uses [`pump`](Dispatcher::pump). A resumed
    /// command's Lua error propagates as `Err`.
    pub fn pump_blocking(&mut self, lua: &Lua, timeout: Duration) -> mlua::Result<bool> {
        match self.resume_rx.recv_timeout(timeout) {
            Ok(resumption) => match self.resume_one(lua, resumption)? {
                Some(Pumped {
                    error: Some(error), ..
                }) => Err(error),
                _ => Ok(true),
            },
            Err(_) => Ok(false),
        }
    }

    /// Number of demoted commands awaiting resumption.
    pub fn parked_count(&self) -> usize {
        self.parked.len()
    }

    /// Dispatch everything `iota.command.spawn` queued during the segment
    /// (docs/completion.org CS-3): each entry runs as its own fresh-coroutine
    /// command with ordinary yield demotion, so synchronous policy code can
    /// hand off work that parks. Errors are isolated per entry (the E-1
    /// rule: a failing spawned gather must not take the loop down) and a
    /// spawned command may queue further spawns, drained in the same call
    /// up to a defensive round bound.
    pub fn drain_spawns(&mut self, lua: &Lua) {
        for _ in 0..8 {
            let batch: Vec<Function> = {
                let Ok(queue) = spawn_queue(lua) else {
                    return;
                };
                if queue.raw_len() == 0 {
                    return;
                }
                let batch = queue.sequence_values::<Function>().flatten().collect();
                let _ = queue.clear();
                batch
            };
            for function in batch {
                if let Err(error) = self.dispatch_function(lua, function, Value::Nil) {
                    log::warn!("spawned command failed: {error}");
                }
            }
        }
        log::warn!("command.spawn: drain rounds exhausted — a spawn loop?");
    }

    /// Drop everything still queued by `iota.command.spawn`. This is part of
    /// the C-g sweep: work that is queued but not dispatched counts as pending.
    pub fn clear_spawns(lua: &Lua) {
        if let Ok(queue) = spawn_queue(lua) {
            let _ = queue.clear();
        }
    }

    /// Cancel a parked command: drop its coroutine (it is simply never resumed)
    /// and signal its background job to stop (DESIGN §4.2 cancellation). A
    /// command parked on a client request (P4-21) has no job to cancel; a late
    /// `Response` then resolves a dead id and is dropped by [`resume`].
    pub fn cancel(&mut self, id: CommandId) -> bool {
        match self.parked.remove(&id) {
            Some(parked) => {
                if let Some(job) = parked.job {
                    self.scheduler.cancel(job);
                }
                true
            }
            None => false,
        }
    }

    /// Cancel every parked command (the `C-g` sweep).
    pub fn cancel_all(&mut self) {
        for (_, parked) in self.parked.drain() {
            if let Some(job) = parked.job {
                self.scheduler.cancel(job);
            }
        }
    }

    /// Resolve a command parked on a server-initiated request (P4-21): feed the
    /// client's answer back over the resumption channel and ring the doorbell so
    /// the resume happens as the next wake iteration (AL1-3). `None` resumes the
    /// command with `nil` (a declined prompt or absent clipboard); `Some(text)`
    /// with the string. A resolve for a canceled id is harmless, because
    /// [`pump_one`](Dispatcher::pump_one) discards it under the stale-resumption
    /// rule. The send failing (channel gone) is ignored, matching the
    /// background-effect path.
    pub fn resolve(&self, id: CommandId, value: Option<String>) {
        let value = match value {
            None => ResumeValue::Unit,
            Some(text) => ResumeValue::Text(text),
        };
        self.resume_gate().send(Resumption { id, value });
    }

    // ── Internals ────────────────────────────────────────────────────

    fn alloc_id(&mut self) -> CommandId {
        let id = CommandId(self.next_id);
        self.next_id += 1;
        id
    }

    /// Resume `thread` once with `resume_value`; park it again if it yields.
    /// `resume_value` is `IntoLuaMulti` so that it accepts either the single
    /// initial argument or a multi-value resume ([`ResumeValue::Outcome`],
    /// AL2-2).
    fn drive(
        &mut self,
        lua: &Lua,
        id: CommandId,
        thread: Thread,
        resume_value: impl IntoLuaMulti,
    ) -> mlua::Result<Dispatch> {
        let yielded: MultiValue = thread.resume(resume_value)?;
        match thread.status() {
            ThreadStatus::Resumable => {
                let effect = yielded.into_iter().next().unwrap_or(Value::Nil);
                let job = self.spawn_effect(lua, id, &effect)?;
                // Park-time observation set. On a first park this is every
                // buffer's current version (the first segment ran
                // synchronously, so there were no foreign edits). On a re-park
                // it carries the active guard forward so unacknowledged foreign
                // edits stay stale.
                let observed = stale::park_observations(lua);
                self.parked.insert(
                    id,
                    Parked {
                        thread,
                        job,
                        observed,
                    },
                );
                Ok(Dispatch::Demoted(id))
            }
            // Finished (returned) or errored-and-finished: either way it is no
            // longer resumable, so the command is done this turn.
            _ => Ok(Dispatch::Completed),
        }
    }

    /// The resumption channel bundled with the doorbell current at this instant.
    /// Because the waker is read here and not at construction, the server can
    /// install it afterward, and each job captures the one in force when it
    /// was spawned.
    fn resume_gate(&self) -> ResumeGate {
        ResumeGate {
            tx: self.resume_tx.clone(),
            waker: self.waker.lock().clone(),
        }
    }

    /// The single resume path (AL1-3): drive `resumption`'s command one segment
    /// and classify the outcome. `Ok(None)` means the command was already
    /// canceled and the resumption is discarded; otherwise the returned
    /// [`Pumped`] names the command, says whether it is now terminal, and carries
    /// any Lua error it raised. Only an infrastructure failure (materializing the
    /// resume value) surfaces as `Err`.
    fn resume_one(&mut self, lua: &Lua, resumption: Resumption) -> mlua::Result<Option<Pumped>> {
        let id = resumption.id;
        let Some(parked) = self.parked.remove(&id) else {
            // Already canceled; drop the stale result.
            return Ok(None);
        };
        let value = resumption.value.into_multi(lua)?;
        // The staleness guard is active for exactly this resumed segment;
        // installing/removing app_data requires no outstanding borrows, which
        // holds here (between keystrokes, outside any editor borrow).
        lua.set_app_data(StaleGuard::new(parked.observed));
        let driven = self.drive(lua, id, parked.thread, value);
        lua.remove_app_data::<StaleGuard>();
        // A re-park is not terminal. A clean finish or a raise both end the
        // command, and an erroring resume must count as terminal so the server
        // can release its ownership.
        Ok(Some(match driven {
            Ok(Dispatch::Demoted(_)) => Pumped {
                id,
                terminal: false,
                error: None,
            },
            Ok(Dispatch::Completed) => Pumped {
                id,
                terminal: true,
                error: None,
            },
            Err(error) => Pumped {
                id,
                terminal: true,
                error: Some(error),
            },
        }))
    }

    /// Interpret a yielded effect table. A background effect (`sleep`, `echo`)
    /// spawns a Rust job that eventually resumes command `id` and returns its
    /// [`JobId`]. A server-initiated request (`prompt`, `clipboard_read`, P4-21)
    /// spawns *no* job: it records a [`ClientRequestEffect`] tagged with `id`
    /// for the server to relay, and is resumed later by [`resolve`] over the
    /// wire, so it returns `None`.
    fn spawn_effect(
        &self,
        lua: &Lua,
        id: CommandId,
        effect: &Value,
    ) -> mlua::Result<Option<JobId>> {
        let table = effect
            .as_table()
            .ok_or_else(|| mlua::Error::external("async effect must be a table"))?;
        let kind: String = table.get("__effect")?;
        // Capture the doorbell current at spawn time alongside the channel, so
        // the job's completion both delivers its value and wakes the loop.
        let gate = self.resume_gate();

        let job = match kind.as_str() {
            "sleep" => {
                let ms: u64 = table.get("ms")?;
                Some(self.scheduler.spawn(move |cancel| async move {
                    tokio::select! {
                        () = cancel.cancelled() => {}
                        () = tokio::time::sleep(Duration::from_millis(ms)) => {
                            gate.send(Resumption { id, value: ResumeValue::Unit });
                        }
                    }
                    Ok::<(), JobError>(())
                }))
            }
            "echo" => {
                let text: String = table.get("text")?;
                Some(self.scheduler.spawn(move |_cancel| async move {
                    gate.send(Resumption {
                        id,
                        value: ResumeValue::Text(text),
                    });
                    Ok::<(), JobError>(())
                }))
            }
            "prompt" => {
                let message: String = table.get("message")?;
                let default: Option<String> = table.get("default")?;
                client_request::push(
                    lua,
                    ClientRequestEffect::Prompt {
                        message,
                        default,
                        command: id,
                    },
                )?;
                None
            }
            "clipboard_read" => {
                let register: Option<String> = table.get("register")?;
                client_request::push(
                    lua,
                    ClientRequestEffect::ClipboardRead {
                        register,
                        command: id,
                    },
                )?;
                None
            }
            // LSP request (docs/lsp.org L-3): params were staged and the
            // request sent before the yield; the waiter fires when the wake
            // path stages the correlated response, and the resumed segment
            // consumes it by token. There is no job: the reply is
            // server-initiated traffic, and the C-g sweep, not a cancel handle,
            // handles eviction.
            "lsp" => {
                let token: u64 = table.get("token")?;
                crate::lsp::register_request_waiter(
                    lua,
                    token,
                    Box::new(move || {
                        gate.send(Resumption {
                            id,
                            value: ResumeValue::Unit,
                        });
                    }),
                )?;
                None
            }
            // Project search (docs/search.org §9): the consuming command parks
            // until the walker's next push. The waiter closure delivers the
            // resumption from the job side (like a completed sleep/io job, with
            // no server relay), and the walker's job id becomes the parked
            // command's, so canceling the command also cancels the walk (S-12).
            "search_wait" => {
                let token: u64 = table.get("token")?;
                crate::project_search::register_waiter(
                    lua,
                    token,
                    Box::new(move || {
                        gate.send(Resumption {
                            id,
                            value: ResumeValue::Unit,
                        });
                    }),
                )?
            }
            // Replace gather (docs/search.org §8.1): the compiled query and
            // store snapshot were staged on the main thread. The job builds
            // the op batch off-thread, checking for cancellation between
            // matches (S-12), and stashes it back for `commit_replace` on the
            // resumed segment. Ops never cross into Lua.
            "replace_gather" => {
                let token: u64 = table.get("token")?;
                let staging = replace_jobs::handle(lua)?;
                match replace_jobs::begin_job(lua, token) {
                    Some(payload) => Some(self.scheduler.spawn(move |cancel| async move {
                        let text = payload.store.slice(0..payload.store.len_bytes());
                        let gathered = payload.query.replace_ops_cancellable(
                            &text,
                            0,
                            &payload.replacement,
                            iota_core::search::MATCH_CAP,
                            || cancel.is_cancelled(),
                        );
                        match gathered {
                            // Canceled with its command: nothing will commit
                            // it, so the entry goes too. No resume, because the
                            // parked coroutine was already dropped.
                            None => replace_jobs::drop_entry(&staging, token),
                            Some(result) => {
                                replace_jobs::stash_result(&staging, token, result);
                                gate.send(Resumption {
                                    id,
                                    value: ResumeValue::Unit,
                                });
                            }
                        }
                        Ok::<(), JobError>(())
                    })),
                    // Defensive: no staged payload (a stale or double-spawned
                    // token). Resume so the command cannot hang;
                    // `commit_replace` reports the missing entry.
                    None => {
                        gate.send(Resumption {
                            id,
                            value: ResumeValue::Unit,
                        });
                        None
                    }
                }
            }
            // Buffer-word scan (docs/completion.org §6): the store snapshot
            // was taken on the main thread. The job traverses it off-thread
            // with periodic cancellation checks and stashes the words back
            // for `__take_words` on the resumed segment. Only the words
            // cross into Lua, and only once.
            "word_scan" => {
                let token: u64 = table.get("token")?;
                let staging = word_jobs::handle(lua)?;
                match word_jobs::begin_job(lua, token) {
                    Some(payload) => Some(self.scheduler.spawn(move |cancel| async move {
                        let text = payload.store.slice(0..payload.store.len_bytes());
                        let scanned = iota_core::completion::collect_words_cancellable(
                            &text,
                            payload.min_len,
                            payload.exclude.as_deref(),
                            payload.limit,
                            || cancel.is_cancelled(),
                        );
                        match scanned {
                            // Canceled with its source's gather: nothing will
                            // take the words, so the entry goes too. No resume,
                            // because the parked coroutine is already gone.
                            None => word_jobs::drop_entry(&staging, token),
                            Some(result) => {
                                word_jobs::stash_result(&staging, token, result);
                                gate.send(Resumption {
                                    id,
                                    value: ResumeValue::Unit,
                                });
                            }
                        }
                        Ok::<(), JobError>(())
                    })),
                    // Defensive: no staged payload (a stale or double-spawned
                    // token). Resume so the source cannot hang; `__take_words`
                    // reports the missing entry as a cancellation.
                    None => {
                        gate.send(Resumption {
                            id,
                            value: ResumeValue::Unit,
                        });
                        None
                    }
                }
            }
            // The journal's flush before a quit (WS-21): park until its writes
            // have landed, or for `ms`. Nothing is staged; the resumed segment
            // asks the journal how they went.
            "journal_wait" => {
                let ms: u64 = table.get("ms")?;
                let settled = journal::settled(lua, Duration::from_millis(ms));
                Some(self.scheduler.spawn(move |_cancel| async move {
                    settled.await;
                    gate.send(Resumption {
                        id,
                        value: ResumeValue::Unit,
                    });
                    Ok::<(), JobError>(())
                }))
            }
            // File IO (AL2-1): the payload was staged on the main thread; the
            // job carries only a handle to the staging map, moving the payload
            // across the boundary exactly once inside Rust.
            "io" => {
                let token: u64 = table.get("token")?;
                let staging = io_effects::handle(lua)?;
                match io_effects::begin_job(lua, token) {
                    IoJobStart::Write {
                        path,
                        content,
                        expected,
                    } => {
                        Some(self.scheduler.spawn(move |_cancel| async move {
                            // An atomic write must run to completion: its
                            // temp+rename lands wholly or not at all, and a
                            // resumed `commit_save` depends on the completion
                            // signal, so the job ignores its cancel handle.
                            //
                            // The snapshot staged on the keystroke segment is
                            // a cheap rope clone; materializing it to a
                            // string and encoding that to bytes are the parts
                            // that scale with buffer size, so both happen
                            // here, off the interactive path.
                            let bytes = match content {
                                io_effects::PendingContent::Bytes(bytes) => bytes,
                                io_effects::PendingContent::Snapshot { store, encoding } => {
                                    let text = store.slice(0..store.len_bytes());
                                    encoding::encode(&text, encoding)
                                }
                            };
                            let written = io::write_atomic(&path, bytes, expected).await;
                            io_effects::finish_write(
                                &staging,
                                token,
                                &path,
                                written.as_ref().ok().copied(),
                            );
                            let result = written.map(|_| ()).map_err(|e| JobFailure::from_io(&e));
                            gate.send(Resumption {
                                id,
                                value: ResumeValue::Outcome(result),
                            });
                            Ok::<(), JobError>(())
                        }))
                    }
                    IoJobStart::Read { path } => {
                        Some(self.scheduler.spawn(move |_cancel| async move {
                            // Reuse the core load pipeline (read + BOM detect +
                            // decode). We keep only the decoded text/flags, not
                            // its Buffer, because `apply_load` mutates the real
                            // one.
                            let outcome: Result<(), String> = match io::load_buffer(&path).await {
                                Ok(buffer) => {
                                    io_effects::stash_loaded(
                                        &staging,
                                        token,
                                        io_effects::LoadedFile {
                                            path: path.clone(),
                                            text: buffer.text(),
                                            encoding: buffer.encoding(),
                                            lossy: buffer.is_lossy_load(),
                                            identity: buffer.disk_identity(),
                                            new_file: false,
                                        },
                                    );
                                    Ok(())
                                }
                                // A missing file is a new-file open, not a
                                // failure (the G5-2 rule): stage an empty buffer.
                                Err(iota_core::error::Error::Io(io_err))
                                    if io_err.kind() == std::io::ErrorKind::NotFound =>
                                {
                                    io_effects::stash_loaded(
                                        &staging,
                                        token,
                                        io_effects::LoadedFile {
                                            path: path.clone(),
                                            text: String::new(),
                                            encoding: encoding::Encoding::default(),
                                            lossy: false,
                                            identity: None,
                                            new_file: true,
                                        },
                                    );
                                    Ok(())
                                }
                                Err(err) => {
                                    io_effects::drop_entry(&staging, token);
                                    Err(format!("open failed: {err}"))
                                }
                            };
                            gate.send(Resumption {
                                id,
                                value: ResumeValue::Outcome(outcome.map_err(JobFailure::from)),
                            });
                            Ok::<(), JobError>(())
                        }))
                    }
                    // Directory listing (CS-4's path source): entries stage
                    // back like a read's decoded text; the resumed segment
                    // consumes them via `__take_list`.
                    IoJobStart::List { path } => {
                        Some(self.scheduler.spawn(move |_cancel| async move {
                            let outcome: Result<(), String> =
                                match io_effects::read_dir_entries(&path).await {
                                    Ok(entries) => {
                                        io_effects::stash_listed(&staging, token, entries);
                                        Ok(())
                                    }
                                    Err(err) => {
                                        io_effects::drop_entry(&staging, token);
                                        Err(format!("list failed: {err}"))
                                    }
                                };
                            gate.send(Resumption {
                                id,
                                value: ResumeValue::Outcome(outcome.map_err(JobFailure::from)),
                            });
                            Ok::<(), JobError>(())
                        }))
                    }
                    // The `iota.fs` jobs (WS-15): a state file's text stages
                    // back like a listing. A write lands or not and needs no
                    // commit, and a removal is idempotent.
                    IoJobStart::Text { path } => {
                        Some(self.scheduler.spawn(move |_cancel| async move {
                            let outcome: Result<(), JobFailure> =
                                match io_effects::read_text(&path).await {
                                    Ok(text) => {
                                        io_effects::stash_text(&staging, token, text);
                                        Ok(())
                                    }
                                    Err(err) => {
                                        io_effects::drop_entry(&staging, token);
                                        // A missing state file is the one
                                        // outcome a caller treats as normal.
                                        Err(JobFailure {
                                            code: err.not_found.then_some("not_found"),
                                            message: format!("read failed: {}", err.message),
                                            seen: None,
                                        })
                                    }
                                };
                            gate.send(Resumption {
                                id,
                                value: ResumeValue::Outcome(outcome),
                            });
                            Ok::<(), JobError>(())
                        }))
                    }
                    IoJobStart::Put {
                        path,
                        bytes,
                        backup,
                    } => {
                        Some(self.scheduler.spawn(move |_cancel| async move {
                            // Runs to completion like a save: the temp+rename
                            // lands wholly or not at all, and the marker must
                            // clear either way for the shutdown drain (AL2-5).
                            let outcome = io_effects::put_bytes(&path, bytes, backup)
                                .await
                                .map_err(|err| format!("write failed: {err}"));
                            io_effects::finish_put(&staging, token, &path);
                            gate.send(Resumption {
                                id,
                                value: ResumeValue::Outcome(outcome.map_err(JobFailure::from)),
                            });
                            Ok::<(), JobError>(())
                        }))
                    }
                    IoJobStart::Remove { path } => {
                        Some(self.scheduler.spawn(move |_cancel| async move {
                            let outcome = io_effects::remove_path(&path)
                                .await
                                .map_err(|err| format!("remove failed: {err}"));
                            io_effects::drop_entry(&staging, token);
                            gate.send(Resumption {
                                id,
                                value: ResumeValue::Outcome(outcome.map_err(JobFailure::from)),
                            });
                            Ok::<(), JobError>(())
                        }))
                    }
                    // The recovery reads (WS-22) stage back either the foreign
                    // journals' headers, or one whole journal with the current
                    // identity of its file. As with a listing, the
                    // `iota.recovery` private functions consume them.
                    IoJobStart::Journals { query } => {
                        Some(self.scheduler.spawn(move |_cancel| async move {
                            let outcome: Result<(), String> =
                                match journal::list_journals(query).await {
                                    Ok(rows) => {
                                        io_effects::stash_journals(&staging, token, rows);
                                        Ok(())
                                    }
                                    Err(err) => {
                                        io_effects::drop_entry(&staging, token);
                                        Err(format!("list failed: {err}"))
                                    }
                                };
                            gate.send(Resumption {
                                id,
                                value: ResumeValue::Outcome(outcome.map_err(JobFailure::from)),
                            });
                            Ok::<(), JobError>(())
                        }))
                    }
                    IoJobStart::Journal { file, path } => {
                        Some(self.scheduler.spawn(move |_cancel| async move {
                            let outcome: Result<(), String> =
                                match journal::read_recovery(file, path).await {
                                    Ok(recovered) => {
                                        io_effects::stash_journal(&staging, token, recovered);
                                        Ok(())
                                    }
                                    Err(err) => {
                                        io_effects::drop_entry(&staging, token);
                                        Err(format!("read failed: {err}"))
                                    }
                                };
                            gate.send(Resumption {
                                id,
                                value: ResumeValue::Outcome(outcome.map_err(JobFailure::from)),
                            });
                            Ok::<(), JobError>(())
                        }))
                    }
                    // Defensive: a token with no live entry (should not happen).
                    // Resume the command so it does not hang.
                    IoJobStart::Unknown => {
                        gate.send(Resumption {
                            id,
                            value: ResumeValue::Outcome(Err("stale io token".to_owned().into())),
                        });
                        None
                    }
                }
            }
            other => {
                return Err(mlua::Error::external(format!(
                    "unknown async effect: {other}"
                )));
            }
        };
        Ok(job)
    }
}

/// The `iota.command.__spawn_queue` table (created by `command.lua`;
/// `Err` before `install` has run, which both callers tolerate).
fn spawn_queue(lua: &Lua) -> mlua::Result<Table> {
    let iota: Table = lua.globals().get("iota")?;
    let command: Table = iota.get("command")?;
    command.get("__spawn_queue")
}

/// Look up a registered command function by name.
fn command_function(lua: &Lua, name: &str) -> mlua::Result<Function> {
    let iota: Table = lua.globals().get("iota")?;
    let command: Table = iota.get("command")?;
    let defs: Table = command.get("__defs")?;
    match defs.get(name)? {
        Value::Function(function) => Ok(function),
        _ => Err(mlua::Error::external(format!("no such command: {name}"))),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use iota_core::editor::Editor;
    use tokio::runtime::Handle;

    use super::*;
    use crate::client_request::{ClientRequestEffect, ClientRequests};
    use crate::runtime::LuaRuntime;
    use crate::scheduler::Scheduler;

    fn setup() -> (LuaRuntime, Dispatcher) {
        let runtime = LuaRuntime::new(Editor::new()).unwrap();
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        let dispatcher = Dispatcher::new(scheduler);
        dispatcher.install(runtime.lua()).unwrap();
        // The client-request queue (and `iota.clipboard.write`) normally installs
        // in `keymap::install`; the command tests exercise the dispatcher alone,
        // so install it directly for the prompt/clipboard effects (P4-21/P4-22).
        crate::client_request::install(runtime.lua()).unwrap();
        // Likewise the io-effect staging map (normally installed by the server):
        // the save/open effects stage through it.
        crate::io_effects::install(runtime.lua()).unwrap();
        runtime
            .exec(r#"TEST_BUFFER = iota.create_buffer("")"#)
            .unwrap();
        (runtime, dispatcher)
    }

    fn buffer_text(runtime: &LuaRuntime) -> String {
        runtime.eval::<String>("TEST_BUFFER:text()").unwrap()
    }

    #[tokio::test]
    async fn interactive_command_completes_without_demotion() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(r#"iota.command.define("hi", function() TEST_BUFFER:insert(0, "hi") end)"#)
            .unwrap();

        let outcome = dispatcher.dispatch(runtime.lua(), "hi").unwrap();
        assert_eq!(outcome, Dispatch::Completed);
        assert_eq!(buffer_text(&runtime), "hi");
        assert_eq!(dispatcher.parked_count(), 0);
    }

    #[tokio::test]
    async fn unknown_command_errors() {
        let (runtime, mut dispatcher) = setup();
        assert!(dispatcher.dispatch(runtime.lua(), "nope").is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn yielding_command_demotes_then_resumes() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(
                r#"iota.command.define("delayed", function()
                       iota.async.sleep(5)
                       TEST_BUFFER:insert(0, "done")
                   end)"#,
            )
            .unwrap();

        let outcome = dispatcher.dispatch(runtime.lua(), "delayed").unwrap();
        assert!(matches!(outcome, Dispatch::Demoted(_)));
        // The edit is not applied yet: the command parked at the yield.
        assert_eq!(buffer_text(&runtime), "");
        assert_eq!(dispatcher.parked_count(), 1);

        while dispatcher.parked_count() > 0 {
            assert!(
                dispatcher
                    .pump_blocking(runtime.lua(), Duration::from_secs(2))
                    .unwrap()
            );
        }
        assert_eq!(buffer_text(&runtime), "done");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gather_async_then_apply_in_transact() {
        let (runtime, mut dispatcher) = setup();
        // Gather a value asynchronously, then apply it in a yield-free transact.
        runtime
            .exec(
                r#"iota.command.define("fetch", function()
                       local s = iota.async.echo("world")
                       TEST_BUFFER:transact(function()
                           TEST_BUFFER:insert(0, s)
                       end)
                   end)"#,
            )
            .unwrap();

        let outcome = dispatcher.dispatch(runtime.lua(), "fetch").unwrap();
        assert!(matches!(outcome, Dispatch::Demoted(_)));

        while dispatcher.parked_count() > 0 {
            dispatcher
                .pump_blocking(runtime.lua(), Duration::from_secs(2))
                .unwrap();
        }
        assert_eq!(buffer_text(&runtime), "world");
    }

    #[tokio::test]
    async fn transact_forbids_yield() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(
                r#"iota.command.define("bad", function()
                       TEST_BUFFER:transact(function() iota.async.sleep(1) end)
                   end)"#,
            )
            .unwrap();

        let err = dispatcher.dispatch(runtime.lua(), "bad").unwrap_err();
        assert!(
            err.to_string().contains("yield is not allowed"),
            "unexpected error: {err}"
        );
        // Nothing parked: the yield was rejected, not demoted.
        assert_eq!(dispatcher.parked_count(), 0);
    }

    #[tokio::test]
    async fn transact_applies_when_not_yielding() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(
                r#"iota.command.define("good", function()
                       TEST_BUFFER:transact(function() TEST_BUFFER:insert(0, "ok") end)
                   end)"#,
            )
            .unwrap();

        assert_eq!(
            dispatcher.dispatch(runtime.lua(), "good").unwrap(),
            Dispatch::Completed
        );
        assert_eq!(buffer_text(&runtime), "ok");
    }

    // ── Server-initiated requests (P4-21/P4-22) ──────────────────────

    fn demoted(outcome: Dispatch) -> CommandId {
        match outcome {
            Dispatch::Demoted(id) => id,
            Dispatch::Completed => unreachable!("expected the command to demote"),
        }
    }

    fn client_requests(runtime: &LuaRuntime) -> Vec<ClientRequestEffect> {
        runtime
            .lua()
            .app_data_ref::<ClientRequests>()
            .unwrap()
            .drain()
    }

    #[tokio::test]
    async fn prompt_parks_then_resolves_with_text() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(
                r#"iota.command.define("ask", function()
                       local answer = iota.prompt("Name?", "world")
                       if answer ~= nil then TEST_BUFFER:insert(0, answer) end
                   end)"#,
            )
            .unwrap();

        let id = demoted(dispatcher.dispatch(runtime.lua(), "ask").unwrap());
        assert_eq!(dispatcher.parked_count(), 1);
        // The command parked at the prompt; nothing applied yet.
        assert_eq!(buffer_text(&runtime), "");
        assert_eq!(
            client_requests(&runtime),
            vec![ClientRequestEffect::Prompt {
                message: "Name?".to_owned(),
                default: Some("world".to_owned()),
                command: id,
            }]
        );

        dispatcher.resolve(id, Some("answer".to_owned()));
        dispatcher.pump(runtime.lua()).unwrap();
        assert_eq!(dispatcher.parked_count(), 0);
        assert_eq!(buffer_text(&runtime), "answer");
    }

    #[tokio::test]
    async fn prompt_resolves_with_nil_on_decline() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(
                r#"iota.command.define("ask", function()
                       ANSWERED_NIL = (iota.prompt("Name?") == nil)
                   end)"#,
            )
            .unwrap();

        let id = demoted(dispatcher.dispatch(runtime.lua(), "ask").unwrap());
        // An omitted default is `None` on the wire.
        assert_eq!(
            client_requests(&runtime),
            vec![ClientRequestEffect::Prompt {
                message: "Name?".to_owned(),
                default: None,
                command: id,
            }]
        );

        dispatcher.resolve(id, None);
        dispatcher.pump(runtime.lua()).unwrap();
        assert_eq!(dispatcher.parked_count(), 0);
        assert!(runtime.eval::<bool>("ANSWERED_NIL").unwrap());
    }

    #[tokio::test]
    async fn clipboard_read_parks_then_resolves() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(
                r#"iota.command.define("paste_clip", function()
                       local text = iota.clipboard.read("+")
                       if text ~= nil then TEST_BUFFER:insert(0, text) end
                   end)"#,
            )
            .unwrap();

        let id = demoted(dispatcher.dispatch(runtime.lua(), "paste_clip").unwrap());
        assert_eq!(dispatcher.parked_count(), 1);
        assert_eq!(
            client_requests(&runtime),
            vec![ClientRequestEffect::ClipboardRead {
                register: Some("+".to_owned()),
                command: id,
            }]
        );

        dispatcher.resolve(id, Some("clip".to_owned()));
        dispatcher.pump(runtime.lua()).unwrap();
        assert_eq!(buffer_text(&runtime), "clip");
    }

    #[tokio::test]
    async fn clipboard_write_enqueues_without_parking() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(
                r#"iota.command.define("copy", function()
                       iota.clipboard.write("payload\n", "+")
                   end)"#,
            )
            .unwrap();

        // Fire-and-forget (P4-22): the command completes in the interactive
        // domain — no yield, no park — but the request is enqueued.
        assert_eq!(
            dispatcher.dispatch(runtime.lua(), "copy").unwrap(),
            Dispatch::Completed
        );
        assert_eq!(dispatcher.parked_count(), 0);
        assert_eq!(
            client_requests(&runtime),
            vec![ClientRequestEffect::ClipboardWrite {
                register: Some("+".to_owned()),
                text: "payload\n".to_owned(),
            }]
        );
    }

    #[tokio::test]
    async fn cancel_all_drops_a_later_prompt_resolution() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(
                r#"iota.command.define("ask", function()
                       iota.prompt("Q?")
                       RESUMED = true
                   end)"#,
            )
            .unwrap();

        let id = demoted(dispatcher.dispatch(runtime.lua(), "ask").unwrap());
        assert_eq!(dispatcher.parked_count(), 1);

        // The `C-g` sweep drops the parked command; a client answer arriving
        // afterward resolves a dead id and must be dropped harmlessly.
        dispatcher.cancel_all();
        assert_eq!(dispatcher.parked_count(), 0);
        dispatcher.resolve(id, Some("late".to_owned()));
        dispatcher.pump(runtime.lua()).unwrap();
        assert_eq!(dispatcher.parked_count(), 0);
        assert!(runtime.eval::<Option<bool>>("RESUMED").unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_all_stops_a_sleeping_job() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(
                r#"iota.command.define("nap", function()
                       iota.async.sleep(5)
                       RESUMED = true
                   end)"#,
            )
            .unwrap();

        demoted(dispatcher.dispatch(runtime.lua(), "nap").unwrap());
        dispatcher.cancel_all();
        assert_eq!(dispatcher.parked_count(), 0);

        // Well past the sleep's own deadline: whether the job observed its
        // canceled token and exited, or its resumption resolved a dead id and
        // was discarded, the body after the yield never runs.
        tokio::time::sleep(Duration::from_millis(50)).await;
        dispatcher.pump(runtime.lua()).unwrap();
        assert!(runtime.eval::<Option<bool>>("RESUMED").unwrap().is_none());
    }

    // ── AL-1: doorbell, pump_one, demotion reporting ─────────────────

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn waker_rings_when_a_job_completes() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(r#"iota.command.define("job", function() iota.async.echo("x") end)"#)
            .unwrap();

        let (tx, rx) = crossbeam_channel::unbounded::<()>();
        dispatcher.set_waker(Arc::new(move || {
            let _ = tx.send(());
        }));

        let id = demoted(dispatcher.dispatch(runtime.lua(), "job").unwrap());
        // No further input: the doorbell alone must announce the ready resumption.
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let pumped = dispatcher.pump_one(runtime.lua()).unwrap().unwrap();
        assert_eq!(pumped.id, id);
        assert!(pumped.terminal);
        assert_eq!(dispatcher.parked_count(), 0);
    }

    #[tokio::test]
    async fn waker_rings_on_resolve() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(r#"iota.command.define("ask", function() iota.prompt("Q?") end)"#)
            .unwrap();

        let (tx, rx) = crossbeam_channel::unbounded::<()>();
        dispatcher.set_waker(Arc::new(move || {
            let _ = tx.send(());
        }));

        let id = demoted(dispatcher.dispatch(runtime.lua(), "ask").unwrap());
        dispatcher.resolve(id, Some("a".to_owned()));
        // A wire `Response` resolving a prompt rings the same doorbell a job does.
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }

    #[tokio::test]
    async fn pump_one_processes_ready_resumptions_in_fifo_order() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(r#"iota.command.define("ask", function() iota.prompt("Q?") end)"#)
            .unwrap();

        let id_a = demoted(dispatcher.dispatch(runtime.lua(), "ask").unwrap());
        let id_b = demoted(dispatcher.dispatch(runtime.lua(), "ask").unwrap());
        dispatcher.resolve(id_a, Some("a".to_owned()));
        dispatcher.resolve(id_b, Some("b".to_owned()));

        assert_eq!(
            dispatcher.pump_one(runtime.lua()).unwrap().unwrap().id,
            id_a
        );
        assert_eq!(
            dispatcher.pump_one(runtime.lua()).unwrap().unwrap().id,
            id_b
        );
        assert!(dispatcher.pump_one(runtime.lua()).unwrap().is_none());
    }

    #[tokio::test]
    async fn pump_one_terminal_flag_tracks_reparks_and_completion() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(
                r#"iota.command.define("ask2", function()
                       iota.prompt("Q1")
                       iota.prompt("Q2")
                   end)"#,
            )
            .unwrap();

        let id = demoted(dispatcher.dispatch(runtime.lua(), "ask2").unwrap());
        dispatcher.resolve(id, Some("a".to_owned()));
        let first = dispatcher.pump_one(runtime.lua()).unwrap().unwrap();
        assert_eq!(first.id, id);
        assert!(!first.terminal, "still parked on the second prompt");
        assert!(first.error.is_none());

        dispatcher.resolve(id, Some("b".to_owned()));
        let second = dispatcher.pump_one(runtime.lua()).unwrap().unwrap();
        assert_eq!(second.id, id);
        assert!(second.terminal);
        assert!(second.error.is_none());
        assert_eq!(dispatcher.parked_count(), 0);
    }

    #[tokio::test]
    async fn pump_one_surfaces_a_resumed_lua_error() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(
                r#"iota.command.define("ask_boom", function()
                       iota.prompt("Q?")
                       error("kaboom")
                   end)"#,
            )
            .unwrap();

        let id = demoted(dispatcher.dispatch(runtime.lua(), "ask_boom").unwrap());
        dispatcher.resolve(id, Some("x".to_owned()));
        let pumped = dispatcher.pump_one(runtime.lua()).unwrap().unwrap();
        assert_eq!(pumped.id, id, "the caller still learns the id on error");
        assert!(pumped.terminal, "a raising resume retires the command");
        let err = pumped.error.unwrap();
        assert!(
            err.to_string().contains("kaboom"),
            "unexpected error: {err}"
        );
        assert_eq!(dispatcher.parked_count(), 0);
    }

    #[tokio::test]
    async fn take_newly_demoted_reports_first_park_only() {
        let (runtime, mut dispatcher) = setup();

        // A command that completes without yielding never appears.
        runtime
            .exec(r#"iota.command.define("sync_cmd", function() TEST_BUFFER:insert(0, "x") end)"#)
            .unwrap();
        assert_eq!(
            dispatcher.dispatch(runtime.lua(), "sync_cmd").unwrap(),
            Dispatch::Completed
        );
        assert!(dispatcher.take_newly_demoted().is_empty());

        // A command that yields twice appears exactly once, at its first park.
        runtime
            .exec(
                r#"iota.command.define("ask2", function()
                       iota.prompt("Q1")
                       iota.prompt("Q2")
                   end)"#,
            )
            .unwrap();
        let id = demoted(dispatcher.dispatch(runtime.lua(), "ask2").unwrap());
        assert_eq!(dispatcher.take_newly_demoted(), vec![id]);
        assert!(
            dispatcher.take_newly_demoted().is_empty(),
            "already drained; nothing new"
        );

        dispatcher.resolve(id, Some("a".to_owned()));
        let first = dispatcher.pump_one(runtime.lua()).unwrap().unwrap();
        assert!(!first.terminal);
        assert!(
            dispatcher.take_newly_demoted().is_empty(),
            "a re-park must not re-report ownership"
        );

        dispatcher.resolve(id, Some("b".to_owned()));
        dispatcher.pump_one(runtime.lua()).unwrap().unwrap();
        assert!(dispatcher.take_newly_demoted().is_empty());
    }

    // ── E_STALE (DESIGN §4.2 staleness rules, invariant #6) ──────────

    use crate::runtime::LuaRuntime as Rt;

    /// Drive `dispatcher` until nothing is parked (all effects resumed).
    fn pump_to_completion(runtime: &Rt, dispatcher: &mut Dispatcher) {
        while dispatcher.parked_count() > 0 {
            assert!(
                dispatcher
                    .pump_blocking(runtime.lua(), Duration::from_secs(2))
                    .unwrap()
            );
        }
    }

    /// Define a command that parks at a sleep, dispatch it, and assert it
    /// demoted. The command body is `prefix .. <yield> .. suffix`.
    fn dispatch_across_yield(
        runtime: &Rt,
        dispatcher: &mut Dispatcher,
        before_yield: &str,
        after_yield: &str,
    ) {
        runtime
            .exec(&format!(
                r#"iota.command.define("staleness_case", function()
                       {before_yield}
                       iota.async.sleep(5)
                       {after_yield}
                   end)"#
            ))
            .unwrap();
        let outcome = dispatcher
            .dispatch(runtime.lua(), "staleness_case")
            .unwrap();
        assert!(matches!(outcome, Dispatch::Demoted(_)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_offset_raises_after_foreign_edit() {
        let (runtime, mut dispatcher) = setup();
        runtime.exec(r#"TEST_BUFFER:insert(0, "hello")"#).unwrap();
        dispatch_across_yield(
            &runtime,
            &mut dispatcher,
            "local off = 0",
            r#"local ok, err = pcall(function() return TEST_BUFFER:slice(off, 5) end)
               RESULT_OK = ok
               RESULT_ERR = tostring(err)"#,
        );

        // A "keystroke" lands while the command is parked: foreign edit.
        runtime.exec(r#"TEST_BUFFER:insert(0, "xx")"#).unwrap();

        pump_to_completion(&runtime, &mut dispatcher);
        assert!(!runtime.eval::<bool>("RESULT_OK").unwrap());
        let err = runtime.eval::<String>("RESULT_ERR").unwrap();
        assert!(err.contains("E_STALE"), "unexpected error: {err}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resumed_command_unaffected_without_foreign_edit() {
        let (runtime, mut dispatcher) = setup();
        runtime.exec(r#"TEST_BUFFER:insert(0, "hello")"#).unwrap();
        dispatch_across_yield(
            &runtime,
            &mut dispatcher,
            "",
            // Positional read passes; the command's own positional edit
            // passes and re-blesses; a read after its own edit passes too.
            r#"assert(TEST_BUFFER:slice(0, 5) == "hello")
               TEST_BUFFER:insert(5, "!")
               assert(TEST_BUFFER:slice(0, 6) == "hello!")"#,
        );

        pump_to_completion(&runtime, &mut dispatcher);
        assert_eq!(buffer_text(&runtime), "hello!");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mark_read_reblesses_the_guard() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(r#"TEST_BUFFER:insert(0, "hello world")"#)
            .unwrap();
        dispatch_across_yield(
            &runtime,
            &mut dispatcher,
            "local m = TEST_BUFFER:create_mark(6)",
            // The mark remaps across the foreign insert; reading it accepts
            // the current version, so positional calls work again.
            r#"local at = m:position()
               RESULT = TEST_BUFFER:slice(at, at + 5)
               m:free()"#,
        );

        runtime.exec(r#"TEST_BUFFER:insert(0, ">> ")"#).unwrap();

        pump_to_completion(&runtime, &mut dispatcher);
        assert_eq!(runtime.eval::<String>("RESULT").unwrap(), "world");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sync_escape_hatch_accepts_current_state() {
        let (runtime, mut dispatcher) = setup();
        runtime.exec(r#"TEST_BUFFER:insert(0, "hello")"#).unwrap();
        dispatch_across_yield(
            &runtime,
            &mut dispatcher,
            "",
            r#"local ok = pcall(function() return TEST_BUFFER:slice(0, 2) end)
               STALE_BEFORE_SYNC = not ok
               TEST_BUFFER:sync()
               RESULT = TEST_BUFFER:slice(0, 2)"#,
        );

        runtime.exec(r#"TEST_BUFFER:insert(0, "xx")"#).unwrap();

        pump_to_completion(&runtime, &mut dispatcher);
        assert!(runtime.eval::<bool>("STALE_BEFORE_SYNC").unwrap());
        assert_eq!(runtime.eval::<String>("RESULT").unwrap(), "xx");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn staleness_carries_across_multiple_yields() {
        let (runtime, mut dispatcher) = setup();
        runtime.exec(r#"TEST_BUFFER:insert(0, "hello")"#).unwrap();
        dispatch_across_yield(
            &runtime,
            &mut dispatcher,
            "",
            // Never acknowledges the foreign edit before parking again: the
            // staleness must survive the second park/resume cycle.
            r#"iota.async.sleep(5)
               local ok, err = pcall(function() return TEST_BUFFER:slice(0, 2) end)
               RESULT_OK = ok
               RESULT_ERR = tostring(err)"#,
        );

        runtime.exec(r#"TEST_BUFFER:insert(0, "xx")"#).unwrap();

        pump_to_completion(&runtime, &mut dispatcher);
        assert!(!runtime.eval::<bool>("RESULT_OK").unwrap());
        let err = runtime.eval::<String>("RESULT_ERR").unwrap();
        assert!(err.contains("E_STALE"), "unexpected error: {err}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guard_stays_active_inside_transact() {
        let (runtime, mut dispatcher) = setup();
        runtime.exec(r#"TEST_BUFFER:insert(0, "hello")"#).unwrap();
        dispatch_across_yield(
            &runtime,
            &mut dispatcher,
            "local off = 0",
            r#"local ok, err = pcall(function()
                   TEST_BUFFER:transact(function() TEST_BUFFER:insert(off, "!") end)
               end)
               RESULT_OK = ok
               RESULT_ERR = tostring(err)"#,
        );

        runtime.exec(r#"TEST_BUFFER:insert(0, "xx")"#).unwrap();

        pump_to_completion(&runtime, &mut dispatcher);
        assert!(!runtime.eval::<bool>("RESULT_OK").unwrap());
        let err = runtime.eval::<String>("RESULT_ERR").unwrap();
        assert!(err.contains("E_STALE"), "unexpected error: {err}");
        // The stale edit was refused: the foreign edit is the only change.
        assert_eq!(buffer_text(&runtime), "xxhello");
    }

    /// Open a view on the test buffer and expose it to Lua as `TEST_VIEW`.
    fn open_test_view(runtime: &Rt) {
        let view_id = {
            let mut editor = runtime
                .lua()
                .app_data_mut::<iota_core::editor::Editor>()
                .unwrap();
            let buffer_id = editor.buffer_ids().next().unwrap();
            editor.open_view(buffer_id).unwrap()
        };
        runtime
            .lua()
            .globals()
            .set("TEST_VIEW", crate::view::ViewHandle::new(view_id))
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn view_cursors_reblesses_and_stale_selections_raise() {
        let (runtime, mut dispatcher) = setup();
        runtime
            .exec(r#"TEST_BUFFER:insert(0, "hello world")"#)
            .unwrap();
        open_test_view(&runtime);

        dispatch_across_yield(
            &runtime,
            &mut dispatcher,
            "",
            // Stale raw offsets are refused by the selection API; reading
            // the live cursor set re-synchronizes, after which writing a
            // selection derived from it succeeds.
            r#"local ok, err = pcall(function()
                   TEST_VIEW:set_selections({ { anchor = 0, head = 5 } })
               end)
               RESULT_OK = ok
               RESULT_ERR = tostring(err)
               local cur = TEST_VIEW:cursors()[1]
               TEST_VIEW:set_selections({ { anchor = cur.head, head = cur.head } })"#,
        );

        runtime.exec(r#"TEST_BUFFER:insert(0, ">> ")"#).unwrap();

        pump_to_completion(&runtime, &mut dispatcher);
        assert!(!runtime.eval::<bool>("RESULT_OK").unwrap());
        let err = runtime.eval::<String>("RESULT_ERR").unwrap();
        assert!(err.contains("E_STALE"), "unexpected error: {err}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mark_based_mutation_succeeds_on_stale_buffer_without_blessing() {
        let (runtime, mut dispatcher) = setup();
        runtime.exec(r#"TEST_BUFFER:insert(0, "hello")"#).unwrap();
        open_test_view(&runtime);

        dispatch_across_yield(
            &runtime,
            &mut dispatcher,
            "",
            // view:insert takes no positional argument: it succeeds on a
            // stale buffer (cursors are marks and remap) but must not
            // re-synchronize, so captured raw offsets stay stale after it.
            r#"TEST_VIEW:insert("!")
               INSERTED = true
               local ok, err = pcall(function() return TEST_BUFFER:slice(0, 2) end)
               RESULT_OK = ok
               RESULT_ERR = tostring(err)"#,
        );

        runtime.exec(r#"TEST_BUFFER:insert(0, "xx")"#).unwrap();

        pump_to_completion(&runtime, &mut dispatcher);
        assert!(runtime.eval::<bool>("INSERTED").unwrap());
        assert!(buffer_text(&runtime).contains('!'));
        assert!(!runtime.eval::<bool>("RESULT_OK").unwrap());
        let err = runtime.eval::<String>("RESULT_ERR").unwrap();
        assert!(err.contains("E_STALE"), "unexpected error: {err}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn buffer_created_while_parked_is_fresh() {
        let (runtime, mut dispatcher) = setup();
        dispatch_across_yield(
            &runtime,
            &mut dispatcher,
            "",
            // NEW_BUFFER did not exist when the command parked: it has no
            // recorded version, so positional calls against it pass even
            // though the command never acknowledged its creation.
            r#"NEW_BUFFER:insert(0, "fresh")
               RESULT = NEW_BUFFER:slice(0, 5)"#,
        );

        runtime
            .exec(r#"NEW_BUFFER = iota.create_buffer("")"#)
            .unwrap();

        pump_to_completion(&runtime, &mut dispatcher);
        assert_eq!(runtime.eval::<String>("RESULT").unwrap(), "fresh");
    }

    // ── AL-2: file-IO effects (docs/async-loop.org §8) ────────────────

    fn io_tempdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn io_path(dir: &tempfile::TempDir, name: &str) -> camino::Utf8PathBuf {
        camino::Utf8PathBuf::from_path_buf(dir.path().join(name)).unwrap()
    }

    /// A command that saves `TEST_VIEW` to `TEST_PATH`, recording the shim's
    /// `(status, err)` into globals for inspection.
    fn define_save_command(runtime: &Rt) {
        runtime
            .exec(
                r#"iota.command.define("io_save", function()
                       SAVE_STATUS, SAVE_ERR = iota.io.save(TEST_VIEW, TEST_PATH)
                   end)"#,
            )
            .unwrap();
    }

    /// Likewise for an open.
    fn define_edit_command(runtime: &Rt) {
        runtime
            .exec(
                r#"iota.command.define("io_edit", function()
                       EDIT_STATUS, EDIT_ERR = iota.io.edit(TEST_VIEW, TEST_PATH)
                   end)"#,
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn save_writes_file_through_dispatch() {
        let (runtime, mut dispatcher) = setup();
        open_test_view(&runtime);
        let dir = io_tempdir();
        let path = io_path(&dir, "out.txt");
        runtime
            .lua()
            .globals()
            .set("TEST_PATH", path.as_str())
            .unwrap();
        runtime.exec(r#"TEST_BUFFER:insert(0, "hello\n")"#).unwrap();
        assert!(runtime.eval::<bool>("TEST_BUFFER:is_modified()").unwrap());
        define_save_command(&runtime);

        let outcome = dispatcher.dispatch(runtime.lua(), "io_save").unwrap();
        assert!(
            matches!(outcome, Dispatch::Demoted(_)),
            "save yields at the io effect"
        );
        pump_to_completion(&runtime, &mut dispatcher);

        // The file exists with exact content, modified clears, status reports it.
        assert_eq!(fs_err::read(&path).unwrap(), b"hello\n");
        assert!(!runtime.eval::<bool>("TEST_BUFFER:is_modified()").unwrap());
        let status = runtime.eval::<String>("SAVE_STATUS").unwrap();
        assert!(status.starts_with("wrote "), "unexpected status: {status}");
        assert!(runtime.eval::<bool>("SAVE_ERR == nil").unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_is_version_gated() {
        let (runtime, mut dispatcher) = setup();
        open_test_view(&runtime);
        let dir = io_tempdir();
        let path = io_path(&dir, "gated.txt");
        runtime
            .lua()
            .globals()
            .set("TEST_PATH", path.as_str())
            .unwrap();
        runtime
            .exec(r#"TEST_BUFFER:insert(0, "original\n")"#)
            .unwrap();
        define_save_command(&runtime);

        let outcome = dispatcher.dispatch(runtime.lua(), "io_save").unwrap();
        assert!(matches!(outcome, Dispatch::Demoted(_)));
        // An edit lands between stage (version recorded) and commit (on resume).
        runtime.exec(r#"TEST_BUFFER:insert(0, "X")"#).unwrap();
        pump_to_completion(&runtime, &mut dispatcher);

        // Disk holds the pre-edit bytes, so the buffer stays dirty.
        assert!(
            runtime.eval::<bool>("TEST_BUFFER:is_modified()").unwrap(),
            "a mid-write edit must leave the buffer modified"
        );
        assert!(
            runtime
                .eval::<String>("SAVE_STATUS")
                .unwrap()
                .starts_with("wrote ")
        );
        assert_eq!(fs_err::read(&path).unwrap(), b"original\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn save_in_flight_refuses_then_succeeds_after_completion() {
        let (runtime, mut dispatcher) = setup();
        open_test_view(&runtime);
        let dir = io_tempdir();
        let path = io_path(&dir, "busy.txt");
        runtime
            .lua()
            .globals()
            .set("TEST_PATH", path.as_str())
            .unwrap();
        runtime.exec(r#"TEST_BUFFER:insert(0, "data\n")"#).unwrap();
        define_save_command(&runtime);

        // Hold the path in flight by hand: a dispatched write clears its
        // marker on the job thread the moment the bytes land, so racing a
        // real write for the refusal is load-sensitive.
        let held = io_effects::stage_write(
            runtime.lua(),
            BufferId::default(),
            path.clone(),
            0,
            io_effects::PendingContent::Bytes(Vec::new()),
            io::Expected::Any,
        )
        .unwrap()
        .unwrap();
        // A second stage on the same path, while a write is in flight, refuses.
        let code = runtime
            .eval::<String>(
                r#"(function()
                       local t, e = TEST_VIEW:stage_save(TEST_PATH)
                       if t == nil then return e.code else return "ok" end
                   end)()"#,
            )
            .unwrap();
        assert_eq!(code, "save_in_flight");
        // Abandon the held write: the marker clears and its entry goes.
        io_effects::finish_write(
            &io_effects::handle(runtime.lua()).unwrap(),
            held,
            &path,
            None,
        );
        assert_eq!(io_effects::pending_writes(runtime.lua()), 0);

        // A real save runs to completion through the dispatcher...
        let outcome = dispatcher.dispatch(runtime.lua(), "io_save").unwrap();
        assert!(matches!(outcome, Dispatch::Demoted(_)));
        pump_to_completion(&runtime, &mut dispatcher);
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "data\n");
        let status = runtime.eval::<String>("SAVE_STATUS").unwrap();
        assert!(status.starts_with("wrote "), "unexpected status: {status}");
        assert!(runtime.eval::<bool>("SAVE_ERR == nil").unwrap());

        // ...and once the write lands, the path is stageable again.
        let ty = runtime
            .eval::<String>(r#"type(TEST_VIEW:stage_save(TEST_PATH))"#)
            .unwrap();
        assert_eq!(ty, "number");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn save_write_failure_cleans_up_and_allows_restage() {
        let (runtime, mut dispatcher) = setup();
        open_test_view(&runtime);
        // A target inside a directory that does not exist: write_atomic fails.
        runtime
            .lua()
            .globals()
            .set("TEST_PATH", "/no/such/iota/dir/out.txt")
            .unwrap();
        runtime.exec(r#"TEST_BUFFER:insert(0, "data\n")"#).unwrap();
        define_save_command(&runtime);

        let outcome = dispatcher.dispatch(runtime.lua(), "io_save").unwrap();
        assert!(matches!(outcome, Dispatch::Demoted(_)));
        pump_to_completion(&runtime, &mut dispatcher);

        // The shim reports a write failure and no status.
        assert_eq!(runtime.eval::<String>("SAVE_ERR.code").unwrap(), "io_write");
        assert!(runtime.eval::<bool>("SAVE_STATUS == nil").unwrap());
        // The staging entry and in-flight marker were cleaned on failure, so the
        // path is stageable again.
        assert_eq!(crate::io_effects::pending_writes(runtime.lua()), 0);
        let ty = runtime
            .eval::<String>(r#"type(TEST_VIEW:stage_save(TEST_PATH))"#)
            .unwrap();
        assert_eq!(ty, "number", "a failed write frees the path");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn save_pins_the_snapshot_taken_at_stage_time() {
        // AL2-3, as amended: `stage_save` takes a rope snapshot rather than
        // encoding eagerly, deferring materialize+encode to the background
        // job. An edit landing after the snapshot but before the job runs
        // must not leak into what gets written: the job encodes the snapshot,
        // not the live buffer.
        let (runtime, mut dispatcher) = setup();
        open_test_view(&runtime);
        let dir = io_tempdir();
        let path = io_path(&dir, "pinned.txt");
        runtime
            .lua()
            .globals()
            .set("TEST_PATH", path.as_str())
            .unwrap();
        runtime
            .exec(r#"TEST_BUFFER:insert(0, "staged\n")"#)
            .unwrap();
        define_save_command(&runtime);

        let outcome = dispatcher.dispatch(runtime.lua(), "io_save").unwrap();
        assert!(matches!(outcome, Dispatch::Demoted(_)));
        runtime
            .exec(r#"TEST_BUFFER:insert(0, "LATE EDIT\n")"#)
            .unwrap();
        pump_to_completion(&runtime, &mut dispatcher);

        // Disk holds exactly the snapshot taken at stage time...
        assert_eq!(fs_err::read(&path).unwrap(), b"staged\n");
        // ...which now differs from the live buffer, so the version gate
        // (AL2-3) correctly leaves it modified.
        assert_eq!(buffer_text(&runtime), "LATE EDIT\nstaged\n");
        assert!(
            runtime.eval::<bool>("TEST_BUFFER:is_modified()").unwrap(),
            "a post-snapshot edit must leave the buffer modified"
        );
    }

    /// A save command that calls `BufferHandle::stage_save` directly, with no
    /// view. `runtime/core/lsp.lua` does this to flush a detached LSP-edit
    /// buffer, since `iota.io.save` takes a view.
    fn define_buffer_save_command(runtime: &Rt) {
        runtime
            .exec(
                r#"iota.command.define("io_save", function()
                       local token, err = TEST_BUFFER:stage_save()
                       if not token then
                           SAVE_STATUS, SAVE_ERR = nil, err
                           return
                       end
                       local ok, why = coroutine.yield({ __effect = "io", token = token })
                       if not ok then
                           SAVE_STATUS, SAVE_ERR = nil, { code = "io_write", message = why }
                           return
                       end
                       SAVE_STATUS, SAVE_ERR = TEST_BUFFER:commit_save(token)
                   end)"#,
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn buffer_stage_save_pins_the_snapshot_taken_at_stage_time() {
        // Same snapshot contract as the save through a view, exercised through
        // the buffer-handle primitive: an edit landing after the snapshot
        // but before the job runs must not leak into what gets written.
        let (runtime, mut dispatcher) = setup();
        let dir = io_tempdir();
        let path = io_path(&dir, "buffer_pinned.txt");
        {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            let id = editor.buffer_ids().next().unwrap();
            editor
                .buffer_mut(id)
                .unwrap()
                .set_file_path(Some(path.clone()));
        }
        runtime
            .exec(r#"TEST_BUFFER:insert(0, "staged\n")"#)
            .unwrap();
        define_buffer_save_command(&runtime);

        let outcome = dispatcher.dispatch(runtime.lua(), "io_save").unwrap();
        assert!(matches!(outcome, Dispatch::Demoted(_)));
        runtime
            .exec(r#"TEST_BUFFER:insert(0, "LATE EDIT\n")"#)
            .unwrap();
        pump_to_completion(&runtime, &mut dispatcher);

        // Disk holds exactly the snapshot taken at stage time...
        assert_eq!(fs_err::read(&path).unwrap(), b"staged\n");
        // ...which now differs from the live buffer, so the version gate
        // (AL2-3) correctly leaves it modified.
        assert_eq!(buffer_text(&runtime), "LATE EDIT\nstaged\n");
        assert!(
            runtime.eval::<bool>("TEST_BUFFER:is_modified()").unwrap(),
            "a post-snapshot edit must leave the buffer modified"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn save_round_trips_a_non_utf8_encoding_through_the_background_encode() {
        // `Utf8Bom` is the one non-default encoding `iota_core::encoding`
        // supports; this pins that the background job's encode step reproduces
        // it (the interactive segment does not encode).
        let (runtime, mut dispatcher) = setup();
        open_test_view(&runtime);
        {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            let id = editor.buffer_ids().next().unwrap();
            editor
                .buffer_mut(id)
                .unwrap()
                .set_encoding(encoding::Encoding::Utf8Bom);
        }
        let dir = io_tempdir();
        let path = io_path(&dir, "bom.txt");
        runtime
            .lua()
            .globals()
            .set("TEST_PATH", path.as_str())
            .unwrap();
        runtime.exec(r#"TEST_BUFFER:insert(0, "héllo\n")"#).unwrap();
        define_save_command(&runtime);

        let outcome = dispatcher.dispatch(runtime.lua(), "io_save").unwrap();
        assert!(matches!(outcome, Dispatch::Demoted(_)));
        pump_to_completion(&runtime, &mut dispatcher);

        let mut expected = encoding::UTF8_BOM.to_vec();
        expected.extend_from_slice("héllo\n".as_bytes());
        assert_eq!(fs_err::read(&path).unwrap(), expected);
        assert!(!runtime.eval::<bool>("TEST_BUFFER:is_modified()").unwrap());
    }

    #[tokio::test]
    async fn stage_save_refuses_lossy_and_pathless() {
        let (runtime, _dispatcher) = setup();
        open_test_view(&runtime);
        // No file path yet: refuse with no_path.
        let code = runtime
            .eval::<String>(
                r#"(function() local t, e = TEST_VIEW:stage_save(nil)
                       return (t == nil) and e.code or "ok" end)()"#,
            )
            .unwrap();
        assert_eq!(code, "no_path");

        // A lossy-loaded buffer refuses even with a path.
        {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            let id = editor.buffer_ids().next().unwrap();
            let buffer = editor.buffer_mut(id).unwrap();
            buffer.set_file_path(Some(camino::Utf8PathBuf::from("/tmp/whatever")));
            buffer.set_lossy_load(true);
        }
        let code = runtime
            .eval::<String>(
                r#"(function() local t, e = TEST_VIEW:stage_save(nil)
                       return (t == nil) and e.code or "ok" end)()"#,
            )
            .unwrap();
        assert_eq!(code, "lossy_load");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn edit_loads_file_through_effect_path() {
        let (runtime, mut dispatcher) = setup();
        open_test_view(&runtime);
        let dir = io_tempdir();
        let path = io_path(&dir, "read.txt");
        fs_err::write(&path, b"line one\nline two\n").unwrap();
        runtime
            .lua()
            .globals()
            .set("TEST_PATH", path.as_str())
            .unwrap();
        define_edit_command(&runtime);

        let outcome = dispatcher.dispatch(runtime.lua(), "io_edit").unwrap();
        assert!(
            matches!(outcome, Dispatch::Demoted(_)),
            "edit yields at the read"
        );
        pump_to_completion(&runtime, &mut dispatcher);

        assert!(runtime.eval::<bool>("EDIT_ERR == nil").unwrap());
        let status = runtime.eval::<String>("EDIT_STATUS").unwrap();
        assert!(status.starts_with("opened "), "unexpected status: {status}");
        assert_eq!(buffer_text(&runtime), "line one\nline two\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn edit_missing_file_opens_new_file() {
        let (runtime, mut dispatcher) = setup();
        open_test_view(&runtime);
        let dir = io_tempdir();
        let path = io_path(&dir, "brand-new.txt");
        runtime
            .lua()
            .globals()
            .set("TEST_PATH", path.as_str())
            .unwrap();
        runtime.exec(r#"TEST_BUFFER:insert(0, "junk")"#).unwrap();
        define_edit_command(&runtime);

        let outcome = dispatcher.dispatch(runtime.lua(), "io_edit").unwrap();
        assert!(matches!(outcome, Dispatch::Demoted(_)));
        pump_to_completion(&runtime, &mut dispatcher);

        let status = runtime.eval::<String>("EDIT_STATUS").unwrap();
        assert!(status.contains("[new file]"), "unexpected status: {status}");
        assert_eq!(buffer_text(&runtime), "", "the buffer is emptied");
        // The path is adopted so the first save creates the file.
        assert_eq!(
            runtime.eval::<String>("TEST_BUFFER:file_path()").unwrap(),
            path.as_str()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn edit_of_a_directory_errors_and_leaves_buffer() {
        let (runtime, mut dispatcher) = setup();
        open_test_view(&runtime);
        let dir = io_tempdir();
        runtime
            .lua()
            .globals()
            .set("TEST_PATH", dir.path().to_str().unwrap())
            .unwrap();
        runtime.exec(r#"TEST_BUFFER:insert(0, "keep me")"#).unwrap();
        define_edit_command(&runtime);

        let outcome = dispatcher.dispatch(runtime.lua(), "io_edit").unwrap();
        assert!(matches!(outcome, Dispatch::Demoted(_)));
        pump_to_completion(&runtime, &mut dispatcher);

        assert_eq!(runtime.eval::<String>("EDIT_ERR.code").unwrap(), "io_read");
        assert!(runtime.eval::<bool>("EDIT_STATUS == nil").unwrap());
        // The read failed before any apply: the buffer is untouched.
        assert_eq!(buffer_text(&runtime), "keep me");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn edit_prompt_then_read_double_parks() {
        let (runtime, mut dispatcher) = setup();
        open_test_view(&runtime);
        let dir = io_tempdir();
        let path = io_path(&dir, "prompted.txt");
        fs_err::write(&path, b"prompted content\n").unwrap();
        // What the real `edit` command does: prompt for the path, then read it.
        runtime
            .exec(
                r#"iota.command.define("io_edit_prompt", function()
                       local p = iota.prompt("File?")
                       EDIT_STATUS, EDIT_ERR = iota.io.edit(TEST_VIEW, p)
                   end)"#,
            )
            .unwrap();

        let id = demoted(
            dispatcher
                .dispatch(runtime.lua(), "io_edit_prompt")
                .unwrap(),
        );
        // First park: at the prompt.
        assert_eq!(dispatcher.parked_count(), 1);
        assert!(matches!(
            client_requests(&runtime).as_slice(),
            [ClientRequestEffect::Prompt { .. }]
        ));

        // Answering resumes the command, which reaches the read and parks again;
        // pump_to_completion drives both parks through to the load.
        dispatcher.resolve(id, Some(path.as_str().to_owned()));
        pump_to_completion(&runtime, &mut dispatcher);

        assert!(runtime.eval::<bool>("EDIT_ERR == nil").unwrap());
        assert_eq!(buffer_text(&runtime), "prompted content\n");
    }

    // ── F1: save-time conflict detection (docs/async-loop.org §8.5) ────

    /// Open `path` into TEST_VIEW through the effect path, so the buffer
    /// records the file's identity exactly as a real `:e` does.
    fn load_into_test_view(runtime: &Rt, dispatcher: &mut Dispatcher, path: &camino::Utf8Path) {
        runtime
            .lua()
            .globals()
            .set("TEST_PATH", path.as_str())
            .unwrap();
        define_edit_command(runtime);
        dispatcher.dispatch(runtime.lua(), "io_edit").unwrap();
        pump_to_completion(runtime, dispatcher);
        assert!(runtime.eval::<bool>("EDIT_ERR == nil").unwrap());
    }

    /// Like `define_save_command`, forcing past the disk check.
    fn define_forced_save_command(runtime: &Rt) {
        runtime
            .exec(
                r#"iota.command.define("io_save_force", function()
                       SAVE_STATUS, SAVE_ERR = iota.io.save(TEST_VIEW, TEST_PATH, { force = true })
                   end)"#,
            )
            .unwrap();
    }

    fn save_test_view(runtime: &Rt, dispatcher: &mut Dispatcher, command: &str) {
        dispatcher.dispatch(runtime.lua(), command).unwrap();
        pump_to_completion(runtime, dispatcher);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn save_refuses_a_file_changed_on_disk_with_its_own_code() {
        let (runtime, mut dispatcher) = setup();
        open_test_view(&runtime);
        let dir = io_tempdir();
        let path = io_path(&dir, "shared.txt");
        fs_err::write(&path, b"original\n").unwrap();
        load_into_test_view(&runtime, &mut dispatcher, &path);
        runtime.exec(r#"TEST_BUFFER:insert(0, "mine: ")"#).unwrap();
        // Another program rewrites the file (a different length, so the
        // detection cannot hinge on a timestamp tick).
        fs_err::write(&path, b"theirs, rewritten meanwhile\n").unwrap();
        define_save_command(&runtime);

        save_test_view(&runtime, &mut dispatcher, "io_save");

        assert_eq!(
            runtime.eval::<String>("SAVE_ERR.code").unwrap(),
            "changed_on_disk"
        );
        assert!(
            runtime
                .eval::<String>("SAVE_ERR.message")
                .unwrap()
                .contains("changed on disk")
        );
        assert_eq!(
            fs_err::read_to_string(&path).unwrap(),
            "theirs, rewritten meanwhile\n",
            "the foreign write survives"
        );
        assert!(runtime.eval::<bool>("TEST_BUFFER:is_modified()").unwrap());
        // The refused write left no staging residue behind.
        assert_eq!(io_effects::pending_writes(runtime.lua()), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_forced_save_overwrites_and_records_the_new_identity() {
        let (runtime, mut dispatcher) = setup();
        open_test_view(&runtime);
        let dir = io_tempdir();
        let path = io_path(&dir, "shared.txt");
        fs_err::write(&path, b"original\n").unwrap();
        load_into_test_view(&runtime, &mut dispatcher, &path);
        runtime.exec(r#"TEST_BUFFER:insert(0, "mine: ")"#).unwrap();
        fs_err::write(&path, b"theirs, rewritten meanwhile\n").unwrap();
        define_forced_save_command(&runtime);
        define_save_command(&runtime);

        save_test_view(&runtime, &mut dispatcher, "io_save_force");

        assert!(runtime.eval::<bool>("SAVE_ERR == nil").unwrap());
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "mine: original\n");
        assert!(!runtime.eval::<bool>("TEST_BUFFER:is_modified()").unwrap());

        // The forced write recorded what it landed, so the next plain save
        // of a further edit is no conflict.
        runtime.exec(r#"TEST_BUFFER:insert(0, "again ")"#).unwrap();
        save_test_view(&runtime, &mut dispatcher, "io_save");

        assert!(
            runtime.eval::<bool>("SAVE_ERR == nil").unwrap(),
            "{}",
            runtime
                .eval::<String>("tostring(SAVE_ERR and SAVE_ERR.message)")
                .unwrap()
        );
        assert_eq!(
            fs_err::read_to_string(&path).unwrap(),
            "again mine: original\n"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_file_open_refuses_to_save_over_a_file_that_appeared() {
        let (runtime, mut dispatcher) = setup();
        open_test_view(&runtime);
        let dir = io_tempdir();
        let path = io_path(&dir, "brand-new.txt");
        load_into_test_view(&runtime, &mut dispatcher, &path);
        assert!(
            runtime
                .eval::<String>("EDIT_STATUS")
                .unwrap()
                .contains("[new file]")
        );
        runtime.exec(r#"TEST_BUFFER:insert(0, "mine")"#).unwrap();
        fs_err::write(&path, b"someone else's\n").unwrap();
        define_save_command(&runtime);

        save_test_view(&runtime, &mut dispatcher, "io_save");

        assert_eq!(
            runtime.eval::<String>("SAVE_ERR.code").unwrap(),
            "changed_on_disk"
        );
        assert!(
            runtime
                .eval::<String>("SAVE_ERR.message")
                .unwrap()
                .contains("exists on disk")
        );
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "someone else's\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn save_as_onto_an_existing_file_is_refused_without_force() {
        let (runtime, mut dispatcher) = setup();
        open_test_view(&runtime);
        let dir = io_tempdir();
        let a = io_path(&dir, "a.txt");
        let b = io_path(&dir, "b.txt");
        fs_err::write(&a, b"a's content\n").unwrap();
        fs_err::write(&b, b"b's content\n").unwrap();
        load_into_test_view(&runtime, &mut dispatcher, &a);
        runtime
            .lua()
            .globals()
            .set("TEST_PATH", b.as_str())
            .unwrap();
        define_save_command(&runtime);
        define_forced_save_command(&runtime);

        save_test_view(&runtime, &mut dispatcher, "io_save");

        assert_eq!(
            runtime.eval::<String>("SAVE_ERR.code").unwrap(),
            "changed_on_disk"
        );
        assert_eq!(fs_err::read_to_string(&b).unwrap(), "b's content\n");

        // Forced, the save-as lands and the buffer now describes `b`: a
        // further plain save to it is no conflict.
        save_test_view(&runtime, &mut dispatcher, "io_save_force");
        assert!(runtime.eval::<bool>("SAVE_ERR == nil").unwrap());
        assert_eq!(fs_err::read_to_string(&b).unwrap(), "a's content\n");
        runtime.exec(r#"TEST_BUFFER:insert(0, "x")"#).unwrap();
        save_test_view(&runtime, &mut dispatcher, "io_save");
        assert!(runtime.eval::<bool>("SAVE_ERR == nil").unwrap());
        assert_eq!(fs_err::read_to_string(&b).unwrap(), "xa's content\n");
        assert_eq!(fs_err::read_to_string(&a).unwrap(), "a's content\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_commit_gated_out_by_a_mid_write_edit_still_records_the_identity() {
        // AL2-3's version gate leaves the buffer modified when an edit lands
        // mid-write; the identity of what *did* land must be recorded all
        // the same, or the next save of the newer content is a false conflict.
        let (runtime, mut dispatcher) = setup();
        open_test_view(&runtime);
        let dir = io_tempdir();
        let path = io_path(&dir, "gated.txt");
        fs_err::write(&path, b"original\n").unwrap();
        load_into_test_view(&runtime, &mut dispatcher, &path);
        runtime.exec(r#"TEST_BUFFER:insert(0, "one ")"#).unwrap();
        define_save_command(&runtime);

        let outcome = dispatcher.dispatch(runtime.lua(), "io_save").unwrap();
        assert!(matches!(outcome, Dispatch::Demoted(_)));
        runtime.exec(r#"TEST_BUFFER:insert(0, "two ")"#).unwrap();
        pump_to_completion(&runtime, &mut dispatcher);
        assert!(runtime.eval::<bool>("SAVE_ERR == nil").unwrap());
        assert!(runtime.eval::<bool>("TEST_BUFFER:is_modified()").unwrap());

        save_test_view(&runtime, &mut dispatcher, "io_save");

        assert!(
            runtime.eval::<bool>("SAVE_ERR == nil").unwrap(),
            "{}",
            runtime
                .eval::<String>("tostring(SAVE_ERR and SAVE_ERR.message)")
                .unwrap()
        );
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "two one original\n");
        assert!(!runtime.eval::<bool>("TEST_BUFFER:is_modified()").unwrap());
    }

    // ── A save-as adopts its path at the commit ──────────────────────

    /// A view on `a.txt`, read from disk and edited, with `TEST_PATH` pointed
    /// at `target`.
    fn editing_a(
        runtime: &Rt,
        dispatcher: &mut Dispatcher,
        dir: &tempfile::TempDir,
        target: &camino::Utf8Path,
    ) -> camino::Utf8PathBuf {
        open_test_view(runtime);
        let a = io_path(dir, "a.txt");
        fs_err::write(&a, b"a\n").unwrap();
        load_into_test_view(runtime, dispatcher, &a);
        runtime.exec(r#"TEST_BUFFER:insert(0, "my ")"#).unwrap();
        define_save_command(runtime);
        aim_at(runtime, target);
        a
    }

    fn aim_at(runtime: &Rt, target: &camino::Utf8Path) {
        let globals = runtime.lua().globals();
        globals.set("TEST_PATH", target.as_str()).unwrap();
    }

    /// The buffer's path and its recorded disk identity.
    fn bound_to(runtime: &Rt) -> (Option<String>, Option<iota_core::io::FileIdentity>) {
        let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        let id = editor.buffer_ids().next().unwrap();
        let buffer = editor.buffer(id).unwrap();
        (
            buffer.file_path().map(|path| path.to_string()),
            buffer.disk_identity(),
        )
    }

    fn save_error(runtime: &Rt) -> Option<String> {
        runtime.eval("SAVE_ERR and SAVE_ERR.code").unwrap()
    }

    fn is_modified(runtime: &Rt) -> bool {
        runtime.eval("TEST_BUFFER:is_modified()").unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_or_refused_save_as_leaves_the_buffer_on_its_file() {
        let (runtime, mut dispatcher) = setup();
        let dir = io_tempdir();
        let nowhere = io_path(&dir, "missing/x.txt");
        let a = editing_a(&runtime, &mut dispatcher, &dir, &nowhere);
        let before = bound_to(&runtime);
        assert_eq!(before.0.as_deref(), Some(a.as_str()));
        let taken = io_path(&dir, "taken.txt");
        fs_err::write(&taken, b"taken\n").unwrap();

        for (target, code) in [(&nowhere, "io_write"), (&taken, "changed_on_disk")] {
            aim_at(&runtime, target);
            save_test_view(&runtime, &mut dispatcher, "io_save");
            assert_eq!(save_error(&runtime).as_deref(), Some(code));
            assert_eq!(bound_to(&runtime), before, "after {code}");
            assert!(is_modified(&runtime));
        }
        assert_eq!(fs_err::read_to_string(&taken).unwrap(), "taken\n");

        // A plain save still goes to the file the buffer came from.
        runtime.exec("TEST_PATH = nil").unwrap();
        save_test_view(&runtime, &mut dispatcher, "io_save");
        assert_eq!(save_error(&runtime), None);
        assert_eq!(fs_err::read_to_string(&a).unwrap(), "my a\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_as_adopts_its_path_when_it_commits() {
        let (runtime, mut dispatcher) = setup();
        let dir = io_tempdir();
        let b = io_path(&dir, "b.txt");
        let a = editing_a(&runtime, &mut dispatcher, &dir, &b);
        let before = bound_to(&runtime);

        dispatcher.dispatch(runtime.lua(), "io_save").unwrap();
        assert_eq!(bound_to(&runtime), before, "not while the write runs");
        pump_to_completion(&runtime, &mut dispatcher);

        assert_eq!(save_error(&runtime), None);
        let on_disk = iota_core::io::FileIdentity::from_metadata(&fs_err::metadata(&b).unwrap());
        assert_eq!(bound_to(&runtime), (Some(b.to_string()), Some(on_disk)));
        assert!(!is_modified(&runtime));
        assert_eq!(fs_err::read_to_string(&b).unwrap(), "my a\n");
        assert_eq!(fs_err::read_to_string(&a).unwrap(), "a\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_to_another_spelling_of_the_file_is_a_plain_save() {
        let (runtime, mut dispatcher) = setup();
        let dir = io_tempdir();
        let respelled = io_path(&dir, "./a.txt");
        let a = editing_a(&runtime, &mut dispatcher, &dir, &respelled);

        save_test_view(&runtime, &mut dispatcher, "io_save");

        assert_eq!(save_error(&runtime), None);
        assert_eq!(bound_to(&runtime).0.as_deref(), Some(a.as_str()));
        assert_eq!(fs_err::read_to_string(&a).unwrap(), "my a\n");
    }

    /// An edit landing mid-write leaves the buffer dirty under its new path,
    /// and a reload of the old file mid-write does too: neither text is what
    /// the new file holds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_as_overtaken_by_a_change_adopts_the_path_modified() {
        for reloaded in [false, true] {
            let (runtime, mut dispatcher) = setup();
            let dir = io_tempdir();
            let b = io_path(&dir, "b.txt");
            editing_a(&runtime, &mut dispatcher, &dir, &b);

            dispatcher.dispatch(runtime.lua(), "io_save").unwrap();
            runtime.exec(r#"TEST_BUFFER:insert(0, "all ")"#).unwrap();
            if reloaded {
                let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
                let id = editor.buffer_ids().next().unwrap();
                editor.buffer_mut(id).unwrap().set_modified(false);
            }
            pump_to_completion(&runtime, &mut dispatcher);

            assert_eq!(bound_to(&runtime).0.as_deref(), Some(b.as_str()));
            assert!(is_modified(&runtime));
            assert_eq!(fs_err::read_to_string(&b).unwrap(), "my a\n");
            save_test_view(&runtime, &mut dispatcher, "io_save");
            assert_eq!(save_error(&runtime), None, "no conflict with itself");
            assert_eq!(fs_err::read_to_string(&b).unwrap(), "all my a\n");
        }
    }

    /// A buffer bound to a third file mid-write keeps it, and stays modified:
    /// the write was a copy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_as_does_not_take_a_buffer_bound_elsewhere_meanwhile() {
        let (runtime, mut dispatcher) = setup();
        let dir = io_tempdir();
        let b = io_path(&dir, "b.txt");
        editing_a(&runtime, &mut dispatcher, &dir, &b);

        dispatcher.dispatch(runtime.lua(), "io_save").unwrap();
        runtime
            .exec(r#"TEST_BUFFER:set_file_path("/elsewhere/c.txt")"#)
            .unwrap();
        pump_to_completion(&runtime, &mut dispatcher);

        assert_eq!(save_error(&runtime), None);
        assert_eq!(
            bound_to(&runtime),
            (Some("/elsewhere/c.txt".to_owned()), None)
        );
        assert!(is_modified(&runtime));
        assert_eq!(fs_err::read_to_string(&b).unwrap(), "my a\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_as_of_a_buffer_closed_meanwhile_reports_it() {
        let (runtime, mut dispatcher) = setup();
        let dir = io_tempdir();
        let b = io_path(&dir, "b.txt");
        editing_a(&runtime, &mut dispatcher, &dir, &b);

        dispatcher.dispatch(runtime.lua(), "io_save").unwrap();
        runtime.exec("TEST_BUFFER:close()").unwrap();
        pump_to_completion(&runtime, &mut dispatcher);

        assert_eq!(save_error(&runtime).as_deref(), Some("no_buffer"));
        assert_eq!(fs_err::read_to_string(&b).unwrap(), "my a\n");
    }

    /// The C-g sweep of a save-as that landed: the buffer keeps its file and
    /// the disk identity recorded for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_as_cancelled_after_it_landed_does_not_bind_the_buffer() {
        let (runtime, mut dispatcher) = setup();
        let dir = io_tempdir();
        let b = io_path(&dir, "b.txt");
        let a = editing_a(&runtime, &mut dispatcher, &dir, &b);
        let before = bound_to(&runtime);

        dispatcher.dispatch(runtime.lua(), "io_save").unwrap();
        assert!(io_effects::drain_writes(
            runtime.lua(),
            Duration::from_secs(5)
        ));
        dispatcher.cancel_all();
        io_effects::clear(runtime.lua());

        assert_eq!(fs_err::read_to_string(&b).unwrap(), "my a\n");
        assert_eq!(bound_to(&runtime), before);
        assert!(is_modified(&runtime));
        runtime.exec("TEST_PATH = nil").unwrap();
        save_test_view(&runtime, &mut dispatcher, "io_save");
        assert_eq!(save_error(&runtime), None);
        assert_eq!(fs_err::read_to_string(&a).unwrap(), "my a\n");
    }

    /// A read-only file is refused under its own code, through a view and
    /// through the bare buffer an LSP edit saves, and a forced save replaces
    /// it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_read_only_file_is_refused_with_its_own_code() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let (runtime, mut dispatcher) = setup();
        let dir = io_tempdir();
        let path = io_path(&dir, "a.txt");
        let a = editing_a(&runtime, &mut dispatcher, &dir, &path);
        fs_err::set_permissions(&a, std::fs::Permissions::from_mode(0o444)).unwrap();
        if fs_err::metadata(&a).unwrap().uid() == 0 {
            return;
        }

        save_test_view(&runtime, &mut dispatcher, "io_save");
        assert_eq!(save_error(&runtime).as_deref(), Some("read_only"));
        assert_eq!(fs_err::read_to_string(&a).unwrap(), "a\n");
        assert!(is_modified(&runtime));

        runtime
            .exec(
                r#"iota.command.define("io_buffer_save", function()
                       local token = TEST_BUFFER:stage_save()
                       local ok, _, code = coroutine.yield({ __effect = "io", token = token })
                       SAVE_ERR = { code = ok and "saved" or code }
                   end)"#,
            )
            .unwrap();
        save_test_view(&runtime, &mut dispatcher, "io_buffer_save");
        assert_eq!(save_error(&runtime).as_deref(), Some("read_only"));

        define_forced_save_command(&runtime);
        save_test_view(&runtime, &mut dispatcher, "io_save_force");
        assert_eq!(save_error(&runtime), None);
        assert_eq!(fs_err::read_to_string(&a).unwrap(), "my a\n");
        assert_eq!(fs_err::metadata(&a).unwrap().mode() & 0o777, 0o444);
    }

    // ── RR-5: the measure_long_line_stage_save harness, H3(c) (P3) ───────

    /// H3(c) of the P3 scaling harness (docs/async-loop.org AL2-3): the
    /// synchronous segment of `stage_save`, which is the encode
    /// (`encoding::encode`), version capture, and write registration. It is
    /// swept against one logical line as well as the same bytes wrapped at 80
    /// columns, since the encode walks the rope's line structure and the
    /// single-line case was otherwise unmeasured. Every iteration stages to its
    /// own path so none refuses as already in flight, and no write is ever
    /// spawned (that only happens through `iota.io.save`'s yield), so nothing
    /// needs draining. Unlike H3(b) (completion.rs), this times through
    /// `runtime.eval`, which recompiles the chunk every iteration. That is a
    /// few percent of the total at 64 KiB and negligible at 1 MiB, so it does
    /// not skew the comparison between the two layouts as it would for a
    /// sub-microsecond operation.
    /// Run:
    /// `cargo test -p iota-lua --release measure_long_line_stage_save -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    #[allow(clippy::print_stdout)]
    async fn measure_long_line_stage_save() {
        fn filled(bytes: usize, wrap: Option<usize>) -> String {
            let unit = "the quick brown fox jumps over the lazy dog and then trots home ";
            let mut out = String::with_capacity(bytes);
            let mut col = 0usize;
            'fill: loop {
                for ch in unit.chars() {
                    if out.len() >= bytes {
                        break 'fill;
                    }
                    out.push(ch);
                    col += 1;
                    if let Some(w) = wrap
                        && col >= w
                    {
                        out.push('\n');
                        col = 0;
                    }
                }
            }
            out
        }

        let p50 = |v: &mut Vec<u128>| {
            v.sort_unstable();
            v[v.len() / 2]
        };

        println!(
            "{:>15}  {:>10}  {:>16}",
            "shape", "bytes", "stage_save p50us"
        );

        for &(label, bytes, wrap) in &[
            ("64KiB one-line", 64 * 1024usize, None),
            ("64KiB wrapped", 64 * 1024, Some(80usize)),
            ("1MiB one-line", 1024 * 1024, None),
            ("1MiB wrapped", 1024 * 1024, Some(80usize)),
        ] {
            let text = filled(bytes, wrap);
            let (runtime, _dispatcher) = setup();
            open_test_view(&runtime);
            runtime
                .lua()
                .globals()
                .set("LONG_TEXT", text.as_str())
                .unwrap();
            runtime.exec("TEST_BUFFER:insert(0, LONG_TEXT)").unwrap();
            let dir = io_tempdir();

            let runs = 15usize;
            let mut times_us = Vec::with_capacity(runs);
            for i in 0..runs {
                let path = io_path(&dir, &format!("bench{i}.txt"));
                runtime
                    .lua()
                    .globals()
                    .set("TEST_PATH", path.as_str())
                    .unwrap();
                let t = std::time::Instant::now();
                let ty = runtime
                    .eval::<String>("type(TEST_VIEW:stage_save(TEST_PATH))")
                    .unwrap();
                times_us.push(t.elapsed().as_micros());
                assert_eq!(ty, "number", "stage_save must not refuse a fresh path");
            }
            println!(
                "{label:>15}  {:>10}  {:>16}",
                text.len(),
                p50(&mut times_us)
            );
        }
    }

    // ── Phase 11 PS-1: `iota.fs` over the io effect (docs/workspaces_sessions.org WS-15) ──

    fn pump_until_idle(runtime: &LuaRuntime, dispatcher: &mut Dispatcher) {
        for _ in 0..400 {
            let _ = dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(5))
                .unwrap();
            if dispatcher.parked_count() == 0 {
                return;
            }
        }
        assert_eq!(dispatcher.parked_count(), 0, "parked command never resumed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fs_round_trip_through_the_effect() {
        let (runtime, mut dispatcher) = setup();
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        runtime.lua().globals().set("ROOT", root.as_str()).unwrap();
        runtime
            .exec(
                r#"iota.command.define("fs-trip", function()
                       local sep = package.config:sub(1, 1)
                       local path = ROOT .. sep .. "nested" .. sep .. "dir" .. sep .. "state.lua"
                       LOG = {}
                       local ok, err = iota.fs.write(path, "return { 1, 2 }\n")
                       LOG[#LOG + 1] = ok and "wrote" or ("write: " .. err.code)
                       local text, rerr = iota.fs.read(path)
                       LOG[#LOG + 1] = text or ("read: " .. rerr.code)
                       local gone, gerr = iota.fs.read(ROOT .. sep .. "absent.lua")
                       LOG[#LOG + 1] = gone or ("absent: " .. gerr.code)
                       local removed = iota.fs.remove(path)
                       LOG[#LOG + 1] = removed and "removed" or "remove failed"
                       local again, aerr = iota.fs.read(path)
                       LOG[#LOG + 1] = again or ("after remove: " .. aerr.code)
                       local twice = iota.fs.remove(path)
                       LOG[#LOG + 1] = twice and "removed again" or "second remove failed"
                   end)"#,
            )
            .unwrap();

        let outcome = dispatcher.dispatch(runtime.lua(), "fs-trip").unwrap();
        assert!(matches!(outcome, Dispatch::Demoted(_)));
        pump_until_idle(&runtime, &mut dispatcher);

        assert_eq!(
            runtime.eval::<Vec<String>>("LOG").unwrap(),
            vec![
                "wrote",
                "return { 1, 2 }\n",
                "absent: not_found",
                "removed",
                "after remove: not_found",
                "removed again",
            ]
        );
        assert!(!root.join("nested").join("dir").join("state.lua").exists());
        assert_eq!(crate::io_effects::pending_writes(runtime.lua()), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fs_write_refuses_a_path_with_a_write_in_flight() {
        let (runtime, mut dispatcher) = setup();
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let held = root.join("held.lua");
        // A write staged to the path as a save stages one, and never spawned,
        // holds the in-flight marker; `iota.fs.write` must refuse before it
        // yields.
        let token = crate::io_effects::stage_write(
            runtime.lua(),
            iota_core::buffer::BufferId::default(),
            held.clone(),
            0,
            crate::io_effects::PendingContent::Bytes(Vec::new()),
            iota_core::io::Expected::Any,
        )
        .unwrap();
        assert!(token.is_some());
        runtime.lua().globals().set("HELD", held.as_str()).unwrap();
        runtime
            .exec(
                r#"iota.command.define("fs-held", function()
                       local ok, err = iota.fs.write(HELD, "x")
                       CODE = ok and "wrote" or err.code
                   end)"#,
            )
            .unwrap();

        let outcome = dispatcher.dispatch(runtime.lua(), "fs-held").unwrap();
        assert_eq!(outcome, Dispatch::Completed, "the refusal never yields");
        assert_eq!(runtime.eval::<String>("CODE").unwrap(), "write_in_flight");
        assert!(!held.exists());
    }
}
