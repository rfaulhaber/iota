//! UI and session effects produced by commands, drained by the server.
//!
//! A command is pure Lua and cannot reach the protocol; yet it must be able to
//! report a status line ("wrote /tmp/x") or a transient message ("unknown
//! command"), and to drive session lifecycle (leave, stop the server). This is
//! the minimal API for that: Lua calls `iota.status(s)` / `iota.message(s)`
//! / `iota.quit()` / `iota.shutdown()`, the effect is queued in [`UiEffects`]
//! (stored in the Lua VM's `app_data`), and the server
//! [`drain`](UiEffects::drain)s the queue after each input, translating status
//! and message effects into protocol notifications and the lifecycle calls into
//! flow control.
//!
//! `iota.status` / `iota.message` also take `{ buffer = handle }` to address the
//! text to every session showing that buffer rather than to the acting client:
//! work that outlives its command (a reload the file watcher started) has no
//! owner to answer to, and its result belongs to whoever is looking at the
//! buffer (`docs/workspaces_sessions.org`).
//!
//! This module is kept small. It keeps the server free of any knowledge of
//! *which* Lua command set a status.

use iota_core::buffer::BufferId;
use iota_core::view::ViewId;
use mlua::Lua;
use parking_lot::Mutex;

use crate::buffer::BufferHandle;
use crate::view::ViewHandle;

/// A user-facing or session effect a command asked the editor to perform.
///
/// Not `Eq`: [`UiEffect::Layout`] carries `f64` fractions, which do not
/// implement `Eq`. `PartialEq` is all the drain-order tests need.
#[derive(Debug, Clone, PartialEq)]
pub enum UiEffect {
    /// Persistent status line text (e.g. save result).
    Status(String),
    /// Transient message-area text (e.g. an error).
    Message(String),
    /// Status text for every session showing `buffer`, from any
    /// segment — including one with no owner.
    BufferStatus { buffer: BufferId, text: String },
    /// Message-area text for every session showing `buffer`.
    BufferMessage { buffer: BufferId, text: String },
    /// Message-area text for every session, from any segment. With none
    /// attached, the server holds it for the next one.
    Announcement(String),
    /// This client asked to leave: the server sends it `Shutdown` and
    /// removes its session; other clients keep editing.
    Quit,
    /// The editor was asked to stop: every session is shut down and the
    /// serve loop returns.
    Shutdown,
    /// Drop every parked command and orphaned background artifact — the global
    /// C-g sweep (`docs/async-loop.org`). The server runs the sweep at the
    /// end of the segment's tail, after this segment's parks have been
    /// recorded in its ownership bookkeeping.
    CancelPending,
    /// A view's caret shape is now `shape`. Which mode gets which shape
    /// is Lua paradigm policy, so the shape is passed as a *string*: `iota-lua`
    /// stays protocol-type-free, and the server parses it to a `CursorShape`
    /// and warns/skips on an unknown name. Routed like `ModeChanged`: every
    /// session focused on `view`.
    CursorStyle {
        view: ViewId,
        shape: String,
        blink: bool,
    },
    /// This connection's window layout: `windows` are the visible views
    /// with their fractional rects, `focused` the view whose caret owns the
    /// hardware cursor. The split-tree policy in `window.lua` computes this and
    /// enqueues it via `iota.window.__emit`; the server multiplies the fractions
    /// by the client's cell size, diffs visibility, and paints. Fractions (not
    /// cells) so a terminal resize reflows with no Lua round trip.
    Layout {
        client: u64,
        focused: ViewId,
        windows: Vec<LayoutWindow>,
    },
}

/// One window in a client's fractional layout: the view `view` occupies
/// the rect `(fx, fy, fw, fh)`, every component a fraction of the drawable area
/// in `0..1`.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutWindow {
    pub view: ViewId,
    pub fx: f64,
    pub fy: f64,
    pub fw: f64,
    pub fh: f64,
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

/// What a client's leaving means to the server, for `iota.quit` to tell
/// whether it is about to end the process ([`set_attached`]).
struct Attached {
    persistent: bool,
    clients: usize,
}

/// Record how many clients are attached, and whether the server outlives
/// them. The server calls this whenever a client comes or goes.
pub fn set_attached(lua: &Lua, persistent: bool, clients: usize) {
    lua.set_app_data(Attached {
        persistent,
        clients,
    });
}

