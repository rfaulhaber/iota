-- iota standard library (core): the command-line entry state (§9.7).
--
-- A minimal, paradigm-neutral line-entry mechanism, in the same neutral slot as
-- the `insert` state: keystrokes accumulate a Lua string echoed to the status
-- line, submitted as a command against the `iota.command` registry. The prompt
-- prefix, the `:` binding, and the ex-command vocabulary are all package policy
-- (runtime/vim) — emacs would bind `M-x` to the same `iota.commandline.enter`
-- with its own parse. Line editing is append/backspace only (v1): no in-line
-- cursor. History rides the shared `iota.history` ring (docs/search.org §10)
-- on <up>/<down>.
--
-- Completion site two (docs/completion.org CP-10, CS-4): <tab> completes the
-- in-progress line through the same framework as buffers — the command
-- source serves the first token, the path source the rest. The engine
-- session anchors to the echo area; every line change here pushes the new
-- trailing token in (`__update_query`), since commandline keystrokes
-- already run Lua.

iota.commandline = iota.commandline or {}

-- Per-view entry state, keyed by view id: the line built so far, the prompt
-- prefix, and the state to return to on submit/cancel.
local sessions = {}

-- A destroyed view takes its entry with it. Submit and cancel are the
-- ordinary exits, but a client that disconnects mid-entry — or a window
-- that closes under one — leaves neither, and the id is never reused.
iota.hook.add("view-closed", function(ev)
  if ev and ev.view then sessions[ev.view:id()] = nil end
end, { id = "commandline.view-closed" })

local function echo(session)
  iota.status(session.prefix .. session.line)
end

-- The completion prefix: the line's trailing run up to whitespace or `/`,
-- so the command source filters on the whole first token ("lsp-st" keeps
-- its dash) and the path source on the basename being typed.
local function completion_prefix(line)
  return line:match("[^%s/]*$") or ""
end

-- Push a line change into the open completion session, or dismiss it when
-- the trailing token vanished (a space or `/` typed, the token deleted) —
-- the commandline half of the CP-3 liveness rules.
local function sync_completion(view)
  if not (iota.completion and iota.completion.active and iota.completion.active(view)) then
    return
  end
  local session = sessions[view:id()]
  local prefix = session and completion_prefix(session.line) or ""
  if prefix == "" then
    iota.completion.dismiss(view)
  else
    iota.completion.__update_query(view, prefix)
  end
end

local function dismiss_completion(view)
  if iota.completion and iota.completion.active and iota.completion.active(view) then
    iota.completion.dismiss(view)
  end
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
  sync_completion(ctx.view)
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

