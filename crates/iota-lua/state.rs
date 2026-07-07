//! State transitions produced by `view:set_state`, drained by the `InputRouter`
//! to fire `on_enter`/`on_exit` hooks (keymap-state-mode.md §4.1).
//!
//! `view:set_state` runs deep inside a command's Lua execution, where firing a
//! hook synchronously would risk unbounded re-entrancy and forbid the hook from
//! yielding (it would try to yield across the `set_state` C-call boundary). So a
//! transition is only *recorded* here; the router drains this queue after the
//! command and dispatches each hook as its own coroutine, exactly like a command.
//! Mirrors [`crate::ui::UiEffects`].

use iota_core::view::ViewId;
use mlua::Lua;
use parking_lot::Mutex;

/// One recorded state change: `view` moved from `from` to `to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transition {
    pub view: ViewId,
    pub from: String,
    pub to: String,
}

/// A FIFO of pending [`Transition`]s, shared between `view:set_state` (producer)
/// and the router (consumer). Stored in the Lua VM's `app_data`.
#[derive(Debug, Default)]
pub struct StateTransitions {
    queue: Mutex<Vec<Transition>>,
}

impl StateTransitions {
    /// Take and clear every queued transition, in production order.
    pub fn drain(&self) -> Vec<Transition> {
        std::mem::take(&mut self.queue.lock())
    }
}

/// Install the [`StateTransitions`] queue into `lua`. Call once per runtime.
pub fn install(lua: &Lua) {
    lua.set_app_data(StateTransitions::default());
}

/// Record a `from → to` transition for `view`. A no-op when the queue is absent
/// (a bare runtime that never installed it), so `set_state` stays infallible.
pub fn record(lua: &Lua, view: ViewId, from: String, to: String) {
    if let Some(queue) = lua.app_data_ref::<StateTransitions>() {
        queue.queue.lock().push(Transition { view, from, to });
    }
}
