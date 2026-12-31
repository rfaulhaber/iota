-- The generic anchored panel (docs/documentation_and_polish.org DP-12..DP-14).
--
-- One panel per view reaches the client (completion.org CP-1). The engine
-- keeps a store of producers for it (hover, signature help, the code-action
-- pick, which-key), each with a fixed priority. The client sees the highest
-- live one, and completion, which keeps its own session machinery, outranks
-- all of them. A producer has one panel per view: `show` replaces its previous
-- one, and `close` removes it. Rows are styled spans against the theme and
-- have no meaning beyond their presentation.
--
-- Programmer errors (a missing producer, a malformed anchor or row) raise;
-- a view that is gone by the time a parked producer shows is not one, so
-- `show` returns false for it.

iota.panel = iota.panel or {}

iota.settings.define{
  name = "panel.max_height", type = "integer", default = 10,
  doc = "Rows a hover, signature-help or pick panel shows at most",
}
iota.settings.define{
  name = "panel.max_width", type = "integer", default = 60,
  doc = "Characters per panel row before clipping",
}

local function check_anchor(anchor)
  if anchor == "echo" then return end
  if type(anchor) == "table" then
    if math.type(anchor.offset) == "integer" and anchor.offset >= 0 then return end
    if math.type(anchor.line) == "integer" and math.type(anchor.col) == "integer"
      and anchor.line >= 0 and anchor.col >= 0 then
      return
    end
  end
  error('panel.show: spec.anchor must be { line, col }, { offset } or "echo"', 3)
end

local function check_rows(rows)
  if type(rows) ~= "table" or rows[1] == nil then
    error("panel.show: spec.rows must be a non-empty list of rows", 3)
  end
  for i, row in ipairs(rows) do
    if type(row) == "table" then
      for j, span in ipairs(row) do
        if type(span) ~= "table" or type(span[1]) ~= "string" or type(span[2]) ~= "string" then
          error(string.format("panel.show: row %d span %d must be { text, group }", i, j), 3)
        end
      end
    elseif type(row) ~= "string" then
      error(string.format("panel.show: row %d must be a string or a list of spans", i), 3)
    end
  end
end

-- Show `spec.producer`'s panel on `view`, replacing its previous one.
-- `spec`: `{ producer, anchor, rows, selected?, max_height?, max_width?,
-- sticky?, version?, priority? }`. `anchor` is `{ line, col }` (0-based,
-- scalar column), `{ offset }` (a byte offset the engine converts) or
-- `"echo"`. A row is a string (one `panel.text` span) or a list of
-- `{ text, group }` spans. `selected` is the 0-based row to mark. A
-- text-anchored panel closes by itself when the caret leaves the anchor
-- line or the buffer's version moves past `version` (default: the version
-- at show time) — DP-13; `sticky = true` opts a producer out, so it closes
-- only through `close`. The shipped producers have fixed priorities (pick
-- 80, signature 60, hover 40, which-key 20; completion, above them all,
-- never goes through here); any other producer sits at 50 unless
-- `priority` says otherwise. Returns true, or false when the view is gone.
function iota.panel.show(view, spec)
  assert(type(spec) == "table", "panel.show: spec must be a table")
  assert(type(spec.producer) == "string" and spec.producer ~= "",
    "panel.show: spec.producer must be a non-empty string")
  check_anchor(spec.anchor)
  check_rows(spec.rows)
  assert(spec.selected == nil
    or (math.type(spec.selected) == "integer" and spec.selected >= 0),
    "panel.show: spec.selected must be a non-negative integer")
  if iota.panel.__show == nil then return false end
  local scope = { buffer = view:buffer() }
  return iota.panel.__show(view, {
    producer = spec.producer,
    priority = spec.priority,
    anchor = spec.anchor,
    rows = spec.rows,
    selected = spec.selected,
    sticky = spec.sticky and true or false,
    version = spec.version,
    max_height = spec.max_height or iota.settings.get("panel.max_height", scope),
    max_width = spec.max_width or iota.settings.get("panel.max_width", scope),
  })
end

-- Close `producer`'s panel on `view`. Returns whether there was one.
function iota.panel.close(view, producer)
  assert(type(producer) == "string", "panel.close: producer must be a string")
  if iota.panel.__close == nil then return false end
  return iota.panel.__close(view, producer)
end

-- The producer whose panel `view` shows ("completion" while a session has
-- rows, else the highest-priority live producer), or nil.
function iota.panel.active(view)
  if iota.panel.__active == nil then return nil end
  return iota.panel.__active(view)
end
