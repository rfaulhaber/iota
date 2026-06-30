//! UI effects produced by commands, drained by the server.
//!
//! A command is pure Lua and cannot reach the protocol; yet it must be able to
//! report a status line ("wrote /tmp/x") or a transient message ("unknown
//! command"). This is the minimal surface for that: Lua calls `iota.status(s)`
//! / `iota.message(s)`, the effect is queued in [`UiEffects`] (stored in the
//! Lua VM's `app_data`), and the server [`drain`](UiEffects::drain)s the queue
//! after each input, translating effects into protocol notifications.
//!
//! This is deliberately small. The general "commands emit effects" system
//! (keymap design §8) will subsume it; until then it keeps the server free of
//! any knowledge of *which* Lua command set a status.

use mlua::Lua;
use parking_lot::Mutex;

/// A user-facing effect a command asked the editor to perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiEffect {
    /// Persistent status line text (e.g. save result).
    Status(String),
    /// Transient message-area text (e.g. an error).
    Message(String),
}

/// A FIFO of pending [`UiEffect`]s, shared between Lua (producer) and the
/// server loop (consumer). Stored in the Lua VM's `app_data`.
#[derive(Debug, Default)]
pub struct UiEffects {
    queue: Mutex<Vec<UiEffect>>,
}

impl UiEffects {
    fn push(&self, effect: UiEffect) {
        self.queue.lock().push(effect);
    }

    /// Take and clear every queued effect, in production order.
    pub fn drain(&self) -> Vec<UiEffect> {
        std::mem::take(&mut self.queue.lock())
    }
}

/// Install the [`UiEffects`] queue into `lua` and register `iota.status` /
/// `iota.message`. The `iota` global must already exist.
pub fn install(lua: &Lua) -> mlua::Result<()> {
    lua.set_app_data(UiEffects::default());

    let iota: mlua::Table = lua.globals().get("iota")?;

    iota.set(
        "status",
        lua.create_function(|lua, text: String| {
            push(lua, UiEffect::Status(text))
        })?,
    )?;
    iota.set(
        "message",
        lua.create_function(|lua, text: String| {
            push(lua, UiEffect::Message(text))
        })?,
    )?;

    Ok(())
}

fn push(lua: &Lua, effect: UiEffect) -> mlua::Result<()> {
    let effects = lua
        .app_data_ref::<UiEffects>()
        .ok_or_else(|| mlua::Error::external("ui effects queue not initialized"))?;
    effects.push(effect);
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn lua_with_iota() -> Lua {
        let lua = Lua::new();
        let iota = lua.create_table().unwrap();
        lua.globals().set("iota", iota).unwrap();
        install(&lua).unwrap();
        lua
    }

    #[test]
    fn status_and_message_queue_in_order() {
        let lua = lua_with_iota();
        lua.load(r#"iota.status("saved"); iota.message("oops")"#)
            .exec()
            .unwrap();

        let effects = lua.app_data_ref::<UiEffects>().unwrap();
        assert_eq!(
            effects.drain(),
            vec![
                UiEffect::Status("saved".to_owned()),
                UiEffect::Message("oops".to_owned()),
            ]
        );
        // Draining is destructive.
        assert!(effects.drain().is_empty());
    }
}
