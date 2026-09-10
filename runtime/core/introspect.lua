-- iota standard library (core): explainable keys and registry browsers
-- (docs/keybinding_packages.org §3, the Phase 10 opener).
--
-- Neutral tools over data every package already has: `describe-key` renders
-- the explain walk (`iota.keymap.explain`) for a key sequence — given as
-- arguments, or read live through a capture state — and the two browsers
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

-- Fill the shared results window with `lines`, caret at the top.
local function show(ctx, lines, on_select)
  local session = iota.project.results_session(ctx, { on_select = on_select or nothing_to_select })
  local buf = session.buffer
  buf:sync()
  buf:insert(0, table.concat(lines, "\n") .. "\n")
  session.view:set_selections({ { anchor = 0, head = 0 } })
  return session
end

local function report(ctx, t)
  iota.status(summary(t))
  show(ctx, { iota.introspect.render(t) })
end

-- ── describe-key ─────────────────────────────────────────────────────

-- Live capture: a state with no keymap of its own and no count/register
-- rules, `exclusive` so modes and base cannot claim keys out from under
-- it, `timeout = false` so a prefix waits. Every key lands in the fallback,
-- which explains the sequence so far against the *resting* state; a proper
-- prefix keeps reading, anything else reports and returns.
local capture = {}  -- view id → { resting, tokens }

iota.hook.add("view-closed", function(ev)
  if ev and ev.view then capture[ev.view:id()] = nil end
end, { id = "introspect.view-closed" })

iota.state.define("describe-key", {
  cursor = "underline",
  exclusive = true,
  timeout = false,
  fallback = function(ctx)
    local id = ctx.view:id()
    local session = capture[id]
    if not session then
      ctx.view:set_state(iota.state.__defs.normal and "normal" or "insert")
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
  capture[id] = { resting = ctx.view:state(), tokens = {} }
  ctx.view:set_state("describe-key")
  iota.status("describe-key: press a key sequence")
end

-- `describe-key [keys…]`: explain how a sequence resolves in the current
-- view — the router's candidate maps in order, each `when` verdict, the
-- winner, fallthrough, capture and the live pending state. Tokens use the
-- keymap notation (`d w`, `C-x C-s`, `<esc>`). With no arguments, read the
-- sequence live.
iota.command.define("describe-key", function(ctx)
  local tokens = ctx.args
  if tokens == nil or #tokens == 0 then
    begin_capture(ctx)
    return
  end
  report(ctx, iota.keymap.explain(ctx, tokens))
end, { desc = "Explain how a key sequence resolves: describe-key [keys]" })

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

-- `list-commands [filter]`: every registered command with its description,
-- substring-filtered; `<cr>` runs the one under the caret with no arguments.
iota.command.define("list-commands", function(ctx)
  local filter = ctx.args and ctx.args[1]
  local lines = {}
  for _, name in ipairs(iota.command.definitions()) do
    if matches(name, filter) then
      local meta = iota.command.describe(name)
      lines[#lines + 1] = meta and meta.desc and (name .. " — " .. meta.desc) or name
    end
  end
  if #lines == 0 then
    iota.message("no commands match " .. tostring(filter))
    return
  end
  show(ctx, lines, run_command_row)
  iota.status(#lines .. (#lines == 1 and " command" or " commands"))
end, { desc = "Browse the command registry: list-commands [filter]" })

-- `<cr>` on a settings row prompts for a new value and sets it buffer-local
-- through `set-option`, so coercion and its messages are shared.
local function set_setting_row(ctx, session, line)
  local name = row_name(line)
  if not name or not iota.settings.describe(name) then return end
  local target = origin_ctx(ctx, session)
  local current = iota.settings.get(name, { buffer = target.buffer })
  local answer = iota.prompt("Set " .. name .. " (buffer): ", tostring(current))
  if answer == nil then
    iota.message("list-settings: cancelled")
    return
  end
  iota.command.run(target, "set-option", { name, answer })
end

-- `list-settings [filter]`: every defined setting with its resolved value at
-- the invoking buffer, type, default and doc; `<cr>` sets one.
iota.command.define("list-settings", function(ctx)
  local filter = ctx.args and ctx.args[1]
  local lines = {}
  for _, name in ipairs(iota.settings.definitions()) do
    if matches(name, filter) then
      local def = iota.settings.describe(name)
      local value = iota.settings.get(name, { buffer = ctx.buffer })
      local line = string.format("%s = %s (%s, default %s)", name, tostring(value),
        tostring(def.type), tostring(def.default))
      if def.doc then line = line .. " — " .. def.doc end
      lines[#lines + 1] = line
    end
  end
  if #lines == 0 then
    iota.message("no settings match " .. tostring(filter))
    return
  end
  show(ctx, lines, set_setting_row)
  iota.status(#lines .. (#lines == 1 and " setting" or " settings"))
end, { desc = "Browse the settings registry: list-settings [filter]" })
