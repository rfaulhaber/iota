-- iota standard library (core): the command registry and async shims.
--
-- This is a *tool*, loaded by every iota regardless of keybinding paradigm
-- (Dispatcher::install). Commands are plain functions; `iota.async.*` are pure
-- shims that yield an effect table the Rust dispatcher interprets (D7).

iota.command = iota.command or {}
iota.command.__defs = iota.command.__defs or {}
function iota.command.define(name, fn)
  assert(type(name) == "string", "command name must be a string")
  assert(type(fn) == "function", "command body must be a function")
  iota.command.__defs[name] = fn
end

-- Look up and run a registered command by name, mirroring the Rust
-- `feed_command` convention: `args` (an array of strings) becomes `ctx.args`.
-- An unknown name reports a message and returns rather than raising, so a
-- mistyped command (e.g. from the `:` prompt) cannot crash the editor
-- (CLAUDE.md decision 12).
function iota.command.run(ctx, name, args)
  local fn = iota.command.__defs[name]
  if fn == nil then
    iota.message("unknown command: " .. tostring(name))
    return
  end
  ctx.args = args
  return fn(ctx)
end

iota.async = iota.async or {}
function iota.async.sleep(ms)
  return coroutine.yield({ __effect = "sleep", ms = ms })
end
function iota.async.echo(text)
  return coroutine.yield({ __effect = "echo", text = text })
end

-- Server-initiated requests (P4-21). Unlike `iota.async.*`, these do not spawn a
-- background job: the yielded effect is relayed to the acting client as a
-- protocol request and the command resumes with the client's answer. Both demote
-- the command on their yield like any async primitive.

-- Ask the client for a line of input, resuming with the answer or `nil` on
-- cancel/decline. `default` is a suggested value the client may pre-fill.
function iota.prompt(message, default)
  return coroutine.yield({ __effect = "prompt", message = message, default = default })
end

-- Read the client's clipboard, resuming with the text or `nil` if unavailable.
-- `write` is installed in Rust (fire-and-forget, P4-22); `or {}` keeps whichever
-- install ran first from clobbering the other.
iota.clipboard = iota.clipboard or {}
function iota.clipboard.read(register)
  return coroutine.yield({ __effect = "clipboard_read", register = register })
end
