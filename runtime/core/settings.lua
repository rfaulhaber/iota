-- iota standard library (core): the settings hierarchy
-- (docs/hooks-modes-settings.org §E-3, DESIGN §10).
--
-- A neutral tool like `hook`/`mode`: it defines *how* a setting resolves over
-- `global → workspace → mode → buffer-local`, imposing no concrete settings
-- (those are defined with their consumers, e.g. `indent_width` in syntax.lua,
-- and in bundled modes' `settings` tables). Settings are Lua-owned
-- (CLAUDE.md); Rust provides only scope identity (`buffer:id()`,
-- `workspace:id()`).

iota.settings = iota.settings or {}
iota.settings.__defs = iota.settings.__defs or {}       -- name → { type, default, doc, scope }
iota.settings.__global = iota.settings.__global or {}   -- name → value
-- Keyed by workspace id (docs/workspaces_sessions.org WS-5); the layer a
-- buffer resolves through is its own workspace's, found via
-- `iota.workspace.of`.
iota.settings.__workspace = iota.settings.__workspace or {}  -- workspace id → { name → value }
iota.settings.__buffer = iota.settings.__buffer or {}   -- buffer id → { name → value }

iota.hook.declare("setting-changed", {
  desc = "A setting was set at a scope",
  payload = { "name", "value", "scope", "buffer", "workspace" },
})

-- The workspace an `opts` table names: `opts.workspace` (a handle), else the
-- buffer's, else the default, so a call that never mentions a workspace
-- behaves as it would if there were only one.
local function workspace_for(opts)
  if opts.workspace then return opts.workspace end
  if opts.buffer and iota.workspace and iota.workspace.of then
    local ws = iota.workspace.of(opts.buffer)
    if ws then return ws end
  end
  return iota.workspace and iota.workspace.current and iota.workspace.current() or nil
end

-- Type predicates. Lua 5.4's `math.type` distinguishes an integer from a float,
-- which matters to an API full of byte offsets.
local TYPE_CHECK = {
  number = function(v) return type(v) == "number" end,
  integer = function(v) return math.type(v) == "integer" end,
  boolean = function(v) return type(v) == "boolean" end,
  string = function(v) return type(v) == "string" end,
}

-- The members of a type name: one scalar, or a `|`-joined union of them
-- (`"integer|boolean"` for a setting that is a number or a switch, like
-- `which_key.delay`). nil for a name that is not made of known scalars.
local function type_members(t)
  local members = {}
  for member in t:gmatch("[^|]+") do
    if not TYPE_CHECK[member] then return nil end
    members[#members + 1] = member
  end
  if #members == 0 then return nil end
  return members
end

local function type_check(t, v)
  for _, member in ipairs(type_members(t)) do
    if TYPE_CHECK[member](v) then return true end
  end
  return false
end

-- Register a setting. `spec`: `{ name, type?, default?, doc?, scope? }`. `type`
-- (when given) is one of `number`/`integer`/`boolean`/`string`, or a union of
-- them joined with `|`; a value that fails it raises on `set` (§9: a type
-- error is a programmer error). `default` is optional: nil means "no
-- opinion", letting a consumer layer its own fallback. `scope` is the finest
-- scope the setting is meant for (stored for introspection; not enforced in
-- v1).
function iota.settings.define(spec)
  assert(type(spec) == "table", "setting definition must be a table")
  assert(type(spec.name) == "string", "setting must have a string name")
  local t = spec.type
  assert(t == nil or type_members(t), "unknown setting type: " .. tostring(t))
  if spec.default ~= nil and t then
    assert(type_check(t, spec.default),
      "default for '" .. spec.name .. "' is not a " .. t)
  end
  iota.settings.__defs[spec.name] = {
    type = t,
    default = spec.default,
    doc = spec.doc,
    scope = spec.scope or "buffer",
  }
  iota.display.__touch()
end

local function require_def(name)
  local def = iota.settings.__defs[name]
  assert(def, "unknown setting: " .. tostring(name))
  return def
end

-- Set `name` at a scope. `opts`: `{ scope = "global"|"workspace"|"buffer",
-- buffer = <handle>, workspace = <handle> }`. Scope is inferred when absent: a
-- `buffer` handle means buffer-local, else global. The workspace scope writes
-- the workspace `opts` names (WS-5): `opts.workspace`, else the buffer's, else
-- the default. Mode scope is not settable here, because a mode's values are in
-- its def's `settings` table (S-2).
function iota.settings.set(name, value, opts)
  opts = opts or {}
  local def = require_def(name)
  if def.type and value ~= nil then
    assert(type_check(def.type, value),
      "setting '" .. name .. "' expects a " .. def.type)
  end
  local scope = opts.scope or (opts.buffer and "buffer") or "global"
  if scope == "buffer" then
    assert(opts.buffer, "buffer scope requires opts.buffer")
    local id = opts.buffer:id()
    local t = iota.settings.__buffer[id]
    if not t then
      t = {}
      iota.settings.__buffer[id] = t
    end
    t[name] = value
  elseif scope == "workspace" then
    local ws = workspace_for(opts)
    assert(ws, "workspace scope needs a workspace")
    local id = ws:id()
    local t = iota.settings.__workspace[id]
    if not t then
      t = {}
      iota.settings.__workspace[id] = t
    end
    t[name] = value
    opts.workspace = ws
  elseif scope == "global" then
    iota.settings.__global[name] = value
  else
    error("cannot set '" .. name .. "' at scope '" .. tostring(scope) .. "'")
  end
  iota.display.__touch()
  -- Consumers that cache a setting engine-side (completion's auto gate)
  -- subscribe here rather than polling per keystroke. Handler errors are
  -- isolated by the bus; a runtime without the hook module (load order,
  -- minimal fixtures) just has no subscribers.
  if iota.hook and iota.hook.run then
    iota.hook.run("setting-changed",
      { name = name, value = value, scope = scope, buffer = opts.buffer,
        workspace = opts.workspace })
  end
end

-- Resolve `name` for a context. `opts`: `{ buffer = <handle> }` or
-- `{ workspace = <handle> }` (omit both for the global layer over the default
-- workspace's). Order (S-2): buffer-local → active modes (highest category
-- first) → the buffer's workspace → global → the definition default.
function iota.settings.get(name, opts)
  opts = opts or {}
  local def = require_def(name)
  local buf = opts.buffer
  if buf then
    local t = iota.settings.__buffer[buf:id()]
    if t and t[name] ~= nil then return t[name] end
    if iota.mode then
      for _, mname in ipairs(iota.mode.active(buf)) do
        local spec = iota.mode.__defs[mname]
        local ms = spec and spec.settings
        if ms and ms[name] ~= nil then return ms[name] end
      end
    end
  end
  local ws = workspace_for(opts)
  if ws then
    local t = iota.settings.__workspace[ws:id()]
    if t and t[name] ~= nil then return t[name] end
  end
  if iota.settings.__global[name] ~= nil then return iota.settings.__global[name] end
  return def.default
end

-- Introspection: a setting's definition, and the sorted list of defined names.
function iota.settings.describe(name)
  return iota.settings.__defs[name]
end

-- A value as one line of Lua for a browser row or a status line: scalars
-- as they print, a table as its literal through `iota.serialize` with the
-- chunk wrapper and the line breaks folded. This is only for display and is
-- never read back, so it is acceptable that a newline inside a string folds to
-- `\ `.
function iota.settings.literal(value)
  if type(value) ~= "table" then return tostring(value) end
  local text = iota.serialize(value):gsub("^return ", ""):gsub("\n%s*", " "):gsub("%s+$", "")
  return text
end

function iota.settings.definitions()
  local names = {}
  for n in pairs(iota.settings.__defs) do names[#names + 1] = n end
  table.sort(names)
  return names
end

-- One parser per scalar type for a command-line string: each returns the
-- value, or nil plus the reason it failed.
local COERCE = {
  integer = function(raw)
    local n = tonumber(raw)
    if not n then return nil, "not a number: " .. raw end
    return math.floor(n)
  end,
  number = function(raw)
    local n = tonumber(raw)
    if not n then return nil, "not a number: " .. raw end
    return n
  end,
  boolean = function(raw)
    if raw == "true" then return true end
    if raw == "false" then return false end
    return nil, "not a boolean: " .. raw
  end,
  string = function(raw) return raw end,
}

-- Coerce a command-line string to the setting's type (for a union, the first
-- member that parses, in the order the type names them). Returns the value, or
-- nil plus an error message when the string does not parse.
local function coerce(def, raw)
  if raw == nil then return nil, "missing value" end
  if def.type == nil then return raw end
  local err
  for _, member in ipairs(type_members(def.type)) do
    local value, why = COERCE[member](raw)
    if value ~= nil then return value end
    err = err or why
  end
  return nil, err
end

-- The public version of `coerce` (docs/commands.org §6): a `setting` value
-- parameter validates through it. Unknown names fail like a bad value.
function iota.settings.coerce(name, raw)
  local def = iota.settings.__defs[name]
  if not def then return nil, "unknown setting: " .. tostring(name) end
  return coerce(def, raw)
end

-- The two settings-command parameters (docs/commands.org §7): the name
-- completes and validates against the registry; the value defaults to the
-- setting's current value at `scope` and validates through `coerce`.
local function setting_params(prompt, scope)
  return {
    { "name", type = "setting", prompt = prompt },
    { "value", prompt = "Value: ",
      default = function(ctx, sofar)
        return tostring(iota.settings.get(sofar.name, scope(ctx)))
      end,
      validate = function(raw, _ctx, sofar) return iota.settings.coerce(sofar.name, raw) end },
  }
end

-- Set a buffer-local setting: `set-option <name> <value>`. Buffer-local is
-- the common `:set` case. A failing `set` reports via the message area
-- rather than crashing (command-line input, like `feed_command`).
iota.command.define("set-option", function(ctx, name, value)
  local ok, set_err = pcall(iota.settings.set, name, value, { buffer = ctx.buffer })
  if not ok then iota.message("set-option: " .. tostring(set_err)); return end
  iota.status(string.format("%s = %s (buffer)", name, tostring(value)))
end, {
  desc = "Set a buffer-local setting",
  params = setting_params("Set option: ", function(ctx) return { buffer = ctx.buffer } end),
})

-- The workspace-scoped sibling (WS-5): `set-workspace-option <name> <value>`
-- writes the acting workspace's layer, which every buffer in it resolves
-- through unless it has a buffer-local or mode value of its own.
iota.command.define("set-workspace-option", function(ctx, name, value)
  local ok, set_err = pcall(iota.settings.set, name, value,
    { scope = "workspace", workspace = ctx.workspace })
  if not ok then iota.message("set-workspace-option: " .. tostring(set_err)); return end
  iota.status(string.format("%s = %s (workspace %s)", name, tostring(value),
    ctx.workspace and ctx.workspace:name() or "?"))
end, {
  desc = "Set a workspace-scoped setting",
  params = setting_params("Set workspace option: ",
    function(ctx) return { workspace = ctx.workspace } end),
})

-- Report a setting's resolved value at the primary caret's buffer, plus its
-- definition. This is the `describe-*` command of the settings layer.
iota.command.define("describe-setting", function(ctx, name)
  local def = iota.settings.__defs[name]
  local value = iota.settings.get(name, { buffer = ctx.buffer })
  local line = string.format("%s = %s (type %s, default %s, scope %s)",
    name, iota.settings.literal(value), tostring(def.type), iota.settings.literal(def.default), def.scope)
  if def.doc then line = line .. " — " .. def.doc end
  iota.status(line)
end, {
  desc = "Show a setting's value and definition",
  params = { { "name", type = "setting", prompt = "Describe setting: " } },
})
