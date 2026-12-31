-- iota standard library (core): the command registry and async shims.
--
-- This is a *tool*, loaded by every iota regardless of keybinding paradigm
-- (Dispatcher::install). Commands are plain functions; `iota.async.*` are pure
-- shims that yield an effect table the Rust dispatcher interprets (D7).

iota.command = iota.command or {}
iota.command.__defs = iota.command.__defs or {}
-- Descriptions are kept beside the registry, never inside it: `__defs` stays a
-- flat name → function table because its consumers call the stored value
-- directly: `iota.command.run` below, the trie walk's string-run lookup, vim's
-- ex aliases, and the Rust `command_def`/`command_function` lookups
-- (docs/keybinding_packages.org).
-- name → { desc, params, source, alias }: `source` is the chunk that defined
-- the command (`iota.__loading`, which each loader sets to the runtime file,
-- the package name or the config path while it runs the chunk;
-- docs/help.org), and `alias` names the target of an alias.
iota.command.__meta = iota.command.__meta or {}
-- The raw bodies of commands that declare `params` (docs/commands.org):
-- for those, `__defs` holds the interactive front door below, and the body
-- is looked up here at call time, so a command redefined during a read runs
-- its new body.
iota.command.__bodies = iota.command.__bodies or {}

-- ── Parameters (docs/commands.org) ────────────────────────────────────
--
-- A command may declare what it takes as data: `params` is an array, and
-- position i of it is argument i of the body after `ctx`. Each entry is
-- `{ name, type?, choices?, prompt?, optional?, default?, complete?,
-- validate?, history? }`. The registry handles missing arguments:
-- what a caller passed on `ctx.args` is coerced against the declaration,
-- and whatever is missing or invalid is read in the command-line state,
-- one entry with N prompts, before the body runs.

local PARAM_TYPES = {
  string = true, number = true, path = true, buffer = true,
  command = true, setting = true, choice = true,
}

local function check_params(name, params)
  assert(type(params) == "table", name .. ": params must be a list")
  for i, p in ipairs(params) do
    local where = name .. ": params[" .. i .. "]"
    assert(type(p) == "table" and type(p[1]) == "string", where .. " must name its parameter")
    local t = p.type or "string"
    assert(PARAM_TYPES[t], where .. ": unknown type " .. tostring(p.type))
    assert(t ~= "choice" or type(p.choices) == "table", where .. ": a choice needs choices")
    assert(p.prompt == nil or type(p.prompt) == "string", where .. ": prompt must be a string")
    assert(p.optional == nil or type(p.optional) == "boolean" or type(p.optional) == "function",
      where .. ": optional must be a boolean or a predicate")
    assert(p.default == nil or type(p.default) == "string" or type(p.default) == "function",
      where .. ": default must be a string or a function")
    assert(p.complete == nil or type(p.complete) == "function", where .. ": complete must be a function")
    assert(p.validate == nil or type(p.validate) == "function", where .. ": validate must be a function")
    assert(p.history == nil or type(p.history) == "string", where .. ": history must be a string")
  end
end

-- Coerce `raw` (a string from a prompt or the invocation line, or a value a
-- Lua caller passed) for `param`, or the parameter's own `validate`. Returns
-- the value, or nil plus the message to re-prompt with. Types validate only
-- what a registry can decide; an empty answer is a value only for `string`.
function iota.command.__coerce(param, raw, ctx, sofar)
  if param.validate then
    local ok, value, message = pcall(param.validate, raw, ctx, sofar)
    if not ok then return nil, tostring(value) end
    if value == nil then return nil, message or ("invalid " .. param[1]) end
    return value
  end
  local t = param.type or "string"
  if t == "string" then return raw end
  if raw == "" or raw == nil then return nil, param[1] .. " is required" end
  if t == "number" then
    local n = type(raw) == "number" and raw or tonumber(raw)
    if n == nil then return nil, "not a number: " .. tostring(raw) end
    return n
  elseif t == "command" then
    if iota.command.__defs[raw] == nil then return nil, "unknown command: " .. tostring(raw) end
    return raw
  elseif t == "setting" then
    if not (iota.settings and iota.settings.__defs[raw]) then
      return nil, "unknown setting: " .. tostring(raw)
    end
    return raw
  elseif t == "choice" then
    for _, choice in ipairs(param.choices) do
      if choice == raw then return raw end
    end
    return nil, "expected one of " .. table.concat(param.choices, ", ")
  end
  -- path, buffer: any text; the body resolves it.
  return raw
