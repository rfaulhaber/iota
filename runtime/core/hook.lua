-- iota standard library (core): the typed hook system — a neutral event bus.
--
-- Like `command`/`keymap`, this is a *tool* loaded by every iota regardless of
-- paradigm (Dispatcher::install → keymap install). An event is just a string
-- key; many handlers register under it with optional `after`/`before` id
-- dependencies, `run` fires them in a stable topological order, and a failing
-- handler is isolated so its siblings still run (DESIGN §8.3). Handlers are
-- plain synchronous Lua — one that yields simply demotes the firing command
-- (the §4.2 two-domain rule), no special machinery here.

iota.hook = iota.hook or {}
-- event name → array of handler records `{ id, fn, after, before }` in
-- registration order (the topological-sort tiebreaker).
iota.hook.__events = iota.hook.__events or {}
iota.hook.__auto = iota.hook.__auto or 0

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
-- `after`/`before` edges form a cycle — the caller falls back to registration
-- order. Kahn's algorithm, always picking the lowest registration index among
-- ready nodes so registration order is the tiebreaker (and the order when there
-- are no deps at all). Dependencies naming an unregistered id are ignored.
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
      iota.message("hook handler error in '" .. event .. "': " .. tostring(err))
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
