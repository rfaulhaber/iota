-- iota vim package: a verb→object modal model over the neutral core.
--
-- Opt-in (keymap-state-mode.md §13): loaded on top of runtime/core + runtime/base
-- when a user wants vim-style editing. It adds the `normal` and `operator-pending`
-- states, concrete WORD motions / text objects / operators, and the bindings —
-- all in terms of the core toolbox, never patching Rust. An emacs or kakoune
-- package is a sibling that does *not* load this.
--
-- v1 simplifications: WORD motions are whitespace-delimited (not word-class
-- aware), and `cw` deletes the trailing space (no `cw`→`ce` special case).

local function is_space(buf, pos)
  if pos < 0 or pos >= buf:len_bytes() then return false end
  local c = buf:char_at(pos)
  return c == " " or c == "\t" or c == "\n" or c == "\r"
end

-- ── Motions: function(buf, head, count) -> to_offset, inclusive ──────────────

iota.motion.define("l", function(buf, head, count)
  local pos = head
  for _ = 1, count do pos = buf:next_boundary(pos) or pos end
  return pos, false
end)
iota.motion.define("h", function(buf, head, count)
  local pos = head
  for _ = 1, count do pos = buf:prev_boundary(pos) or pos end
  return pos, false
end)
iota.motion.define("0", function(buf, head, _count)
  return buf:line_to_byte(buf:byte_to_line(head)), false
end)
iota.motion.define("$", function(buf, head, _count)
  local line = buf:byte_to_line(head)
  return buf:line_to_byte(line) + buf:line_content_len(line), false
end)
iota.motion.define("w", function(buf, head, count)
  local pos, len = head, buf:len_bytes()
  for _ = 1, count do
    while pos < len and not is_space(buf, pos) do pos = buf:next_boundary(pos) or len end
    while pos < len and is_space(buf, pos) do pos = buf:next_boundary(pos) or len end
  end
  return pos, false
end)
iota.motion.define("e", function(buf, head, count)
  local pos, len = head, buf:len_bytes()
  for _ = 1, count do
    pos = buf:next_boundary(pos) or len
    while pos < len and is_space(buf, pos) do pos = buf:next_boundary(pos) or len end
    while pos < len do
      local nb = buf:next_boundary(pos) or len
      if nb >= len or is_space(buf, nb) then break end
      pos = nb
    end
  end
  return pos, true
end)
iota.motion.define("b", function(buf, head, count)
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
end)

-- ── Text objects: function(buf, head) -> { from, to } ───────────────────────

iota.textobject.define("iw", function(buf, head)
  local len, on_space = buf:len_bytes(), is_space(buf, head)
  local from, to = head, head
  while from > 0 do
    local pb = buf:prev_boundary(from) or 0
    if is_space(buf, pb) ~= on_space then break end
    from = pb
  end
  while to < len and is_space(buf, to) == on_space do to = buf:next_boundary(to) or len end
  return { from = from, to = to }
end)
iota.textobject.define("aw", function(buf, head)
  local inner = iota.textobject.__defs.iw(buf, head)
  local len, to = buf:len_bytes(), inner.to
  local added = false
  while to < len and is_space(buf, to) do to = buf:next_boundary(to) or len; added = true end
  if added then return { from = inner.from, to = to } end
  local from = inner.from
  while from > 0 do
    local pb = buf:prev_boundary(from) or 0
    if not is_space(buf, pb) then break end
    from = pb
  end
  return { from = from, to = inner.to }
end)

-- ── Registers: yank / cut grab, paste (multiple-cursor-semantics.md MC-5) ────

-- Gather each cursor's region text into the selected register (`ctx.register`,
-- the `"x` prefix; default `"`), normalizing a line-wise grab to bare line
-- content so paste can re-add newlines. A named grab also mirrors into `"` —
-- vim's rule that the unnamed register always holds the last yank/cut.
local function collect_register(ctx, regions)
  local linewise = regions[1] and regions[1].linewise or false
  local slots = {}
  for i, r in ipairs(regions) do
    local s = ctx.buffer:slice(r.from, r.to)
    if linewise then s = (s:gsub("^\n", "")):gsub("\n$", "") end
    slots[i] = s
  end
  if ctx.register and ctx.register ~= '"' then
    iota.register.set(ctx.register, slots, linewise)
  end
  iota.register.set('"', slots, linewise)
