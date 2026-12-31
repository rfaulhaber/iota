-- iota standard library (core): the command-line entry state
-- (docs/keymap-state-mode.org).
--
-- A minimal, paradigm-neutral line-entry mechanism, in the same neutral slot as
-- the `insert` state: keystrokes accumulate a Lua string echoed to the status
-- line, submitted as a command against the `iota.command` registry. The prompt
-- prefix, the `:` binding, and the ex-command vocabulary are all package policy
-- (runtime/vim). The emacs package binds `M-x` to the same
-- `iota.commandline.enter`, with the neutral parse. Line editing is
-- append/backspace only: no in-line cursor. <up>/<down> recall history from
-- the shared `iota.history` ring (docs/search.org).
--
-- The command line is the second completion site (docs/completion.org): <tab>
-- completes the in-progress line through the same framework as buffers. The
-- command source serves the first token, the path and buffer-name sources what
-- follows it. The engine session anchors to the echo area. Every line change
-- here pushes the new trailing token in (`__update_query`), since commandline
-- keystrokes already run Lua.

iota.commandline = iota.commandline or {}

-- Per-view entry state, keyed by view id: the line built so far, the prompt
-- prefix, and the state to return to on submit/cancel.
local sessions = {}

-- Drop a destroyed view's entry. Submit and cancel are the ordinary exits,
-- but a client that disconnects mid-entry, or a window that closes under one,
-- goes through neither, and the id is never reused.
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

-- The parameter a read session is prompting for, or nil on the invocation
-- line.
local function current_param(session)
  local read = session and session.read
  return read and read.pending[read.at].param or nil
end

-- The file name being typed, spaces included, or nil: the answer to a prompt
-- for a path, or what follows a command that takes one.
local function path_for(session)
  local param = current_param(session)
  if param then return param.type == "path" and session.line or nil end
  local name, rest = session.line:match("^%s*(%S+)%s+(.*)$")
  return name and iota.command.__takes_path(name) and rest or nil
end

local path_segment = package.config:sub(1, 1) == "\\" and "[^/\\]*$" or "[^/]*$"

-- A read's prompted value is the whole line (docs/commands.org), so
-- its completion prefix is the whole line too — except for a path, where
-- the trailing segment after the last separator is what completes.
-- A buffer's name on the invocation line is what follows the command, spaces
-- and separators included.
local function prefix_for(session)
  local path = path_for(session)
  if path then return path:match(path_segment) end
  if current_param(session) then return session.line end
  local name, rest = session.line:match("^%s*(%S+)%s+(.*)$")
  if name and iota.command.__takes_buffer(name) then return rest end
  return completion_prefix(session.line)
end

-- The history ring a session walks: the `command` ring on the invocation
-- line. In a read, the ring is per parameter type, or the parameter's own
-- `history`, so every file prompt shares one ring, as Emacs's does.
local function ring_for(session)
  local param = current_param(session)
  if param then return iota.history.ring(param.history or param.type or "string") end
  return iota.history.ring("command")
end

-- Push a line change into the open completion session, or dismiss it when
-- the trailing token vanished (a space or `/` typed, the token deleted).
-- This is the command line's half of the rules for when a session closes.
local function sync_completion(view)
  if not (iota.completion and iota.completion.active and iota.completion.active(view)) then
    return
  end
  local session = sessions[view:id()]
  local prefix = session and prefix_for(session) or ""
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
-- `normal` wins when it exists (the common modal case); otherwise the
-- state active at entry, so a modeless package returns where it started.
local function leave(ctx)
  local id = ctx.view:id()
  local session = sessions[id]
  sessions[id] = nil
  local resting = iota.state.__defs.normal and "normal" or (session and session.resting)
  ctx.view:set_state(resting or iota.state.__default)
end

-- The neutral parse: the first whitespace-delimited token is the command
-- name, the rest are its args (`iota.command.split_args`). A package may install its own through
-- `enter`'s `opts.parse` (vim's ex grammar: ranges, `:s/…/…/`, `:3`).
local function default_parse(line)
  local name, rest = line:match("^%s*(%S+)(.*)$")
  if name == nil then return nil end
  return name, iota.command.split_args(name, rest)
end

-- Submit the line through the session's parse. Clear the echo and return to
-- the resting state *before* dispatching, so the command runs in its resting
-- context and has the status line to itself. An empty line just cancels.
local function submit_invocation(ctx, session)
  local line = session and session.line or ""
  local parse = session and session.parse or default_parse
  local name, args = parse(line)
  if name then iota.history.ring("command"):push(line) end
  leave(ctx)
  iota.status("")
  if name then iota.command.run(ctx, name, args or {}) end
end

-- ── The parameter reader (docs/commands.org) ─────────────────────────
--
-- A command whose declared parameters were not all given arrives here from
-- its front door (`iota.commandline.__read` below) with the pending ones. It is
-- the same state with a queue of prompts. The first missing parameter's prompt
-- shows, and a non-final submit swaps the prompt without leaving the state.
-- The final submit leaves and calls the body inside this keystroke's
-- coroutine, so there is no gap for a key to land in the resting state and a
-- macro replays its answers exactly. <esc>, C-g and <bs> on an empty
-- line cancel the whole invocation silently, through the ordinary
-- paths.

