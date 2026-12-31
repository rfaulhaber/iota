-- iota standard library (core): explainable keys and registry browsers
-- (docs/keybinding_packages.org).
--
-- Neutral tools over data every package already has: `describe-key` renders
-- the explain walk (`iota.keymap.explain`) for a key sequence (given as
-- arguments, or read live through a capture state), and the two browsers
-- list the command and settings registries in the shared results window.
-- Packages bind these to their help keys; nothing here presumes a paradigm.

iota.introspect = iota.introspect or {}

-- ── Rendering ────────────────────────────────────────────────────────

local function joined(tokens)
  return table.concat(tokens, " ")
end

-- A binding's description: its own `desc`, else its command's.
local function binding_desc(row)
  if row.desc then return row.desc end
  local meta = row.run and iota.command.describe(row.run)
  return meta and meta.desc or nil
end

-- One status-line summary: what the sequence does, in which state.
local function summary(t)
  local seq = joined(t.tokens)
  if t.winner then
    local row = t.candidates[t.winner]
    local what = row.run or "<function>"
    local desc = binding_desc(row)
    local tail = t.capture and "  (captures the next key)" or ""
    return string.format("%s → %s%s  [%s]%s", seq, what, desc and ("  " .. desc) or "", t.state, tail)
  elseif t.more then
    return string.format("%s → prefix, waiting for more keys  [%s]", seq, t.state)
  else
    return string.format("%s → no binding; fallback: %s  [%s]", seq,
      t.fallback and "the state's fallback" or "none", t.state)
  end
end