end

local function delete_edits(region)
  if region.from >= region.to then return {} end
  return { { op = "delete", start = region.from, ["end"] = region.to } }
end

-- ── Operators ───────────────────────────────────────────────────────────────
-- delete/change also fill the register (vim's "delete is cut").

iota.operator.define("delete", { after = "normal", collect = collect_register, apply = delete_edits })
iota.operator.define("change", { after = "insert", collect = collect_register, apply = delete_edits })
iota.operator.define("yank",   { after = "normal", collect = collect_register, apply = function() return {} end })

-- Paste the selected register (default `"`) at each cursor. Slot i → cursor i
-- when counts match (MC-5), else the slots are joined. Line-wise pastes open
-- lines below (`p`) or above (`P`); char-wise inserts after (`p`) or at (`P`)
-- the caret.
function iota.op.paste(ctx, after)
  local slots, linewise = iota.register.get(ctx.register or '"')
  if not slots or #slots == 0 then return end
  local cursors = ctx.view:cursors()
  local edits, carets = {}, {}
  for i, cur in ipairs(cursors) do
    local text = slots[i]
    if text == nil or #slots ~= #cursors then
      text = table.concat(slots, linewise and "\n" or "")
    end
    if linewise then
      local line = ctx.buffer:byte_to_line(cur.head)
      if not after then
        local at = ctx.buffer:line_to_byte(line)
        edits[#edits + 1] = { op = "insert", at = at, text = text .. "\n" }
        carets[i] = at
      elseif line + 1 < ctx.buffer:len_lines() then
        local at = ctx.buffer:line_to_byte(line + 1)
        edits[#edits + 1] = { op = "insert", at = at, text = text .. "\n" }
        carets[i] = at
      else
        local at = ctx.buffer:len_bytes()
        edits[#edits + 1] = { op = "insert", at = at, text = "\n" .. text }
        carets[i] = at + 1
      end
    else
      local at = after and (ctx.buffer:next_boundary(cur.head) or cur.head) or cur.head
      edits[#edits + 1] = { op = "insert", at = at, text = text }
      carets[i] = at
    end
  end
  ctx.view:apply_operator(edits, carets)
end

-- ── `.`-repeat (keymap-state-mode.md §9.1) ─────────────────────────────────
-- Pure-Lua, package-private. The per-view records are upvalues that persist
-- across keystrokes (this chunk loads once; the bindings below close over them).
-- A change stores a replay(ctx) closure rebuilt at the current cursor set; `.`
-- re-runs it. Yank is not a change. Insert sessions **accumulate** the text as it
-- is inserted (not a buffer slice), so caret motion or a sibling cursor's edit
-- during the session can never capture pre-existing buffer bytes.

local last = {}        -- view id -> { replay = fn }
local insert_rec = {}  -- view id -> { prefix = fn|nil, text = "", dirty = bool }
local replaying = {}   -- view id -> bool

local CHANGE_OP = { delete = true, change = true }  -- yank is not a change

local function set_last(ctx, replay)
  local vid = ctx.view:id()
  if not replaying[vid] then last[vid] = { replay = replay }; insert_rec[vid] = nil end
end

-- Open an insert-session record: `prefix` is the change that led into insert
-- (nil for a plain `i`); the text is accumulated by the insert hooks below.
local function begin_insert(ctx, prefix)
  local vid = ctx.view:id()
  if not replaying[vid] then insert_rec[vid] = { prefix = prefix, text = "", dirty = false } end
end

-- Insert-session hooks (driven by the augmented insert state below).
local function rec_type(ctx, s)
  local r = insert_rec[ctx.view:id()]
  if r and not replaying[ctx.view:id()] and s and #s > 0 then r.text = r.text .. s end
end

local function drop_last_char(s)  -- drop one trailing UTF-8 scalar
  local i = #s
  while i > 1 do
    local b = s:byte(i)
    if b >= 0x80 and b < 0xC0 then i = i - 1 else break end
  end
  return s:sub(1, i - 1)
end

local function rec_backspace(ctx)
  local r = insert_rec[ctx.view:id()]
  if not r or replaying[ctx.view:id()] then return end
  if #r.text > 0 then r.text = drop_last_char(r.text) else r.dirty = true end
end

-- Caret motion / forward-delete mid-insert can't be replayed as a typed run;
-- mark the session non-repeatable rather than capture stale text.
local function rec_dirty(ctx)
  local r = insert_rec[ctx.view:id()]
  if r then r.dirty = true end
end

-- Close an insert-session record on <esc>. Drop the text if the session went
-- dirty; record nothing for an empty plain insert (keep any prior record).
-- The replay wraps itself in an undo group so a repeated change (prefix +
-- typed text) lands as one node, like the original session did.
local function finish_insert(ctx)
  local vid = ctx.view:id()
  local r = insert_rec[vid]
  if not r or replaying[vid] then return end
  insert_rec[vid] = nil
  local text = (not r.dirty) and r.text or ""
  local prefix = r.prefix
  if not prefix and #text == 0 then return end
  last[vid] = { replay = function(c)
    c.view:begin_undo_group()
    if prefix then prefix(c) end
    if #text > 0 then c.view:insert(text) end
    c.view:end_undo_group()
    c.view:set_state("normal")
  end }
end

local function play(ctx)
  local rec = last[ctx.view:id()]
  if not rec then return end
  replaying[ctx.view:id()] = true
  local ok, err = pcall(rec.replay, ctx)
  replaying[ctx.view:id()] = false
  -- A replay that died mid-group must not leave the hold open (no-op if the
  -- replay closed it or never opened one).
  ctx.view:end_undo_group()
  if not ok then error(err) end
end

-- Record a change for `.` after its edit ran: a delete-class op finalizes now; a
-- change (after = insert) defers, finalizing the inserted text on <esc>. Yank
-- and other non-change ops record nothing. The register selection is part of
-- the record; a prefix on `.` itself overrides it (vim's `["x].`).
local function record_change(ctx, op_name, region_fn)
  if not (op_name and CHANGE_OP[op_name]) then return end
  local op = iota.operator.__defs[op_name]
  local reg = ctx.register
  local replay = function(c)
    if c.register == nil then c.register = reg end
    iota.op.run(c, op, region_fn)
  end
  if op.after == "insert" then begin_insert(ctx, replay) else set_last(ctx, replay) end
end

-- A change operator (after = insert) melds its delete with the insert session
-- that follows into one undo node (vim: `cw` + typed text undoes together).
-- Called before the operator applies; the group ends on <esc>.
local function begin_change_group(ctx, op_name)
  local op = op_name and iota.operator.__defs[op_name]
  if op and op.after == "insert" then ctx.view:begin_undo_group() end
end

-- Operator-pending completions that also record. Each reads the pending operator
-- BEFORE completing (completion clears it) and captures a self-contained region
-- builder so replay reconstructs the region at the current cursor.
local function rec_motion(ctx, motion)
  local p = iota.op.__pending[ctx.view:id()]
  local op_name = p and p.name
  local count = ((p and p.count) or 1) * (ctx.count or 1)
  begin_change_group(ctx, op_name)
  iota.op.complete_motion(ctx, motion)
  record_change(ctx, op_name, function(buf, cur) return iota.op.region_motion(buf, cur, motion, count) end)
end

local function rec_textobject(ctx, name)
  local p = iota.op.__pending[ctx.view:id()]
  local op_name = p and p.name
  begin_change_group(ctx, op_name)
  iota.op.complete_textobject(ctx, name)
  record_change(ctx, op_name, function(buf, cur) return iota.op.region_textobject(buf, cur, name) end)
end

local function rec_linewise(ctx)
  local p = iota.op.__pending[ctx.view:id()]
  local op_name = p and p.name
  local count = ((p and p.count) or 1) * (ctx.count or 1)
  begin_change_group(ctx, op_name)
  iota.op.complete_linewise(ctx)
  record_change(ctx, op_name, function(buf, cur) return iota.op.region_linewise(buf, cur, count) end)
end

-- Single-shot changes (record their own effect). A counted `x` groups its
-- per-char deletes into one undo node, both live and on replay.
local function rec_x(ctx)
  local count = ctx.count or 1
  local function run(c)
    c.view:begin_undo_group()
    for _ = 1, count do c.view:delete_forward() end
    c.view:end_undo_group()
  end
  run(ctx)
  set_last(ctx, run)
end

local function rec_paste(ctx, after)
  iota.op.paste(ctx, after)
  local reg = ctx.register
  set_last(ctx, function(c)
    if c.register == nil then c.register = reg end
    iota.op.paste(c, after)
  end)
end

-- Visual verbs: apply the operator to the selection and record it for `.` with
-- the primary selection's extent in characters (§9.2: vim's "same amount of
-- text" from the current cursor — exact for single-line selections, a
-- length-based approximation for multi-line ones). Mirrors rec_motion: the
-- change-group opens before a change-class operator so visual `c` melds with
-- its insert session; yank records nothing (record_change filters it).
local function rec_visual(ctx, op_name)
  local extent = 0
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then
      local pos, to = math.min(cur.anchor, cur.head), math.max(cur.anchor, cur.head)
      while pos < to do
        pos = ctx.buffer:next_boundary(pos) or to
        extent = extent + 1
      end
    end
  end
  begin_change_group(ctx, op_name)
  iota.op.apply_selection(ctx, op_name)
  record_change(ctx, op_name, function(buf, cur)
    local to, len = cur.head, buf:len_bytes()
    for _ = 1, extent do
      if to >= len then break end
      to = buf:next_boundary(to) or len
    end
    return { from = cur.head, to = to }
  end)
end

-- `i`: enter insert and open an insert-session record (no change prefix).
-- The whole session is one undo node (vim semantics): the group opened here
-- is released by `<esc>`.
local function rec_insert(ctx)
  ctx.view:begin_undo_group()
  ctx.view:set_state("insert")
  begin_insert(ctx, nil)
end

-- Augment the neutral `insert` state (from runtime/base) so an open `.`-repeat
-- session observes every text change. vim layers recording keymaps onto the
-- insert state (which base leaves empty, so these win over the base map) and
-- wraps the self-insert fallback + commit_text. Each delegates to the base
-- behaviour, then records — base stays neutral on disk; this is vim policy when
-- loaded. With no session open, the hooks are no-ops.
do
  local insert_def = iota.state.__defs.insert
  insert_def.keymaps = insert_def.keymaps or {}
  local function wrap(key, after)
    local base = iota.keymap.base[key]
    insert_def.keymaps[key] = { run = function(ctx) base.run(ctx); after(ctx) end }
  end
  wrap("<cr>", function(ctx) rec_type(ctx, "\n") end)
  wrap("<tab>", function(ctx) rec_type(ctx, "\t") end)
  wrap("<bs>", rec_backspace)
  wrap("<del>", rec_dirty)
  -- Caret motion mid-insert starts a new undo point (vim ins-special-special):
  -- the forced boundary splits the session's held group at the motion.
  for _, k in ipairs({ "<left>", "<right>", "<up>", "<down>", "<home>", "<end>" }) do
    wrap(k, function(ctx) ctx.view:undo_boundary(); rec_dirty(ctx) end)
  end

  local base_fallback = insert_def.fallback
  insert_def.fallback = function(ctx) base_fallback(ctx); rec_type(ctx, ctx.text) end

  local base_commit = iota.keymap.commit_text
  iota.keymap.commit_text = function(ctx) base_commit(ctx); rec_type(ctx, ctx.text) end
end

-- ── States ──────────────────────────────────────────────────────────────────

iota.state.define("normal", {
  cursor = "block",
  count = "prefix",
  register = "prefix",
  fallback = function(_ctx) end,
  keymaps = {
    ["i"] = { run = function(ctx) rec_insert(ctx) end },
    ["h"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("left") end end },
    ["l"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("right") end end },
    ["j"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("down") end end },
    ["k"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("up") end end },
    ["0"] = { run = function(ctx) ctx.view:move("line_start") end },
    ["$"] = { run = function(ctx) ctx.view:move("line_end") end },
    ["x"] = { run = function(ctx) rec_x(ctx) end },
    ["u"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:undo() end end },
    ["C-r"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:redo() end end },
    ["d"] = { run = function(ctx) iota.op.enter(ctx, "delete") end },
    ["c"] = { run = function(ctx) iota.op.enter(ctx, "change") end },
    ["y"] = { run = function(ctx) iota.op.enter(ctx, "yank") end },
    ["p"] = { run = function(ctx) rec_paste(ctx, true) end },
    ["P"] = { run = function(ctx) rec_paste(ctx, false) end },
    ["."] = { run = function(ctx) play(ctx) end },
    ["w"] = { run = function(ctx) iota.op.move(ctx, "w") end },
    ["b"] = { run = function(ctx) iota.op.move(ctx, "b") end },
    ["e"] = { run = function(ctx) iota.op.move(ctx, "e") end },
    ["v"] = { run = function(ctx)
      -- Vim's visual is inclusive of the char under the cursor: grow each head
      -- one boundary forward so a bare `vd` deletes that char. Selections stay
      -- half-open in the engine; this +1 is the vim package's inclusivity policy.
      local targets = {}
      for i, cur in ipairs(ctx.view:cursors()) do
        targets[i] = ctx.buffer:next_boundary(cur.head) or cur.head
      end
      ctx.view:extend(targets)
      ctx.view:set_state("visual")
    end },
  },
})

-- Visual (char-wise selection) mode: motions *extend* the selection; an operator
-- applies to the selection (object→verb). This is vim's own selection-first
-- corner, and it exercises the engine's selection API end to end.
iota.state.define("visual", {
  cursor = "block",
  count = "prefix",
  register = "prefix",
  fallback = function(_ctx) end,
  keymaps = {
    ["<esc>"] = { run = function(ctx) ctx.view:collapse_selections(); ctx.view:set_state("normal") end },
    ["v"]     = { run = function(ctx) ctx.view:collapse_selections(); ctx.view:set_state("normal") end },
    ["h"] = { run = function(ctx) iota.op.extend(ctx, "h") end },
    ["l"] = { run = function(ctx) iota.op.extend(ctx, "l") end },
    ["0"] = { run = function(ctx) iota.op.extend(ctx, "0") end },
    ["$"] = { run = function(ctx) iota.op.extend(ctx, "$") end },
    ["w"] = { run = function(ctx) iota.op.extend(ctx, "w") end },
    ["b"] = { run = function(ctx) iota.op.extend(ctx, "b") end },
    ["e"] = { run = function(ctx) iota.op.extend(ctx, "e") end },
    ["d"] = { run = function(ctx) rec_visual(ctx, "delete") end },
    ["c"] = { run = function(ctx) rec_visual(ctx, "change") end },
    ["y"] = { run = function(ctx) rec_visual(ctx, "yank") end },
  },
})

iota.state.define("operator-pending", {
  cursor = "underline",
  count = "prefix",
  fallback = function(_ctx) end,
  keymaps = {
    ["<esc>"] = { run = function(ctx) iota.op.cancel(ctx) end },
    ["h"] = { run = function(ctx) rec_motion(ctx, "h") end },
    ["l"] = { run = function(ctx) rec_motion(ctx, "l") end },
    ["0"] = { run = function(ctx) rec_motion(ctx, "0") end },
    ["$"] = { run = function(ctx) rec_motion(ctx, "$") end },
    ["w"] = { run = function(ctx) rec_motion(ctx, "w") end },
    ["b"] = { run = function(ctx) rec_motion(ctx, "b") end },
    ["e"] = { run = function(ctx) rec_motion(ctx, "e") end },
    ["d"] = { run = function(ctx) rec_linewise(ctx) end },
    ["c"] = { run = function(ctx) rec_linewise(ctx) end },
    ["y"] = { run = function(ctx) rec_linewise(ctx) end },
    ["i"] = { ["w"] = { run = function(ctx) rec_textobject(ctx, "iw") end } },
    ["a"] = { ["w"] = { run = function(ctx) rec_textobject(ctx, "aw") end } },
  },
})

-- Enter normal from anywhere; `i` returns to insert. Leaving insert finalizes an
-- in-progress `.`-repeat insert record and releases the session's undo group
-- (`<esc>` is unbound in the insert state, so this base binding handles it;
-- end_undo_group is a no-op when no session opened one).
iota.keymap.base["<esc>"] = { run = function(ctx)
  finish_insert(ctx)
  ctx.view:end_undo_group()
  ctx.view:set_state("normal")
end }
