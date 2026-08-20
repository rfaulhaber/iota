-- iota cua package: the release-default modeless editing model (Slice G-2).
--
-- Opt-in sibling of runtime/vim (keymap-state-mode.org §13, §14) and the
-- no-config default (decision #33). It redefines the neutral `insert` state to
-- be *selection-replacing* and carries a CUA / nano / vscode chord set —
-- shift-arrow selection, C-c/C-x/C-v clipboard, C-a select-all, C-q quit —
-- entirely in the state's own keymap, so nothing leaks into `iota.keymap.base`
-- or any sibling package (G2-1). Everything here is package policy over seams
-- that already exist: the C-3a selection API, the F-5 clipboard requests, the
-- F-4 lifecycle commands. No engine changes.
--
-- v1 gaps (G2-7): the word-step logic is duplicated from the vim package
-- (sharing it is a noted cleanup, not a blocker); no S-<page> extends, no
-- multi-cursor chords. Find landed with Phase 7 (C-f / F3 / S-F3,
-- docs/search.org §11).

local function is_space(buf, pos)
  if pos < 0 or pos >= buf:len_bytes() then return false end
  local c = buf:char_at(pos)
  return c == " " or c == "\t" or c == "\n" or c == "\r"
end

-- ── Motions: function(buf, head, count) -> to_offset, inclusive ──────────────
-- Package-local closures (not registered in iota.motion.__defs) so they never
-- leak into a sibling package's registry (G2-1). Fed to the neutral
-- iota.op.extend / iota.op.move seams exactly as vim-visual feeds its motions.

local function char_left(buf, head, count)
  local pos = head
  for _ = 1, count do pos = buf:prev_boundary(pos) or pos end
  return pos, false
end
local function char_right(buf, head, count)
  local pos = head
  for _ = 1, count do pos = buf:next_boundary(pos) or pos end
  return pos, false
end
local function line_start(buf, head, _count)
  return buf:line_to_byte(buf:byte_to_line(head)), false
end
local function line_end(buf, head, _count)
  local line = buf:byte_to_line(head)
  return buf:line_to_byte(line) + buf:line_content_len(line), false
end
local function buffer_start(_buf, _head, _count) return 0, false end
local function buffer_end(buf, _head, _count) return buf:len_bytes(), false end

-- Vertical step, holding the byte column (ASCII-exact, the cursors.lua
-- add_below v1 simplification) and snapping the result down to a char boundary
-- so a multibyte target row never yields a mid-codepoint offset. Only the
-- shift-arrow extend path needs a motion closure; the plain vertical arrows
-- lean on base's `view:move`, which tracks a preferred column.
local function vertical(down)
  return function(buf, head, count)
    local line = buf:byte_to_line(head)
    local col = head - buf:line_to_byte(line)
    local target = down and math.min(line + count, buf:len_lines() - 1)
                        or  math.max(line - count, 0)
    local start = buf:line_to_byte(target)
    local content = buf:line_content_len(target)
    local limit = start + math.min(col, content)
    local pos = start
    while pos < limit do
      local nb = buf:next_boundary(pos)
      if not nb or nb > limit then break end
      pos = nb
    end
    return pos, false
  end
end

-- Word step (G2-3): whitespace-class only (v1), duplicated from the vim
-- package's `w`/`b`. Forward lands on the start of the next word; backward on
-- the start of the current / previous word.
local function word_forward(buf, head, count)
  local pos, len = head, buf:len_bytes()
  for _ = 1, count do
    while pos < len and not is_space(buf, pos) do pos = buf:next_boundary(pos) or len end
    while pos < len and is_space(buf, pos) do pos = buf:next_boundary(pos) or len end
  end
  return pos, false
end
local function word_backward(buf, head, count)
  local pos = head
  for _ = 1, count do
    pos = buf:prev_boundary(pos) or 0
    while pos > 0 and is_space(buf, pos) do pos = buf:prev_boundary(pos) or 0 end
    while pos > 0 do
      local pb = buf:prev_boundary(pos) or 0
      if is_space(buf, pb) then break end
      pos = pb
    end
  end
  return pos, false
end

-- ── Selections ──────────────────────────────────────────────────────────────

local function has_selection(ctx)
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.anchor ~= cur.head then return true end
  end
  return false
end

-- Delete every non-collapsed selection as one batch (one undo node), collapsing
-- each caret to its selection start. Selections are half-open [min, max) like
-- everywhere else in the engine.
local function delete_selections(ctx)
  local edits, carets = {}, {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local from = math.min(cur.anchor, cur.head)
    local to = math.max(cur.anchor, cur.head)
    if from < to then edits[#edits + 1] = { op = "delete", start = from, ["end"] = to } end
    carets[i] = from
  end
  ctx.view:apply_operator(edits, carets)
end

-- Delete each caret's whole line including its trailing newline (or, on the
-- last line, the preceding one) so the line count drops — the cut counterpart
-- of the linewise copy. One undo node; mirrors iota.op.region_linewise.
local function delete_current_lines(ctx)
  local buf = ctx.buffer
  local edits, carets = {}, {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local line = buf:byte_to_line(cur.head)
    local from = buf:line_to_byte(line)
    local last, to = line + 1, nil
    if last < buf:len_lines() then
      to = buf:line_to_byte(last)
    else
      to = buf:len_bytes()
      if from > 0 then from = from - 1 end
    end
    if from < to then edits[#edits + 1] = { op = "delete", start = from, ["end"] = to } end
    carets[i] = from
  end
  ctx.view:apply_operator(edits, carets)
end

-- Self-insert `text`, replacing any selection first (G2-2). With a selection
-- the delete and the insert land in one undo node — the D-2 begin/end group the
-- vim package uses for `cw` — so a single undo restores the replaced text along
-- with the selection's original contents. With no selection this is base's
-- plain coalescing self-insert.
local function insert_replacing(ctx, text)
  if text == nil or #text == 0 then return end
  if has_selection(ctx) then
    ctx.view:begin_undo_group()
    delete_selections(ctx)
    ctx.view:insert(text)
    ctx.view:end_undo_group()
  else
    ctx.view:insert(text, { coalesce = true })
  end
end

-- Paste `slots` at each caret, replacing any selection first, as one undo node
-- (G2-4). Charwise text inserts at the caret; a linewise grab opens a line
-- above the caret's line (the vscode line-paste affordance). Slot i → cursor i
-- when the counts match (MC-5), else the slots join.
local function paste_replacing(ctx, slots, linewise)
  ctx.view:begin_undo_group()
  if has_selection(ctx) then delete_selections(ctx) end
  local buf = ctx.buffer
  local cursors = ctx.view:cursors()
  local edits, carets = {}, {}
  for i, cur in ipairs(cursors) do
    local text = slots[i]
    if text == nil or #slots ~= #cursors then
      text = table.concat(slots, linewise and "\n" or "")
    end
    if linewise then
      local at = buf:line_to_byte(buf:byte_to_line(cur.head))
      edits[#edits + 1] = { op = "insert", at = at, text = text .. "\n" }
      carets[i] = at
    else
      edits[#edits + 1] = { op = "insert", at = cur.head, text = text }
      carets[i] = cur.head
    end
  end
  ctx.view:apply_operator(edits, carets)
  ctx.view:end_undo_group()
end

-- ── Clipboard (G2-4) ─────────────────────────────────────────────────────────

-- Grab each cursor's selection text; with no selection, the whole current line
-- (linewise — the vscode "copy line" affordance). Returns slots (one per
-- cursor, MC-5) and the linewise flag.
local function grab(ctx)
  local buf = ctx.buffer
  local cursors = ctx.view:cursors()
  if has_selection(ctx) then
    local slots = {}
    for i, cur in ipairs(cursors) do
      slots[i] = buf:slice(math.min(cur.anchor, cur.head), math.max(cur.anchor, cur.head))
    end
    return slots, false
  end
  local slots = {}
  for i, cur in ipairs(cursors) do
    local line = buf:byte_to_line(cur.head)
    local from = buf:line_to_byte(line)
    slots[i] = buf:slice(from, from + buf:line_content_len(line))
  end
  return slots, true
end

-- Copy / cut fan the grab out to *both* the system clipboard (fire-and-forget,
-- P4-22) and the neutral unnamed register (G2-4): a client may decline
-- clipboard reads (the TUI has no read handler yet), so the register guarantees
-- copy→paste round-trips in-session, while external clipboard content wins
-- whenever the client can supply it. The trailing-"\n" sentinel marks a
-- linewise grab, matching the vim F-5 heuristic paste reads back.
local function write_out(slots, linewise)
  local joined = table.concat(slots, "\n")
  if linewise then joined = joined .. "\n" end
  iota.clipboard.write(joined)
  iota.register.set('"', slots, linewise)
end

local function copy(ctx)
  local slots, linewise = grab(ctx)
  write_out(slots, linewise)
end

local function cut(ctx)
  local had_selection = has_selection(ctx)
  local slots, linewise = grab(ctx)
  write_out(slots, linewise)
  if had_selection then delete_selections(ctx) else delete_current_lines(ctx) end
end

local function paste(ctx)
  -- Read the client's clipboard (yields, P4-21): the command demotes and
  -- resumes with the text, or nil if the client declined / has no clipboard.
  local text = iota.clipboard.read()
  local slots, linewise
  if text ~= nil then
    -- Trailing "\n" ⇒ linewise, matching the copy sentinel and vim's own
    -- clipboard heuristic. Strip it so the linewise paste re-adds it.
    linewise = text:sub(-1) == "\n"
    if linewise then text = text:sub(1, -2) end
    slots = { text }
  else
    -- No client clipboard: fall back to the unnamed register an in-session
    -- copy/cut wrote, so copy→paste always round-trips.
    slots, linewise = iota.register.get('"')
  end
  if not slots or #slots == 0 then
    iota.message("clipboard empty")
    return
  end
  paste_replacing(ctx, slots, linewise)
end

-- ── Plain motion ──────────────────────────────────────────────────────────────

-- Plain arrow: collapse any selection, then move one unit through base's
-- `view:move` (which tracks a preferred column for vertical motion). Explicit
-- in-state (G2-3) so cua owns arrow behavior rather than leaning on base's
-- fallthrough.
local function collapse_move(ctx, dir)
  ctx.view:collapse_selections()
  ctx.view:move(dir)
end

-- ── The selection-replacing insert state (G2-2) ──────────────────────────────
-- Like vim, cua redefines base's `insert` state — but stays there (modeless).
-- Its fallback / commit replace a selection before inserting, and its keymap
-- carries every cua chord, so nothing pollutes iota.keymap.base (G2-1). C-s
-- (save), C-z/C-y (undo/redo), <cr>/<tab> and the rest fall through to base.

iota.state.define("insert", {
  cursor = "bar",
  -- Typed text and committed (paste / IME) batches both replace a selection.
  fallback = function(ctx) insert_replacing(ctx, ctx.text) end,
  commit = function(ctx) insert_replacing(ctx, ctx.text) end,
  keymaps = {
    -- Shift-arrow selection (G2-3): extend through the neutral op seam; a
    -- collapsed caret leaves its anchor here, so the first press anchors it.
    ["S-<left>"]  = { run = function(ctx) iota.op.extend(ctx, char_left) end },
    ["S-<right>"] = { run = function(ctx) iota.op.extend(ctx, char_right) end },
    ["S-<up>"]    = { run = function(ctx) iota.op.extend(ctx, vertical(false)) end },
    ["S-<down>"]  = { run = function(ctx) iota.op.extend(ctx, vertical(true)) end },
    ["S-<home>"]  = { run = function(ctx) iota.op.extend(ctx, line_start) end },
    ["S-<end>"]   = { run = function(ctx) iota.op.extend(ctx, line_end) end },
    -- Ctrl-arrow word move; Ctrl-Shift-arrow word extend. Canonical token
    -- order is ctrl-before-shift (`C-S-<left>`), per the server's key_token.
    ["C-<left>"]    = { run = function(ctx) iota.op.move(ctx, word_backward) end },
    ["C-<right>"]   = { run = function(ctx) iota.op.move(ctx, word_forward) end },
    ["C-S-<left>"]  = { run = function(ctx) iota.op.extend(ctx, word_backward) end },
    ["C-S-<right>"] = { run = function(ctx) iota.op.extend(ctx, word_forward) end },
    -- Plain arrows collapse then move (G2-3), overriding base's in-state.
    ["<left>"]  = { run = function(ctx) collapse_move(ctx, "left") end },
    ["<right>"] = { run = function(ctx) collapse_move(ctx, "right") end },
    ["<up>"]    = { run = function(ctx) collapse_move(ctx, "up") end },
    ["<down>"]  = { run = function(ctx) collapse_move(ctx, "down") end },
    -- Buffer ends (G2-3).
    ["C-<home>"] = { run = function(ctx) iota.op.move(ctx, buffer_start) end },
    ["C-<end>"]  = { run = function(ctx) iota.op.move(ctx, buffer_end) end },
    -- <esc> drops the selection but stays in insert — cua is modeless (G2-2).
    ["<esc>"] = { run = function(ctx) ctx.view:collapse_selections() end },
    -- Backspace / forward-delete remove a selection when there is one, else the
    -- base character delete. The state map wins over base, so the non-selection
    -- fallthrough is replicated here rather than left to base (G2-3).
    ["<bs>"] = { run = function(ctx)
      if has_selection(ctx) then delete_selections(ctx) else ctx.view:delete_backward() end
    end },
    ["<del>"] = { run = function(ctx)
      if has_selection(ctx) then delete_selections(ctx) else ctx.view:delete_forward() end
    end },
    -- Select-all (G2-3): one selection spanning the whole buffer.
    ["C-a"] = { run = function(ctx)
      ctx.view:set_selections({ { anchor = 0, head = ctx.buffer:len_bytes() } })
    end },
    -- Clipboard (G2-4).
    ["C-c"] = { run = function(ctx) copy(ctx) end },
    ["C-x"] = { run = function(ctx) cut(ctx) end },
    ["C-v"] = { run = function(ctx) paste(ctx) end },
    -- Open / quit (G2-5). C-o runs the F-5 `edit` command (bare → prompt);
    -- C-q runs the F-4 `quit` command (server-side session shutdown).
    ["C-o"] = { run = "edit" },
    ["C-q"] = { run = "quit" },
    -- Find (Phase 7, docs/search.org §11) — the C-f the G2-7 shipped-state
    -- notes reserved. F3 / S-F3 repeat, the Windows/VS Code idiom; the match
    -- lands selected, so typing replaces it (the cua insert state's rule).
    ["C-f"] = { run = function(ctx) iota.search.start(ctx, { prefix = "Find: " }) end },
    ["<f3>"] = { run = "search-next" },
    ["S-<f3>"] = { run = "search-prev" },
  },
})

-- One-time discoverability hint (G2-6): the nano-style key legend until a real
-- help surface exists. Runs once when the package loads (require caches it).
iota.status("C-s save · C-o open · C-f find · C-q quit")
