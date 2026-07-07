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