/// Install the [`UiEffects`] queue into `lua` and register `iota.status` /
/// `iota.message`. The `iota` global must already exist.
pub fn install(lua: &Lua) -> mlua::Result<()> {
    lua.set_app_data(UiEffects::default());

    let iota: mlua::Table = lua.globals().get("iota")?;

    iota.set(
        "status",
        lua.create_function(|lua, (text, opts): (String, Option<mlua::Table>)| {
            match addressed_buffer(opts)? {
                Some(buffer) => push(lua, UiEffect::BufferStatus { buffer, text }),
                None => push(lua, UiEffect::Status(text)),
            }
        })?,
    )?;
    iota.set(
        "message",
        lua.create_function(|lua, (text, opts): (String, Option<mlua::Table>)| {
            match addressed_buffer(opts)? {
                Some(buffer) => push(lua, UiEffect::BufferMessage { buffer, text }),
                None => push(lua, UiEffect::Message(text)),
            }
        })?,
    )?;
    // The primitives are `__`-prefixed because `iota.quit`/`iota.shutdown` are
    // Lua wrappers (`command.lua`) that run `before-quit` before pushing them.
    iota.set(
        "__quit",
        lua.create_function(|lua, ()| push(lua, UiEffect::Quit))?,
    )?;
    iota.set(
        "__shutdown",
        lua.create_function(|lua, ()| push(lua, UiEffect::Shutdown))?,
    )?;
    // Whether the acting client's leaving ends the server and every buffer
    // with it. An embedding that never calls `set_attached` counts as its own
    // last client.
    iota.set(
        "__quit_stops_server",
        lua.create_function(|lua, ()| {
            Ok(lua
                .app_data_ref::<Attached>()
                .is_none_or(|attached| !attached.persistent && attached.clients <= 1))
        })?,
    )?;

    // `iota.cancel_pending()`: the mechanism half of global C-g.
    // Which key triggers it — and whether anything else does — is Lua policy.
    iota.set(
        "cancel_pending",
        lua.create_function(|lua, ()| push(lua, UiEffect::CancelPending))?,
    )?;

    // `iota.log(level, text)`: the structured log, from Lua — what a
    // registry's "logs once and proceeds" means, and where the full text of
    // an error the echo abbreviates goes. `level` is error, warn, info,
    // debug or trace; anything else logs at info.
    iota.set(
        "log",
        lua.create_function(|_, (level, text): (String, String)| {
            let level = match level.as_str() {
                "error" => log::Level::Error,
                "warn" => log::Level::Warn,
                "debug" => log::Level::Debug,
                "trace" => log::Level::Trace,
                _ => log::Level::Info,
            };
            log::log!(target: "iota_lua::lua", level, "{text}");
            Ok(())
        })?,
    )?;

    // `iota.__announce(text)`: a message for whoever is attached, or attaches
    // next, about something no client asked for.
    iota.set(
        "__announce",
        lua.create_function(|lua, text: String| push(lua, UiEffect::Announcement(text)))?,
    )?;

    // `iota.cursor_style(view, shape[, blink])`. `view` is a view handle
    // (the `ctx.view` a command / state hook receives); `blink` defaults false.
    iota.set(
        "cursor_style",
        lua.create_function(
            |lua,
             (view, shape, blink): (
                mlua::UserDataRef<crate::view::ViewHandle>,
                String,
                Option<bool>,
            )| {
                push(
                    lua,
                    UiEffect::CursorStyle {
                        view: view.view_id(),
                        shape,
                        blink: blink.unwrap_or(false),
                    },
                )
            },
        )?,
    )?;

    // The raw layout emitter: `window.lua`'s split-tree policy computes
    // the fractional window list and calls this to enqueue the `Layout` effect.
    // Kept private-ish (`__emit`) so packages drive the public `iota.window.*`
    // surface `window.lua` installs on top of this table; `iota.window = iota.window
    // or {}` there preserves this entry regardless of load order.
    let window = lua.create_table()?;
    window.set(
        "__emit",
        lua.create_function(
            |lua, (client, focused, windows): (u64, mlua::UserDataRef<ViewHandle>, mlua::Table)| {
                let focused_id = focused.view_id();
                // The focused view is also one of `windows`, so the loop borrows
                // the same handle; release this one first (shared UserDataRefs of
                // one userdata still conflict in mlua).
                drop(focused);
                let mut list = Vec::new();
                for entry in windows.sequence_values::<mlua::Table>() {
                    let entry = entry?;
                    let view = entry.get::<mlua::UserDataRef<ViewHandle>>("view")?;
                    let view_id = view.view_id();
                    drop(view);
                    list.push(LayoutWindow {
                        view: view_id,
                        fx: entry.get("fx")?,
                        fy: entry.get("fy")?,
                        fw: entry.get("fw")?,
                        fh: entry.get("fh")?,
                    });
                }
                push(
                    lua,
                    UiEffect::Layout {
                        client,
                        focused: focused_id,
                        windows: list,
                    },
                )
            },
        )?,
    )?;
    iota.set("window", window)?;

    Ok(())
}

