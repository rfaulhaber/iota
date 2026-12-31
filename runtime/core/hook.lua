-- iota standard library (core): the typed hook system, a neutral event bus.
--
-- Like `command`/`keymap`, this is a *tool* loaded by every iota regardless of
-- paradigm (Dispatcher::install → keymap install). An event is a string key.
-- Many handlers can register under it, with optional `after`/`before` id
-- dependencies. `run` fires them in a stable topological order, and a failing
-- handler is isolated so its siblings still run (DESIGN §8.3). Handlers are
-- plain synchronous Lua. One that yields demotes the firing command (the §4.2
-- two-domain rule), so nothing special is needed here.

iota.hook = iota.hook or {}
-- event name → array of handler records `{ id, fn, after, before }` in
-- registration order (the topological-sort tiebreaker).
iota.hook.__events = iota.hook.__events or {}
iota.hook.__auto = iota.hook.__auto or 0
-- The registry help reads (docs/documentation_and_polish.org DP-2): event
-- name → `{ desc, payload }`, declared by the module that owns the event.
iota.hook.__declared = iota.hook.__declared or {}
-- Events subscribed to without a declaration, each noted once.
iota.hook.__undeclared = iota.hook.__undeclared or {}
-- Whether `add` checks declarations: off while the core loads (a module may
-- subscribe before the owner's chunk has run), and on from
-- `__finish_bootstrap`, which also sweeps what the core subscribed to.
iota.hook.__strict = iota.hook.__strict or false

local function log(level, text)
  if iota.log then iota.log(level, text) end
end

-- Declare `event`: `spec` is `{ desc = "one line", payload = { "field", … } }`,
-- the names of the payload fields handlers receive. `list-hooks` and the
-- configuration guide's hook table read this; declaring is what makes an
-- event documented, not what makes it fire.
function iota.hook.declare(event, spec)
  assert(type(event) == "string", "hook event must be a string")
  assert(type(spec) == "table", "hook declaration must be a table")
  assert(spec.desc == nil or type(spec.desc) == "string", "hook desc must be a string")
  assert(spec.payload == nil or type(spec.payload) == "table", "hook payload must be a list of field names")
  iota.hook.__declared[event] = { desc = spec.desc, payload = spec.payload or {} }
  iota.hook.__undeclared[event] = nil
end

-- The declared events, sorted by name: `{ name, desc, payload }` rows.
function iota.hook.events()
  local names = {}
  for name in pairs(iota.hook.__declared) do names[#names + 1] = name end
  table.sort(names)
  local out = {}
  for i, name in ipairs(names) do
    local d = iota.hook.__declared[name]
    out[i] = { name = name, desc = d.desc, payload = d.payload }
  end
  return out
end

-- Note in the log, once per event, that a handler was added for an event with
-- no declaration, and proceed. A user-defined event stays legal; it is only
-- undocumented.
local function note_undeclared(event)
  if iota.hook.__declared[event] or iota.hook.__undeclared[event] then return end
  iota.hook.__undeclared[event] = true
  log("warn", "hook: a handler was added for the undeclared event '" .. event .. "'")
end

-- The undeclared events noted so far, sorted. Introspection for tests.
function iota.hook.undeclared()
  local names = {}
  for name in pairs(iota.hook.__undeclared) do names[#names + 1] = name end
  table.sort(names)
  return names
end

-- Called by the loader once every core chunk has run: from here `add`
-- checks declarations at once, and anything the core subscribed to without
-- a declaration is noted now.
function iota.hook.__finish_bootstrap()
  iota.hook.__strict = true
  local names = {}
  for name in pairs(iota.hook.__events) do names[#names + 1] = name end
  table.sort(names)
  for _, name in ipairs(names) do note_undeclared(name) end
end

-- Normalize an `after`/`before` option (nil, a single id, or a list) to a list.
local function id_list(value)
  if value == nil then
    return {}
  elseif type(value) == "string" then
    return { value }
  end
  local out = {}
  for _, id in ipairs(value) do
    out[#out + 1] = id
  end
  return out
end

-- Register `handler(payload)` for `event`. `opts` (optional):
-- `{ id = "name", after = id|{ids}, before = id|{ids} }`. Returns the id
-- (auto-generated when absent) for later `remove`.
function iota.hook.add(event, handler, opts)
  assert(type(event) == "string", "hook event must be a string")
  assert(type(handler) == "function", "hook handler must be a function")
  opts = opts or {}

  local list = iota.hook.__events[event]
  if list == nil then
    list = {}
    iota.hook.__events[event] = list
  end

  local id = opts.id
  if id == nil then
    iota.hook.__auto = iota.hook.__auto + 1
    id = event .. "#" .. iota.hook.__auto
  end

  list[#list + 1] = {
    id = id,
    fn = handler,
    after = id_list(opts.after),
    before = id_list(opts.before),
  }
  if iota.hook.__strict then note_undeclared(event) end
  return id
end

-- Unregister every handler with `id` from `event`.
function iota.hook.remove(event, id)
  local list = iota.hook.__events[event]
  if list == nil then
    return
  end
  for i = #list, 1, -1 do
    if list[i].id == id then
      table.remove(list, i)
    end
  end
end

-- Resolve the dependency-respecting firing order for `list` (a registration-
-- ordered array of handler records). Returns the ordered array, or `nil` if the
-- `after`/`before` edges form a cycle, and the caller falls back to
-- registration order. Kahn's algorithm, always picking the lowest registration
-- index among ready nodes so registration order is the tiebreaker (and the
-- order when there are no deps at all). Dependencies naming an unregistered id
-- are ignored.
local function resolve_order(list)
  local n = #list
  local index_of = {}
  for i = 1, n do
    local id = list[i].id
    if index_of[id] == nil then
      index_of[id] = i
    end
  end

  local successors = {}
  local indegree = {}
  for i = 1, n do
    successors[i] = {}
    indegree[i] = 0
  end

  local seen = {}
  local function add_edge(u, v)
    if u == nil or v == nil or u == v then
      return
    end
    local key = u .. "->" .. v
    if seen[key] then
      return
    end
    seen[key] = true
    successors[u][#successors[u] + 1] = v
    indegree[v] = indegree[v] + 1
  end

  for i = 1, n do
    local rec = list[i]
    for _, dep in ipairs(rec.after) do
      add_edge(index_of[dep], i) -- dep must run before i
    end
    for _, dep in ipairs(rec.before) do
      add_edge(i, index_of[dep]) -- i must run before dep
    end
  end

  local order = {}
  local done = {}
  while #order < n do
    local pick = nil
    for i = 1, n do
      if not done[i] and indegree[i] == 0 then
        pick = i
        break
      end
    end
    if pick == nil then
      return nil -- a cycle: no ready node remains
    end
    done[pick] = true
    order[#order + 1] = list[pick]
    for _, v in ipairs(successors[pick]) do
      indegree[v] = indegree[v] - 1
    end
  end
  return order
end

-- Fire every handler for `event` in dependency order, passing `payload`
-- (default `{}`). Each handler runs under `pcall`; a failure is reported and
-- its siblings still run. A dependency cycle is reported once and degrades to
-- registration order rather than raising. Returns nothing (fire-and-forget).
function iota.hook.run(event, payload)
  local list = iota.hook.__events[event]
  if list == nil or #list == 0 then
    return
  end
  payload = payload or {}

  local order = resolve_order(list)
  if order == nil then
    iota.message("hook cycle in event '" .. event .. "'; firing in registration order")
    order = list
  end

  for _, rec in ipairs(order) do
    local ok, err = pcall(rec.fn, payload)
    if not ok then
      -- Report by handler id (DP-11), and log the text in full.
      local text = "hook handler '" .. tostring(rec.id) .. "' failed in '" .. event .. "': " .. tostring(err)
      iota.message(text)
      log("error", text)
    end
  end
end

-- Introspection: the handler ids for `event` in firing order (registration
-- order on a cycle). An unknown event yields an empty list.
function iota.hook.handlers(event)
  local list = iota.hook.__events[event]
  if list == nil then
    return {}
  end
  local order = resolve_order(list) or list
  local ids = {}
  for _, rec in ipairs(order) do
    ids[#ids + 1] = rec.id
  end
  return ids
end

-- The editor-lifecycle events fired from more than one module (`edit`,
-- `iota.buffer.open`, the jumps, session restore and recovery all fire
-- `buffer-open`) are declared here, by the bus, rather than by one of them.
iota.hook.declare("buffer-open", {
  desc = "A buffer was loaded from a file, or switched to under a path",
  payload = { "view", "buffer", "path" },
})
iota.hook.declare("buffer-save", {
  desc = "A buffer was written to its file",
  payload = { "view", "buffer", "path" },
})
iota.hook.declare("before-quit", {
  desc = "A client is about to leave (kind \"quit\") or the server to stop (\"shutdown\")",
  payload = { "kind", "client" },
})
