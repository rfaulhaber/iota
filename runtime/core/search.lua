-- iota standard library (core): search (docs/search.md).
--
-- Slice SR-1 carries the query-builder surface; the incremental-search
-- session and `search` state (docs/search.md §6) land with Slice SR-3 and
-- extend this module. Neutral tools (keymap-state-mode.md §13): no bindings
-- live here.

iota.search = iota.search or {}

-- Fluent query builder (docs/search.md §4): sugar over the plain spec table
-- that `buffer:find_all` / `buffer:find` / `buffer:replace_all` accept. The
-- built data lives under `.spec` so method names can never collide with spec
-- fields; the Rust boundary accepts either a builder or a bare spec table.
local Query = {}
Query.__index = Query

-- Create an empty query. Chain the methods below, then pass the builder (or
-- any table with the same fields) to a buffer search method:
--   buffer:find_all(iota.query():regex("fn\\s+(\\w+)"):case_insensitive())
function iota.query()
  return setmetatable({ spec = { pattern = "" } }, Query)
end

-- Match `pattern` as literal text.
function Query:literal(pattern)
  self.spec.pattern = pattern
  self.spec.regex = false
  return self
end

-- Match `pattern` as a regular expression (Rust `regex` crate syntax).
function Query:regex(pattern)
  self.spec.pattern = pattern
  self.spec.regex = true
  return self
end

function Query:case_insensitive()
  self.spec.case_insensitive = true
  return self
end

-- Match only at word boundaries.
function Query:whole_word()
  self.spec.whole_word = true
  return self
end

-- Restrict execution to the byte range [from, to). Range edges act as text
-- boundaries for anchors and \b (docs/search.md §3).
function Query:in_range(from, to)
  self.spec.in_range = { from = from, to = to }
  return self
end
