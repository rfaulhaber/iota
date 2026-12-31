-- iota emacs package: a modeless model over the neutral core
-- (docs/keybinding_packages.org).
--
-- Opt-in like vim and cua (docs/keymap-state-mode.org): loaded on top of
-- runtime/core + runtime/base with `require("emacs")`. It redefines the
-- `insert` state and stays in it. Prefixes (`C-x`, `C-h`, and the ESC map) are
-- trie nodes that wait forever, the ESC map mirrors every `M-` binding, the
-- universal argument is package state, the region is a selection the server
-- paints, the kill ring is policy over the register store, and the package
-- does its own `last-command` bookkeeping. It is all Lua and adds nothing to
-- iota.keymap.base.
--
-- Limits: no `C-l` recenter; no rectangles or registers (`C-x r`); `M-t`
-- transpose-words and `C-x C-o` are unbound.

-- ── Per-view bookkeeping ─────────────────────────────────────────────────────

local this, last = {}, {}   -- view id → the command running / the one before
local args = {}             -- view id → pending universal argument
local active = {}           -- view id → the mark is active (a live region)
local yanked = {}           -- view id → the last yank's `{ from = mark, to = mark }`, one per cursor

local function forget_yank(id)
  for _, span in ipairs(yanked[id] or {}) do
    span.from:free()
    span.to:free()
  end
  yanked[id] = nil
end

iota.hook.add("view-closed", function(ev)
  if not (ev and ev.view) then return end
  local id = ev.view:id()
  this[id], last[id], args[id], active[id] = nil, nil, nil, nil
  forget_yank(id)
end, { id = "emacs.view-closed" })

-- ── The universal argument ────────────────────────────────────────────────────
-- `C-u` alone is 4 and multiplies by 4 on repetition; digits typed after it
-- (or `M-<digit>` / `C-<digit>` on their own) accumulate a literal count.
-- `arg(ctx)` hands the value to the command that consumes it and clears it;
-- a key that *feeds* the argument is marked `keeps_arg` so the wrapper
-- below does not clear it.

-- The keymap engine's own limit on a count.
local ARG_MAX = 99999999
-- The most text one command inserts by repetition, in bytes.
local REPEAT_MAX = 10 * 1024 * 1024

local function feed_universal(ctx)
  local a = args[ctx.view:id()]
  if a and a.raw then
    a.value = math.min(a.value * 4, ARG_MAX)
  else
    args[ctx.view:id()] = { value = 4, raw = true }
  end
  iota.status("C-u " .. tostring(args[ctx.view:id()].value) .. "-")
end

local function feed_digit(ctx, digit)
  local id = ctx.view:id()
  local a = args[id]
  if a and not a.raw then
    a.value = math.min(a.value * 10 + digit, ARG_MAX)
  else
    args[id] = { value = digit, raw = false }
  end
  iota.status("C-u " .. tostring(args[id].value) .. "-")
end

-- The pending argument (or `default`). Consumes the argument and clears its
-- echo.
local function arg(ctx, default)
  local id = ctx.view:id()
  local a = args[id]
  args[id] = nil
  if a then
    iota.status("")
    return a.value
  end
  return ctx.count or default
end

-- Do `step` as many times as the argument says, or until it returns false: a
-- command at the edge of the text has nothing left to repeat.
local function repeated(ctx, step)
  for _ = 1, arg(ctx, 1) do
    if not step() then break end
  end
end

-- `text` as many times as the argument says; nil, with a message, when the
-- result would exceed REPEAT_MAX.
local function repeated_text(ctx, text)
  local n = arg(ctx, 1)
  if n * #text > REPEAT_MAX then
    iota.message(string.format("%d repetitions is too much text to insert", n))
    return nil
  end
  return string.rep(text, n)
end

-- ── Keyboard macros (docs/keybinding_packages.org) ───────────────────────────
-- `F3` / `C-x (` start defining, `F4` / `C-x )` end, `F4` / `C-x e` replay the
-- last macro defined, with the universal argument as the repeat count. emacs
-- keeps one last macro, not one per view; the recording itself is per client.
local kbd_macro = nil -- the tokens of the last keyboard macro defined
local defining = {}   -- client id → true between F3 and F4

local function kmacro_start(ctx)
  defining[ctx.client] = true
  iota.keymap.record(ctx, true)
  iota.status("Defining kbd macro...")
end

local function kmacro_end(ctx)
  if not defining[ctx.client] then
    iota.message("Not defining a keyboard macro")
    return
  end
  defining[ctx.client] = nil
  kbd_macro = iota.keymap.record(ctx, false) or kbd_macro
  iota.status("Keyboard macro defined")
end

local function kmacro_call(ctx)
  if not kbd_macro or #kbd_macro == 0 then
    iota.message("No keyboard macro defined")
    return
  end
  for _ = 1, arg(ctx, 1) do
    local ok, err = iota.keymap.inject(ctx.view, kbd_macro)
    if not ok then
      iota.message("Keyboard macro stopped: " .. tostring(err))
      break
    end
  end
