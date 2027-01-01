-- iota standard library (core): the mode framework, for file-type detection and
-- per-buffer mode activation (docs/hooks-modes-settings.org, DESIGN §8.3).
--
-- A *mode* is a named bundle `{ category, activate, settings, keybindings,
-- hooks }`. This is the neutral mechanism: the registry, the extension/shebang
-- detector, the buffer-open activation diff, the keymap contribution, and the
-- `mode-enter`/`mode-exit` typed events. It imposes no paradigm and ships no
-- concrete modes. The bundled `rust`/`lua` language modes are defaults in
-- `runtime/base/modes.lua`. Loaded after the hook bus (it subscribes to
-- `buffer-open` and fires typed events through `iota.hook`).

iota.mode = iota.mode or {}
iota.mode.__defs = iota.mode.__defs or {}      -- name → spec
iota.mode.__active = iota.mode.__active or {}  -- buffer id → ordered active names
iota.mode.__order = iota.mode.__order or 0     -- registration counter (tiebreak)

-- Priority of each category. Higher wins (DESIGN §8.1: UI > completion >
-- service > language). It is data, so packages and users can add categories or
-- reprioritize.
iota.mode.categories = iota.mode.categories or {
  language = 1,
  service = 2,
  completion = 3,
  ui = 4,
}

iota.hook.declare("mode-defined", {
  desc = "A mode was defined, or redefined",
  payload = { "name", "spec" },
})
iota.hook.declare("mode-enter", {
  desc = "A mode became active on a buffer",
  payload = { "view", "buffer", "mode" },
})
iota.hook.declare("mode-exit", {
  desc = "A mode stopped being active on a buffer",
  payload = { "view", "buffer", "mode" },
})

