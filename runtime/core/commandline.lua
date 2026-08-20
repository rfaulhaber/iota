-- iota standard library (core): the command-line entry state (§9.7).
--
-- A minimal, paradigm-neutral line-entry mechanism, in the same neutral slot as
-- the `insert` state: keystrokes accumulate a Lua string echoed to the status
-- line, submitted as a command against the `iota.command` registry. The prompt
-- prefix, the `:` binding, and the ex-command vocabulary are all package policy
-- (runtime/vim) — emacs would bind `M-x` to the same `iota.commandline.enter`
-- with its own parse. Line editing is append/backspace only (v1): no in-line
-- cursor or completion. History rides the shared `iota.history` ring
-- (docs/search.org §10) on <up>/<down>.

iota.commandline = iota.commandline or {}

-- Per-view entry state, keyed by view id: the line built so far, the prompt
-- prefix, and the state to return to on submit/cancel.
local sessions = {}

local function echo(session)
  iota.status(session.prefix .. session.line)
end

-- Drop one trailing UTF-8 scalar (the trailing-scalar-drop trick vim's insert
-- record uses), so <bs> never splits a multibyte character.
local function drop_last_char(s)
  local i = #s
  while i > 1 do
    local b = s:byte(i)
    if b >= 0x80 and b < 0xC0 then i = i - 1 else break end
  end
  return s:sub(1, i - 1)
end

-- Append committed/typed text to the open line and re-echo. Shared by the
-- state's `fallback` (per-key printables) and its `commit` handler (pasted or
-- committed batches routed here by iota.keymap.commit_text).
local function accept(ctx)
  local session = sessions[ctx.view:id()]
  if not session then return end
  if ctx.text and #ctx.text > 0 then
    session.line = session.line .. ctx.text
  end
  echo(session)
end

-- Leave the command line: clear the session and return to the resting state.
-- `normal` wins when it exists (the common modal case, §9.7); otherwise the
-- state active at entry, so a modeless package returns where it started.
local function leave(ctx)
  local id = ctx.view:id()
  local session = sessions[id]
  sessions[id] = nil
  local resting = iota.state.__defs.normal and "normal" or (session and session.resting)
  ctx.view:set_state(resting or "normal")
end

-- Submit the line: first whitespace-delimited token is the command name, the
-- rest are its args. Clear the echo and return to the resting state *before*
-- dispatching, so the command runs in its resting context and owns the status
-- line thereafter. An empty line just cancels.
local function submit(ctx)
  local session = sessions[ctx.view:id()]
  local line = session and session.line or ""
  local args = {}
  for token in line:gmatch("%S+") do
    args[#args + 1] = token
  end
  local name = table.remove(args, 1)
  if name then iota.history.ring("command"):push(line) end
  leave(ctx)
  iota.status("")
  if name then iota.command.run(ctx, name, args) end
end

local function cancel(ctx)
  leave(ctx)
  iota.status("")
end

-- <bs> drops the last scalar; on an already-empty line it cancels (vim).
local function backspace(ctx)
  local session = sessions[ctx.view:id()]
  if not session then return end
  if #session.line == 0 then
    cancel(ctx)
    return
  end
  session.line = drop_last_char(session.line)
  echo(session)
end

-- <up>/<down> walk the command history; stepping past the newest entry
-- restores the line the user had been typing (the search state's rule).
local function history_prev(ctx)
  local session = sessions[ctx.view:id()]
  if not session then return end
  local entry = iota.history.ring("command"):prev()
  if not entry then return end
  if session.draft == nil then session.draft = session.line end
  session.line = entry
  echo(session)
end

local function history_next(ctx)
  local session = sessions[ctx.view:id()]
  if not session then return end
  local entry = iota.history.ring("command"):next()
  if entry == nil then
    if session.draft ~= nil then
      session.line, session.draft = session.draft, nil
      echo(session)
    end
    return
  end
  session.line = entry
  echo(session)
end

-- No count/register rules: every key is literal line text. `cursor = "bar"`
-- signals text entry. Enter tokenizes as `<cr>` (§3); `<enter>` is a friendly
-- alias for configs that write it.
iota.state.define("command-line", {
  cursor = "bar",
  fallback = accept,
  commit = accept,
  keymaps = {
    ["<cr>"]    = { run = function(ctx) submit(ctx) end },
    ["<enter>"] = { run = function(ctx) submit(ctx) end },
    ["<esc>"]   = { run = function(ctx) cancel(ctx) end },
    -- The C-g convention (§9, CG1-8): in a text-entry state it means the
    -- state's own local cancel, exactly like <esc> — not the global sweep.
    ["C-g"]     = { run = function(ctx) cancel(ctx) end },
    ["<bs>"]    = { run = function(ctx) backspace(ctx) end },
    ["<up>"]    = { run = function(ctx) history_prev(ctx) end },
    ["<down>"]  = { run = function(ctx) history_next(ctx) end },
  },
})

-- Begin command-line entry with a prompt `prefix` (default ":"), recording the
-- current resting state so submit/cancel can return there, and echoing the
-- prefix.
function iota.commandline.enter(ctx, prefix)
  local id = ctx.view:id()
  sessions[id] = { line = "", prefix = prefix or ":", resting = ctx.view:state() }
  iota.history.ring("command"):reset()
  ctx.view:set_state("command-line")
  echo(sessions[id])
end
