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
//! the `E_STALE` guardrail for raw offsets is a later refinement.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use mlua::{Function, Lua, MultiValue, Table, Thread, ThreadStatus, Value};

use crate::scheduler::{JobId, Scheduler};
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
/// async shims that turn a yield into an effect descriptor.
const SETUP_LUA: &str = r#"
iota.command = iota.command or {}
iota.command.__defs = iota.command.__defs or {}
function iota.command.define(name, fn)
  assert(type(name) == "string", "command name must be a string")
  assert(type(fn) == "function", "command body must be a function")
  iota.command.__defs[name] = fn
end

iota.async = iota.async or {}
function iota.async.sleep(ms)
  return coroutine.yield({ __effect = "sleep", ms = ms })
end
function iota.async.echo(text)
  return coroutine.yield({ __effect = "echo", text = text })
end
"#;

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

/// A parked command: its coroutine and the background job feeding it.
struct Parked {
    thread: Thread,
    job: JobId,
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
    /// and signal its background job to stop (DESIGN §4.2 cancellation).
    pub fn cancel(&mut self, id: CommandId) -> bool {
        match self.parked.remove(&id) {
            Some(parked) => {
                self.scheduler.cancel(parked.job);
                true
            }
            None => false,
        }
    }

    /// Cancel every parked command (the `C-g` sweep).
    pub fn cancel_all(&mut self) {
        for (_, parked) in self.parked.drain() {
            self.scheduler.cancel(parked.job);
        }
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
                self.parked.insert(id, Parked { thread, job });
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
        self.drive(lua, resumption.id, parked.thread, value)?;
        Ok(())
    }

    /// Interpret a yielded effect table and spawn the Rust work that will
    /// eventually resume command `id`.
    fn spawn_effect(&self, _lua: &Lua, id: CommandId, effect: &Value) -> mlua::Result<JobId> {
        let table = effect
            .as_table()
            .ok_or_else(|| mlua::Error::external("async effect must be a table"))?;
        let kind: String = table.get("__effect")?;
        let tx = self.resume_tx.clone();

        let job = match kind.as_str() {
            "sleep" => {
                let ms: u64 = table.get("ms")?;
                self.scheduler.spawn(move |cancel| async move {
                    tokio::select! {
                        () = cancel.cancelled() => {}
                        () = tokio::time::sleep(Duration::from_millis(ms)) => {
                            let _ = tx.send(Resumption { id, value: ResumeValue::Unit });
                        }
                    }
                    Ok::<(), JobError>(())
                })
            }
            "echo" => {
                let text: String = table.get("text")?;
                self.scheduler.spawn(move |_cancel| async move {
                    let _ = tx.send(Resumption {
                        id,
                        value: ResumeValue::Text(text),
                    });
                    Ok::<(), JobError>(())
                })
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
    use crate::runtime::LuaRuntime;
    use crate::scheduler::Scheduler;

    fn setup() -> (LuaRuntime, Dispatcher) {
        let runtime = LuaRuntime::new(Editor::new()).unwrap();
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        let dispatcher = Dispatcher::new(scheduler);
        dispatcher.install(runtime.lua()).unwrap();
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
}
