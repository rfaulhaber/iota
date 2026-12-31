-- iota cua package: the release-default modeless editing model (Slice G-2).
--
-- Opt-in sibling of runtime/vim (keymap-state-mode.org §13, §14) and the
-- no-config default (decision #33). It redefines the neutral `insert` state to
-- be *selection-replacing* and defines a CUA / nano / vscode chord set
-- (shift-arrow selection, C-c/C-x/C-v clipboard, C-a select-all, C-q quit)
-- entirely in the state's own keymap, so nothing leaks into `iota.keymap.base`
-- or any sibling package (G2-1). Everything here is package policy over APIs
-- that already exist, with no engine changes: the C-3a selection API, the F-5
-- clipboard requests, the F-4 lifecycle commands.
--
-- v1 gaps (G2-7; K-8 resolved the word-step duplication): no S-<page> extends,
-- no multi-cursor chords. Find is on C-f / F3 / S-F3 (Phase 7,
-- docs/search.org §11).

-- ── Motions: function(buf, head, count) -> to_offset, inclusive ──────────────
-- Package-local closures (not registered in iota.motion.__defs) so they never
-- leak into a sibling package's registry (G2-1). They are passed to the
-- neutral iota.op.extend / iota.op.move seams the same way vim-visual passes
-- its motions.

local function char_left(buf, head, count)
  local pos = head
  for _ = 1, count do
    if pos == 0 then break end
    pos = buf:prev_boundary(pos) or 0
  end
  return pos, false
end
local function char_right(buf, head, count)
  local pos = head
  for _ = 1, count do
    local after = buf:next_boundary(pos)
    if not after then break end
    pos = after
  end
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
-- use base's `view:move`, which tracks a preferred column.
local function vertical(down)
  return function(buf, head, count)
    local line = buf:byte_to_line(head)
    local col = head - buf:line_to_byte(line)
    local target = down and math.min(line + count, buf:len_lines() - 1)
                        or  math.max(line - count, 0)
    local start = buf:line_to_byte(target)
    local content = buf:line_content_len(target)
    return buf:snap_to_boundary(start + math.min(col, content)), false
  end
end

-- Word step (G2-3): whitespace-class only, over the K-8 scanner shared with
-- vim's `W`/`B`. Forward lands on the start of the next word; backward on
-- the start of the current / previous word.
local function word_forward(buf, head, count)
  local pos = head
  for _ = 1, count do
    local after = iota.text.next_word_start(buf, pos, "WORD")
    if after == pos then break end
    pos = after
  end
  return pos, false
end
local function word_backward(buf, head, count)
  local pos = head
  for _ = 1, count do
    local before = iota.text.prev_word_start(buf, pos, "WORD")
    if before == pos then break end
    pos = before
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
-- last line, the preceding one) so the line count drops. This is the cut
-- counterpart of the linewise copy. One undo node; mirrors
-- iota.op.region_linewise.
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
-- the delete and the insert go into one undo node (the D-2 begin/end group the
-- vim package uses for `cw`), so a single undo restores the replaced text
-- along with the selection's original contents. With no selection this is
-- base's plain coalescing self-insert.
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
-- above the caret's line (as vscode pastes a line). Slot i goes to cursor i
-- when the counts match (MC-5); otherwise every cursor gets all the slots
-- joined.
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

-- What `token` is bound to beneath this state's map: a context with no state
-- limits the walk to the buffer's modes (when a buffer is given) and base.
local function beneath(token, view, buffer)
  return iota.keymap.walk({ view = view, buffer = buffer }, { token }).run
end

-- `<cr>` / `<tab>`: a selection is replaced, as typing replaces it, and the key
-- then does what it does beneath this state. With nothing selected, the guard
-- is false when a mode binds the key, so the key falls through to that binding
-- and help names what will run.
local function replacing(token, desc)
  return {
    when = function(ctx)
      return has_selection(ctx)
        or beneath(token, ctx.view, ctx.buffer) == beneath(token, ctx.view)
    end,
    run = function(ctx)
      local selected = has_selection(ctx)
      if selected then
        ctx.view:begin_undo_group()
        delete_selections(ctx)
      end
      local plain = beneath(token, ctx.view, ctx.buffer)
      if plain then plain(ctx) end
      if selected then ctx.view:end_undo_group() end
    end,
    desc = desc,
  }
