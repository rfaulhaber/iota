-- iota standard library (core): the multiple-cursor toolkit.
--
-- Neutral tools (keymap-state-mode.org §13), not a paradigm: packages bind these
-- to keys. They build only on the engine's selection API
-- (view:cursors / :set_selections / :extend / :add_cursor / :collapse_cursors),
-- so a vim, kakoune, or helix package reaches multi-cursor the same way without
-- patching Rust. No bindings live here.

iota.cursors = iota.cursors or {}

-- Walk boundaries forward from `start` to the last one at or before `limit`,
-- so a byte column never yields a mid-codepoint offset.
local function snap_to_boundary(buf, start, limit)
  local pos = start
  while pos < limit do
    local nb = buf:next_boundary(pos)
    if not nb or nb > limit then break end
    pos = nb
  end
  return pos
end

-- Add a collapsed cursor `delta` lines from each current cursor, at the same
-- byte column (clamped to the target line's content). v1 keeps a byte column
-- (ASCII-exact), matching the core vertical-motion simplification, but snaps the
-- result down to a char boundary so a multibyte target line never yields a
-- mid-codepoint offset (which add_cursor would reject).
local function add_vertical(ctx, delta)
  local buf = ctx.buffer
  for _, cur in ipairs(ctx.view:cursors()) do
    local line = buf:byte_to_line(cur.head)
    local col = cur.head - buf:line_to_byte(line)
    local target = line + delta
    if target >= 0 and target < buf:len_lines() then
      local start = buf:line_to_byte(target)
      local content = buf:line_content_len(target)
      local limit = start + (col < content and col or content)
      ctx.view:add_cursor(snap_to_boundary(buf, start, limit))
    end
  end
end

-- Add a cursor on the line below / above each cursor (Sublime / VS Code idiom).
function iota.cursors.add_below(ctx) add_vertical(ctx, 1) end
function iota.cursors.add_above(ctx) add_vertical(ctx, -1) end

-- Replace the cursor set with a selection over every occurrence of `needle`
-- (kakoune / helix selection-first creation). `opts` takes the search spec
-- flags (docs/search.org §2.1): regex / case_insensitive / whole_word; the
-- default is a literal, case-sensitive match. Zero-width matches are skipped —
-- an empty "selection" per match is noise, not a selection set.
function iota.cursors.select_all_matches(ctx, needle, opts)
  if not needle or #needle == 0 then return end
  opts = opts or {}
  local matches, err = ctx.buffer:find_all({
    pattern = needle,
    regex = opts.regex,
    case_insensitive = opts.case_insensitive,
    whole_word = opts.whole_word,
  })
  if not matches then
    iota.message("select-all-matches: " .. err.message)
    return
  end
  local sels = {}
  for _, m in ipairs(matches) do
    if m.to > m.from then
      sels[#sels + 1] = { anchor = m.from, head = m.to }
    end
  end
  if #sels > 0 then ctx.view:set_selections(sels) end
end

-- Decompose a rectangle into one char-wise selection per row (keymap §9.3):
-- corners `a`/`b` are `{ line, col }` in byte-column space, cols half-open
-- `[left, right)`, and the returned `{ anchor, head }` list (top row first) is
-- meant to *become* the view's cursors — blockwise-ness lives entirely in this
-- decomposition, never in a selection kind. Byte columns snap down to char
-- boundaries (the add_below v1 simplification; both upgrade to display columns
-- together). A row shorter than the left column yields a zero-width selection
-- at its line end rather than being skipped, so rows stay aligned with
-- register slots and a caret survives on every row.
function iota.cursors.block_selections(buf, a, b)
  local top, bot = math.min(a.line, b.line), math.max(a.line, b.line)
  local left, right = math.min(a.col, b.col), math.max(a.col, b.col)
  local sels = {}
  for line = top, bot do
    local start = buf:line_to_byte(line)
    local content = buf:line_content_len(line)
    local from = snap_to_boundary(buf, start, start + math.min(left, content))
    local to = snap_to_boundary(buf, from, start + math.min(right, content))
    sels[#sels + 1] = { anchor = from, head = to }
  end
  return sels
end

-- Reduce to the primary cursor (kakoune "keep primary selection").
function iota.cursors.keep_primary(ctx) ctx.view:collapse_cursors() end