end

-- `optional` and `default`, evaluated under pcall: a callback that
-- raises cancels the invocation with its message.
function iota.command.__optional(param, ctx)
  if type(param.optional) == "function" then
    local ok, verdict = pcall(param.optional, ctx)
    if not ok then return nil, tostring(verdict) end
    return verdict and true or false
  end
  return param.optional == true
end

-- A default may stand for a value its text does not single out, like one of
-- two buffers with the same name: the function returns that value second, and
-- an empty answer gives it to the body as it is.
function iota.command.__default(param, ctx, sofar)
  if type(param.default) == "function" then
    local ok, text, value = pcall(param.default, ctx, sofar)
    if not ok then return nil, tostring(text) end
    if text ~= nil then text = tostring(text) end
    return text, nil, value
  end
  return param.default
end

-- Call `name`'s body with the values, in parameter order (trailing nils
-- arrive through the declared count). The body is looked up at call time.
local function call_body(name, ctx, values, n)
  local body = iota.command.__bodies[name]
  if body == nil then
    iota.message("unknown command: " .. tostring(name))
    return
  end
  return body(ctx, table.unpack(values, 1, n))
end

-- The values read or given for the parameters before index `upto`, keyed by
-- name and by position, which is what `default`, `complete` and `validate` see.
local function sofar_before(params, values, upto)
  local sofar = {}
  for i = 1, upto - 1 do
    sofar[i] = values[i]
    sofar[params[i][1]] = values[i]
  end
  return sofar
end

-- The reader's view of the same: `read` is its invocation record.
function iota.command.__sofar(read, upto)
  return sofar_before(read.params, read.values, upto)
end