-- The full trace, one candidate map per line, for the results window.
function iota.introspect.render(t)
  local lines = { string.format("%s  in state %s", joined(t.tokens), t.state) }
  for i, row in ipairs(t.candidates) do
    local parts = {}
    if not row.reached then
      parts[#parts + 1] = "—"
    else
      parts[#parts + 1] = "reached"
      if row.has_run then parts[#parts + 1] = "run" end
      if row.more then parts[#parts + 1] = "continues" end
      if row.when ~= nil then parts[#parts + 1] = "when=" .. tostring(row.when) end
      if row.winner then
        local desc = binding_desc(row)
        parts[#parts + 1] = "← winner: " .. (row.run or "<function>")
          .. (desc and (' ("' .. desc .. '")') or "")
        if row.capture then parts[#parts + 1] = "captures the next key" end
      elseif row.has_run and row.when == false then
        parts[#parts + 1] = "declined, falls through"
      elseif row.has_run and row.when == "skipped" then
        parts[#parts + 1] = "below the winner"
      elseif row.has_run then
        parts[#parts + 1] = "below the winner"
      end
    end
    lines[#lines + 1] = string.format("  %d. %-24s %s", i, row.origin, table.concat(parts, "  "))
  end
  local facts = {}
  facts[#facts + 1] = t.more and "a longer binding continues" or "no continuation"
  facts[#facts + 1] = t.capture and "captures the next key" or "not a capture"
  facts[#facts + 1] = "state fallback: " .. (t.fallback and "yes" or "none")
  lines[#lines + 1] = "  " .. table.concat(facts, "; ")
  local p = t.pending
  if p then
    local bits = {}
    if #p.tokens > 0 then bits[#bits + 1] = "tokens " .. joined(p.tokens) end
    if p.count then bits[#bits + 1] = "count " .. tostring(p.count) end
    if p.register then bits[#bits + 1] = 'register "' .. p.register end
    if p.awaiting then bits[#bits + 1] = "awaiting " .. p.awaiting end
    lines[#lines + 1] = "  pending: " .. table.concat(bits, ", ")
  else
    lines[#lines + 1] = "  pending: none"
  end
  return table.concat(lines, "\n") .. "\n"
end

-- ── The results window ───────────────────────────────────────────────

local function nothing_to_select()
  iota.message("nothing to open on this line")
end

-- Fill the shared results window, called `name`, with `lines`, caret at the
-- top.
local function show(ctx, name, lines, on_select)
  return iota.project.results_fill(ctx, lines, {
    name = name,
    on_select = on_select or nothing_to_select,
  })
end

local function report(ctx, t)
  iota.status(summary(t))
  show(ctx, "Key: " .. joined(t.tokens), { iota.introspect.render(t) })
end

-- ── describe-key ─────────────────────────────────────────────────────

-- Live capture: a state with no keymap of its own and no count/register
-- rules, `exclusive` so modes and base cannot take keys from it, and
-- `timeout = false` so a prefix waits. Every key goes to the fallback, which
-- explains the sequence so far against the *resting* state. A proper prefix
-- keeps reading, and anything else reports and returns.
local capture = {}  -- view id → { resting, tokens }

iota.hook.add("view-closed", function(ev)
  if ev and ev.view then capture[ev.view:id()] = nil end
end, { id = "introspect.view-closed" })

iota.state.define("describe-key", {
  cursor = "underline",
  exclusive = true,
  timeout = false,
  resting = function(view)
    local session = capture[view:id()]
    return session and session.resting
  end,
  fallback = function(ctx)
    local id = ctx.view:id()
    local session = capture[id]
    if not session then
      ctx.view:set_state(iota.state.__default)
      return
    end
    local tokens = session.tokens
    tokens[#tokens + 1] = ctx.key
    -- Explain in the resting state's context: `when` predicates see the
    -- real ctx (view, buffer, count) through the metatable.
    local probe = setmetatable({ state = session.resting }, { __index = ctx })
    local t = iota.keymap.explain(probe, tokens)
    if t.winner == nil and t.more then
      iota.status("describe-key: " .. joined(tokens) .. " …")
      return
    end
    capture[id] = nil
    ctx.view:set_state(session.resting)
    -- The router's live entry here is the capture state's own flush of this
    -- key, not anything the user asked about.
    t.pending = nil
    report(ctx, t)
  end,
})

local function begin_capture(ctx)
  local id = ctx.view:id()
  capture[id] = { resting = iota.state.resting(ctx.view), tokens = {} }
  ctx.view:set_state("describe-key")
  iota.status("describe-key: press a key sequence")
end

-- `describe-key [keys…]`: explain how a sequence resolves in the current
-- view. The report covers the router's candidate maps in order, each `when`
-- verdict, the winner, fallthrough, capture and the live pending state. Tokens
-- use the keymap notation (`d w`, `C-x C-s`, `<esc>`). With no arguments,
-- read the sequence live.
iota.command.define("describe-key", function(ctx)
  local tokens = ctx.args
  if tokens == nil or #tokens == 0 then
    begin_capture(ctx)
    return
  end
  report(ctx, iota.keymap.explain(ctx, tokens))
end, { desc = "Explain how a key sequence resolves, pressed live or named" })

-- ── Browsers ─────────────────────────────────────────────────────────

-- Run a row's command in the origin window's context when it is still on
-- screen (a command should act where the user was, not on the results
-- buffer), else where the results are.
local function origin_ctx(ctx, session)
  if session.origin_view and iota.window.focus_view(ctx, session.origin_view:id()) then
    return {
      client = ctx.client,
      view = session.origin_view,
      buffer = session.origin_buffer,
      state = session.origin_view:state(),
      workspace = iota.workspace.of(session.origin_buffer),
    }
  end
  return ctx
end

local function row_name(line)
  return line:match("^(%S+)")
end

local function matches(name, filter)
  return filter == nil or name:find(filter, 1, true) ~= nil
end

local function run_command_row(ctx, session, line)
  local name = row_name(line)
  if not name then return end
  iota.command.run(origin_ctx(ctx, session), name, {})
end

-- `list-commands [filter]`: every registered command with its signature
-- (`name <required> [optional]`, docs/commands.org) and description,
-- substring-filtered; an alias shows as `name — alias of <target>`. `<cr>`
-- runs the one under the caret with no arguments, and a command with
-- parameters then reads them.
iota.command.define("list-commands", function(ctx, filter)
  local lines = {}
  for _, name in ipairs(iota.command.definitions()) do
    if matches(name, filter) then
      local meta = iota.command.describe(name)
      if meta and meta.alias then
        lines[#lines + 1] = name .. " — alias of " .. meta.alias
      else
        local signature = iota.command.signature(name)
        lines[#lines + 1] = meta and meta.desc and (signature .. " — " .. meta.desc) or signature
      end
    end
  end
  if #lines == 0 then
    iota.message("no commands match " .. tostring(filter))
    return
  end
  show(ctx, "Commands", lines, run_command_row)
  iota.status(#lines .. (#lines == 1 and " command" or " commands"))
end, { desc = "Browse the command registry", params = { { "filter", optional = true } } })

-- `<cr>` on a settings row runs `set-option <name>` in the origin window.
-- `set-option`'s front door reads the value there, with the current value as
-- the default (docs/commands.org), so coercion and its messages are shared.
local function set_setting_row(ctx, session, line)
  local name = row_name(line)
  if not name or not iota.settings.describe(name) then return end
  iota.command.run(origin_ctx(ctx, session), "set-option", { name })
end

-- `list-settings [filter]`: every defined setting with its resolved value at
-- the invoking buffer, type, default and doc; `<cr>` sets one.
iota.command.define("list-settings", function(ctx, filter)
  local lines = {}
  for _, name in ipairs(iota.settings.definitions()) do
    if matches(name, filter) then
      local def = iota.settings.describe(name)
      local value = iota.settings.get(name, { buffer = ctx.buffer })
      local line = string.format("%s = %s (%s, default %s)", name, iota.settings.literal(value),
        tostring(def.type), iota.settings.literal(def.default))
      if def.doc then line = line .. " — " .. def.doc end
      lines[#lines + 1] = line
    end
  end
  if #lines == 0 then
    iota.message("no settings match " .. tostring(filter))
    return
  end
  show(ctx, "Settings", lines, set_setting_row)
  iota.status(#lines .. (#lines == 1 and " setting" or " settings"))
end, { desc = "Browse the settings registry", params = { { "filter", optional = true } } })

-- ── which-key ────────────────────────────────────────────────────────
-- The pending-prefix hint (docs/help.org): once a
-- key leaves a prefix pending, the router arms a second deadline beside the
-- ambiguity timeout and, when it fires, calls `iota.keymap.__which_key` to
-- paint the prefix's continuations on the echo-anchored panel. The router
-- does all the closing: on the next key, the ambiguity timeout or C-g. This
-- section is here rather than in keymap.lua because the settings registry
-- loads after keymap.lua.

-- `integer|boolean`: milliseconds, `0` paints at once, `false` never;
-- `true` is the default delay.
iota.settings.define{
  name = "which_key.delay", type = "integer|boolean", default = 400,
  doc = "Milliseconds a pending prefix waits before its continuations show (0 = at once, false = never)",
}

local function display_width(s)
  return utf8.len(s) or #s
end

-- The rows which-key paints for `entries` (from `iota.keymap.continuations`),
-- packed into columns. Each cell is `token  desc`, with prefixes marked `+`.
-- Following the which-key convention, the cells fill top to bottom then left
-- to right in as few columns as fit `max_height`. Each column is clipped to
-- its share of `max_width` with an ellipsis, so every continuation is on the
-- panel even when the descriptions are long. A binding that would not run now
-- (its `when` declined or raised) is left out unless the token also
-- continues. A prefix with no `desc` reads `+prefix`, and a closure with no
-- `desc` shows its token alone.
local function which_key_rows(entries, max_width, max_height)
  local cells = {}
  for _, e in ipairs(entries) do
    if e.when == true or e.more then
      local label = e.desc
      if label == nil then
        if e.run == nil then label = "prefix"
        elseif e.run ~= "<function>" then label = e.run
        else label = "" end
      end
      local spans = { { e.token, "panel.key" } }
      if label ~= "" then
        spans[#spans + 1] = { "  ", "panel.text" }
        if e.more then spans[#spans + 1] = { "+", "panel.detail" } end
        spans[#spans + 1] = { label, "panel.text" }
      end
      cells[#cells + 1] = spans
    end
  end
  if #cells == 0 then return {} end
  local gap = 2
  local columns = math.max(1, math.ceil(#cells / math.max(1, max_height)))
  local cell_width = math.max(1, (max_width + gap) // columns - gap)
  local height = math.ceil(#cells / columns)
  local rows = {}
  for i, spans in ipairs(cells) do
    local col, row = (i - 1) // height, (i - 1) % height + 1
    local out = rows[row]
    if out == nil then
      out = {}
      rows[row] = out
    end
    -- Clip from the end: the label shrinks first, then the token; a span
    -- that no longer fits at all is dropped.
    local width = 0
    for _, span in ipairs(spans) do width = width + display_width(span[1]) end
    local over = width - cell_width
    local j = #spans
    while over > 0 and j > 0 do
      local text = spans[j][1]
      local keep = display_width(text) - over - 1
      if keep > 0 then
        spans[j][1] = text:sub(1, utf8.offset(text, keep + 1) - 1) .. "…"
        over = 0
      else
        over = over - display_width(text)
        table.remove(spans, j)
        j = j - 1
      end
    end
    width = 0
    for _, span in ipairs(spans) do
      width = width + display_width(span[1])
      out[#out + 1] = span
    end
    local last_in_row = col == columns - 1 or i + height > #cells
    if not last_in_row then
      out[#out + 1] = { (" "):rep(cell_width - width + gap), "panel.text" }
    end
  end
  return rows
end

-- Paint the which-key panel for `ctx.view`'s pending input, or close it
-- when there is nothing to show. Called by the router when its which-key
-- deadline fires (and at once under `which_key.delay = 0`), with the
-- context the timeout dispatch would build. Returns whether a panel shows.
function iota.keymap.__which_key(ctx)
  local view = ctx.view
  local p = iota.keymap.pending(view)
  local rows
  if p == nil then
    rows = nil
  elseif p.awaiting == "register" then
    rows = { { { "awaiting register", "panel.detail" } } }
  elseif p.awaiting == "arg" then
    rows = { { { "awaiting argument", "panel.detail" } } }
  elseif #p.tokens > 0 then
    local scope = { buffer = ctx.buffer }
    rows = which_key_rows(iota.keymap.continuations(ctx, p.tokens),
      iota.settings.get("panel.max_width", scope),
      iota.settings.get("panel.max_height", scope))
  end
  if rows == nil or #rows == 0 then
    iota.panel.close(view, "which-key")
    return false
  end
  return iota.panel.show(view, { producer = "which-key", anchor = "echo", rows = rows })
end
