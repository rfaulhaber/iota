-- iota standard library (core): the data codec for the editor's own files
-- (docs/workspaces_sessions.org WS-9).
--
-- A session or any other state file is a Lua chunk that returns one table —
-- the configuration language is the data language (decision 13). `serialize`
-- emits a deterministic chunk (sorted keys, stable number formatting) over
-- nil, booleans, finite numbers, strings and acyclic tables, and raises on
-- anything else, so a file never silently drops a field. `deserialize` loads
-- that chunk as text with an empty environment: table constructors and
-- literals need no globals, and a file that tries to call anything fails
-- instead of running.

local KEYWORDS = {}
for word in ("and break do else elseif end false for function goto if in local "
  .. "nil not or repeat return then true until while"):gmatch("%S+") do
  KEYWORDS[word] = true
end

local function is_identifier(s)
  return type(s) == "string" and s:match("^[%a_][%w_]*$") ~= nil and not KEYWORDS[s]
end

local function format_number(n)
  if math.type(n) == "integer" then return string.format("%d", n) end
  if n ~= n or n == math.huge or n == -math.huge then
    error("serialize: cannot serialize a non-finite number")
  end
  local text = string.format("%.17g", n)
  -- "%.17g" drops the point from a whole float; keep it a float on reload.
  if not text:find("[%.eEn]") then text = text .. ".0" end
  return text
end

local TYPE_RANK = { number = 1, string = 2, boolean = 3 }

-- Keys other than the array run, in a stable order: numbers, then strings,
-- then booleans, each ascending.
local function sorted_keys(t, array_len)
  local keys = {}
  for k in pairs(t) do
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
  while t[n + 1] ~= nil do n = n + 1 end
  return n
end

local write_value

local function write_table(t, out, indent, seen)
  if seen[t] then error("serialize: cycle") end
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
    write_value(t[i], out, inner, seen)
    out[#out + 1] = ",\n"
  end
  for _, k in ipairs(keys) do
    out[#out + 1] = inner
    if is_identifier(k) then
      out[#out + 1] = k
    else
      out[#out + 1] = "["
      write_value(k, out, inner, seen)
      out[#out + 1] = "]"
    end
    out[#out + 1] = " = "
    write_value(t[k], out, inner, seen)
    out[#out + 1] = ",\n"
  end
  out[#out + 1] = indent .. "}"
  seen[t] = nil
end

write_value = function(v, out, indent, seen)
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
    write_table(v, out, indent, seen)
  else
    error("serialize: cannot serialize a " .. kind)
  end
end

-- The chunk text for `value`: `return <literal>` plus a newline. Raises on a
-- function, userdata, thread, non-finite number, unsupported key or cycle.
function iota.serialize(value)
  local out = { "return " }
  write_value(value, out, "", {})
  out[#out + 1] = "\n"
  return table.concat(out)
end

-- The value a chunk from `serialize` returns, or `nil, err` when the text
-- does not parse, is not pure data, or raises. Text-only, empty environment.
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
  return value
end
