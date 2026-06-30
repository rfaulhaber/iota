//! The keymap / state layer: turn a normalized key (or committed text, or a
//! named command) into a dispatched command, through Lua.
//!
//! This is **Slice A** of the keymap design: the ownership inversion plus
//! single-token resolution. The server normalizes a `KeyEvent` to a canonical
//! token string (keymap design §3) — that stays on the server, the protocol
//! boundary — and calls [`feed_key`] here with the token. Resolution itself is
//! Lua (`iota.keymap.resolve`): it walks the active state's keymap then the base
//! map, falling back to the state's fallback (self-insert in `insert`). The
//! resolved function runs through the D7 [`Dispatcher`], inheriting yield
//! demotion.
//!
//! What is deliberately *not* here yet (Slice B/C): multi-token tries, counts,
//! the ambiguity timeout, `when`/fallthrough between candidate maps beyond the
//! single predicate check, and operators/motions as Lua. The cross-keystroke
//! state machine those need (keymap design §6) will live beside the
//! [`Dispatcher`]; today there is no pending state because every binding is one
//! token.

use iota_core::editor::Editor;
use iota_core::view::ViewId;
use mlua::{Function, Lua, Table, Value};

use crate::buffer::BufferHandle;
use crate::command::{Dispatch, Dispatcher};
use crate::view::ViewHandle;

/// Install the `iota.state` / `iota.keymap` surface and the baseline states and
/// bindings. Requires the `iota` global, `iota.command` (from
/// [`Dispatcher::install`](crate::command::Dispatcher::install)), and
/// `iota.status` (from [`ui::install`](crate::ui::install)) to already exist.
pub fn install(lua: &Lua) -> mlua::Result<()> {
    lua.load(KEYMAP_SETUP).exec()?;
    lua.load(BASE_CONFIG).exec()?;
    Ok(())
}

/// Resolve and dispatch `token` (a canonical key token, §3) in `view`'s context.
///
/// `text` is the printable string a self-inserting fallback should commit (the
/// character for an unmodified `Char` key), or `None` for non-printable keys.
pub fn feed_key(
    lua: &Lua,
    dispatcher: &mut Dispatcher,
    view: ViewId,
    token: &str,
    text: Option<&str>,
) -> mlua::Result<Dispatch> {
    let ctx = build_context(lua, view, Some(token), text, &[])?;
    let resolve = keymap_fn(lua, "resolve")?;
    let resolved: Value = resolve.call(ctx.clone())?;
    match resolved {
        Value::Function(function) => dispatcher.dispatch_function(lua, function, Value::Table(ctx)),
        // Nil (or anything non-function): nothing bound and no fallback fired.
        _ => Ok(Dispatch::Completed),
    }
}

/// Commit `text` (paste / IME / a typed run) to `view`, bypassing key
/// resolution and self-inserting as one batch (§3).
pub fn feed_text(
    lua: &Lua,
    dispatcher: &mut Dispatcher,
    view: ViewId,
    text: &str,
) -> mlua::Result<Dispatch> {
    let ctx = build_context(lua, view, None, Some(text), &[])?;
    let commit = keymap_fn(lua, "commit_text")?;
    dispatcher.dispatch_function(lua, commit, Value::Table(ctx))
}

/// Dispatch a named command in `view`'s context, passing `args` as `ctx.args`.
///
/// Returns `Ok(false)` if no command by that name is registered, so the caller
/// can report "unknown command" without it being a hard error.
pub fn feed_command(
    lua: &Lua,
    dispatcher: &mut Dispatcher,
    view: ViewId,
    name: &str,
    args: &[String],
) -> mlua::Result<bool> {
    let Some(function) = command_def(lua, name)? else {
        return Ok(false);
    };
    let ctx = build_context(lua, view, None, None, args)?;
    dispatcher.dispatch_function(lua, function, Value::Table(ctx))?;
    Ok(true)
}

/// Build the dispatch context table passed to commands and `when` predicates
/// (keymap design §8): `{ view, buffer, state, key?, text?, args? }`.
fn build_context(
    lua: &Lua,
    view_id: ViewId,
    key: Option<&str>,
    text: Option<&str>,
    args: &[String],
) -> mlua::Result<Table> {
    let (state, buffer_id) = {
        let editor = lua
            .app_data_ref::<Editor>()
            .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
        let view = editor
            .view(view_id)
            .ok_or_else(|| mlua::Error::external("view closed"))?;
        (view.state().to_owned(), view.buffer_id())
    };

    let ctx = lua.create_table()?;
    ctx.set("view", ViewHandle::new(view_id))?;
    ctx.set("buffer", BufferHandle::new(buffer_id))?;
    ctx.set("state", state)?;
    if let Some(key) = key {
        ctx.set("key", key)?;
    }
    if let Some(text) = text {
        ctx.set("text", text)?;
    }
    if !args.is_empty() {
        let table = lua.create_table()?;
        for (i, arg) in args.iter().enumerate() {
            table.set(i + 1, arg.as_str())?;
        }
        ctx.set("args", table)?;
    }
    Ok(ctx)
}

