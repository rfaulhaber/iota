//! Server-initiated client requests, built on the yield-demotion machinery.
//! A command that calls `iota.prompt` / `iota.clipboard.read` yields
//! an effect table like any async primitive, but instead of spawning a
//! background job the [`Dispatcher`](crate::command::Dispatcher) records the
//! request here — tagged with the parked [`CommandId`] — and returns no job.
//! The server drains this queue on the acting path (beside [`crate::ui::UiEffects`]),
//! sends the corresponding `ServerRequest`, and later feeds the client's answer
//! back through [`Dispatcher::resolve`](crate::command::Dispatcher::resolve).
//!
//! `iota.clipboard.write` is the exception: a fire-and-forget store that
//! enqueues a [`ClientRequestEffect::ClipboardWrite`] *without yielding*, so a
//! yank to `"+` does not demote the command just to await an unused `Ack`.
//! Its entry carries no `CommandId`.
//!
//! Mirrors [`crate::ui::UiEffects`].

use mlua::Lua;
use parking_lot::Mutex;

use crate::command::CommandId;

/// A request a command asked the editor to relay to the acting client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientRequestEffect {
    /// A command suspended awaiting a prompt answer. `command` is
    /// resumed via [`Dispatcher::resolve`](crate::command::Dispatcher::resolve):
    /// the text answer, or `nil` on cancel/decline.
    Prompt {
        message: String,
        default: Option<String>,
        command: CommandId,
    },
    /// A command suspended awaiting the client's clipboard contents.
    /// `register` distinguishes `"+`/`"*` on the wire; the client decides what
    /// each one means.
    ClipboardRead {
        register: Option<String>,
        command: CommandId,
    },
    /// Fire-and-forget clipboard store: no command waits on the ack, so this
    /// carries no `CommandId`.
    ClipboardWrite {
        register: Option<String>,
        text: String,
    },
}

/// A FIFO of pending [`ClientRequestEffect`]s, shared between the dispatcher /
/// Lua (producers) and the server loop (consumer). Stored in the Lua VM's
/// `app_data`.
#[derive(Debug, Default)]
pub struct ClientRequests {
    queue: Mutex<Vec<ClientRequestEffect>>,
}

impl ClientRequests {
    /// Take and clear every queued request, in production order.
    pub fn drain(&self) -> Vec<ClientRequestEffect> {
        std::mem::take(&mut self.queue.lock())
    }

    /// Put back requests that [`drain`](Self::drain) took, for a caller that
    /// had to keep them apart from another segment's.
    pub fn restore(&self, requests: Vec<ClientRequestEffect>) {
        self.queue.lock().splice(0..0, requests);
    }
}

/// Install the [`ClientRequests`] queue and register `iota.clipboard.write`
/// (fire-and-forget, no yield). Called from
/// [`keymap::install`](crate::keymap::install) so the server and tests share
/// one setup path. The `iota` global must already exist.
///
/// `iota.clipboard` is get-or-created so this composes with `command.lua`'s
/// `iota.clipboard.read` regardless of which install ran first.
pub fn install(lua: &Lua) -> mlua::Result<()> {
    lua.set_app_data(ClientRequests::default());

    let iota: mlua::Table = lua.globals().get("iota")?;
    let clipboard: mlua::Table = match iota.get::<mlua::Value>("clipboard")? {
        mlua::Value::Table(table) => table,
        _ => {
            let table = lua.create_table()?;
            iota.set("clipboard", &table)?;
            table
        }
    };
    clipboard.set(
        "write",
        lua.create_function(|lua, (text, register): (String, Option<String>)| {
            push(lua, ClientRequestEffect::ClipboardWrite { register, text })
        })?,
    )?;
    Ok(())
}

/// Enqueue a client request. Used by the fire-and-forget `iota.clipboard.write`
/// shim and by the dispatcher when it recognizes a prompt/clipboard-read yield.
pub(crate) fn push(lua: &Lua, effect: ClientRequestEffect) -> mlua::Result<()> {
    let requests = lua
        .app_data_ref::<ClientRequests>()
        .ok_or_else(|| mlua::Error::external("client requests queue not initialized"))?;
    requests.queue.lock().push(effect);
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
    fn clipboard_write_enqueues_with_register() {
        let lua = lua_with_iota();
        lua.load(r#"iota.clipboard.write("hi\n", "+")"#)
            .exec()
            .unwrap();

        let requests = lua.app_data_ref::<ClientRequests>().unwrap();
        assert_eq!(
            requests.drain(),
            vec![ClientRequestEffect::ClipboardWrite {
                register: Some("+".to_owned()),
                text: "hi\n".to_owned(),
            }]
        );
    }

    #[test]
    fn clipboard_write_register_is_optional() {
        let lua = lua_with_iota();
        lua.load(r#"iota.clipboard.write("bare")"#).exec().unwrap();

        let requests = lua.app_data_ref::<ClientRequests>().unwrap();
        assert_eq!(
            requests.drain(),
            vec![ClientRequestEffect::ClipboardWrite {
                register: None,
                text: "bare".to_owned(),
            }]
        );
    }

    #[test]
    fn install_preserves_a_preexisting_clipboard_table() {
        // command.lua may have created `iota.clipboard` (with `read`) first;
        // installing must not clobber it, only add `write`.
        let lua = Lua::new();
        let iota = lua.create_table().unwrap();
        lua.globals().set("iota", &iota).unwrap();
        lua.load(r#"iota.clipboard = { read = function() return "sentinel" end }"#)
            .exec()
            .unwrap();
        install(&lua).unwrap();

        assert_eq!(
            lua.load(r#"return iota.clipboard.read()"#)
                .eval::<String>()
                .unwrap(),
            "sentinel"
        );
        assert!(
            lua.load(r#"return type(iota.clipboard.write) == "function""#)
                .eval::<bool>()
                .unwrap()
        );
    }
}