end

local function kmacro_end_or_call(ctx)
  if defining[ctx.client] then kmacro_end(ctx) else kmacro_call(ctx) end
end

-- ── The command wrapper ───────────────────────────────────────────────────────
-- The package's own commands go through `cmd`, which records this/last for the
-- kill ring and yank-pop, clears a consumed argument, and deactivates the mark
-- when the command edited the buffer (transient-mark-mode's rule: a
-- modification ends the region; motions keep it). A command that is not the
-- package's own only ends what the one before it left open (`after_command`).
-- The emacs name is registered as a command when it
-- is free, so `M-x forward-char` runs it and help can find the key that does.

local function deactivate(ctx)
  local id = ctx.view:id()
  if active[id] then
    active[id] = nil
    ctx.view:collapse_selections()
  end
end

local function cmd(name, fn, opts)
  opts = opts or {}
  local run = function(ctx)
    local id = ctx.view:id()
    this[id] = name
    local before = ctx.buffer:version()
    fn(ctx)
    if not opts.keeps_mark and ctx.buffer:version() ~= before then deactivate(ctx) end
    -- A prefix command is not a `last-command`: a kill after `M-1` still
    -- appends to the kill before it.
    if not opts.keeps_arg then args[id], last[id] = nil, name end
  end
  -- A free name is registered with this wrapper as its body and the key
  -- binds it by name. A name already taken (by a core command, or by an
  -- earlier key bound to the same emacs name) keeps that definition, and
  -- this key stays a closure over its own wrapper. It takes the name's
  -- description unless the key gives its own. This applies the rule for a
  -- binding's description by hand, since a closure has no name for the rule
  -- to follow.
  if iota.command.__defs[name] == nil then
    iota.command.define(name, run, { desc = opts.desc })
    return { run = name, desc = opts.desc }
  end
  local meta = iota.command.describe(name)
  return { run = run, desc = opts.desc or (meta and meta.desc) }
end

-- The state's `settle` hook, which runs after every command. One that did not
-- record itself in `this` is a core command, a mode's or the user's: it is no
-- kill or yank for the next command to continue, and it takes no argument, so
-- a pending one ends with it.
local function after_command(ctx)
  local id = ctx.view:id()
  if this[id] == nil then last[id], args[id] = nil, nil end
  this[id] = nil
end

-- ── Motions ──────────────────────────────────────────────────────────────────
-- Package-local closures over the neutral motion signature
-- `(buf, head, count) -> to, inclusive`. With an active mark a motion
-- extends the region (`iota.op.extend`); otherwise it moves.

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
local function back_to_indentation(buf, head, _count)
  return iota.text.first_non_blank(buf, buf:byte_to_line(head)), false
end

-- Vertical step holding the byte column, snapped to a grapheme cluster
-- boundary (the cua closure's rule).
local function vertical(down)
  return function(buf, head, count)
    local line = buf:byte_to_line(head)
    local col = head - buf:line_to_byte(line)
    local target = down and math.min(line + count, buf:len_lines() - 1)
                        or  math.max(line - count, 0)
    local start = buf:line_to_byte(target)
    return buf:snap_to_boundary(start + math.min(col, buf:line_content_len(target))), false
  end
end

-- Emacs words: runs of word constituents; punctuation is skipped like
-- whitespace (the shared scanner's classes, emacs's own policy over them).
-- `M-f` lands *after* the word, `M-b` at its start.
local function is_word_at(buf, pos)
  if pos < 0 or pos >= buf:len_bytes() then return false end
  return iota.text.class(buf:char_at(pos), "word") == "word"
end
local function word_forward(buf, head, count)
  local pos, len = head, buf:len_bytes()
  for _ = 1, count do
    if pos >= len then break end
    while pos < len and not is_word_at(buf, pos) do pos = buf:next_boundary(pos) or len end
    while pos < len and is_word_at(buf, pos) do pos = buf:next_boundary(pos) or len end
  end
  return pos, false
end
local function word_backward(buf, head, count)
  local pos = head
  for _ = 1, count do
    if pos == 0 then break end
    pos = buf:prev_boundary(pos) or 0
    while pos > 0 and not is_word_at(buf, pos) do pos = buf:prev_boundary(pos) or 0 end
    while pos > 0 do
      local pb = buf:prev_boundary(pos) or 0
      if not is_word_at(buf, pb) then break end
      pos = pb
    end
  end
  return pos, false
end

-- Paragraphs: an empty line (content length 0) is the boundary.
local function paragraph_forward(buf, head, count)
  local line, last_line = buf:byte_to_line(head), buf:len_lines() - 1
  for _ = 1, count do
    if line == last_line then break end
    -- leave the current paragraph (or blank run), then stop at the next blank
    while line < last_line and buf:line_content_len(line) == 0 do line = line + 1 end
    while line < last_line and buf:line_content_len(line) > 0 do line = line + 1 end
  end
  if line == last_line and buf:line_content_len(line) > 0 then
    return buf:len_bytes(), false
  end
  return buf:line_to_byte(line), false
end
local function paragraph_backward(buf, head, count)
  local line = buf:byte_to_line(head)
  for _ = 1, count do
    if line == 0 then break end
    line = line - 1
    while line > 0 and buf:line_content_len(line) == 0 do line = line - 1 end
    while line > 0 and buf:line_content_len(line - 1) > 0 do line = line - 1 end
    if line > 0 and buf:line_content_len(line) > 0 then line = line - 1 end
  end
  return buf:line_to_byte(line), false
end

-- Pages: the view's height (a closure over `ctx.view`, as in vim's page
-- motions), less two lines to read on from. Where lines wrap, the shared motion
-- turns the page, and the line that is on both is what there is to read on
-- from.
local function page(ctx, down)
  local view = ctx.view
  return iota.op.page_motion(ctx, down) or function(buf, head, count)
    local height = math.max(view:viewport().height - 2, 1)
    return vertical(down)(buf, head, height * count)
  end