local function cancel_read(ctx, message)
  dismiss_completion(ctx.view)
  leave(ctx)
  iota.status("")
  iota.message(message)
end

-- The prompt prefix for a parameter: its `prompt` (default `name: `), with
-- a default shown as `(default X)` before the colon.
local function prompt_prefix(param, default)
  local prefix = param.prompt or (param[1] .. ": ")
  if default == nil then return prefix end
  local head, tail = prefix:match("^(.-)(:%s*)$")
  if head then return head .. " (default " .. default .. ")" .. tail end
  return prefix .. "(default " .. default .. ") "
end

-- Show the current pending parameter's prompt: compute its default, reset
-- its ring, echo. A default callback that raises cancels the invocation.
local function show_prompt(ctx, session)
  local read = session.read
  local entry = read.pending[read.at]
  local sofar = iota.command.__sofar(read, entry.index)
  local default, err, value = iota.command.__default(entry.param, read.ctx, sofar)
  if err then
    cancel_read(ctx, read.command .. ": " .. err)
    return
  end
  read.default, read.default_value = default, value
  session.prefix = prompt_prefix(entry.param, default)
  session.line = ""
  session.draft = nil
  ring_for(session):reset()
  if entry.message then
    iota.message(entry.message)
    entry.message = nil
  end
  echo(session)
end

-- A read's submit: the line, or the default on an empty line, coerced. A
-- failure re-prompts with the message, the line cleared. Success
-- records the value and either shows the next prompt (no `set_state`, no
-- hook, no gap) or finishes through the registry's continuation.
local function submit_read(ctx, session)
  local read = session.read
  local entry = read.pending[read.at]
  local raw = session.line
  local value, err
  if raw == "" and read.default ~= nil then raw, value = read.default, read.default_value end
  if value == nil then
    local sofar = iota.command.__sofar(read, entry.index)
    value, err = iota.command.__coerce(entry.param, raw, read.ctx, sofar)
  end
  if err then
    iota.message(err)
    session.line = ""
    echo(session)
    return
  end
  ring_for(session):push(session.line)
  read.values[entry.index] = value
  read.given[entry.index] = raw
  read.at = read.at + 1
  if read.at <= #read.pending then
    show_prompt(ctx, session)
    return
  end
  leave(ctx)
  iota.status("")
  iota.command.__finish(read)
end

-- Submit the line: a read answers its current prompt; the invocation line
-- parses through the session's parse. Either way the echo is cleared and
-- the resting state restored *before* the body runs, so the command runs
-- in its resting context and has the status line to itself. An empty
-- invocation line just cancels.
local function submit(ctx)
  dismiss_completion(ctx.view)
  local session = sessions[ctx.view:id()]
  if session and session.read then
    submit_read(ctx, session)
  else
    submit_invocation(ctx, session)
  end
end

local function cancel(ctx)
  dismiss_completion(ctx.view)
  leave(ctx)
  iota.status("")
end

-- <bs> drops the last grapheme cluster (docs/text-units.org); on an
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
  local entry = ring_for(session):prev()
  if not entry then return end
  dismiss_completion(ctx.view)
  if session.draft == nil then session.draft = session.line end
  session.line = entry
  echo(session)
end

local function history_next(ctx)
  local session = sessions[ctx.view:id()]
  if not session then return end
  local entry = ring_for(session):next()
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