-- Register a mode. `spec` (all fields optional):
--   category    = "language"|"service"|"completion"|"ui" (default "language")
--   activate    = { extensions = {...}, shebang = "<lua pattern>" }
--                 | function(info) -> boolean
--   keybindings = a keymap table contributed as a candidate map when active
--   hooks       = { enter = function(payload), exit = function(payload) }
--   settings    = buffer-local settings (stored; resolved by iota.settings)
--
-- Fires `mode-defined` (`{ name, spec }`) after the def is written, on first
-- definition and on redefinition. Consumers that cache something derived from
-- `spec.settings` (completion's auto gate) need the event, since they would
-- otherwise only refresh on the next unrelated `settings.set`.
function iota.mode.define(name, spec)
  assert(type(name) == "string", "mode name must be a string")
  assert(type(spec) == "table", "mode definition must be a table")
  spec.name = name
  spec.category = spec.category or "language"
  iota.mode.__order = iota.mode.__order + 1
  spec.__order = iota.mode.__order
  iota.mode.__defs[name] = spec
  iota.display.__touch()
  iota.hook.run("mode-defined", { name = name, spec = spec })
end

local function priority_of(name)
  local spec = iota.mode.__defs[name]
  return spec and (iota.mode.categories[spec.category] or 0) or 0
end

-- Sort mode names into firing/candidate order: descending category priority,
-- then registration order (DESIGN §8.3). Sorts in place, returns the array.
local function order_modes(names)
  table.sort(names, function(a, b)
    local pa, pb = priority_of(a), priority_of(b)
    if pa ~= pb then return pa > pb end
    local sa = iota.mode.__defs[a].__order or 0
    local sb = iota.mode.__defs[b].__order or 0
    return sa < sb
  end)
  return names
end

-- The lowercased extension of a path (text after the last dot in the basename),
-- or nil when the file has no extension. `foo/bar.RS` → `rs`.
local function path_extension(path)
  if not path then return nil end
  local base = path:match("[^/\\]*$")
  local ext = base:match("%.([^.]+)$")
  return ext and ext:lower() or nil
end

-- Whether mode `spec` matches this file. A function `activate` decides
-- directly; a table matches on extension (exact, lowercased) or a `#!`
-- shebang pattern.
local function spec_matches(spec, info)
  local act = spec.activate
  if act == nil then return false end
  if type(act) == "function" then
    return act(info) and true or false
  end
  if act.extensions and info.extension then
    for _, ext in ipairs(act.extensions) do
      if ext:lower() == info.extension then return true end
    end
  end
  if act.shebang and info.first_line and info.first_line:match("^#!") then
    if info.first_line:match(act.shebang) then return true end
  end
  return false
end

-- Every registered mode whose `activate` matches `info`, unordered.
function iota.mode.detect(info)
  local matches = {}
  for name, spec in pairs(iota.mode.__defs) do
    if spec_matches(spec, info) then matches[#matches + 1] = name end
  end
  return matches
end

-- Run one mode's own `enter`/`exit` hook under pcall so a broken mode never
-- blocks its siblings (mirrors the hook bus's per-handler isolation). The
-- global `mode-enter`/`mode-exit` events are isolated by the bus itself.
local function run_mode_hook(spec, which, payload)
  local fn = spec.hooks and spec.hooks[which]
  if type(fn) ~= "function" then return end
  local ok, err = pcall(fn, payload)
  if not ok then
    iota.message("mode '" .. spec.name .. "' " .. which .. " hook error: " .. tostring(err))
  end
end

-- Activate mode `name` on `buffer` (visible in `view`): its `enter` hook, then
-- the `mode-enter` event. Callers maintain the active set through
-- `__set_active`; this is the transition.
function iota.mode.enter(view, buffer, name)
  local spec = iota.mode.__defs[name]
  if not spec then return end
  local payload = { view = view, buffer = buffer, mode = name }
  run_mode_hook(spec, "enter", payload)
  iota.hook.run("mode-enter", payload)
end

function iota.mode.exit(view, buffer, name)
  local spec = iota.mode.__defs[name]
  if not spec then return end
  local payload = { view = view, buffer = buffer, mode = name }
  run_mode_hook(spec, "exit", payload)
  iota.hook.run("mode-exit", payload)
end

-- Introspection: the active mode names for a buffer, in candidate order.
function iota.mode.active(buffer)
  return iota.mode.__active[buffer:id()] or {}
end

-- Store the ordered active mode names of the buffer with id `bufid`. The only
-- writer of `__active`: a buffer's settings resolve through its modes, so what
-- the renderer keeps of them ends here.
function iota.mode.__set_active(bufid, names)
  iota.mode.__active[bufid] = names
  iota.display.__touch()
end

-- Build the detection `info` from a `buffer-open` payload — path + extension,
-- and the first line (for shebangs) read straight off the buffer.
local function file_info(payload)
  local first_line
  if payload.buffer then
    local ok, line = pcall(function() return payload.buffer:line(0) end)
    if ok then first_line = line end
  end
  return {
    path = payload.path,
    extension = path_extension(payload.path),
    first_line = first_line,
    buffer = payload.buffer,
  }
end

-- buffer id -> `{ path, modes }`: the file name detection last ran for, and the
-- set of modes it chose.
local detected = {}

-- Recompute the modes that match `payload` (`{ view, buffer, path }`, the
-- `buffer-open` shape) and diff them against the ones detection chose before:
-- exit those that no longer match, enter the new ones, and store the new
-- ordered set. A mode that something else made active stays. Re-opening the
-- same type is a no-op; switching type swaps the modes.
local function redetect(payload)
  local buffer, view = payload.buffer, payload.view
  if not buffer then return end
  local bufid = buffer:id()

  local matching = iota.mode.detect(file_info(payload))
  local chosen = {}
  for _, n in ipairs(matching) do chosen[n] = true end

  local before = detected[bufid] and detected[bufid].modes or {}
  local current, kept = {}, {}
  for _, n in ipairs(iota.mode.active(buffer)) do
    current[n] = true
    if not chosen[n] then
      if before[n] then iota.mode.exit(view, buffer, n) else kept[#kept + 1] = n end
    end
  end
  for _, n in ipairs(order_modes(matching)) do
    if not current[n] then iota.mode.enter(view, buffer, n) end
  end

  detected[bufid] = { path = buffer:file_path(), modes = chosen }
  iota.mode.__set_active(bufid, order_modes(table.move(kept, 1, #kept, #matching + 1, matching)))
end

iota.hook.add("buffer-open", redetect, { id = "mode-activation" })

-- A save that gave the buffer another name may have given it another type.
iota.hook.add("buffer-save", function(payload)
  local buffer = payload.buffer
  if not buffer then return end
  local path, last = buffer:file_path(), detected[buffer:id()]
  if last == nil or last.path ~= path then
    redetect({ view = payload.view, buffer = buffer, path = path })
  end
end, { id = "mode-save" })

-- Take `name`, which detection did not choose, out of the buffer's active modes.
function iota.mode.__drop(view, buffer, name)
  local rest = {}
  for _, n in ipairs(iota.mode.active(buffer)) do
    if n ~= name then rest[#rest + 1] = n end
  end
  if #rest == #iota.mode.active(buffer) then return end
  iota.mode.exit(view, buffer, name)
  iota.mode.__set_active(buffer:id(), rest)
end

-- The keymap candidate maps an open buffer's active modes contribute, highest
-- category priority first (the stored order). Consulted by `iota.keymap.walk`
-- between the state map and base (DESIGN §8.1 step 2). Empty when no mode is
-- active or the buffer has none.
function iota.mode.candidate_keymaps(buffer)
  local out = {}
  if not buffer then return out end
  local active = iota.mode.__active[buffer:id()]
  if not active then return out end
  for _, name in ipairs(active) do
    local spec = iota.mode.__defs[name]
    if spec and spec.keybindings then out[#out + 1] = spec.keybindings end
  end
  return out
end
