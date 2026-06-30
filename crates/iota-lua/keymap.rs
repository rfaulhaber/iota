//! The keymap / state layer: turn keys (or committed text, or a named command)
//! into dispatched commands, through Lua.
//!
//! **Slice B** of the keymap design: multi-token tries, per-view pending state,
//! priority resolution with `when`/fallthrough, count prefixes, and the
//! ambiguity timeout. The split is the design's §6 hybrid:
//!
//! - **Rust owns the cross-keystroke machine** ([`InputRouter`]): the per-view
//!   pending token sequence, the accumulated count, and the timeout deadline.
//!   These outlive a single key, so they live here beside the [`Dispatcher`].
//! - **Lua owns the trie walk** (`iota.keymap.walk`): given the candidate maps
//!   (the active state's keymap, then the base map) and the pending tokens, it
//!   reports *facts* — is there a complete binding here (`run`), is there a
//!   longer one (`more`), and what is the state's fallback. The router turns
//!   those facts into policy: dispatch now, wait for more keys, or flush.
//!
//! The ambiguity timeout (§7) is a deadline, not a background timer: an armed
//! pending sequence records `Instant + timeout`, the server blocks with
//! `recv_deadline`, and on expiry the router re-walks the sequence and dispatches
//! the shorter complete binding (or flushes to the fallback). Re-walking from the
//! authoritative pending state removes the staleness problem a fire-and-forget
//! timer would have — there are no stray signals to invalidate.
//!
//! Still deferred to Slice C: operators/motions/text objects and registers.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use iota_core::editor::Editor;
use iota_core::view::ViewId;
use mlua::{Function, Lua, Table, Value};

use crate::buffer::BufferHandle;
use crate::command::Dispatcher;
use crate::view::ViewHandle;

/// Default ambiguity-timeout window (§7). Configurable per [`InputRouter`].
const DEFAULT_TIMEOUT_MS: u64 = 500;

/// Install the `iota.state` / `iota.keymap` surface and the baseline states and
/// bindings. Requires `iota`, `iota.command` (from
/// [`Dispatcher::install`](crate::command::Dispatcher::install)), and
/// `iota.status` (from [`ui::install`](crate::ui::install)) to already exist.
pub fn install(lua: &Lua) -> mlua::Result<()> {
    lua.load(KEYMAP_SETUP).exec()?;
    lua.load(BASE_CONFIG).exec()?;
    lua.load(OPERATOR_CONFIG).exec()?;
    Ok(())
}

/// Per-view pending input: the token sequence built so far, its parallel
/// printable texts (for flushing to a self-insert fallback), an accumulated
/// count prefix, and the ambiguity-timeout deadline once armed.
#[derive(Debug, Default)]
struct Pending {
    tokens: Vec<String>,
    texts: Vec<Option<String>>,
    count: Option<u32>,
    /// Set when the sequence is an incomplete prefix awaiting disambiguation.
    deadline: Option<Instant>,
}

impl Pending {
    fn is_idle(&self) -> bool {
        self.tokens.is_empty() && self.count.is_none()
    }
}

/// The cross-keystroke input state machine: owns each view's pending sequence
/// and drives resolution through the Lua trie walk and the [`Dispatcher`].
pub struct InputRouter {
    pending: HashMap<ViewId, Pending>,
    timeout: Duration,
}

impl Default for InputRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl InputRouter {
    pub fn new() -> Self {
        Self::with_timeout_ms(DEFAULT_TIMEOUT_MS)
    }

    /// Build a router with a custom ambiguity-timeout window (tests use a short
    /// one).
    pub fn with_timeout_ms(ms: u64) -> Self {
        Self {
            pending: HashMap::new(),
            timeout: Duration::from_millis(ms),
        }
    }