-- Open (or cycle) the completion session for the in-progress line. This is
-- the <tab> body and the routed target of `iota.completion.trigger` in the
-- command-line state. The ctx gives the framework the line, its
-- trailing token, and the function that edits the line on accept.
function iota.commandline.complete(view, opts)
  if iota.completion == nil or iota.completion.__trigger_site == nil then return false end
  if iota.completion.active(view) then
    iota.completion.select(view, 1)
    return true
  end
  local session = sessions[view:id()]
  if not session then return false end
  -- In a read, `param` marks the prompt for the sources: the three
  -- invocation-line sources offer nothing and the argument source serves the
  -- parameter's candidates.
  local param = current_param(session)
  local ctx = {
    site = "commandline",
    text = session.line,
    prefix = prefix_for(session),
    path = path_for(session),
    view = view,
    buffer = view:buffer(),
    param = param and {
      type = param.type or "string",
      choices = param.choices,
      complete = param.complete,
      sofar = iota.command.__sofar(session.read, session.read.pending[session.read.at].index),
      ctx = session.read.ctx,
    } or nil,
    replace = function(info)
      local live = sessions[view:id()]
      if not live then return end
      live.line = live.line:sub(1, #live.line - #info.prefix) .. info.text
      echo(live)
    end,
  }
  return iota.completion.__trigger_site(view, ctx, opts)
end

-- The in-progress line, or nil when `view` is not in command-line entry, for
-- completion routing and package-level previews.
function iota.commandline.line(view)
  local session = sessions[view:id()]
  return session and session.line or nil
end

-- Accept the selected completion row, else fall back to the key's plain
-- meaning. The state's own keymap outranks the completion layer's, so that
-- layer's accept-only-when-selected convention is repeated here: <cr> submits
-- the line unless a row was explicitly chosen.
local function submit_or_accept(ctx)
  if iota.completion and iota.completion.selected and iota.completion.selected(ctx.view) then
    iota.completion.accept(ctx.view)
    return
  end
  submit(ctx)
end

-- <esc>/C-g close the popup first and the command line second. This is the
-- state's side of the rule that the first C-g dismisses the popup.
local function cancel_or_dismiss(ctx)
  if iota.completion and iota.completion.active and iota.completion.active(ctx.view) then
    iota.completion.dismiss(ctx.view)
    return
  end
  cancel(ctx)
end

-- No count/register rules: every key is literal line text. `cursor = "bar"`
-- signals text entry. Enter tokenizes as `<cr>`. The state is
-- `exclusive` because the modes' and base's keys edit and move in the
-- document, and a <del> meant for the prompt must not reach the document.
-- C-n/C-p cycle the completion, or open it, which routes back to
-- `iota.commandline.complete` via the state check in `completion.trigger`.
iota.state.define("command-line", {
  cursor = "bar",
  exclusive = true,
  resting = function(view)
    local session = sessions[view:id()]
    return session and session.resting
  end,
  fallback = accept,
  commit = accept,
  -- State hooks fire after the command that switched state, so a
  -- resting state whose `on_exit` clears the status (vim's visual states)
  -- would wipe the echo `enter` made: show the line again from here, after
  -- that exit has run.
  on_enter = function(ctx)
    local session = sessions[ctx.view:id()]
    if session then echo(session) end
  end,
  keymaps = {
    ["<cr>"]    = { run = function(ctx) submit_or_accept(ctx) end,
      desc = "Run the command line, or accept the selected completion" },
    ["<tab>"]   = { run = function(ctx) iota.commandline.complete(ctx.view) end,
      desc = "Complete the command line" },
    ["<esc>"]   = { run = function(ctx) cancel_or_dismiss(ctx) end,
      desc = "Dismiss the completion, or cancel the command line" },
    -- The C-g convention (docs/async-loop.org): in a text-entry state it
    -- means the state's own local cancel, exactly like <esc>, not the global
    -- sweep.
    ["C-g"]     = { run = function(ctx) cancel_or_dismiss(ctx) end,
      desc = "Dismiss the completion, or cancel the command line" },
    ["<bs>"]    = { run = function(ctx) backspace(ctx) end,
      desc = "Delete the character before the cursor" },
    ["C-n"]     = { run = "completion-next" },
    ["C-p"]     = { run = "completion-prev" },
    ["<up>"]    = { run = function(ctx) history_prev(ctx) end, desc = "Recall the previous command line" },
    ["<down>"]  = { run = function(ctx) history_next(ctx) end, desc = "Recall the next command line" },
  },
})

-- Begin command-line entry with a prompt `prefix` (default ":"), recording the
-- current resting state so submit/cancel can return there, and echoing the
-- prefix. `opts.parse(line) -> name, args` replaces the neutral
-- whitespace split for this entry (a package's own command grammar);
-- `opts.line` is text the line opens with, as if the user had typed it
-- (vim's `:'<,'>` from a visual state).
function iota.commandline.enter(ctx, prefix, opts)
  local id = ctx.view:id()
  sessions[id] = {
    line = opts and opts.line or "",
    prefix = prefix or ":",
    resting = iota.state.resting(ctx.view),
    parse = opts and opts.parse or nil,
  }
  iota.history.ring("command"):reset()
  ctx.view:set_state("command-line")
  echo(sessions[id])
end

-- The neutral command for entering the command line (docs/help.org). A
-- package with no command line of its own binds its `M-x` to it, and it is one
-- of the commands `help` looks up to say how the command line is reached. The
-- prompt is emacs's, and the parse is the whitespace split above.
iota.command.define("command-line", function(ctx)
  iota.commandline.enter(ctx, "M-x ")
end, { desc = "Run a command by name" })

-- Begin reading a command's missing parameters (docs/commands.org),
-- reached only through a front door: `invocation` is `{ command, params,
-- pending, values, given }`, the pending entries `{ index, param,
-- message? }` in parameter order. An invocation from the command line has
-- already left it; one that finds a prompt open (a command that was parked
-- while the user opened it) takes that prompt's place.
function iota.commandline.__read(ctx, invocation)
  local id = ctx.view:id()
  local session = {
    line = "",
    prefix = "",
    resting = iota.state.resting(ctx.view),
    read = {
      command = invocation.command,
      params = invocation.params,
      pending = invocation.pending,
      values = invocation.values,
      given = invocation.given,
      at = 1,
      ctx = ctx,
    },
  }
  sessions[id] = session
  ctx.view:set_state("command-line")
  show_prompt(ctx, session)
end
