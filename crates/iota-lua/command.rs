//! The command dispatcher: fresh coroutine per command, with yield demotion
//! (DESIGN §4.2).
//!
//! A command is a Lua function registered via `iota.command.define`. Dispatching
//! one runs it in a fresh coroutine resumed *synchronously on the main thread*:
//!
//! - If it returns without yielding, it was interactive — done in this tick.
//! - If it yields, it is **demoted**: the coroutine is parked, the yielded
//!   *effect* descriptor is handed to the background [`Scheduler`], and the
//!   keystroke pipeline returns immediately. When the effect's Rust future
//!   completes, it sends a plain value back over a channel; [`pump`](Dispatcher::pump),
//!   called on the main thread between keystrokes, resumes the coroutine with it.
//!
//! This is the reconciliation DESIGN §9 demands: Lua only ever runs on the main
//! thread. Async primitives are pure-Lua shims that `coroutine.yield` an effect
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
use mlua::{Function, Lua, MultiValue, Table, Thread, ThreadStatus, Value};

use crate::client_request::{self, ClientRequestEffect};
use crate::scheduler::{JobId, Scheduler};
use crate::stale::{self, StaleGuard};
use crate::task::JobError;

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

/// The Lua setup installed into the `iota` global: the command registry and the
/// async shims that turn a yield into an effect descriptor. Authored as a real
/// `.lua` file and embedded at compile time so the binary stays self-contained
/// (keymap-state-mode.md §13.x packaging).
const SETUP_LUA: &str = include_str!("../../runtime/core/command.lua");

/// A value handed back to a parked coroutine when its effect completes.
enum ResumeValue {
    /// Resume with `nil` (e.g. after a sleep).
    Unit,
    /// Resume with a string (e.g. the result of a fetch).
    Text(String),
}

impl ResumeValue {
    fn into_lua_value(self, lua: &Lua) -> mlua::Result<Value> {
        match self {
            ResumeValue::Unit => Ok(Value::Nil),
            ResumeValue::Text(text) => Ok(Value::String(lua.create_string(&text)?)),
        }
    }
}

/// A completed effect, ready to resume its command on the main thread.
struct Resumption {
    id: CommandId,
    value: ResumeValue,
}