-- The neutral parse: the first whitespace-delimited token is the command
-- name, the rest are its args. A package may install its own through
-- `enter`'s `opts.parse` (vim's ex grammar: ranges, `:s/…/…/`, `:3`).
local function default_parse(line)
  local args = {}
  for token in line:gmatch("%S+") do
    args[#args + 1] = token
  end
  local name = table.remove(args, 1)
  return name, args
end

-- Submit the line through the session's parse. Clear the echo and return to
-- the resting state *before* dispatching, so the command runs in its resting
-- context and owns the status line thereafter. An empty line just cancels.
local function submit(ctx)
  dismiss_completion(ctx.view)
  local session = sessions[ctx.view:id()]
  local line = session and session.line or ""
  local parse = session and session.parse or default_parse
  local name, args = parse(line)
  if name then iota.history.ring("command"):push(line) end
  leave(ctx)
  iota.status("")
  if name then iota.command.run(ctx, name, args or {}) end
end

local function cancel(ctx)
  dismiss_completion(ctx.view)
  leave(ctx)
  iota.status("")
end

-- <bs> drops the last grapheme cluster (docs/text-units.org TU-5); on an
-- already-empty line it cancels (vim).
local function backspace(ctx)
  local session = sessions[ctx.view:id()]
  if not session then return end
  if #session.line == 0 then
    cancel(ctx)
    return
  end
  session.line = iota.text.drop_last(session.line)
  echo(session)
  sync_completion(ctx.view)
end

-- <up>/<down> walk the command history; stepping past the newest entry
-- restores the line the user had been typing (the search state's rule).
-- The line is replaced wholesale, so an open completion session dismisses.
local function history_prev(ctx)
  local session = sessions[ctx.view:id()]
  if not session then return end
  local entry = iota.history.ring("command"):prev()
  if not entry then return end
  dismiss_completion(ctx.view)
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
      dismiss_completion(ctx.view)
      session.line, session.draft = session.draft, nil
      echo(session)
    end
    return
  end
  dismiss_completion(ctx.view)
  session.line = entry
  echo(session)
end

-- Open (or cycle) the completion session for the in-progress line — the
-- <tab> body and the routed target of `iota.completion.trigger` in the
-- command-line state (CP-10). The ctx hands the framework the line, its
-- trailing token, and the accept-time line surgery.
function iota.commandline.complete(view, opts)
  if iota.completion == nil or iota.completion.__trigger_site == nil then return false end
  if iota.completion.active(view) then
    iota.completion.select(view, 1)
    return true
  end
  local session = sessions[view:id()]
  if not session then return false end
  local ctx = {
    site = "commandline",
    text = session.line,
    prefix = completion_prefix(session.line),
    view = view,
    buffer = view:buffer(),
    replace = function(info)
      local live = sessions[view:id()]
      if not live then return end
      live.line = live.line:sub(1, #live.line - #info.prefix) .. info.text
      echo(live)
    end,
  }
  return iota.completion.__trigger_site(view, ctx, opts)
end

-- The in-progress line, or nil when `view` is not in command-line entry —
-- for completion routing and package-level previews.
function iota.commandline.line(view)
  local session = sessions[view:id()]
  return session and session.line or nil
end

-- Accept the selected completion row, else fall back to the key's plain
-- meaning. The state's own keymap outranks the completion layer's, so the
-- CP-6 accept-only-when-selected convention is re-made here: <cr> submits
-- the line unless a row was explicitly chosen.
local function submit_or_accept(ctx)
  if iota.completion and iota.completion.selected and iota.completion.selected(ctx.view) then
    iota.completion.accept(ctx.view)
    return
  end
  submit(ctx)
end

-- <esc>/C-g close the popup first, the command line second (the CP-3
-- first-C-g-dismisses layering, state-side).
local function cancel_or_dismiss(ctx)
  if iota.completion and iota.completion.active and iota.completion.active(ctx.view) then
    iota.completion.dismiss(ctx.view)
    return
  end
  cancel(ctx)
end

-- No count/register rules: every key is literal line text. `cursor = "bar"`
-- signals text entry. Enter tokenizes as `<cr>` (§3); `<enter>` is a friendly
-- alias for configs that write it. C-n/C-p are deliberately unbound here:
-- they fall through to the completion layer's cycle bindings, and with no
-- session open, to base's trigger-or-cycle — which routes back to
-- `iota.commandline.complete` via the state check in `completion.trigger`.
iota.state.define("command-line", {
  cursor = "bar",
  fallback = accept,
  commit = accept,
  keymaps = {
    ["<cr>"]    = { run = function(ctx) submit_or_accept(ctx) end,
      desc = "Run the command line, or accept the selected completion" },
    ["<enter>"] = { run = function(ctx) submit_or_accept(ctx) end,
      desc = "Run the command line, or accept the selected completion" },
    ["<tab>"]   = { run = function(ctx) iota.commandline.complete(ctx.view) end,
      desc = "Complete the command line" },
    ["<esc>"]   = { run = function(ctx) cancel_or_dismiss(ctx) end,
      desc = "Dismiss the completion, or cancel the command line" },
    -- The C-g convention (§9, CG1-8): in a text-entry state it means the
    -- state's own local cancel, exactly like <esc> — not the global sweep.
    ["C-g"]     = { run = function(ctx) cancel_or_dismiss(ctx) end,
      desc = "Dismiss the completion, or cancel the command line" },
    ["<bs>"]    = { run = function(ctx) backspace(ctx) end,
      desc = "Delete the character before the cursor" },
    ["<up>"]    = { run = function(ctx) history_prev(ctx) end, desc = "Recall the previous command line" },
    ["<down>"]  = { run = function(ctx) history_next(ctx) end, desc = "Recall the next command line" },
  },
})

-- Begin command-line entry with a prompt `prefix` (default ":"), recording the
-- current resting state so submit/cancel can return there, and echoing the
-- prefix. `opts.parse(line) -> name, args` replaces the neutral
-- whitespace split for this entry (a package's own command grammar).
function iota.commandline.enter(ctx, prefix, opts)
  local id = ctx.view:id()
  sessions[id] = {
    line = "",
    prefix = prefix or ":",
    resting = ctx.view:state(),
    parse = opts and opts.parse or nil,
  }
  iota.history.ring("command"):reset()
  ctx.view:set_state("command-line")
  echo(sessions[id])
end