    /// Resolve and dispatch `token` (a canonical key token, §3) in `view`'s
    /// context, accumulating into the pending sequence as needed.
    ///
    /// `text` is the printable string a self-inserting fallback should commit
    /// (the character for an unmodified `Char` key), or `None`.
    pub fn feed_key(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        view: ViewId,
        token: &str,
        text: Option<&str>,
    ) -> mlua::Result<()> {
        let state = view_state(lua, view)?;

        // Count prefix: a digit at the start of a sequence accumulates rather
        // than resolving. `0` is a count digit only after a non-zero digit;
        // otherwise it is an ordinary key (e.g. line-start). §6.
        if count_rule_is_prefix(lua, &state)? {
            let pending = self.pending.entry(view).or_default();
            if pending.tokens.is_empty()
                && let Some(digit) = count_digit(token)
                && (digit != 0 || pending.count.is_some())
            {
                let acc = pending.count.unwrap_or(0);
                pending.count = Some(acc.saturating_mul(10).saturating_add(digit));
                return Ok(());
            }
        }

        let (tokens, count) = {
            let pending = self.pending.entry(view).or_default();
            pending.tokens.push(token.to_owned());
            pending.texts.push(text.map(str::to_owned));
            (pending.tokens.clone(), pending.count)
        };

        let ctx = build_context(lua, view, Some(token), text, count, &[])?;
        let outcome = walk(lua, &ctx, &tokens)?;

        if outcome.more {
            // Incomplete prefix: keep waiting. Arm the timeout so a complete
            // binding at this node (or the fallback) fires if no key follows —
            // unless the active state opts out (`timeout = false`), the
            // emacs-style "prefix keys wait forever" behaviour (§13).
            let deadline = state_timeout(lua, &state, self.timeout)?
                .map(|window| Instant::now() + window);
            self.pending.entry(view).or_default().deadline = deadline;
            Ok(())
        } else if let Some(run) = outcome.run {
            dispatcher.dispatch_function(lua, run, Value::Table(ctx))?;
            self.pending.remove(&view);
            Ok(())
        } else {
            self.flush_to_fallback(lua, dispatcher, view, outcome.fallback.as_ref())?;
            self.pending.remove(&view);
            Ok(())
        }
    }

    /// Commit `text` (paste / IME / a typed run) to `view`, bypassing key
    /// resolution and self-inserting as one batch (§3). Abandons any pending
    /// prefix first.
    pub fn feed_text(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        view: ViewId,
        text: &str,
    ) -> mlua::Result<()> {
        self.pending.remove(&view);
        let ctx = build_context(lua, view, None, Some(text), None, &[])?;
        let commit = keymap_fn(lua, "commit_text")?;
        dispatcher.dispatch_function(lua, commit, Value::Table(ctx))?;
        Ok(())
    }

    /// Dispatch a named command in `view`'s context, passing `args` as
    /// `ctx.args`. Returns `Ok(false)` if no command by that name is registered.
    pub fn feed_command(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        view: ViewId,
        name: &str,
        args: &[String],
    ) -> mlua::Result<bool> {
        let Some(function) = command_def(lua, name)? else {
            return Ok(false);
        };
        let ctx = build_context(lua, view, None, None, None, args)?;
        dispatcher.dispatch_function(lua, function, Value::Table(ctx))?;
        Ok(true)
    }

    /// The earliest armed timeout deadline across all views, if any. The server
    /// passes this to `recv_deadline` so the loop wakes to service it.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().filter_map(|p| p.deadline).min()
    }

    /// Resolve every pending sequence whose timeout has passed as of `now`.
    /// Returns `true` if anything fired (so the caller can re-render).
    pub fn fire_due(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        now: Instant,
    ) -> mlua::Result<bool> {
        let due: Vec<ViewId> = self
            .pending
            .iter()
            .filter(|(_, p)| p.deadline.is_some_and(|d| d <= now))
            .map(|(&view, _)| view)
            .collect();
        let fired = !due.is_empty();
        for view in due {
            self.resolve_on_timeout(lua, dispatcher, view)?;
        }
        Ok(fired)
    }

    /// On timeout, re-walk the pending sequence as final: dispatch the complete
    /// binding at the current node if any, else flush to the fallback. The
    /// `more` fact is irrelevant now — no further key is coming.
    fn resolve_on_timeout(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        view: ViewId,
    ) -> mlua::Result<()> {
        let Some(pending) = self.pending.get(&view) else {
            return Ok(());
        };
        let tokens = pending.tokens.clone();
        let count = pending.count;
        let last_token = tokens.last().cloned();
        let last_text = pending.texts.last().cloned().flatten();

        let ctx = build_context(lua, view, last_token.as_deref(), last_text.as_deref(), count, &[])?;
        let outcome = walk(lua, &ctx, &tokens)?;
        if let Some(run) = outcome.run {
            dispatcher.dispatch_function(lua, run, Value::Table(ctx))?;
        } else {
            self.flush_to_fallback(lua, dispatcher, view, outcome.fallback.as_ref())?;
        }
        self.pending.remove(&view);
        Ok(())
    }

    /// Replay each buffered token through the state fallback (self-insert in the
    /// `insert` state; a no-op in `normal`). For a single key this is the
    /// ordinary self-insert path.
    fn flush_to_fallback(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        view: ViewId,
        fallback: Option<&Function>,
    ) -> mlua::Result<()> {
        let Some(fallback) = fallback else {
            return Ok(());
        };
        let buffered: Vec<(String, Option<String>)> = match self.pending.get(&view) {
            Some(pending) => pending
                .tokens
                .iter()
                .cloned()
                .zip(pending.texts.iter().cloned())
                .collect(),
            None => return Ok(()),
        };
        for (token, text) in buffered {
            let ctx = build_context(lua, view, Some(&token), text.as_deref(), None, &[])?;
            dispatcher.dispatch_function(lua, fallback.clone(), Value::Table(ctx))?;
        }
        Ok(())
    }

    // ── Test / introspection accessors ────────────────────────────────

    /// Whether `view` has a non-empty pending sequence or count.
    pub fn has_pending(&self, view: ViewId) -> bool {
        self.pending.get(&view).is_some_and(|p| !p.is_idle())
    }
}