/// A parked command: its coroutine, the background job feeding it (if any), and
/// the buffer versions it had acknowledged when it parked (DESIGN §4.2 — these
/// become the [`StaleGuard`] for its next resumed segment).
///
/// `job` is `None` for a command parked on a *server-initiated request* (P4-21):
/// a prompt or clipboard read has no tokio job to cancel — it is resolved by a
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
        }
    }

    /// Install the `iota.command` / `iota.async` Lua surface. Call once, after
    /// the `iota` global exists.
    pub fn install(&self, lua: &Lua) -> mlua::Result<()> {
        lua.load(SETUP_LUA).exec()
    }

    /// Dispatch the registered command `name`: run it in a fresh coroutine,
    /// resumed once synchronously with no argument.
    pub fn dispatch(&mut self, lua: &Lua, name: &str) -> mlua::Result<Dispatch> {
        let function = command_function(lua, name)?;
        self.dispatch_function(lua, function, Value::Nil)
    }

    /// Dispatch an anonymous command `function`, passing `arg` as its single
    /// argument (the dispatch context, for keymap-resolved bindings — keymap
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
        self.drive(lua, id, thread, arg)
    }

    /// Resume every command whose effect has completed since the last call,
    /// without blocking. Call on the main thread between keystrokes.
    pub fn pump(&mut self, lua: &Lua) -> mlua::Result<()> {
        while let Ok(resumption) = self.resume_rx.try_recv() {
            self.resume(lua, resumption)?;
        }
        Ok(())
    }

    /// Block up to `timeout` for one effect to complete and resume its command.
    /// Returns `true` if one was processed. Intended for tests and simple
    /// drivers; production code uses [`pump`](Dispatcher::pump).
    pub fn pump_blocking(&mut self, lua: &Lua, timeout: Duration) -> mlua::Result<bool> {
        match self.resume_rx.recv_timeout(timeout) {
            Ok(resumption) => {
                self.resume(lua, resumption)?;
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }

    /// Number of demoted commands awaiting resumption.
    pub fn parked_count(&self) -> usize {
        self.parked.len()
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
    /// client's answer back over the resumption channel so the next
    /// [`pump`](Dispatcher::pump) resumes it. `None` resumes the command with
    /// `nil` (a declined prompt or absent clipboard); `Some(text)` with the
    /// string. A resolve for a cancelled id sends harmlessly — [`resume`] drops
    /// it under the existing stale-resumption rule. The send failing (channel
    /// gone) is ignored, matching the background-effect path.
    pub fn resolve(&self, id: CommandId, value: Option<String>) {
        let value = match value {
            None => ResumeValue::Unit,
            Some(text) => ResumeValue::Text(text),
        };
        let _ = self.resume_tx.send(Resumption { id, value });
    }

    // ── Internals ────────────────────────────────────────────────────

    fn alloc_id(&mut self) -> CommandId {
        let id = CommandId(self.next_id);
        self.next_id += 1;
        id
    }

    /// Resume `thread` once with `resume_value`; park it again if it yields.
    fn drive(
        &mut self,
        lua: &Lua,
        id: CommandId,
        thread: Thread,
        resume_value: Value,
    ) -> mlua::Result<Dispatch> {
        let yielded: MultiValue = thread.resume(resume_value)?;
        match thread.status() {
            ThreadStatus::Resumable => {
                let effect = yielded.into_iter().next().unwrap_or(Value::Nil);
                let job = self.spawn_effect(lua, id, &effect)?;
                // Park-time observation set: on a first park this is every
                // buffer's current version (the first segment ran
                // synchronously, nothing edited behind it); on a re-park it
                // carries the active guard forward so unacknowledged foreign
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

    fn resume(&mut self, lua: &Lua, resumption: Resumption) -> mlua::Result<()> {
        let Some(parked) = self.parked.remove(&resumption.id) else {
            // Already cancelled; drop the stale result.
            return Ok(());
        };
        let value = resumption.value.into_lua_value(lua)?;
        // The staleness guard is active for exactly this resumed segment;
        // installing/removing app_data requires no outstanding borrows, which
        // holds here (between keystrokes, outside any editor borrow).
        lua.set_app_data(StaleGuard::new(parked.observed));
        let driven = self.drive(lua, resumption.id, parked.thread, value);
        lua.remove_app_data::<StaleGuard>();
        driven.map(|_| ())
    }

    /// Interpret a yielded effect table. A background effect (`sleep`, `echo`)
    /// spawns a Rust job that eventually resumes command `id` and returns its
    /// [`JobId`]. A server-initiated request (`prompt`, `clipboard_read`, P4-21)
    /// spawns *no* job: it records a [`ClientRequestEffect`] tagged with `id`
    /// for the server to relay, and is resumed later by [`resolve`] over the wire
    /// — so it returns `None`.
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
        let tx = self.resume_tx.clone();

        let job = match kind.as_str() {
            "sleep" => {
                let ms: u64 = table.get("ms")?;
                Some(self.scheduler.spawn(move |cancel| async move {
                    tokio::select! {
                        () = cancel.cancelled() => {}
                        () = tokio::time::sleep(Duration::from_millis(ms)) => {
                            let _ = tx.send(Resumption { id, value: ResumeValue::Unit });
                        }
                    }
                    Ok::<(), JobError>(())
                }))
            }
            "echo" => {
                let text: String = table.get("text")?;
                Some(self.scheduler.spawn(move |_cancel| async move {
                    let _ = tx.send(Resumption {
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
            other => {
                return Err(mlua::Error::external(format!(
                    "unknown async effect: {other}"
                )));
            }
        };
        Ok(job)
    }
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
        // The edit is NOT applied yet — the command parked at the yield.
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
        // afterwards resolves a dead id and must be dropped harmlessly.
        dispatcher.cancel_all();
        assert_eq!(dispatcher.parked_count(), 0);
        dispatcher.resolve(id, Some("late".to_owned()));
        dispatcher.pump(runtime.lua()).unwrap();
        assert_eq!(dispatcher.parked_count(), 0);
        assert!(runtime.eval::<Option<bool>>("RESUMED").unwrap().is_none());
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
            // re-synchronize — captured raw offsets stay stale after it.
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
}
