-- iota standard library (core): the data codec for the editor's own files
-- (docs/workspaces_sessions.org).
--
-- A session or any other state file is a Lua chunk that returns one table, so
-- the configuration language is also the data language.
-- `serialize` emits a deterministic chunk (sorted keys, stable number
-- formatting) over nil, booleans, finite numbers, strings and acyclic tables,
-- and raises on anything else, so a file never silently drops a field.
-- `deserialize` loads that chunk as text with an empty environment: table
-- constructors and literals need no globals, and a file that tries to call
-- anything fails instead of running.

local KEYWORDS = {}
for word in ("and break do else elseif end false for function goto if in local "
  .. "nil not or repeat return then true until while"):gmatch("%S+") do
  KEYWORDS[word] = true
end

local function is_identifier(s)
  return type(s) == "string" and s:match("^[%a_][%w_]*$") ~= nil and not KEYWORDS[s]
end

-- Numbers read back with the subtype they had, in decimal. An integer is
-- `%d`, except `math.mininteger`, whose decimal spelling lexes as a float,
-- so it takes `%q`'s hexadecimal form. A float has 17 significant digits,
-- enough to read back as the same value, and is kept a float when it is whole
-- (`1.0`, not `1`); the infinities are the literal Lua reads back as such. NaN
-- has no literal and would come back as an expression, and a data file holds
-- values only.
local function format_number(n)
  if math.type(n) == "integer" then
    if n == math.mininteger then return string.format("%q", n) end
    return string.format("%d", n)
  end
  if n ~= n then error("serialize: cannot serialize NaN") end
  if n == math.huge then return "1e9999" end
  if n == -math.huge then return "-1e9999" end
  local text = string.format("%.17g", n)
  if not text:find("[%.eE]") then text = text .. ".0" end
  return text
end

-- Nesting is bounded well under the interpreter's C-stack limit, so a file
-- `serialize` writes is one `deserialize` can read back.
local MAX_DEPTH = 100

local TYPE_RANK = { number = 1, string = 2, boolean = 3 }

-- Keys other than the array run, in a stable order: numbers, then strings,
-- then booleans, each ascending.
local function sorted_keys(t, array_len)
  local keys = {}
  for k in next, t do
    local skip = math.type(k) == "integer" and k >= 1 and k <= array_len
    if not skip then
      if not TYPE_RANK[type(k)] then
        error("serialize: unsupported key type " .. type(k))
      end
      keys[#keys + 1] = k
    end
  end
  table.sort(keys, function(a, b)
    local ra, rb = TYPE_RANK[type(a)], TYPE_RANK[type(b)]
    if ra ~= rb then return ra < rb end
    if ra == 3 then return (not a) and b end
    return a < b
  end)
  return keys
end

local function array_len(t)
  local n = 0
  while rawget(t, n + 1) ~= nil do n = n + 1 end
  return n
end

local write_value

local function write_table(t, out, indent, seen, depth)
  if seen[t] then error("serialize: cycle") end
  if getmetatable(t) ~= nil then
    error("serialize: cannot serialize a table with a metatable")
  end
  if depth > MAX_DEPTH then error("serialize: nesting deeper than " .. MAX_DEPTH) end
  seen[t] = true
  local n = array_len(t)
  local keys = sorted_keys(t, n)
  if n == 0 and #keys == 0 then
    out[#out + 1] = "{}"
    seen[t] = nil
    return
  end
  local inner = indent .. "  "
  out[#out + 1] = "{\n"
  for i = 1, n do
    out[#out + 1] = inner
    write_value(rawget(t, i), out, inner, seen, depth + 1)
    out[#out + 1] = ",\n"
  end
  for _, k in ipairs(keys) do
    out[#out + 1] = inner
    if is_identifier(k) then
      out[#out + 1] = k
    else
      out[#out + 1] = "["
      write_value(k, out, inner, seen, depth + 1)
      out[#out + 1] = "]"
    end
    out[#out + 1] = " = "
    write_value(rawget(t, k), out, inner, seen, depth + 1)
    out[#out + 1] = ",\n"
  end
  out[#out + 1] = indent .. "}"
  seen[t] = nil
end

write_value = function(v, out, indent, seen, depth)
  local kind = type(v)
  if kind == "nil" then
    out[#out + 1] = "nil"
  elseif kind == "boolean" then
    out[#out + 1] = tostring(v)
  elseif kind == "number" then
    out[#out + 1] = format_number(v)
  elseif kind == "string" then
    out[#out + 1] = string.format("%q", v)
  elseif kind == "table" then
    write_table(v, out, indent, seen, depth)
  else
    error("serialize: cannot serialize a " .. kind)
  end
end

-- The chunk text for `value`: `return <literal>` plus a newline. Raises on a
-- function, userdata, thread, NaN, a table with a metatable, an unsupported
-- key, a cycle, or nesting past the depth cap.
function iota.serialize(value)
  local out = { "return " }
  write_value(value, out, "", {}, 0)
  out[#out + 1] = "\n"
  return table.concat(out)
end

-- The value a chunk from `serialize` returns, or `nil, err` when the text
-- does not parse, returns nothing, or raises. Text-only, with an empty
-- environment: no global is reachable, so a file can build values but cannot
-- call into the editor. String methods and plain loops are still Lua, so a
-- hostile file in one's own state directory can waste time but cannot act.
function iota.deserialize(text)
  if type(text) ~= "string" then
    return nil, "deserialize: text must be a string"
  end
  local chunk, err = load(text, "=data", "t", {})
  if not chunk then
    return nil, err
  end
  local ok, value = pcall(chunk)
  if not ok then
    return nil, tostring(value)
  end
  if value == nil then
    return nil, "deserialize: the chunk returned no value"
  end
  return value
end