/// Fetch a function from the `iota.keymap` table.
fn keymap_fn(lua: &Lua, name: &str) -> mlua::Result<Function> {
    let iota: Table = lua.globals().get("iota")?;
    let keymap: Table = iota.get("keymap")?;
    keymap.get(name)
}

/// Look up a registered command function by name, if any.
fn command_def(lua: &Lua, name: &str) -> mlua::Result<Option<Function>> {
    let iota: Table = lua.globals().get("iota")?;
    let command: Table = iota.get("command")?;
    let defs: Table = command.get("__defs")?;
    match defs.get(name)? {
        Value::Function(function) => Ok(Some(function)),
        _ => Ok(None),
    }
}

/// The registry functions: `iota.state.define`, `iota.keymap.resolve`,
/// `iota.keymap.commit_text`. Pure Lua so packages can override resolution
/// (keymap design §6).
const KEYMAP_SETUP: &str = r#"
iota.state = iota.state or {}
iota.state.__defs = iota.state.__defs or {}
function iota.state.define(name, def)
  assert(type(name) == "string", "state name must be a string")
  assert(type(def) == "table", "state definition must be a table")
  iota.state.__defs[name] = def
end

iota.keymap = iota.keymap or {}
iota.keymap.base = iota.keymap.base or {}

-- Single-token resolution (Slice A). Returns the function to dispatch for this
-- key, or nil for "do nothing". Candidate maps are walked in priority order —
-- the active state's keymap, then the base map — and a missing binding falls
-- through to the active state's fallback. Multi-token tries, counts, and the
-- ambiguity timeout are Slice B.
function iota.keymap.resolve(ctx)
  local state = iota.state.__defs[ctx.state]
  local candidates = {}
  if state and state.keymaps then candidates[#candidates + 1] = state.keymaps end
  candidates[#candidates + 1] = iota.keymap.base
  for _, map in ipairs(candidates) do
    local binding = map[ctx.key]
    if binding ~= nil then
      local run, guard = binding, nil
      if type(binding) == "table" then
        run, guard = binding.run, binding.when
      end
      if type(run) == "string" then
        run = iota.command.__defs[run]
      end
      -- A `when` predicate selects; it does not swallow. A false predicate
      -- falls through to the next candidate (relevant once states layer maps).
      if type(run) == "function" and (guard == nil or guard(ctx)) then
        return run
      end
    end
  end
  if state and type(state.fallback) == "function" then
    return state.fallback
  end
  return nil
end

-- Committed text bypasses key resolution and self-inserts as one batch (§3).
function iota.keymap.commit_text(ctx)
  if ctx.text and #ctx.text > 0 then
    ctx.view:insert(ctx.text)
  end
end
"#;

/// The baseline states, the `save` command, and the default key bindings. This
/// is the embedded stand-in for `runtime/base/*.lua`; it moves to disk once
/// config-file loading exists.
const BASE_CONFIG: &str = r#"
iota.state.define("insert", {
  cursor = "bar",
  fallback = function(ctx)
    if ctx.text and #ctx.text > 0 then
      ctx.view:insert(ctx.text)
    end
  end,
})

iota.state.define("normal", {
  cursor = "block",
  -- A real bell / which-key prompt lands with Slice B.
  fallback = function(_ctx) end,
})

iota.command.define("save", function(ctx)
  local path = ctx.args and ctx.args[1]
  iota.status(ctx.view:save(path))
end)

iota.keymap.base["<cr>"]    = { run = function(ctx) ctx.view:insert("\n") end }
iota.keymap.base["<tab>"]   = { run = function(ctx) ctx.view:insert("\t") end }
iota.keymap.base["<bs>"]    = { run = function(ctx) ctx.view:delete_backward() end }
iota.keymap.base["<del>"]   = { run = function(ctx) ctx.view:delete_forward() end }
iota.keymap.base["<left>"]  = { run = function(ctx) ctx.view:move("left") end }
iota.keymap.base["<right>"] = { run = function(ctx) ctx.view:move("right") end }
iota.keymap.base["<up>"]    = { run = function(ctx) ctx.view:move("up") end }
iota.keymap.base["<down>"]  = { run = function(ctx) ctx.view:move("down") end }
iota.keymap.base["<home>"]  = { run = function(ctx) ctx.view:move("line_start") end }
iota.keymap.base["<end>"]   = { run = function(ctx) ctx.view:move("line_end") end }
iota.keymap.base["C-s"]     = { run = "save" }
"#;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use iota_core::editor::Editor;
    use tokio::runtime::Handle;

    use super::*;
    use crate::runtime::LuaRuntime;
    use crate::scheduler::Scheduler;
    use crate::ui;

    /// Build a runtime with the full editor API installed and one view open.
    fn setup() -> (LuaRuntime, Dispatcher, ViewId) {
        let mut editor = Editor::new();
        let buffer = editor.create_buffer_from_text("");
        let view = editor.open_view(buffer).unwrap();

        let runtime = LuaRuntime::new(editor).unwrap();
        ui::install(runtime.lua()).unwrap();
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        let dispatcher = Dispatcher::new(scheduler);
        dispatcher.install(runtime.lua()).unwrap();
        install(runtime.lua()).unwrap();

        (runtime, dispatcher, view)
    }

    fn view_text(runtime: &LuaRuntime, view: ViewId) -> String {
        let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        let buffer_id = editor.view(view).unwrap().buffer_id();
        editor.buffer(buffer_id).unwrap().text()
    }

    #[tokio::test]
    async fn printable_key_self_inserts_via_insert_fallback() {
        let (runtime, mut dispatcher, view) = setup();
        feed_key(runtime.lua(), &mut dispatcher, view, "a", Some("a")).unwrap();
        feed_key(runtime.lua(), &mut dispatcher, view, "b", Some("b")).unwrap();
        assert_eq!(view_text(&runtime, view), "ab");
    }

    #[tokio::test]
    async fn committed_text_self_inserts_as_a_batch() {
        let (runtime, mut dispatcher, view) = setup();
        feed_text(runtime.lua(), &mut dispatcher, view, "hello world").unwrap();
        assert_eq!(view_text(&runtime, view), "hello world");
    }

    #[tokio::test]
    async fn enter_binding_inserts_a_newline() {
        let (runtime, mut dispatcher, view) = setup();
        feed_text(runtime.lua(), &mut dispatcher, view, "ab").unwrap();
        feed_key(runtime.lua(), &mut dispatcher, view, "<cr>", None).unwrap();
        feed_text(runtime.lua(), &mut dispatcher, view, "cd").unwrap();
        assert_eq!(view_text(&runtime, view), "ab\ncd");
    }

    #[tokio::test]
    async fn backspace_binding_deletes_a_character() {
        let (runtime, mut dispatcher, view) = setup();
        feed_text(runtime.lua(), &mut dispatcher, view, "abc").unwrap();
        feed_key(runtime.lua(), &mut dispatcher, view, "<bs>", None).unwrap();
        assert_eq!(view_text(&runtime, view), "ab");
    }

    #[tokio::test]
    async fn normal_state_swallows_printable_keys() {
        let (runtime, mut dispatcher, view) = setup();
        runtime
            .exec(r#"iota.command.define("to_normal", function(ctx) ctx.view:set_state("normal") end)"#)
            .unwrap();
        // Enter normal state, then a printable key does nothing (no-op fallback).
        feed_command(runtime.lua(), &mut dispatcher, view, "to_normal", &[]).unwrap();
        feed_key(runtime.lua(), &mut dispatcher, view, "a", Some("a")).unwrap();
        assert_eq!(view_text(&runtime, view), "");
    }

    #[tokio::test]
    async fn lua_can_rebind_a_key() {
        let (runtime, mut dispatcher, view) = setup();
        // Rebind "a" to a command that inserts "!" instead of self-inserting.
        runtime
            .exec(
                r#"
                iota.command.define("bang", function(ctx) ctx.view:insert("!") end)
                iota.keymap.base["a"] = { run = "bang" }
            "#,
            )
            .unwrap();
        feed_key(runtime.lua(), &mut dispatcher, view, "a", Some("a")).unwrap();
        assert_eq!(view_text(&runtime, view), "!");
    }

    #[tokio::test]
    async fn unknown_command_reports_not_found() {
        let (runtime, mut dispatcher, view) = setup();
        let found = feed_command(runtime.lua(), &mut dispatcher, view, "nope", &[]).unwrap();
        assert!(!found);
    }
}