end

-- ── Clipboard (G2-4) ─────────────────────────────────────────────────────────

-- Grab each cursor's selection text; with no selection, the whole current line
-- (linewise, like vscode's "copy line"). Returns slots (one per cursor, MC-5)
-- and the linewise flag.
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

-- Copy / cut send the grabbed text to *both* the system clipboard
-- (fire-and-forget, P4-22) and the neutral unnamed register (G2-4): a client
-- may decline clipboard reads (the TUI has no read handler yet), so the
-- register guarantees that copy then paste works within a session, while
-- external clipboard content is used whenever the client can supply it. A
-- trailing "\n" marks a linewise grab, matching the vim F-5 heuristic that
-- paste applies when it reads the text back.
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
    -- A trailing "\n" means linewise, matching the copy sentinel and vim's own
    -- clipboard heuristic. Strip it because the linewise paste adds it back.
    linewise = text:sub(-1) == "\n"
    if linewise then text = text:sub(1, -2) end
    slots = { text }
  else
    -- No client clipboard: fall back to the unnamed register an in-session
    -- copy/cut wrote, so a paste after a copy always gets the text back.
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
-- `view:move` (which tracks a preferred column for vertical motion). The
-- binding is explicit in this state (G2-3), so cua defines arrow behavior
-- itself instead of relying on base's fallthrough.
local function collapse_move(ctx, dir)
  ctx.view:collapse_selections()
  ctx.view:move(dir)
end

-- ── The selection-replacing insert state (G2-2) ──────────────────────────────
-- Like vim, cua redefines base's `insert` state, but it stays there
-- (modeless). Its fallback / commit replace a selection before inserting, and
-- its keymap holds every cua chord, so iota.keymap.base is left unchanged
-- (G2-1). C-s (save), C-z/C-y (undo/redo) and the rest fall through to base.

iota.state.define("insert", {
  cursor = "bar",
  -- Typed text and committed (paste / IME) batches both replace a selection.
  fallback = function(ctx) insert_replacing(ctx, ctx.text) end,
  commit = function(ctx) insert_replacing(ctx, ctx.text) end,
  keymaps = {
    -- Shift-arrow selection (G2-3): extend through the neutral op seam; a
    -- collapsed caret leaves its anchor here, so the first press anchors it.
    ["S-<left>"]  = { run = function(ctx) iota.op.extend(ctx, char_left) end,
      desc = "Extend the selection left" },
    ["S-<right>"] = { run = function(ctx) iota.op.extend(ctx, char_right) end,
      desc = "Extend the selection right" },
    ["S-<up>"]    = { run = function(ctx) iota.op.extend(ctx, vertical(false)) end,
      desc = "Extend the selection up a line" },
    ["S-<down>"]  = { run = function(ctx) iota.op.extend(ctx, vertical(true)) end,
      desc = "Extend the selection down a line" },
    ["S-<home>"]  = { run = function(ctx) iota.op.extend(ctx, line_start) end,
      desc = "Extend the selection to the start of the line" },
    ["S-<end>"]   = { run = function(ctx) iota.op.extend(ctx, line_end) end,
      desc = "Extend the selection to the end of the line" },
    -- Ctrl-arrow word move; Ctrl-Shift-arrow word extend. Canonical token
    -- order is ctrl-before-shift (`C-S-<left>`), per the server's key_token.
    ["C-<left>"]    = { run = function(ctx) iota.op.move(ctx, word_backward) end,
      desc = "Move to the previous word" },
    ["C-<right>"]   = { run = function(ctx) iota.op.move(ctx, word_forward) end,
      desc = "Move to the next word" },
    ["C-S-<left>"]  = { run = function(ctx) iota.op.extend(ctx, word_backward) end,
      desc = "Extend the selection to the previous word" },
    ["C-S-<right>"] = { run = function(ctx) iota.op.extend(ctx, word_forward) end,
      desc = "Extend the selection to the next word" },
    -- Plain arrows collapse then move (G2-3), overriding base's in-state.
    ["<left>"]  = { run = function(ctx) collapse_move(ctx, "left") end, desc = "Move left" },
    ["<right>"] = { run = function(ctx) collapse_move(ctx, "right") end, desc = "Move right" },
    ["<up>"]    = { run = function(ctx) collapse_move(ctx, "up") end, desc = "Move up a line" },
    ["<down>"]  = { run = function(ctx) collapse_move(ctx, "down") end, desc = "Move down a line" },
    -- Buffer ends (G2-3).
    ["C-<home>"] = { run = function(ctx) iota.op.move(ctx, buffer_start) end,
      desc = "Move to the start of the buffer" },
    ["C-<end>"]  = { run = function(ctx) iota.op.move(ctx, buffer_end) end,
      desc = "Move to the end of the buffer" },
    -- <esc> drops the selection but stays in insert: cua is modeless (G2-2).
    ["<esc>"] = { run = function(ctx) ctx.view:collapse_selections() end, desc = "Drop the selection" },
    -- Backspace / forward-delete remove a selection when there is one;
    -- otherwise they do base's character delete. The state map takes
    -- precedence over base, so the non-selection fallthrough is replicated
    -- here rather than left to base (G2-3).
    ["<bs>"] = { run = function(ctx)
      if has_selection(ctx) then delete_selections(ctx) else ctx.view:delete_backward() end
    end, desc = "Delete the selection, or the character before the caret" },
    ["<del>"] = { run = function(ctx)
      if has_selection(ctx) then delete_selections(ctx) else ctx.view:delete_forward() end
    end, desc = "Delete the selection, or the character after the caret" },
    ["<cr>"]  = replacing("<cr>", "Insert a newline, replacing any selection"),
    ["<tab>"] = replacing("<tab>", "Insert a tab, replacing any selection"),
    -- Select-all (G2-3): one selection spanning the whole buffer.
    ["C-a"] = { run = function(ctx)
      ctx.view:set_selections({ { anchor = 0, head = ctx.buffer:len_bytes() } })
    end, desc = "Select the whole buffer" },
    -- Clipboard (G2-4).
    ["C-c"] = { run = function(ctx) copy(ctx) end, desc = "Copy the selection" },
    ["C-x"] = { run = function(ctx) cut(ctx) end, desc = "Cut the selection" },
    ["C-v"] = { run = function(ctx) paste(ctx) end, desc = "Paste" },
    -- Open / quit (G2-5). C-o runs the F-5 `edit` command, which prompts for
    -- a path when given none; C-q runs the F-4 `quit` command (server-side
    -- session shutdown).
    ["C-o"] = { run = "edit" },
    ["C-q"] = { run = "quit" },
    -- Find (Phase 7, docs/search.org §11), on the C-f that the G2-7
    -- shipped-state notes reserved. F3 / S-F3 repeat, as in Windows and VS
    -- Code; the match is left selected, so typing replaces it (the cua insert
    -- state's rule).
    ["C-f"] = { run = function(ctx) iota.search.start(ctx, { prefix = "Find: " }) end,
      desc = "Find text incrementally" },
    ["<f3>"] = { run = "search-next" },
    ["S-<f3>"] = { run = "search-prev" },
    -- Help and the command line (docs/documentation_and_polish.org DP-9):
    -- F1 is the help key of every platform's menus, and M-x, which is free
    -- here because the modifier is Ctrl, is the chord people try when nothing
    -- else works. The command line uses the neutral whitespace parse.
    ["<f1>"] = { run = "help" },
    ["M-x"] = { run = "command-line" },
  },
})

-- The find bar's toggles (docs/search.org §6): Alt+R regex, Alt+C match
-- case, Alt+W whole word, which are the chords VS Code's find widget shows.
-- They are in the search state's own map, so they exist only while finding.
do
  local search = iota.state.keymap("search")
  search["M-r"] = { run = "search-toggle-regex" }
  search["M-c"] = { run = "search-toggle-case" }
  search["M-w"] = { run = "search-toggle-word" }
end

-- One-time discoverability hint (G2-6): the nano-style key legend until a real
-- help surface exists. Runs once when the package loads (require caches it).
iota.status("C-s save · C-o open · C-f find · C-q quit · F1 help")
