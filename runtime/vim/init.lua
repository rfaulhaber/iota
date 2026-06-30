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

-- Gather each cursor's region text into the unnamed register `"`, normalizing a
-- line-wise grab to bare line content so paste can re-add newlines.
local function collect_register(ctx, regions)
  local linewise = regions[1] and regions[1].linewise or false
  local slots = {}
  for i, r in ipairs(regions) do
    local s = ctx.buffer:slice(r.from, r.to)
    if linewise then s = (s:gsub("^\n", "")):gsub("\n$", "") end
    slots[i] = s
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

-- Paste the unnamed register at each cursor. Slot i → cursor i when counts match
-- (MC-5), else the slots are joined. Line-wise pastes open lines below (`p`) or
-- above (`P`); char-wise inserts after (`p`) or at (`P`) the caret.
function iota.op.paste(ctx, after)
  local slots, linewise = iota.register.get('"')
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

-- ── States ──────────────────────────────────────────────────────────────────

iota.state.define("normal", {
  cursor = "block",
  count = "prefix",
  fallback = function(_ctx) end,
  keymaps = {
    ["i"] = { run = function(ctx) ctx.view:set_state("insert") end },
    ["h"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("left") end end },
    ["l"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("right") end end },
    ["j"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("down") end end },
    ["k"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("up") end end },
    ["0"] = { run = function(ctx) ctx.view:move("line_start") end },
    ["$"] = { run = function(ctx) ctx.view:move("line_end") end },
    ["x"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:delete_forward() end end },
    ["d"] = { run = function(ctx) iota.op.enter(ctx, "delete") end },
    ["c"] = { run = function(ctx) iota.op.enter(ctx, "change") end },
    ["y"] = { run = function(ctx) iota.op.enter(ctx, "yank") end },
    ["p"] = { run = function(ctx) iota.op.paste(ctx, true) end },
    ["P"] = { run = function(ctx) iota.op.paste(ctx, false) end },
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
    ["d"] = { run = function(ctx) iota.op.apply_selection(ctx, "delete") end },
    ["c"] = { run = function(ctx) iota.op.apply_selection(ctx, "change") end },
    ["y"] = { run = function(ctx) iota.op.apply_selection(ctx, "yank") end },
  },
})

iota.state.define("operator-pending", {
  cursor = "underline",
  count = "prefix",
  fallback = function(_ctx) end,
  keymaps = {
    ["<esc>"] = { run = function(ctx) iota.op.cancel(ctx) end },
    ["h"] = { run = function(ctx) iota.op.complete_motion(ctx, "h") end },
    ["l"] = { run = function(ctx) iota.op.complete_motion(ctx, "l") end },
    ["0"] = { run = function(ctx) iota.op.complete_motion(ctx, "0") end },
    ["$"] = { run = function(ctx) iota.op.complete_motion(ctx, "$") end },
    ["w"] = { run = function(ctx) iota.op.complete_motion(ctx, "w") end },
    ["b"] = { run = function(ctx) iota.op.complete_motion(ctx, "b") end },
    ["e"] = { run = function(ctx) iota.op.complete_motion(ctx, "e") end },
    ["d"] = { run = function(ctx) iota.op.complete_linewise(ctx) end },
    ["c"] = { run = function(ctx) iota.op.complete_linewise(ctx) end },
    ["y"] = { run = function(ctx) iota.op.complete_linewise(ctx) end },
    ["i"] = { ["w"] = { run = function(ctx) iota.op.complete_textobject(ctx, "iw") end } },
    ["a"] = { ["w"] = { run = function(ctx) iota.op.complete_textobject(ctx, "aw") end } },
  },
})

-- Enter normal from anywhere; `i` (above) returns to insert.
iota.keymap.base["<esc>"] = { run = function(ctx) ctx.view:set_state("normal") end }