/// The buffer `opts.buffer` addresses, if any. A value that is not a buffer
/// handle raises: it is a programmer error, not an environmental failure
/// (DESIGN §9).
fn addressed_buffer(opts: Option<mlua::Table>) -> mlua::Result<Option<BufferId>> {
    let Some(opts) = opts else {
        return Ok(None);
    };
    let buffer = opts.get::<Option<mlua::UserDataRef<BufferHandle>>>("buffer")?;
    Ok(buffer.map(|buffer| buffer.id()))
}

pub(crate) fn push(lua: &Lua, effect: UiEffect) -> mlua::Result<()> {
    let effects = lua
        .app_data_ref::<UiEffects>()
        .ok_or_else(|| mlua::Error::external("ui effects queue not initialized"))?;
    effects.push(effect);
    Ok(())
}

/// Queue a message for the acting client's message area — `iota.message`
/// for Rust-side callers: the router's echo of a raising `when` predicate and
/// the binary's notice of a config that failed to load.
pub fn message(lua: &Lua, text: impl Into<String>) -> mlua::Result<()> {
    push(lua, UiEffect::Message(text.into()))
}

/// The one line of a Lua error to echo: its first line, without the
/// `runtime error: ` / `syntax error: ` kind prefix mlua prepends, so what is
/// left is the chunk name, the line and the message. The traceback that may
/// follow belongs in the log, not the echo.
pub fn brief_error(err: &mlua::Error) -> String {
    let text = err.to_string();
    let first = text.lines().next().unwrap_or("").trim();
    first
        .strip_prefix("runtime error: ")
        .or_else(|| first.strip_prefix("syntax error: "))
        .unwrap_or(first)
        .to_owned()
}

/// Report a Lua error that ended `what` at the dispatch boundary: its one line
/// in the message area of the client the current segment belongs to, the whole
/// of it, traceback included, in the log.
pub fn report_error(lua: &Lua, what: &str, err: &mlua::Error) {
    log::warn!("{what} failed: {err}");
    if let Err(err) = message(lua, brief_error(err)) {
        log::warn!("could not report the failure: {err}");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use iota_core::editor::Editor;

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

    #[test]
    fn a_buffer_address_queues_the_buffer_effects() {
        let lua = lua_with_iota();
        let id = Editor::new().create_buffer_from_text("");
        lua.globals()
            .set("b", lua.create_userdata(BufferHandle::new(id)).unwrap())
            .unwrap();
        lua.load(
            r#"
            iota.status("s", { buffer = b })
            iota.message("m", { buffer = b })
            iota.status("plain", {})
            iota.message("plain", nil)
        "#,
        )
        .exec()
        .unwrap();

        let effects = lua.app_data_ref::<UiEffects>().unwrap();
        assert_eq!(
            effects.drain(),
            vec![
                UiEffect::BufferStatus {
                    buffer: id,
                    text: "s".to_owned()
                },
                UiEffect::BufferMessage {
                    buffer: id,
                    text: "m".to_owned()
                },
                UiEffect::Status("plain".to_owned()),
                UiEffect::Message("plain".to_owned()),
            ]
        );
    }

    #[test]
    fn a_buffer_address_that_is_not_a_handle_raises() {
        let lua = lua_with_iota();
        assert!(
            lua.load(r#"iota.status("s", { buffer = 3 })"#)
                .exec()
                .is_err()
        );
        assert!(
            lua.load(r#"iota.message("m", { buffer = "b" })"#)
                .exec()
                .is_err()
        );
        assert!(
            lua.load(r#"iota.message("m", "b")"#).exec().is_err(),
            "opts must be a table"
        );
        assert!(lua.app_data_ref::<UiEffects>().unwrap().drain().is_empty());
    }
}