end

-- `m` is the motion closure. Under `opts.factory` it is instead a function of
-- `ctx` that builds the closure per invocation, because the page motions need
-- the view's height, which is not part of the motion signature.
local function motion(name, m, opts)
  return cmd(name, function(ctx)
    local n = arg(ctx, 1)
    local fn = (opts and opts.factory) and m(ctx) or m
    local counted = function(buf, head, _count) return fn(buf, head, n) end
    if active[ctx.view:id()] then
      iota.op.extend(ctx, counted)
    else
      iota.op.move(ctx, counted)
    end
  end, { keeps_mark = true, desc = opts and opts.desc })
end

-- ── The mark and the region ──────────────────────────────────────────────────

local function set_mark(ctx)
  -- `C-u C-SPC`: pop the mark ring, which is the window's jump list.
  if args[ctx.view:id()] then
    arg(ctx, nil)
    if not iota.jumps.back(ctx) then iota.message("No mark set in this buffer") end
    return
  end
  -- Setting the mark is a jump-list push too (emacs's mark ring).
  iota.jumps.push(ctx)
  local targets, primary = {}, 1
  for i, cur in ipairs(ctx.view:cursors()) do
    targets[i] = { anchor = cur.head, head = cur.head }
    if cur.primary then primary = i end
  end
  ctx.view:set_selections(targets, primary)
  active[ctx.view:id()] = true
  iota.status("Mark set")
end

local function exchange_point_and_mark(ctx)
  local targets, primary = {}, 1
  for i, cur in ipairs(ctx.view:cursors()) do
    targets[i] = { anchor = cur.head, head = cur.anchor }
    if cur.primary then primary = i end
  end
  ctx.view:set_selections(targets, primary)
  active[ctx.view:id()] = true
end

local function mark_whole_buffer(ctx)
  ctx.view:set_selections({ { anchor = ctx.buffer:len_bytes(), head = 0 } })
  active[ctx.view:id()] = true
end

local function has_region(ctx)
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.anchor ~= cur.head then return true end
  end
  return false
end

-- ── The kill ring ────────────────────────────────────────────────────────────
-- A package-local ring whose head is copied to the unnamed register and the
-- system clipboard (cua's write-through), so killed text can be pasted
-- anywhere.
-- Consecutive kills append (or prepend, for backward kills) to one entry. A
-- kill is charwise even when it ends in a newline, so a yank puts back exactly
-- the text killed.

local RING_CAP = 60
local ring = { entries = {}, index = 0 }   -- index: 0 = the head

local KILLS = {
  ["kill-line"] = true, ["kill-region"] = true, ["kill-word"] = true,
  ["backward-kill-word"] = true, ["kill-ring-save"] = true,
}

local function push_kill(ctx, slots, backward)
  local id = ctx.view:id()
  local head = ring.entries[#ring.entries]
  if head and KILLS[last[id]] then
    -- Append to the entry the previous kill made (prepend for a backward
    -- kill), slot by slot; if the slot counts differ, each side is first
    -- joined into one slot.
    if #head.slots ~= #slots then
      head.slots = { table.concat(head.slots, "\n") }
      slots = { table.concat(slots, "\n") }
    end
    for i, s in ipairs(slots) do
      head.slots[i] = backward and (s .. head.slots[i]) or (head.slots[i] .. s)
    end
  else
    ring.entries[#ring.entries + 1] = { slots = slots }
    if #ring.entries > RING_CAP then table.remove(ring.entries, 1) end
  end
  ring.index = 0
  local top = ring.entries[#ring.entries]
  iota.clipboard.write(table.concat(top.slots, "\n"))
  iota.register.set('"', top.slots)
end

-- The entry `index` steps back from the head, or nil.
local function ring_entry(index)
  return ring.entries[#ring.entries - index]
end

-- Kill each cursor's `[from, to)` from `region_fn(buf, cur)` as one undo
-- node, recording the text first. Spans that overlap or touch are one kill
-- with one slot: their carets meet, and no character is taken twice.
local function kill_regions(ctx, region_fn, backward)
  local buf = ctx.buffer
  local spans = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local from, to = region_fn(buf, cur)
    spans[i] = { from = from, to = to, cursor = i }
  end
  table.sort(spans, function(a, b) return a.from < b.from end)
  local merged, carets = {}, {}
  for _, span in ipairs(spans) do
    local top = merged[#merged]
    if top and span.from <= top.to then
      top.to = math.max(top.to, span.to)
    else
      top = { from = span.from, to = span.to }
      merged[#merged + 1] = top
    end
    carets[span.cursor] = top.from
  end
  local slots, edits = {}, {}
  for i, span in ipairs(merged) do
    slots[i] = buf:slice(span.from, span.to)
    if span.from < span.to then
      edits[#edits + 1] = { op = "delete", start = span.from, ["end"] = span.to }
    end
  end
  push_kill(ctx, slots, backward)
  ctx.view:apply_operator(edits, carets)
end

-- `C-k`: to the end of the line, or the newline itself when already there.
-- With an argument N, from point through the Nth newline; with 0, back to the
-- start of the line.
local function kill_line(ctx)
  local n = arg(ctx, nil)
  if n then
    kill_regions(ctx, function(buf, cur)
      local line = buf:byte_to_line(cur.head)
      if n == 0 then return buf:line_to_byte(line), cur.head end
      local to = line + n < buf:len_lines() and buf:line_to_byte(line + n) or buf:len_bytes()
      return cur.head, to
    end, n == 0)
    return
  end
  kill_regions(ctx, function(buf, cur)
    local line = buf:byte_to_line(cur.head)
    local eol = buf:line_to_byte(line) + buf:line_content_len(line)
    if cur.head < eol then return cur.head, eol end
    local nb = buf:next_boundary(cur.head)
    return cur.head, nb or cur.head
  end)
end

local function kill_region(ctx)
  if not has_region(ctx) then iota.message("The mark is not active now"); return end
  kill_regions(ctx, function(_buf, cur)
    return math.min(cur.anchor, cur.head), math.max(cur.anchor, cur.head)
  end)
  active[ctx.view:id()] = nil
end

local function kill_ring_save(ctx)
  if not has_region(ctx) then iota.message("The mark is not active now"); return end
  local buf = ctx.buffer
  local slots = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    slots[i] = buf:slice(math.min(cur.anchor, cur.head), math.max(cur.anchor, cur.head))
  end
  push_kill(ctx, slots)
  deactivate(ctx)
end

local function kill_word(ctx)
  local n = arg(ctx, 1)
  kill_regions(ctx, function(buf, cur)
    return cur.head, (word_forward(buf, cur.head, n))
  end)
end

local function backward_kill_word(ctx)
  local n = arg(ctx, 1)
  kill_regions(ctx, function(buf, cur)
    return (word_backward(buf, cur.head, n)), cur.head
  end, true)
end

-- Insert `entry` at every caret (slot i goes to cursor i if the counts match;
-- otherwise all slots are joined) and remember each inserted span as a pair of
-- marks, in cursor order, so `M-y` can replace them.
local function insert_entry(ctx, entry)
  local id = ctx.view:id()
  forget_yank(id)
  local cursors = ctx.view:cursors()
  local edits, carets, spans = {}, {}, {}
  for i, cur in ipairs(cursors) do
    local text = entry.slots[i]
    if text == nil or #entry.slots ~= #cursors then
      text = table.concat(entry.slots, "\n")
    end
    edits[#edits + 1] = { op = "insert", at = cur.head, text = text }
    carets[i] = cur.head
    -- Stays in front of the text inserted at it.
    spans[i] = { from = ctx.buffer:create_mark(cur.head, "before") }
  end
  ctx.view:apply_operator(edits, carets)
  for i, cur in ipairs(ctx.view:cursors()) do
    spans[i].to = ctx.buffer:create_mark(cur.head, "before")
  end
  yanked[id] = spans
end

-- `C-y`: the clipboard when the client has one and it differs from the head
-- (emacs's interprogram paste), else the ring head. Parks on the read.
local function yank(ctx)
  local text = iota.clipboard.read()
  local head = ring_entry(0)
  if text ~= nil and #text > 0 then
    local joined = head and table.concat(head.slots, "\n") or nil
    if text ~= joined then
      ring.entries[#ring.entries + 1] = { slots = { text } }
      if #ring.entries > RING_CAP then table.remove(ring.entries, 1) end
      iota.register.set('"', { text })
    end
  end
  ring.index = 0
  local entry = ring_entry(0)
  if not entry then iota.message("Kill ring is empty"); return end
  insert_entry(ctx, entry)
end

-- `M-y`: valid only after a yank. Replaces what was yanked at every cursor with
-- the next-older entry, rotating through the ring.
local function yank_pop(ctx)
  local id = ctx.view:id()
  if last[id] ~= "yank" and last[id] ~= "yank-pop" then
    iota.message("Previous command was not a yank")
    return
  end
  local spans = yanked[id]
  if not spans or #ring.entries == 0 then return end
  -- An edit in another view may have merged cursors since.
  if #spans ~= ctx.view:cursor_count() then
    iota.message("Previous command was not a yank")
    return
  end
  ring.index = (ring.index + 1) % #ring.entries
  local entry = ring_entry(ring.index)
  local edits, carets = {}, {}
  for i, span in ipairs(spans) do
    local from = span.from:position()
    edits[i] = { op = "delete", start = from, ["end"] = span.to:position() }
    carets[i] = from
  end
  ctx.view:begin_undo_group()
  ctx.view:apply_operator(edits, carets)
  insert_entry(ctx, entry)
  ctx.view:end_undo_group()
end

-- ── Editing ──────────────────────────────────────────────────────────────────

local function self_insert(ctx)
  if not (ctx.text and #ctx.text > 0) then return end
  this[ctx.view:id()] = "self-insert"
  -- A digit typed while an argument is pending continues it (`C-u 3 4`,
  -- `M-3 4`); only a digit with no argument open is text.
  if args[ctx.view:id()] and ctx.text:match("^%d$") then
    feed_digit(ctx, tonumber(ctx.text))
    return
  end
  local text = repeated_text(ctx, ctx.text)
  if not text then return end
  ctx.view:insert(text, { coalesce = true })
  deactivate(ctx)
  last[ctx.view:id()] = "self-insert"
end

-- One deletion per count, for as long as each finds something to delete.
local function delete_counted(ctx, method)
  repeated(ctx, function()
    local before = ctx.buffer:len_bytes()
    ctx.view[method](ctx.view)
    return ctx.buffer:len_bytes() ~= before
  end)
end

local function delete_char(ctx)
  delete_counted(ctx, "delete_forward")
end

local function delete_backward_char(ctx)
  delete_counted(ctx, "delete_backward")
end

-- `C-o`: a newline after point, point staying put.
local function open_line(ctx)
  local text = repeated_text(ctx, "\n")
  if not text then return end
  local edits, carets = {}, {}
  for i, cur in ipairs(ctx.view:cursors()) do
    edits[#edits + 1] = { op = "insert", at = cur.head, text = text }
    carets[i] = cur.head
  end
  ctx.view:apply_operator(edits, carets)
end

-- `C-t`: swap the two characters around point, moving forward.
local function transpose_chars(ctx)
  local buf = ctx.buffer
  local edits, carets = {}, {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local a = buf:prev_boundary(cur.head)
    local b = buf:next_boundary(cur.head)
    if a and b then
      local left, right = buf:slice(a, cur.head), buf:slice(cur.head, b)
      edits[#edits + 1] = { op = "delete", start = a, ["end"] = b }
      edits[#edits + 1] = { op = "insert", at = a, text = right .. left }
      carets[i] = b
    else
      carets[i] = cur.head
    end
  end
  ctx.view:apply_operator(edits, carets)
end

-- Case commands: from point to the end of the word, point moving past it.
local function case_word(transform)
  return function(ctx)
    local n = arg(ctx, 1)
    local buf = ctx.buffer
    -- A caret inside another's span takes only what lies past it, so no
    -- character is rewritten twice.
    local spans, done = {}, 0
    for i, cur in ipairs(ctx.view:cursors()) do
      local to = (word_forward(buf, cur.head, n))
      spans[i] = { from = math.max(cur.head, done), to = to }
      done = math.max(done, to)
    end
    -- A case mapping may change the length, so each caret has to be moved by
    -- the edits. Spans are edited last first, and the new text is inserted
    -- after the old before the old is deleted, which leaves the caret at its
    -- own span's end even where the next span starts there.
    local edits, carets = {}, {}
    for i = #spans, 1, -1 do
      local from, to = spans[i].from, spans[i].to
      if from < to then
        edits[#edits + 1] = { op = "insert", at = to, text = transform(buf:slice(from, to)) }
        edits[#edits + 1] = { op = "delete", start = from, ["end"] = to }
      end
      carets[i] = to
    end
    ctx.view:apply_operator(edits, carets)
  end
end

-- Every word in `s` capitalized, with words defined as the motions define
-- them.
local function capitalize(s)
  local out, word = {}, {}
  local function flush()
    out[#out + 1] = iota.text.capitalize(table.concat(word))
    word = {}
  end
  for _, cluster in ipairs(iota.text.graphemes(s)) do
    if iota.text.class(cluster, "word") == "word" then
      word[#word + 1] = cluster
    else
      flush()
      out[#out + 1] = cluster
    end
  end
  flush()
  return table.concat(out)
end

-- `M-^`: join this line to the previous one with a single space.
local function delete_indentation(ctx)
  local buf = ctx.buffer
  local edits, carets = {}, {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local line = buf:byte_to_line(cur.head)
    if line > 0 then
      local prev_end = buf:line_to_byte(line - 1) + buf:line_content_len(line - 1)
      local from = prev_end
      while from > buf:line_to_byte(line - 1) and iota.text.is_space(buf:char_at(buf:prev_boundary(from))) do
        from = buf:prev_boundary(from)
      end
      local to = iota.text.first_non_blank(buf, line)
      edits[#edits + 1] = { op = "delete", start = from, ["end"] = to }
      edits[#edits + 1] = { op = "insert", at = from, text = " " }
      carets[i] = from
    else
      carets[i] = cur.head
    end
  end
  ctx.view:apply_operator(edits, carets)
end

-- ── Files, buffers, windows, search, help ────────────────────────────────────

-- `write-file` is `save` with a path read in the command line, defaulting to
-- the buffer's own path (docs/commands.org). The shared `save` command
-- handles the rest: the overwrite question for a file that already exists
-- (docs/async-loop.org) and the `buffer-save` hook. `M-%` and `C-x b` bind
-- the shared `replace-interactive` and `buffer` directly, and use those
-- commands' own prompts.
iota.command.define("write-file", function(ctx, path)
  iota.command.run(ctx, "save", { path })
end, {
  desc = "Save the buffer under a new name",
  params = {
    { "path", type = "path", prompt = "Write file: ",
      default = function(ctx) return ctx.buffer:file_path() end },
  },
})

local function keyboard_quit(ctx)
  deactivate(ctx)
  args[ctx.view:id()] = nil
  iota.command.run(ctx, "cancel", {})
end

local function undo(ctx)
  repeated(ctx, function() return ctx.view:undo() end)
end
local function redo(ctx)
  repeated(ctx, function() return ctx.view:redo() end)
end

-- ── The state ────────────────────────────────────────────────────────────────

local keymaps = {
  -- Movement
  ["C-f"]       = motion("forward-char", char_right, { desc = "Move forward a character" }),
  ["C-b"]       = motion("backward-char", char_left, { desc = "Move backward a character" }),
  ["C-n"]       = motion("next-line", vertical(true), { desc = "Move down a line" }),
  ["C-p"]       = motion("previous-line", vertical(false), { desc = "Move up a line" }),
  ["C-a"]       = motion("move-beginning-of-line", line_start, { desc = "Move to the start of the line" }),
  ["C-e"]       = motion("move-end-of-line", line_end, { desc = "Move to the end of the line" }),
  ["M-f"]       = motion("forward-word", word_forward, { desc = "Move forward a word" }),
  ["M-b"]       = motion("backward-word", word_backward, { desc = "Move backward a word" }),
  ["M-m"]       = motion("back-to-indentation", back_to_indentation, { desc = "Move to the first non-blank" }),
  ["M-<"]       = motion("beginning-of-buffer", buffer_start, { desc = "Move to the start of the buffer" }),
  ["M->"]       = motion("end-of-buffer", buffer_end, { desc = "Move to the end of the buffer" }),
  ["M-{"]       = motion("backward-paragraph", paragraph_backward, { desc = "Move back a paragraph" }),
  ["M-}"]       = motion("forward-paragraph", paragraph_forward, { desc = "Move forward a paragraph" }),
  ["C-v"]       = motion("scroll-up-command", function(ctx) return page(ctx, true) end, { factory = true, desc = "Move down a page" }),
  ["M-v"]       = motion("scroll-down-command", function(ctx) return page(ctx, false) end, { factory = true, desc = "Move up a page" }),
  ["<left>"]    = motion("left-char", char_left, { desc = "Move left a character" }),
  ["<right>"]   = motion("right-char", char_right, { desc = "Move right a character" }),
  ["<up>"]      = motion("previous-line", vertical(false)),
  ["<down>"]    = motion("next-line", vertical(true)),
  ["<home>"]    = motion("move-beginning-of-line", line_start),
  ["<end>"]     = motion("move-end-of-line", line_end),
  -- The argument
  ["C-u"]       = cmd("universal-argument", feed_universal, { keeps_arg = true, keeps_mark = true, desc = "Universal argument: C-u [digits]" }),
  -- Keyboard macros
  ["<f3>"]      = cmd("kmacro-start-macro", kmacro_start, { keeps_mark = true, desc = "Start defining a keyboard macro" }),
  ["<f4>"]      = cmd("kmacro-end-or-call-macro", kmacro_end_or_call, { keeps_mark = true, desc = "End the keyboard macro being defined, or replay the last one" }),
  -- Mark and region
  -- Ctrl-space tokenizes as `C- ` (the server folds the modifier onto the
  -- character); `C-@` is what a terminal without the modifier sends.
  ["C- "]       = cmd("set-mark-command", set_mark, { keeps_mark = true, desc = "Set the mark at point" }),
  ["C-@"]       = cmd("set-mark-command", set_mark, { keeps_mark = true, desc = "Set the mark at point" }),
  ["C-g"]       = cmd("keyboard-quit", keyboard_quit, { desc = "Cancel: deactivate the mark, drop pending work" }),
  -- Killing and yanking
  ["C-k"]       = cmd("kill-line", kill_line, { desc = "Kill to the end of the line" }),
  ["C-w"]       = cmd("kill-region", kill_region, { desc = "Kill the region" }),
  ["M-w"]       = cmd("kill-ring-save", kill_ring_save, { desc = "Copy the region to the kill ring" }),
  ["M-d"]       = cmd("kill-word", kill_word, { desc = "Kill the next word" }),
  ["M-<bs>"]    = cmd("backward-kill-word", backward_kill_word, { desc = "Kill the previous word" }),
  ["C-y"]       = cmd("yank", yank, { desc = "Yank the last kill" }),
  ["M-y"]       = cmd("yank-pop", yank_pop, { desc = "Replace the yank with the previous kill" }),
  -- Editing
  ["C-d"]       = cmd("delete-char", delete_char, { desc = "Delete the character after point" }),
  ["<del>"]     = cmd("delete-char", delete_char),
  ["<bs>"]      = cmd("delete-backward-char", delete_backward_char, { desc = "Delete the character before point" }),
  ["C-o"]       = cmd("open-line", open_line, { desc = "Insert a newline after point" }),
  ["C-t"]       = cmd("transpose-chars", transpose_chars, { desc = "Swap the characters around point" }),
  ["M-u"]       = cmd("upcase-word", case_word(iota.text.upper), { desc = "Upcase to the end of the word" }),
  ["M-l"]       = cmd("downcase-word", case_word(iota.text.lower), { desc = "Downcase to the end of the word" }),
  ["M-c"]       = cmd("capitalize-word", case_word(capitalize), { desc = "Capitalize the word" }),
  ["M-^"]       = cmd("delete-indentation", delete_indentation, { desc = "Join this line to the previous one" }),
  -- Declines when a mode binds the key, which the state map would outrank.
  ["<tab>"]     = { run = "indent-line", desc = "Reindent the line", when = function(ctx)
    local beneath = { view = ctx.view }
    local plain = iota.keymap.walk(beneath, { "<tab>" }).run
    beneath.buffer = ctx.buffer
    return iota.keymap.walk(beneath, { "<tab>" }).run == plain
  end },
  ["C-j"]       = { run = "newline-and-indent", desc = "Newline and indent" },
  -- Undo
  ["C-/"]       = cmd("undo", undo, { desc = "Undo" }),
  ["C-_"]       = cmd("undo", undo, { desc = "Undo" }),
  ["C-M-_"]     = cmd("undo-redo", redo, { desc = "Redo" }),
  -- Search
  ["C-s"]       = cmd("isearch-forward", function(ctx) iota.search.start(ctx, { direction = "forward", prefix = "I-search: " }) end, { keeps_mark = true, desc = "Incremental search forward" }),
  ["C-r"]       = cmd("isearch-backward", function(ctx) iota.search.start(ctx, { direction = "backward", prefix = "I-search backward: " }) end, { keeps_mark = true, desc = "Incremental search backward" }),
  ["C-M-s"]     = cmd("isearch-forward-regexp", function(ctx) iota.search.start(ctx, { direction = "forward", regex = true, prefix = "Regexp I-search: " }) end, { keeps_mark = true, desc = "Incremental regexp search forward" }),
  ["C-M-r"]     = cmd("isearch-backward-regexp", function(ctx) iota.search.start(ctx, { direction = "backward", regex = true, prefix = "Regexp I-search backward: " }) end, { keeps_mark = true, desc = "Incremental regexp search backward" }),
  ["M-%"]       = { run = "replace-interactive", desc = "Replace matches one at a time" },
  -- M-x keeps the argument: in `C-u 3 M-x forward-char` the count is for
  -- `forward-char` (docs/commands.org) and is consumed when that command
  -- runs.
  ["M-x"]       = cmd("execute-extended-command", function(ctx) iota.commandline.enter(ctx, "M-x ") end, { keeps_arg = true, keeps_mark = true, desc = "Run a command by name" }),
  -- Prefix maps: wait forever (timeout = false on the state).
  ["C-x"] = {
    ["("]   = cmd("kmacro-start-macro", kmacro_start, { keeps_mark = true, desc = "Start defining a keyboard macro" }),
    [")"]   = cmd("kmacro-end-macro", kmacro_end, { keeps_mark = true, desc = "End the keyboard macro being defined" }),
    ["e"]   = cmd("kmacro-end-and-call-macro", kmacro_call, { keeps_mark = true, desc = "Replay the last keyboard macro" }),
    ["C-s"] = { run = "save", desc = "Save the buffer" },
    ["C-f"] = { run = "edit", desc = "Open a file" },
    ["C-w"] = { run = "write-file", desc = "Save the buffer under a new name" },
    ["C-c"] = { run = "quit", desc = "Leave the editor" },
    ["C-x"] = cmd("exchange-point-and-mark", exchange_point_and_mark, { keeps_mark = true, desc = "Swap point and mark" }),
    ["h"]   = cmd("mark-whole-buffer", mark_whole_buffer, { keeps_mark = true, desc = "Select the whole buffer" }),
    ["u"]   = cmd("undo", undo, { desc = "Undo" }),
    ["0"]   = { run = "close-window", desc = "Close this window" },
    ["1"]   = { run = "close-others", desc = "Close every other window" },
    ["2"]   = { run = "split", desc = "Split the window horizontally" },
    ["3"]   = { run = "vsplit", desc = "Split the window vertically" },
    ["o"]   = { run = "focus-next", desc = "Focus the next window" },
    ["b"]   = { run = "buffer", desc = "Switch to a buffer by name" },
    ["k"]   = { run = "kill-buffer", desc = "Close this buffer" },
    ["C-b"] = { run = "list-buffers", desc = "List the open buffers" },
  },
  ["C-h"] = {
    ["k"] = { run = "describe-key", desc = "Describe a key sequence" },
    ["f"] = { run = "list-commands", desc = "Browse the commands" },
    ["v"] = { run = "list-settings", desc = "Browse the settings" },
    ["a"] = { run = "apropos", desc = "Search help" },
    ["?"] = { run = "help", desc = "Open help" },
    ["m"] = { run = "describe-mode", desc = "Describe the modes active here" },
    ["b"] = { run = "list-bindings", desc = "List every key reachable here" },
  },
  ["<f1>"] = { run = "help", desc = "Open help" },
}

-- `C-M-i`, which some terminals send as `M-<tab>`, opens completion or takes the
-- next candidate. An open menu has `C-n` and `C-p` too: they decline, and the
-- completion mode's bindings beneath this map get them.
keymaps["C-M-i"] = { run = "completion-next" }
keymaps["M-<tab>"] = { run = "completion-next" }
for _, key in ipairs({ "C-n", "C-p" }) do
  keymaps[key].when = function(ctx) return not iota.completion.active(ctx.view) end
end

-- The emacs names for two shared commands, reachable from `M-x`.
iota.command.alias("query-replace", "replace-interactive")
iota.command.alias("switch-to-buffer", "buffer")

-- `M-<digit>` and `C-<digit>` feed the argument.
for d = 0, 9 do
  local digit = d
  local binding = cmd("digit-argument", function(ctx) feed_digit(ctx, digit) end,
    { keeps_arg = true, keeps_mark = true, desc = "Numeric argument" })
  keymaps["M-" .. d] = binding
  keymaps["C-" .. d] = binding
end

-- The ESC prefix mirrors every `M-` binding, for terminals with no
-- modifier protocol: `<esc> x` is `M-x`, and `<esc> C-s` is `C-M-s`. It waits
-- like every prefix. It is a view of the state's map and not a copy, so a key
-- bound later in `init.lua` has its ESC form too. A key set on the prefix
-- itself comes first.
local function with_meta(key)
  return key:match("^C%-.") and "C-M-" .. key:sub(3) or "M-" .. key
end
keymaps["<esc>"] = setmetatable({}, {
  __index = function(_, key)
    return type(key) == "string" and keymaps[with_meta(key)] or nil
  end,
  __pairs = function(own)
    local merged = {}
    for key, binding in next, keymaps do
      local control, rest = key:match("^(C?%-?)M%-(.+)$")
      if rest and (control == "" or control == "C-") then merged[control .. rest] = binding end
    end
    for key, binding in next, own do merged[key] = binding end
    return next, merged, nil
  end,
})

iota.state.define("insert", {
  cursor = "bar",
  timeout = false,
  fallback = self_insert,
  commit = function(ctx)
    if ctx.text and #ctx.text > 0 then ctx.view:insert(ctx.text, { coalesce = true }) end
    deactivate(ctx)
  end,
  settle = after_command,
  -- The command line and the search leave this state, and what is run from
  -- there is not the command that opened them.
  on_exit = function(ctx) this[ctx.view:id()] = nil end,
  keymaps = keymaps,
})

-- `C-s` / `C-r` inside a search continue it: the search state's own map
-- gains the two keys. `search-next` acts on the accepted search, so a step
-- inside the search accepts it, as `<cr>` does, and then runs it. The key names
-- the direction, whichever way the search was going.
do
  local search = iota.state.__defs.search
  if search and search.keymaps then
    local function again(direction)
      return {
        run = function(ctx)
          local accept = search.keymaps["<cr>"].run
          accept(ctx)
          if iota.search.last then iota.search.last.direction = direction end
          iota.command.run(ctx, "search-next", {})
        end,
        desc = direction == "forward" and "Move to the next match" or "Move to the previous match",
      }
    end
    search.keymaps["C-s"] = again("forward")
    search.keymaps["C-r"] = again("backward")
    -- isearch's own toggles: M-r regexp, M-c case folding, M-s w word.
    search.keymaps["M-r"] = { run = "search-toggle-regex" }
    search.keymaps["M-c"] = { run = "search-toggle-case" }
    search.keymaps["M-s"] = { ["w"] = { run = "search-toggle-word" } }
  end
end

-- One-time key legend, as in cua.
iota.status("C-x C-s save · C-x C-f open · C-s search · C-x C-c quit · C-h k describe key")