/// The outcome of a Lua trie walk: the resolved complete binding at the current
/// sequence (after `when`/fallthrough), whether a longer binding exists, and the
/// active state's fallback.
struct Walk {
    run: Option<Function>,
    more: bool,
    fallback: Option<Function>,
}

fn walk(lua: &Lua, ctx: &Table, tokens: &[String]) -> mlua::Result<Walk> {
    let walk_fn = keymap_fn(lua, "walk")?;
    let token_table = lua.create_table()?;
    for (i, token) in tokens.iter().enumerate() {
        token_table.set(i + 1, token.as_str())?;
    }
    let result: Table = walk_fn.call((ctx.clone(), token_table))?;
    Ok(Walk {
        run: as_function(result.get("run")?),
        more: result.get::<Option<bool>>("more")?.unwrap_or(false),
        fallback: as_function(result.get("fallback")?),
    })
}

fn as_function(value: Value) -> Option<Function> {
    match value {
        Value::Function(function) => Some(function),
        _ => None,
    }
}

/// Build the dispatch context table (keymap design §8):
/// `{ view, buffer, state, key?, text?, count?, args? }`.
fn build_context(
    lua: &Lua,
    view_id: ViewId,
    key: Option<&str>,
    text: Option<&str>,
    count: Option<u32>,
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
    if let Some(count) = count {
        ctx.set("count", count)?;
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

/// The active state name on a view.
fn view_state(lua: &Lua, view: ViewId) -> mlua::Result<String> {
    let editor = lua
        .app_data_ref::<Editor>()
        .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
    let view = editor
        .view(view)
        .ok_or_else(|| mlua::Error::external("view closed"))?;
    Ok(view.state().to_owned())
}

/// Whether a state opts into count prefixes (`count = "prefix"`).
fn count_rule_is_prefix(lua: &Lua, state: &str) -> mlua::Result<bool> {
    let iota: Table = lua.globals().get("iota")?;
    let states: Table = iota.get::<Table>("state")?.get("__defs")?;
    match states.get::<Value>(state)? {
        Value::Table(def) => Ok(def.get::<Option<String>>("count")?.as_deref() == Some("prefix")),
        _ => Ok(false),
    }
}

/// The ambiguity-timeout window for a state: `Some(window)` to arm, or `None`
/// if the state set `timeout = false` (emacs-style prefixes that never expire,
/// §13). A `timeout = <ms>` field overrides the router default.
fn state_timeout(lua: &Lua, state: &str, default: Duration) -> mlua::Result<Option<Duration>> {
    let iota: Table = lua.globals().get("iota")?;
    let states: Table = iota.get::<Table>("state")?.get("__defs")?;
    let Value::Table(def) = states.get::<Value>(state)? else {
        return Ok(Some(default));
    };
    match def.get::<Value>("timeout")? {
        Value::Boolean(false) => Ok(None),
        Value::Integer(ms) if ms >= 0 => Ok(Some(Duration::from_millis(ms as u64))),
        Value::Number(ms) if ms >= 0.0 => Ok(Some(Duration::from_millis(ms as u64))),
        // nil, `true`, or anything else → the router default.
        _ => Ok(Some(default)),
    }
}

/// A token that is exactly one ASCII digit, as its value.
fn count_digit(token: &str) -> Option<u32> {
    let mut chars = token.chars();
    let c = chars.next()?;
    if chars.next().is_none() && c.is_ascii_digit() {
        c.to_digit(10)
    } else {
        None
    }
}

fn keymap_fn(lua: &Lua, name: &str) -> mlua::Result<Function> {
    let iota: Table = lua.globals().get("iota")?;
    let keymap: Table = iota.get("keymap")?;
    keymap.get(name)
}

fn command_def(lua: &Lua, name: &str) -> mlua::Result<Option<Function>> {
    let iota: Table = lua.globals().get("iota")?;
    let command: Table = iota.get("command")?;
    let defs: Table = command.get("__defs")?;
    Ok(as_function(defs.get(name)?))
}

/// The registry functions and the trie walk. Pure Lua so packages can override
/// resolution (keymap design §6).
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

-- Walk the candidate maps (the active state's keymap, then the base map) for the
-- full token sequence and report facts for the Rust router to act on:
--   run      = the complete binding at this node, resolved through `when`
--              fallthrough (highest-priority map whose predicate passes), or nil
--   more     = whether some candidate has a longer binding (a continuation)
--   fallback = the active state's fallback function, or nil
-- A node may carry both `run` and child tokens (an ambiguous prefix like `d`
-- vs `dd`): then `run` and `more` are both set and the router arms the timeout.
function iota.keymap.walk(ctx, tokens)
  local state = iota.state.__defs[ctx.state]
  local candidates = {}
  if state and state.keymaps then candidates[#candidates + 1] = state.keymaps end
  candidates[#candidates + 1] = iota.keymap.base

  local run, more = nil, false
  for _, map in ipairs(candidates) do
    local node = map
    for _, tok in ipairs(tokens) do
      if type(node) ~= "table" then node = nil break end
      node = node[tok]
      if node == nil then break end
    end
    if type(node) == "function" then
      -- bare-function leaf binding: complete, no continuation
      if run == nil then run = node end
    elseif type(node) == "table" then
      for k in pairs(node) do
        if k ~= "run" and k ~= "when" and k ~= "desc" then more = true break end
      end
      if run == nil and node.run ~= nil then
        local r, guard = node.run, node.when
        if type(r) == "string" then r = iota.command.__defs[r] end
        -- A `when` predicate selects; a false one falls through to the next
        -- candidate map rather than swallowing the key.
        if type(r) == "function" and (guard == nil or guard(ctx)) then run = r end
      end
    end
  end
  return { run = run, more = more, fallback = state and state.fallback or nil }
end

-- Committed text bypasses key resolution and self-inserts as one batch (§3).
function iota.keymap.commit_text(ctx)
  if ctx.text and #ctx.text > 0 then
    ctx.view:insert(ctx.text)
  end
end
"#;

/// The baseline states, commands, and default key bindings. Embedded stand-in
/// for `runtime/base/*.lua` until config-file loading exists.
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
  count = "prefix",
  -- Unbound keys in normal do nothing (a real bell / which-key lands later).
  fallback = function(_ctx) end,
  keymaps = {
    ["i"] = { run = function(ctx) ctx.view:set_state("insert") end },
    ["h"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("left") end end },
    ["l"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("right") end end },
    ["j"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("down") end end },
    ["k"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("up") end end },
    ["0"] = { run = function(ctx) ctx.view:move("line_start") end },
    ["$"] = { run = function(ctx) ctx.view:move("line_end") end },
    ["x"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:delete_forward() end end },
    -- `d`/`c` (operators), `w`/`b`/`e` (word motions), and the
    -- `operator-pending` state are added by OPERATOR_CONFIG below.
  },
})

iota.command.define("save", function(ctx)
  local path = ctx.args and ctx.args[1]
  iota.status(ctx.view:save(path))
end)

iota.keymap.base["<esc>"]   = { run = function(ctx) ctx.view:set_state("normal") end }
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

/// The operator / motion / text-object framework (keymap design §9,
/// `docs/multiple-cursor-semantics.md` §4). Operators are pure Lua functions
/// returning edit *data*; the framework gathers per cursor and applies once via
/// `view:apply_operator` (one undo node). WORD motions are whitespace-delimited
/// for v1. Yank/registers and `.`-repeat are Slice C-2.
const OPERATOR_CONFIG: &str = r#"
iota.motion = iota.motion or {}
iota.motion.__defs = iota.motion.__defs or {}
function iota.motion.define(name, fn) iota.motion.__defs[name] = fn end

iota.textobject = iota.textobject or {}
iota.textobject.__defs = iota.textobject.__defs or {}
function iota.textobject.define(name, fn) iota.textobject.__defs[name] = fn end

iota.operator = iota.operator or {}
iota.operator.__defs = iota.operator.__defs or {}
-- An operator is { apply = function(region, ctx) -> edits, after = state }.
function iota.operator.define(name, def) iota.operator.__defs[name] = def end

iota.op = iota.op or {}
iota.op.__pending = iota.op.__pending or {}   -- view id -> { operator, after, count }

local function is_space(buf, pos)
  if pos < 0 or pos >= buf:len_bytes() then return false end
  local c = buf:char_at(pos)
  return c == " " or c == "\t" or c == "\n" or c == "\r"
end

-- WORD motions (whitespace-delimited; real word classes are a later refinement).
iota.motion.define("l", function(buf, head, count)
  local pos = head
  for _ = 1, count do pos = buf:next_boundary(pos) or pos end
  return pos, false
end)
iota.motion.define("h", function(buf, head, count)
  local pos = head
  for _ = 1, count do pos = buf:prev_boundary(pos) or pos end
  return pos, false
end)
iota.motion.define("0", function(buf, head, _count)
  return buf:line_to_byte(buf:byte_to_line(head)), false
end)
iota.motion.define("$", function(buf, head, _count)
  local line = buf:byte_to_line(head)
  return buf:line_to_byte(line) + buf:line_content_len(line), false
end)
iota.motion.define("w", function(buf, head, count)
  local pos, len = head, buf:len_bytes()
  for _ = 1, count do
    while pos < len and not is_space(buf, pos) do pos = buf:next_boundary(pos) or len end
    while pos < len and is_space(buf, pos) do pos = buf:next_boundary(pos) or len end
  end
  return pos, false
end)
iota.motion.define("e", function(buf, head, count)
  local pos, len = head, buf:len_bytes()
  for _ = 1, count do
    pos = buf:next_boundary(pos) or len
    while pos < len and is_space(buf, pos) do pos = buf:next_boundary(pos) or len end
    while pos < len do
      local nb = buf:next_boundary(pos) or len
      if nb >= len or is_space(buf, nb) then break end
      pos = nb
    end
  end
  return pos, true
end)
iota.motion.define("b", function(buf, head, count)
  local pos = head
  for _ = 1, count do
    pos = buf:prev_boundary(pos) or 0
    while pos > 0 and is_space(buf, pos) do pos = buf:prev_boundary(pos) or 0 end
    while pos > 0 do
      local pb = buf:prev_boundary(pos) or 0
      if is_space(buf, pb) then break end
      pos = pb
    end
  end
  return pos, false
end)

iota.textobject.define("iw", function(buf, head)
  local len, on_space = buf:len_bytes(), is_space(buf, head)
  local from, to = head, head
  while from > 0 do
    local pb = buf:prev_boundary(from) or 0
    if is_space(buf, pb) ~= on_space then break end
    from = pb
  end
  while to < len and is_space(buf, to) == on_space do to = buf:next_boundary(to) or len end
  return { from = from, to = to }
end)
iota.textobject.define("aw", function(buf, head)
  local inner = iota.textobject.__defs.iw(buf, head)
  local len, to = buf:len_bytes(), nil
  to = inner.to
  local added = false
  while to < len and is_space(buf, to) do to = buf:next_boundary(to) or len; added = true end
  if added then return { from = inner.from, to = to } end
  local from = inner.from
  while from > 0 do
    local pb = buf:prev_boundary(from) or 0
    if not is_space(buf, pb) then break end
    from = pb
  end
  return { from = from, to = inner.to }
end)

iota.operator.define("delete", { after = "normal", apply = function(region)
  if region.from >= region.to then return {} end
  return { { op = "delete", start = region.from, ["end"] = region.to } }
end })
iota.operator.define("change", { after = "insert", apply = function(region)
  if region.from >= region.to then return {} end
  return { { op = "delete", start = region.from, ["end"] = region.to } }
end })

-- Gather `region_fn` per cursor, run the pending operator, apply as one batch.
function iota.op.complete(ctx, region_fn)
  local pending = iota.op.__pending[ctx.view:id()]
  if not pending then return end
  local count = (pending.count or 1) * (ctx.count or 1)
  local edits, carets = {}, {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local region = region_fn(ctx.buffer, cur, count)
    carets[i] = region.from
    for _, e in ipairs(pending.operator(region, ctx)) do edits[#edits + 1] = e end
  end
  ctx.view:apply_operator(edits, carets)
  iota.op.__pending[ctx.view:id()] = nil
  ctx.view:set_state(pending.after or "normal")
end

function iota.op.complete_motion(ctx, motion_name)
  iota.op.complete(ctx, function(buf, cur, count)
    local to, inclusive = iota.motion.__defs[motion_name](buf, cur.head, count)
    local lo, hi = math.min(cur.head, to), math.max(cur.head, to)
    if inclusive and hi < buf:len_bytes() then hi = buf:next_boundary(hi) or hi end
    return { from = lo, to = hi }
  end)
end

function iota.op.complete_textobject(ctx, name)
  iota.op.complete(ctx, function(buf, cur, _count)
    return iota.textobject.__defs[name](buf, cur.head)
  end)
end

-- The doubled operator key (`dd`, `cc`): linewise over `count` lines.
function iota.op.complete_linewise(ctx)
  iota.op.complete(ctx, function(buf, cur, count)
    local line = buf:byte_to_line(cur.head)
    local from = buf:line_to_byte(line)
    local last = line + count
    if last < buf:len_lines() then
      return { from = from, to = buf:line_to_byte(last) }
    end
    if from > 0 then from = from - 1 end
    return { from = from, to = buf:len_bytes() }
  end)
end

function iota.op.enter(ctx, op_name)
  local op = iota.operator.__defs[op_name]
  iota.op.__pending[ctx.view:id()] = { operator = op.apply, after = op.after, count = ctx.count }
  ctx.view:set_state("operator-pending")
end

function iota.op.cancel(ctx)
  iota.op.__pending[ctx.view:id()] = nil
  ctx.view:set_state("normal")
end

-- Plain (non-operator) movement: collapse every cursor to the motion target.
function iota.op.move(ctx, motion_name)
  local targets = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    targets[i] = (iota.motion.__defs[motion_name](ctx.buffer, cur.head, ctx.count or 1))
  end
  ctx.view:apply_operator({}, targets)
end

iota.state.define("operator-pending", {
  cursor = "underline",
  count = "prefix",
  fallback = function(_ctx) end,
  keymaps = {
    ["<esc>"] = { run = function(ctx) iota.op.cancel(ctx) end },
    ["h"] = { run = function(ctx) iota.op.complete_motion(ctx, "h") end },
    ["l"] = { run = function(ctx) iota.op.complete_motion(ctx, "l") end },
    ["0"] = { run = function(ctx) iota.op.complete_motion(ctx, "0") end },
    ["$"] = { run = function(ctx) iota.op.complete_motion(ctx, "$") end },
    ["w"] = { run = function(ctx) iota.op.complete_motion(ctx, "w") end },
    ["b"] = { run = function(ctx) iota.op.complete_motion(ctx, "b") end },
    ["e"] = { run = function(ctx) iota.op.complete_motion(ctx, "e") end },
    ["d"] = { run = function(ctx) iota.op.complete_linewise(ctx) end },
    ["c"] = { run = function(ctx) iota.op.complete_linewise(ctx) end },
    ["i"] = { ["w"] = { run = function(ctx) iota.op.complete_textobject(ctx, "iw") end } },
    ["a"] = { ["w"] = { run = function(ctx) iota.op.complete_textobject(ctx, "aw") end } },
  },
})

-- Wire operators and word motions into the baseline normal state.
local n = iota.state.__defs.normal.keymaps
n["d"] = { run = function(ctx) iota.op.enter(ctx, "delete") end }
n["c"] = { run = function(ctx) iota.op.enter(ctx, "change") end }
n["w"] = { run = function(ctx) iota.op.move(ctx, "w") end }
n["b"] = { run = function(ctx) iota.op.move(ctx, "b") end }
n["e"] = { run = function(ctx) iota.op.move(ctx, "e") end }
"#;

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
    use crate::ui;

    fn setup() -> (LuaRuntime, Dispatcher, InputRouter, ViewId) {
        let mut editor = Editor::new();
        let buffer = editor.create_buffer_from_text("");
        let view = editor.open_view(buffer).unwrap();

        let runtime = LuaRuntime::new(editor).unwrap();
        ui::install(runtime.lua()).unwrap();
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        let dispatcher = Dispatcher::new(scheduler);
        dispatcher.install(runtime.lua()).unwrap();
        install(runtime.lua()).unwrap();

        (runtime, dispatcher, InputRouter::new(), view)
    }

    fn view_text(runtime: &LuaRuntime, view: ViewId) -> String {
        let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        let buffer_id = editor.view(view).unwrap().buffer_id();
        editor.buffer(buffer_id).unwrap().text()
    }

    fn set_state(runtime: &LuaRuntime, view: ViewId, state: &str) {
        let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
        editor.view_mut(view).unwrap().set_state(state);
    }

    fn key(
        router: &mut InputRouter,
        runtime: &LuaRuntime,
        dispatcher: &mut Dispatcher,
        view: ViewId,
        token: &str,
    ) {
        let text = if token.len() == 1 && !token.starts_with('<') {
            Some(token)
        } else {
            None
        };
        router
            .feed_key(runtime.lua(), dispatcher, view, token, text)
            .unwrap();
    }

    #[tokio::test]
    async fn printable_key_self_inserts() {
        let (rt, mut d, mut r, v) = setup();
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "b");
        assert_eq!(view_text(&rt, v), "ab");
        assert!(!r.has_pending(v));
    }

    #[tokio::test]
    async fn committed_text_self_inserts_as_a_batch() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, v, "hello world").unwrap();
        assert_eq!(view_text(&rt, v), "hello world");
    }

    #[tokio::test]
    async fn d_enters_operator_pending_then_dd_deletes_a_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, v, "one\ntwo\nthree").unwrap();
        set_state(&rt, v, "normal");
        // Move to the top so `dd` removes "one".
        key(&mut r, &rt, &mut d, v, "k");
        key(&mut r, &rt, &mut d, v, "k");

        // `d` enters operator-pending (a state change, not an InputRouter prefix).
        key(&mut r, &rt, &mut d, v, "d");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "operator-pending");
        assert_eq!(view_text(&rt, v), "one\ntwo\nthree");

        // The doubled `d` is linewise delete.
        key(&mut r, &rt, &mut d, v, "d");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        assert_eq!(view_text(&rt, v), "two\nthree");
    }

    #[tokio::test]
    async fn dw_deletes_a_word_and_d_dollar_to_end_of_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, v, "alpha beta gamma").unwrap();
        set_state(&rt, v, "normal");
        // Caret is at end after typing; go to line start.
        key(&mut r, &rt, &mut d, v, "0");
        // dw removes "alpha " (word + trailing space, WORD motion).
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), "beta gamma");
        // d$ removes to end of line from the start.
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "$");
        assert_eq!(view_text(&rt, v), "");
    }

    #[tokio::test]
    async fn count_composes_across_operator_and_motion() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, v, "a b c d e f g").unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        // 3dw → delete 3 WORDs ("a b c " → leaves "d e f g").
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), "d e f g");
    }

    #[tokio::test]
    async fn diw_deletes_inner_word() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, v, "foo bar baz").unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "w"); // caret at "bar"
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), "foo  baz"); // inner word gone, spaces kept
    }

    #[tokio::test]
    async fn change_deletes_then_enters_insert() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, v, "foo bar").unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "c");
        key(&mut r, &rt, &mut d, v, "w"); // change first WORD
        assert_eq!(view_state(rt.lua(), v).unwrap(), "insert");
        key(&mut r, &rt, &mut d, v, "X"); // typed in insert
        assert_eq!(view_text(&rt, v), "Xbar");
    }

    #[tokio::test]
    async fn operator_is_one_undo_node() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, v, "alpha beta gamma").unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), "beta gamma");
        // One undo restores the whole word-delete.
        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            assert!(editor.undo(v).unwrap());
        }
        assert_eq!(view_text(&rt, v), "alpha beta gamma");
    }

    #[tokio::test]
    async fn operator_applies_to_every_cursor_in_one_batch() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, v, "foo bar").unwrap();
        set_state(&rt, v, "normal");
        // Two cursors: one at the start of each word.
        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            let (view, buffer) = editor.view_and_buffer_mut(v).unwrap();
            view.primary().move_to(buffer, 0).unwrap();
            view.add_cursor(buffer, 4).unwrap();
        }
        // `dl` deletes one char at each cursor, as a single batch / undo node.
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "l");
        assert_eq!(view_text(&rt, v), "oo ar");
        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            assert!(editor.undo(v).unwrap());
        }
        assert_eq!(view_text(&rt, v), "foo bar");
    }

    #[tokio::test]
    async fn count_prefix_repeats_a_motion() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, v, "abcdef").unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0"); // line start (0 is not a count here)
        // 3l → right three times.
        key(&mut r, &rt, &mut d, v, "3");
        assert!(r.has_pending(v)); // count accumulating
        key(&mut r, &rt, &mut d, v, "l");
        assert!(!r.has_pending(v));

        // Verify the caret landed at column 3 by inserting a marker there.
        set_state(&rt, v, "insert");
        key(&mut r, &rt, &mut d, v, "|");
        assert_eq!(view_text(&rt, v), "abc|def");
    }

    #[tokio::test]
    async fn multi_digit_count() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.state.__defs.normal.keymaps["w"] =
                 { run = function(ctx) SEEN_COUNT = ctx.count end }"#,
        );
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "1");
        key(&mut r, &rt, &mut d, v, "2");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(rt.eval::<u32>("SEEN_COUNT").unwrap(), 12);
    }

    #[tokio::test]
    async fn timeout_flushes_pending_prefix() {
        let (rt, mut d, mut r, v) = setup();
        // A state where `g` is *only* a prefix of `gg`; `g` alone has no run.
        runtime_define(
            &rt,
            r#"iota.state.define("nav", {
                 fallback = function(_ctx) end,
                 keymaps = { ["g"] = { ["g"] = { run = function() FIRED = "gg" end } } },
               })"#,
        );
        set_state(&rt, v, "nav");
        key(&mut r, &rt, &mut d, v, "g");
        assert!(r.has_pending(v));
        let deadline = r.next_deadline().unwrap();

        // Fire the timeout: `g` alone resolves to nothing (flush to no-op).
        let fired = r
            .fire_due(rt.lua(), &mut d, deadline + Duration::from_millis(1))
            .unwrap();
        assert!(fired);
        assert!(!r.has_pending(v));
        assert!(rt.eval::<Option<String>>("FIRED").unwrap().is_none());
    }

    #[tokio::test]
    async fn state_can_disable_the_timeout() {
        let (rt, mut d, mut r, v) = setup();
        // An emacs-style state: prefix keys wait forever (§13 neutrality).
        runtime_define(
            &rt,
            r#"iota.state.define("emacsish", {
                 timeout = false,
                 fallback = function(_ctx) end,
                 keymaps = { ["C-x"] = { ["C-s"] = { run = function() SAVED = true end } } },
               })"#,
        );
        set_state(&rt, v, "emacsish");
        r.feed_key(rt.lua(), &mut d, v, "C-x", None).unwrap();
        assert!(r.has_pending(v));
        assert!(r.next_deadline().is_none(), "disabled timeout should not arm");
        // The sequence still completes on the next key.
        r.feed_key(rt.lua(), &mut d, v, "C-s", None).unwrap();
        assert!(rt.eval::<bool>("SAVED").unwrap());
        assert!(!r.has_pending(v));
    }

    #[tokio::test]
    async fn timeout_dispatches_shorter_binding() {
        let (rt, mut d, mut r, v) = setup();
        // `d` is both complete (delete-forward) and a prefix of `dd`.
        runtime_define(
            &rt,
            r#"iota.state.define("op", {
                 fallback = function(_ctx) end,
                 keymaps = {
                   ["d"] = {
                     run = function() FIRED = "d" end,
                     ["d"] = { run = function() FIRED = "dd" end },
                   },
                 },
               })"#,
        );
        set_state(&rt, v, "op");
        key(&mut r, &rt, &mut d, v, "d");
        let deadline = r.next_deadline().unwrap();
        r.fire_due(rt.lua(), &mut d, deadline + Duration::from_millis(1))
            .unwrap();
        assert_eq!(rt.eval::<String>("FIRED").unwrap(), "d");
        assert!(!r.has_pending(v));
    }

    #[tokio::test]
    async fn false_when_falls_through_to_base_map() {
        let (rt, mut d, mut r, v) = setup();
        // State binds `q` with a predicate that fails; base binds `q` plainly.
        runtime_define(
            &rt,
            r#"
            iota.state.define("guarded", {
              fallback = function(_ctx) end,
              keymaps = { ["q"] = { run = function() FIRED = "state" end, when = function() return false end } },
            })
            iota.keymap.base["q"] = { run = function() FIRED = "base" end }
            "#,
        );
        set_state(&rt, v, "guarded");
        key(&mut r, &rt, &mut d, v, "q");
        assert_eq!(rt.eval::<String>("FIRED").unwrap(), "base");
    }

    #[tokio::test]
    async fn two_views_have_independent_pending() {
        let (rt, mut d, mut r, v1) = setup();
        let v2 = {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            let buffer = editor.view(v1).unwrap().buffer_id();
            editor.open_view(buffer).unwrap()
        };
        // A state with a genuine multi-token trie prefix (`g` → `gg`).
        runtime_define(
            &rt,
            r#"iota.state.define("nav", {
                 fallback = function(_ctx) end,
                 keymaps = { ["g"] = { ["g"] = { run = function() end } } },
               })"#,
        );
        set_state(&rt, v1, "nav");
        set_state(&rt, v2, "nav");

        // v1 starts a `g` prefix (InputRouter pending); v2 is untouched.
        key(&mut r, &rt, &mut d, v1, "g");
        assert!(r.has_pending(v1));
        assert!(!r.has_pending(v2));
    }

    #[tokio::test]
    async fn lua_can_rebind_a_key() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"
            iota.command.define("bang", function(ctx) ctx.view:insert("!") end)
            iota.keymap.base["a"] = { run = "bang" }
            "#,
        );
        key(&mut r, &rt, &mut d, v, "a");
        assert_eq!(view_text(&rt, v), "!");
    }

    #[tokio::test]
    async fn unknown_command_reports_not_found() {
        let (rt, mut d, mut r, v) = setup();
        assert!(!r.feed_command(rt.lua(), &mut d, v, "nope", &[]).unwrap());
    }

    fn runtime_define(runtime: &LuaRuntime, code: &str) {
        runtime.exec(code).unwrap();
    }
}