-- The interactive front door stored in `__defs` for a command with `params`:
-- coerce the positional strings on `ctx.args`, call the body at once
-- when every required parameter is satisfied (in the caller's segment, as a
-- plain body runs), else hand the pending ones to the reader with a
-- continuation. Named keys on `ctx.args` (vim's `force`) stay for the body.
local function front_door(name, params)
  return function(ctx)
    local raw = type(ctx.args) == "table" and ctx.args or {}
    local values, given, pending = {}, {}, {}
    for i, param in ipairs(params) do
      if raw[i] ~= nil then
        local value, err = iota.command.__coerce(param, raw[i], ctx, sofar_before(params, values, i))
        if err then
          pending[#pending + 1] = { index = i, param = param, message = err }
        else
          values[i], given[i] = value, raw[i]
        end
      else
        local optional, err = iota.command.__optional(param, ctx)
        if err then
          iota.message(name .. ": " .. err)
          return
        end
        if not optional then
          pending[#pending + 1] = { index = i, param = param }
        end
      end
    end
    if #pending == 0 then
      return call_body(name, ctx, values, #params)
    end
    if not (iota.commandline and iota.commandline.__read) then
      iota.message(name .. ": missing " .. pending[1].param[1])
      return
    end
    iota.commandline.__read(ctx, {
      command = name, params = params, pending = pending, values = values, given = given,
    })
  end
end

-- The reader's continuation: the body's context is the entry
-- context refreshed. `buffer` is re-read from the view (a demoted command may
-- have swapped it), `state` is the resting state the reader returned to, `key`
-- and `text` are cleared, `count` and `register` are as captured, and `args`
-- keeps its named keys, with the positions holding the raw strings as given or
-- read.
function iota.command.__finish(read)
  local ctx = read.ctx
  ctx.buffer = ctx.view:buffer()
  ctx.state = ctx.view:state()
  ctx.key, ctx.text = nil, nil
  local args = {}
  if type(ctx.args) == "table" then
    for k, v in pairs(ctx.args) do
      if type(k) ~= "number" then args[k] = v end
    end
  end
  for i = 1, #read.params do args[i] = read.given[i] end
  ctx.args = args
  return call_body(read.command, ctx, read.values, #read.params)
end

-- The parameters `name` declares, an alias those of its target.
local function params_of(name)
  local meta = iota.command.__meta[name]
  if meta and meta.alias then meta = iota.command.__meta[meta.alias] end
  return meta and meta.params or {}
end

-- The position of the parameter that takes the rest of a typed line, spaces
-- included, or nil: a last one that names a file or a buffer, or a buffer with
-- only a choice after it (`kill-buffer`'s `!`).
local function rest_position(params)
  local n = #params
  local last, before = params[n], params[n - 1]
  if last == nil then return nil end
  if last.type == "path" or last.type == "buffer" then return n end
  if last.type == "choice" and before and before.type == "buffer" then return n - 1 end
  return nil
end

-- Whether what follows `name` on a typed line is a buffer's name, to its end.
function iota.command.__takes_buffer(name)
  local params = params_of(name)
  return rest_position(params) == 1 and params[1].type == "buffer"
end

-- Whether what follows `name` on a typed line is a file's name, to its end.
function iota.command.__takes_path(name)
  local params = params_of(name)
  return rest_position(params) == 1 and params[1].type == "path"
end

-- Split the text after `name` on a typed command line into its argument
-- strings: at whitespace, except that the names of files and buffers contain
-- spaces, so a parameter that takes one has the rest of the text as typed
-- (`rest_position`). A choice declared after it is split off the end when the
-- last word is one. `opts.unescape` reads `\ ` in a path as a space, for a
-- grammar whose users escape it; a buffer's name is taken literally.
function iota.command.split_args(name, text, opts)
  local params = params_of(name)
  local whole = rest_position(params)
  local args, at = {}, 1
  while true do
    local from, to = text:find("%S+", at)
    if from == nil then return args end
    if #args + 1 == whole then
      local rest = text:sub(from):match("^(.-)%s*$")
      if params[whole].type == "path" and opts and opts.unescape then
        rest = rest:gsub("\\ ", " ")
      end
      args[whole] = rest
      local after = params[whole + 1]
      local head, word = rest:match("^(.-)%s+(%S+)$")
      for _, choice in ipairs(after and head and after.choices or {}) do
        if choice == word then args[whole], args[whole + 1] = head, word end
      end
      return args
    end
    args[#args + 1] = text:sub(from, to)
    at = to + 1
  end
end

-- The signature `list-commands` and the help pages render: the name, then
-- each parameter as `<name>` or, when optional, `[name]`.
function iota.command.signature(name)
  local meta = iota.command.__meta[name]
  local parts = { name }
  for _, param in ipairs(meta and meta.params or {}) do
    if param.optional then
      parts[#parts + 1] = "[" .. param[1] .. "]"
    else
      parts[#parts + 1] = "<" .. param[1] .. ">"
    end
  end
  return table.concat(parts, " ")
end

-- Register `fn` as command `name`. `opts` (optional): `{ desc = "one line",
-- params = { … } }`, giving the user-facing description `list-commands` and
-- `describe-key` show, and the parameter declaration above. With
-- `params` the body is called as `fn(ctx, v1, …, vn)` and `__defs` holds
-- the front door; without, `fn` is stored raw and the hot path of a bound
-- command gains no call. Redefining a command replaces all three tables,
-- so a stale front door or description never outlives its body.
function iota.command.define(name, fn, opts)
  assert(type(name) == "string", "command name must be a string")
  assert(type(fn) == "function", "command body must be a function")
  assert(opts == nil or type(opts) == "table", "command options must be a table")
  local params = opts and opts.params
  local source = iota.__loading
  if params ~= nil then
    check_params(name, params)
    iota.command.__bodies[name] = fn
    iota.command.__defs[name] = front_door(name, params)
    iota.command.__meta[name] = { desc = opts.desc, params = params, source = source }
  else
    iota.command.__bodies[name] = nil
    iota.command.__defs[name] = fn
    iota.command.__meta[name] = { desc = opts and opts.desc or nil, source = source }
  end
end

-- Make `name` run `target`'s definition (docs/help.org): the same callable in
-- `__defs` (a front door keeps reading its target's parameters, a raw body
-- runs as is), with `{ alias = target }` beside it, so `list-commands` and
-- `describe-command` show the alias as one entry rather than as a second
-- command. The target must already exist.
function iota.command.alias(name, target)
  assert(type(name) == "string", "alias name must be a string")
  assert(type(target) == "string", "alias target must be a string")
  local fn = iota.command.__defs[target]
  assert(fn ~= nil, "alias target is not a command: " .. target)
  iota.command.__bodies[name] = nil
  iota.command.__defs[name] = fn
  iota.command.__meta[name] = { alias = target, source = iota.__loading }
end

-- Introspection, mirroring `iota.settings.describe`/`definitions`: a command's
-- metadata (`{ desc, params, source, alias }`, every field optional) for a
-- registered name (an empty table for one placed in `__defs` directly) and
-- nil for an unknown one; and the sorted list of every registered name.
function iota.command.describe(name)
  local meta = iota.command.__meta[name]
  if meta ~= nil then return meta end
  if iota.command.__defs[name] ~= nil then return {} end
  return nil
end

function iota.command.definitions()
  local names = {}
  for n in pairs(iota.command.__defs) do names[#names + 1] = n end
  table.sort(names)
  return names
end

-- Look up and run a registered command by name, mirroring the Rust
-- `feed_command` convention: `args` (an array of strings) becomes `ctx.args`.
-- An unknown name reports a message and returns rather than raising, so a
-- mistyped command (e.g. from the `:` prompt) cannot crash the editor.
function iota.command.run(ctx, name, args)
  local fn = iota.command.__defs[name]
  if fn == nil then
    iota.message("unknown command: " .. tostring(name))
    return
  end
  ctx.args = args
  return fn(ctx)
end

-- Queue `fn` to run as its own dispatched command after the current segment
-- (docs/completion.org): a fresh coroutine with full yield-demotion
-- rights, owned by the queueing segment's owner. This is how synchronous
-- policy code (a sweep consult, a trigger) hands off work that needs to
-- park, since it cannot yield itself and a spawned command can. The server
-- drains the queue after each segment; a C-g sweep clears it unrun.
iota.command.__spawn_queue = iota.command.__spawn_queue or {}
function iota.command.spawn(fn)
  assert(type(fn) == "function", "command.spawn: fn must be a function")
  local queue = iota.command.__spawn_queue
  queue[#queue + 1] = fn
end

-- Global cancel (docs/async-loop.org): drop whatever is pending. That is
-- the view's half-typed operator, then every demoted command and its
-- background work via the server's C-g sweep. Non-yielding by design: a cancel
-- that parked would be swept by its own trigger. The operator reset only fires
-- when one is actually pending: `iota.op.cancel` re-enters the paradigm's
-- `normal` state, which the neutral base does not define.
iota.command.define("cancel", function(ctx)
  if iota.op and iota.op.__pending[ctx.view:id()] then
    iota.op.cancel(ctx)
  end
  iota.cancel_pending()
  iota.status("Quit")
end, { desc = "Cancel the pending operator and every background command" })

iota.async = iota.async or {}
function iota.async.sleep(ms)
  return coroutine.yield({ __effect = "sleep", ms = ms })
end
function iota.async.echo(text)
  return coroutine.yield({ __effect = "echo", text = text })
end

-- Server-initiated requests. Unlike `iota.async.*`, these do not spawn a
-- background job: the yielded effect is relayed to the acting client as a
-- protocol request and the command resumes with the client's answer. Both demote
-- the command on their yield like any async primitive.

-- Ask the client for a line of input, resuming with the answer or `nil` on
-- cancel/decline. `default` is a suggested value the client may pre-fill.
function iota.prompt(message, default)
  return coroutine.yield({ __effect = "prompt", message = message, default = default })
end

-- Read the client's clipboard, resuming with the text or `nil` if unavailable.
-- `write` is installed in Rust (fire-and-forget); `or {}` keeps whichever
-- install ran first from clobbering the other.
iota.clipboard = iota.clipboard or {}
function iota.clipboard.read(register)
  return coroutine.yield({ __effect = "clipboard_read", register = register })
end

-- File IO as a yield effect (docs/async-loop.org). Both shims work the same way:
-- a synchronous primitive stages the operation (returning an opaque token), the
-- command demotes on the yield while the atomic write / read runs in the
-- background domain, and a synchronous primitive applies the result on resume.
-- Bytes never cross into Lua; the yield resumes multi-value (`true` /
-- `nil, message`).
iota.io = iota.io or {}

-- Every shim below stages first and parks second. If the yield never reaches
-- the dispatcher (a call from the top level of init.lua, from a hook Rust
-- fires outside any coroutine, or from a coroutine of the caller's own), a
-- write's one-writer-per-path marker would stay set for the rest of the
-- process's life. A context that cannot park is therefore refused before
-- anything is staged.
local function must_park(name)
  if not coroutine.isyieldable() then
    error(name .. ": must run inside a command (it parks)", 3)
  end
end

-- Save `view`'s buffer, to `path` when given: a path naming another file becomes
-- the buffer's once the write has landed, so a save that fails or is refused
-- leaves the buffer on the file it had. Returns the status on success or
-- `nil, { code, message }` on refusal (lossy/no-path/in-flight), a write failure
-- (`io_write`), a file that changed on disk since the buffer read it
-- (`changed_on_disk`, docs/async-loop.org) or one this process may not write
-- (`read_only`). Those two carry the file that was found as `seen`; passed back
-- as `opts.seen` once the user agrees, it lets the save replace that file, and a
-- file written since is refused again. `opts.force` skips both checks. A
-- refusal that depends only on the buffer is returned before the yield, so a
-- save that is bound to fail never demotes.
function iota.io.save(view, path, opts)
  must_park("iota.io.save")
  local token, err = view:stage_save(path, opts)
  if not token then
    return nil, err
  end
  local ok, why, code, seen = coroutine.yield({ __effect = "io", token = token })
  if not ok then
    return nil, { code = code or "io_write", message = why, seen = seen }
  end
  return view:commit_save(token)
end

-- List a directory's entries as `{ { name, dir } … }`, sorted by name. The
-- completion path source uses this listing (docs/completion.org).
-- Relative paths resolve like `:e` does (against the server's working
-- directory). Parks on the listing; returns `nil, { code, message }` on
-- failure or when the staged result was swept (C-g) before the resume
-- consumed it.
function iota.io.list_dir(path)
  assert(type(path) == "string", "iota.io.list_dir: path must be a string")
  must_park("iota.io.list_dir")
  if iota.io.__stage_list == nil then
    return nil, { code = "unavailable", message = "io unavailable" }
  end
  local token = iota.io.__stage_list(path)
  local ok, why = coroutine.yield({ __effect = "io", token = token })
  if not ok then
    return nil, { code = "io_list", message = why }
  end
  local entries = iota.io.__take_list(token)
  if entries == nil then
    return nil, { code = "io_list", message = "listing was cancelled" }
  end
  return entries
end

-- Load `path` into `view`'s buffer wholesale. `path` must be resolved by the
-- caller (the bare-`:e` prompt fallback is the `edit` command's job).
-- Returns the open status or `nil, { code, message }` on a read failure.
function iota.io.edit(view, path)
  assert(type(path) == "string", "iota.io.edit: path must be a string")
  must_park("iota.io.edit")
  local token = view:stage_read(path)
  local ok, why = coroutine.yield({ __effect = "io", token = token })
  if not ok then
    return nil, { code = "io_read", message = why }
  end
  return view:apply_load(token)
end

-- Whole files for the editor's own state (docs/workspaces_sessions.org):
-- sessions, journals, anything under `iota.paths.state`. The text crosses
-- into Lua here (the one exception to keeping file bytes out of Lua, capped in
-- the engine at a few megabytes), so these are for state files, never for
-- editing. Each parks once; each returns `nil, { code, message }` on failure
-- or when the staged result was swept (C-g) before the resume consumed it.
-- Relative paths resolve against the server's working directory.
iota.fs = iota.fs or {}

local function fs_unavailable()
  return nil, { code = "unavailable", message = "fs unavailable" }
end

-- Read `path` whole as UTF-8 text. A missing file fails with the code
-- `not_found`, the one failure a caller treats as ordinary.
function iota.fs.read(path)
  assert(type(path) == "string", "iota.fs.read: path must be a string")
  must_park("iota.fs.read")
  if iota.fs.__stage_text == nil then return fs_unavailable() end
  local token = iota.fs.__stage_text(path)
  local ok, why, code = coroutine.yield({ __effect = "io", token = token })
  if not ok then
    return nil, { code = code or "fs_read", message = why }
  end
  local text = iota.fs.__take_text(token)
  if text == nil then
    return nil, { code = "fs_read", message = "read was cancelled" }
  end
  return text
end

-- Write `text` to `path` atomically, creating parent directories. One writer
-- per path is shared with buffer saves: a write to a path with one in
-- flight is refused (`write_in_flight`), not queued. With `opts.backup` a file
-- already there is first renamed to `<path>.bak` (`.bak2` and so on when that
-- name is taken); if it cannot be, nothing is written.
function iota.fs.write(path, text, opts)
  assert(type(path) == "string", "iota.fs.write: path must be a string")
  assert(type(text) == "string", "iota.fs.write: text must be a string")
  must_park("iota.fs.write")
  if iota.fs.__stage_put == nil then return fs_unavailable() end
  local token = iota.fs.__stage_put(path, text, opts and opts.backup)
  if token == nil then
    return nil, { code = "write_in_flight", message = "a write to " .. path .. " is in flight" }
  end
  local ok, why = coroutine.yield({ __effect = "io", token = token })
  if not ok then
    return nil, { code = "fs_write", message = why }
  end
  return true
end

-- Remove the file at `path`; a file already gone counts as removed. Refused
-- (`write_in_flight`) while a write to the path is landing, since a remove
-- that ran first would leave the file the write renames into place.
function iota.fs.remove(path)
  assert(type(path) == "string", "iota.fs.remove: path must be a string")
  must_park("iota.fs.remove")
  if iota.fs.__stage_remove == nil then return fs_unavailable() end
  local token = iota.fs.__stage_remove(path)
  if token == nil then
    return nil, { code = "write_in_flight", message = "a write to " .. path .. " is in flight" }
  end
  local ok, why = coroutine.yield({ __effect = "io", token = token })
  if not ok then
    return nil, { code = "fs_remove", message = why }
  end
  return true
end

-- Quitting or shutting down runs `before-quit` first so a session can be
-- written from inside the quitting command's coroutine
-- (docs/workspaces_sessions.org); the effect is pushed only after every
-- handler (and any write it parked on) has finished.
--
-- Before either, when the server is about to stop, the journals are written.
-- If unsaved text would still be lost with it, the person is asked, and
-- any answer but yes cancels. `opts.force` skips the question, and a context
-- that cannot park is not asked: it has nobody to wait for.
local function may_leave(kind, opts)
  if opts and opts.force or not coroutine.isyieldable() then return true end
  local at_exit = iota.recovery and iota.recovery.__at_exit
  if not at_exit then return true end
  if kind == "quit" and not iota.__quit_stops_server() then return true end
  local agreed = 0
  while true do
    local _, lost = at_exit()
    -- Counted again after each answer: other clients edit while it waits.
    if lost <= agreed then return true end
    local answer = iota.prompt(string.format("%d unsaved %s will be lost, not kept for recovery; %s anyway? (y/n) ",
      lost, lost == 1 and "buffer" or "buffers", kind == "quit" and "quit" or "shut down"))
    if answer == nil or not answer:match("^%s*[yY]") then
      iota.message(kind .. ": cancelled")
      return false
    end
    agreed = lost
  end
end

function iota.quit(ctx, opts)
  if not may_leave("quit", opts) then return end
  iota.hook.run("before-quit", { kind = "quit", client = ctx and ctx.client or nil })
  iota.__quit()
end
function iota.shutdown(ctx, opts)
  if not may_leave("shutdown", opts) then return end
  iota.hook.run("before-quit", { kind = "shutdown", client = ctx and ctx.client or nil })
  iota.__shutdown()
end
