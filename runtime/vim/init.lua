-- iota vim package: a verb→object modal model over the neutral core.
--
-- Opt-in (keymap-state-mode.org §13): loaded on top of runtime/core + runtime/base
-- when a user wants vim-style editing. It adds the `normal` and `operator-pending`
-- states, concrete WORD motions / text objects / operators, and the bindings —
-- all in terms of the core toolbox, never patching Rust. An emacs or kakoune
-- package is a sibling that does *not* load this.
--
-- v1 simplifications: `cw` deletes the trailing space (no `cw`→`ce` special
-- case, the file's stated simplification, docs/keybinding_packages.org §4.1).

-- ── Motions: function(buf, head, count) -> to_offset, inclusive[, "linewise"] ─

iota.motion.define("l", function(buf, head, count)
  local pos = head
  for _ = 1, count do pos = buf:next_boundary(pos) or pos end
  return pos, false
end, { desc = "Right one character" })
iota.motion.define("h", function(buf, head, count)
  local pos = head
  for _ = 1, count do pos = buf:prev_boundary(pos) or pos end
  return pos, false
end, { desc = "Left one character" })
iota.motion.define("0", function(buf, head, _count)
  return buf:line_to_byte(buf:byte_to_line(head)), false
end, { desc = "To the start of the line" })
iota.motion.define("$", function(buf, head, _count)
  local line = buf:byte_to_line(head)
  return buf:line_to_byte(line) + buf:line_content_len(line), false
end, { desc = "To the end of the line" })
iota.motion.define("^", function(buf, head, _count)
  return iota.text.first_non_blank(buf, buf:byte_to_line(head)), false
end, { desc = "To the first non-blank character of the line" })

-- Word motions (K-8): `w`/`b`/`e` are the three-class scanner ("word");
-- `W`/`B`/`E` are the two-class one ("WORD"), moved into runtime/core/text.lua
-- so vim and cua share one implementation. `e`/`E` are inclusive.
-- vim's `w`/`W`/`b`/`B` stop on an empty line ("an empty line is also a
-- word"); `e`/`E` do not. The scanner leaves that to the caller, so a
-- modeless package's word hop is not vim's.
local WORD_OPTS = { stop_at_empty_line = true }
local function word_motion(scan, mode, inclusive, opts)
  return function(buf, head, count)
    local pos = head
    for _ = 1, count do pos = scan(buf, pos, mode, opts) end
    return pos, inclusive
  end
end
iota.motion.define("w", word_motion(iota.text.next_word_start, "word", false, WORD_OPTS),
  { desc = "To the next word start" })
iota.motion.define("b", word_motion(iota.text.prev_word_start, "word", false, WORD_OPTS),
  { desc = "To the previous word start" })
iota.motion.define("e", word_motion(iota.text.next_word_end, "word", true),
  { desc = "To the next word end (inclusive)" })
iota.motion.define("W", word_motion(iota.text.next_word_start, "WORD", false, WORD_OPTS),
  { desc = "To the next WORD start" })
iota.motion.define("B", word_motion(iota.text.prev_word_start, "WORD", false, WORD_OPTS),
  { desc = "To the previous WORD start" })
iota.motion.define("E", word_motion(iota.text.next_word_end, "WORD", true),
  { desc = "To the next WORD end (inclusive)" })

-- `gg`/`G`: absolute line `count` (1-based, clamped), first non-blank,
-- linewise as an operator motion (`dG`, `dgg` operate on whole lines). Both
-- names share this — `gg` with no count and `G` with an explicit count are
-- the same "go to line N" computation; only bare `G` (no count at all)
-- differs, and that distinction is resolved at the binding (see `G_motion`
-- below), since by the time a count reaches a motion function it has already
-- been defaulted to 1 and "no count" is indistinguishable from "count 1".
local function goto_line_motion(buf, _head, count)
  local last = iota.vim.last_line(buf)
  local line = math.min(math.max(count - 1, 0), last)
  return iota.text.first_non_blank(buf, line), false, "linewise"
end
iota.motion.define("gg", goto_line_motion, { desc = "To the first line, or line N (linewise)" })
iota.motion.define("G", goto_line_motion, { desc = "To the last line, or line N (linewise)" })

-- vim's last line: the rope counts the empty line after a trailing newline
-- as a line of its own, vim does not — `G` and the ex `$` both stop on the
-- last line that holds text (or the sole empty line of an empty buffer).
iota.vim = iota.vim or {}
function iota.vim.last_line(buf)
  local last = buf:len_lines() - 1
  if last > 0 and buf:line_content_len(last) == 0 then return last - 1 end
  return last
end

local function last_line_motion(buf, _head, _count)
  return iota.text.first_non_blank(buf, iota.vim.last_line(buf)), false, "linewise"
end

-- Resolve `G`'s bare/counted split at bind time, where the raw `ctx.count`
-- (still `nil` when absent) is available. A count typed before the operator
-- (`3dG`) has already been taken by it, so the pending operator's count
-- counts too; `iota.op.complete` composes the two for the motion.
local function G_motion(ctx)
  local pending = iota.op.__pending[ctx.view:id()]
  local counted = ctx.count or (pending and pending.count)
  return counted and "G" or last_line_motion
end

-- `{`/`}`: to the next/previous EMPTY line (content length 0 — a
-- whitespace-only line is not a boundary, vim's rule) or the buffer
-- start/end; exclusive; a count repeats the step.
local function is_empty_line(buf, line) return buf:line_content_len(line) == 0 end
-- A paragraph boundary is the empty line *after a paragraph*: leaving a
-- blank run first, then the paragraph it leads to, so consecutive blank
-- lines are one boundary (vim's `did_skip`). With no blank line after the
-- last paragraph, `}` lands at the end of its last line; `{` at the buffer
-- start. The rope's empty line after a trailing newline is not a line.
iota.motion.define("}", function(buf, head, count)
  local pos, last = head, iota.vim.last_line(buf)
  for _ = 1, count do
    local l = buf:byte_to_line(pos)
    if l > last then break end
    while l <= last and is_empty_line(buf, l) do l = l + 1 end
    while l <= last and not is_empty_line(buf, l) do l = l + 1 end
    if l > last then
      pos = buf:line_to_byte(last) + buf:line_content_len(last)
    else
      pos = buf:line_to_byte(l)
    end
  end
  return pos, false
end, { desc = "To the next paragraph boundary" })
iota.motion.define("{", function(buf, head, count)
  local pos = head
  for _ = 1, count do
    local l = math.min(buf:byte_to_line(pos), iota.vim.last_line(buf))
    while l > 0 and is_empty_line(buf, l) do l = l - 1 end
    while l > 0 and not is_empty_line(buf, l) do l = l - 1 end
    pos = buf:line_to_byte(l)
  end
  return pos, false
end, { desc = "To the previous paragraph boundary" })

-- ── Structural motions (TS-4): next/prev function start ─────────────────────
-- Built on the neutral `iota.syntax` toolbox; with no language attached the
-- helpers return nil and the motion holds still (feature-testable, no error).

iota.motion.define("]f", function(buf, head, count)
  local pos = head
  for _ = 1, count do
    local nxt = iota.syntax.next_object(buf, pos, "function")
    if not nxt then break end
    pos = nxt
  end
  return pos, false
end, { desc = "To the next function start" })
iota.motion.define("[f", function(buf, head, count)
  local pos = head
  for _ = 1, count do
    local prev = iota.syntax.prev_object(buf, pos, "function")
    if not prev then break end
    pos = prev
  end
  return pos, false
end, { desc = "To the previous function start" })

-- ── Bracket matching (`%`) ────────────────────────────────────────────────
-- Forward scan from an opener's position to its matching closer, and backward
-- from a point to an enclosing opener, counting nesting across the whole
-- buffer (quotes/comments are not special, v1). Shared with the pair text
-- objects below.

local BRACKET_OPEN = { ["("] = ")", ["["] = "]", ["{"] = "}" }
local BRACKET_CLOSE = { [")"] = "(", ["]"] = "[", ["}"] = "{" }

local function match_forward(buf, from, open, close)
  local len = buf:len_bytes()
  local depth, p = 1, from
  while p < len do
    p = buf:next_boundary(p) or len
    if p >= len then break end
    local c = buf:char_at(p)
    if c == open then depth = depth + 1
    elseif c == close then
      depth = depth - 1
      if depth == 0 then return p end
    end
  end
  return nil
end

-- The scan starts one boundary *before* `pos`, so a closer sitting at `pos`
-- is never counted: whether `pos` is that closer or ordinary content inside
-- the pair, the first unmatched opener met going back is the one wanted,
-- and the depth starts at zero in both cases.
local function match_backward(buf, pos, open, close)
  local depth, p = 0, pos
  while p > 0 do
    p = buf:prev_boundary(p) or 0
    local c = buf:char_at(p)
    if c == close then depth = depth + 1
    elseif c == open then
      if depth == 0 then return p end
      depth = depth - 1
    end
  end
  return nil
end

-- Scan forward on the caret's line for the first of `( ) [ ] { }`; jump to
-- its match. No bracket on the line → no move. Inclusive (the target bracket
-- itself is covered, so `d%` deletes through it).
iota.motion.define("%", function(buf, head, _count)
  local line = buf:byte_to_line(head)
  local line_end = buf:line_to_byte(line) + buf:line_content_len(line)
  local pos, ch = head, nil
  while pos < line_end do
    local c = buf:char_at(pos)
    if BRACKET_OPEN[c] or BRACKET_CLOSE[c] then ch = c; break end
    pos = buf:next_boundary(pos) or line_end
  end
  if not ch then return head, false end
  local target = BRACKET_OPEN[ch] and match_forward(buf, pos, ch, BRACKET_OPEN[ch])
    or match_backward(buf, pos, BRACKET_CLOSE[ch], ch)
  if not target then return head, false end
  return target, true
end, { desc = "To the bracket matching the first one on the line (inclusive)" })

-- ── Text objects: function(buf, head) -> { from, to } ───────────────────────

-- `iw`/`iW`: the run under the caret (K-8's word/WORD classes). `aw`/`aW`
-- add the trailing blanks on the line — never the newline, so `daw` on a
-- line's last word does not join the next line — or, with none, the leading
-- blanks; on whitespace the object is that run plus the word after it (vim).
local function blank(c) return c == " " or c == "\t" end
local function around_word(buf, head, mode)
  local from, to = iota.text.word_at(buf, head, mode)
  local len = buf:len_bytes()
  if from < to and iota.text.class(buf:char_at(from), mode) == "space" then
    if to < len and not iota.text.is_space(buf:char_at(to)) then
      local _, word_to = iota.text.word_at(buf, to, mode)
      return { from = from, to = word_to }
    end
    return { from = from, to = to }
  end
  local added = false
  while to < len and blank(buf:char_at(to)) do
    to = buf:next_boundary(to) or len
    added = true
  end
  if added then return { from = from, to = to } end
  while from > 0 do
    local pb = buf:prev_boundary(from) or 0
    if not blank(buf:char_at(pb)) then break end
    from = pb
  end
  return { from = from, to = to }
end
iota.textobject.define("iw", function(buf, head)
  local from, to = iota.text.word_at(buf, head, "word")
  return { from = from, to = to }
end, { desc = "Inner word" })
iota.textobject.define("aw", function(buf, head) return around_word(buf, head, "word") end,
  { desc = "A word, with its trailing blanks" })
iota.textobject.define("iW", function(buf, head)
  local from, to = iota.text.word_at(buf, head, "WORD")
  return { from = from, to = to }
end, { desc = "Inner WORD" })
iota.textobject.define("aW", function(buf, head) return around_word(buf, head, "WORD") end,
  { desc = "A WORD, with its trailing blanks" })

-- Function text objects (TS-4): `af` is the whole enclosing function, `if`
-- its body's contents. Outside any function (or with no tree) the object is
-- the empty region at the caret — the operator applies to nothing.
local function fn_object(inner)
  return function(buf, head)
    return iota.syntax.object_region(buf, head, "function", inner)
      or { from = head, to = head }
  end
end
iota.textobject.define("af", fn_object(false), { desc = "A function (the whole definition)" })
iota.textobject.define("if", fn_object(true), { desc = "Inner function (its body)" })

-- Whole-line span `[from_line, to_line]` as a linewise region; mirrors
-- `iota.op.region_linewise`'s last-line rule (eat the preceding newline
-- instead of a following one that does not exist).
local function line_span(buf, from_line, to_line)
  local from = buf:line_to_byte(from_line)
  local after = to_line + 1
  if after < buf:len_lines() then
    return { from = from, to = buf:line_to_byte(after), linewise = true }
  end
  if from > 0 then from = from - 1 end
  return { from = from, to = buf:len_bytes(), linewise = true }
end

local function line_empty(buf, line) return buf:line_content_len(line) == 0 end

-- The maximal run of lines around `line` sharing `want_empty`'s blank-ness.
local function paragraph_run(buf, line, want_empty)
  local last = iota.vim.last_line(buf)
  local from, to = math.min(line, last), math.min(line, last)
  while from > 0 and line_empty(buf, from - 1) == want_empty do from = from - 1 end
  while to < last and line_empty(buf, to + 1) == want_empty do to = to + 1 end
  return from, to
end

-- `ip`/`ap`: a paragraph is the run of non-empty lines around the caret, or
-- the run of empty lines when the caret sits on one. `ap` adds the following
-- run of empty lines, or — with none after (buffer end) — the preceding run;
-- on a blank run, `ap` adds the paragraph that follows it (vim). The rope's
-- empty line after a trailing newline is never part of a run.
iota.textobject.define("ip", function(buf, head)
  local line = math.min(buf:byte_to_line(head), iota.vim.last_line(buf))
  local from, to = paragraph_run(buf, line, line_empty(buf, line))
  return line_span(buf, from, to)
end, { desc = "Inner paragraph" })
iota.textobject.define("ap", function(buf, head)
  local last = iota.vim.last_line(buf)
  local line = math.min(buf:byte_to_line(head), last)
  local want_empty = line_empty(buf, line)
  local from, to = paragraph_run(buf, line, want_empty)
  if want_empty then
    if to < last then
      local _, to2 = paragraph_run(buf, to + 1, false)
      to = to2
    end
  elseif to < last and line_empty(buf, to + 1) then
    local _, to2 = paragraph_run(buf, to + 1, true)
    to = to2
  elseif from > 0 and line_empty(buf, from - 1) then
    local from2 = (paragraph_run(buf, from - 1, true))
    from = from2
  end
  return line_span(buf, from, to)
end, { desc = "A paragraph, with the blank lines after it" })

-- ── Bracket and quote text objects ──────────────────────────────────────────
-- Pair keys → the two delimiter characters, plus vim's `b`/`B` aliases.
local PAIR_KEYS = {
  ["("] = { "(", ")" }, [")"] = { "(", ")" }, b = { "(", ")" },
  ["["] = { "[", "]" }, ["]"] = { "[", "]" },
  ["{"] = { "{", "}" }, ["}"] = { "{", "}" }, B = { "{", "}" },
  ["<"] = { "<", ">" }, [">"] = { "<", ">" },
}
local QUOTE_KEYS = { ['"'] = '"', ["'"] = "'", ["`"] = "`" }

-- The innermost `open`/`close` pair enclosing `pos`, `level` levels out
-- (`2i(`): the caret on an opener or closer counts as inside that pair. No
-- such level → nil (the operator applies to nothing, the `if`/`af` rule).
local function find_pair(buf, pos, open, close, level)
  local from, to
  for i = 1, level do
    local c = pos < buf:len_bytes() and buf:char_at(pos) or nil
    if c == open then from = pos
    else from = match_backward(buf, pos, open, close) end
    if not from then return nil end
    to = match_forward(buf, from, open, close)
    if not to then return nil end
    -- The next level out starts before this opener; an opener at the buffer
    -- start has nothing outside it (`3i(` with two levels selects nothing).
    if i < level then
      if from == 0 then return nil end
      pos = buf:prev_boundary(from) or 0
    end
  end
  return from, to
end

local function pair_region(buf, head, open, close, inner, level)
  local from, to = find_pair(buf, head, open, close, math.max(level, 1))
  if not from then return { from = head, to = head } end
  if inner then return { from = buf:next_boundary(from) or from, to = to } end
  return { from = from, to = buf:next_boundary(to) or to }
end

-- Every `[open, close]` span for one quote character on `line`, scanned as
-- alternating open/close; a backslash escapes the char after it (including
-- the quote itself, which then neither opens nor closes a span).
local function quote_spans(buf, line, quote)
  local start = buf:line_to_byte(line)
  local stop = start + buf:line_content_len(line)
  local spans, open, pos = {}, nil, start
  while pos < stop do
    local c = buf:char_at(pos)
    if c == "\\" then
      pos = buf:next_boundary(pos) or stop
      pos = buf:next_boundary(pos) or stop
    else
      if c == quote then
        if open then spans[#spans + 1] = { open, pos }; open = nil
        else open = pos end
      end
      pos = buf:next_boundary(pos) or stop
    end
  end
  return spans
end

-- vim's quote rule: current line only. Inside a span (counting quotes from
-- the line start) → that span; else the first span after the caret; else nil.
local function quote_target(buf, head, quote)
  local spans = quote_spans(buf, buf:byte_to_line(head), quote)
  for _, s in ipairs(spans) do
    if head >= s[1] and head <= s[2] then return s[1], s[2] end
  end
  for _, s in ipairs(spans) do
    if s[1] > head then return s[1], s[2] end
  end
  return nil
end

local function quote_region(buf, head, quote, inner)
  local open_pos, close_pos = quote_target(buf, head, quote)
  if not open_pos then return { from = head, to = head } end
  if inner then return { from = buf:next_boundary(open_pos) or open_pos, to = close_pos } end
  local line = buf:byte_to_line(open_pos)
  local line_start = buf:line_to_byte(line)
  local line_stop = line_start + buf:line_content_len(line)
  local from, to, added = open_pos, buf:next_boundary(close_pos) or close_pos, false
  while to < line_stop and iota.text.is_space(buf:char_at(to)) do
    to = buf:next_boundary(to) or line_stop
    added = true
  end
  if added then return { from = from, to = to } end
  while from > line_start do
    local pb = buf:prev_boundary(from) or line_start
    if not iota.text.is_space(buf:char_at(pb)) then break end
    from = pb
  end
  return { from = from, to = to }
end

for key, p in pairs(PAIR_KEYS) do
  iota.textobject.define("i" .. key, function(buf, head) return pair_region(buf, head, p[1], p[2], true, 1) end,
    { desc = "Inside the enclosing " .. p[1] .. p[2] })
  iota.textobject.define("a" .. key, function(buf, head) return pair_region(buf, head, p[1], p[2], false, 1) end,
    { desc = "The enclosing " .. p[1] .. p[2] .. " and its contents" })
end
for key, q in pairs(QUOTE_KEYS) do
  iota.textobject.define("i" .. key, function(buf, head) return quote_region(buf, head, q, true) end,
    { desc = "Inside the enclosing " .. q .. " quotes" })
  iota.textobject.define("a" .. key, function(buf, head) return quote_region(buf, head, q, false) end,
    { desc = "The enclosing " .. q .. " quotes and their contents" })
end

-- ── Registers: the vim register model (keymap-state-mode.org §9.4) ────────────
-- The store (`iota.register`) is neutral core; everything here is vim policy —
-- the special registers (black hole `"_`, numbered `"0`/`"1`-`"9`, small-delete
-- `"-`, uppercase append `"A`-`"Z`) and the unnamed-register mirroring rule.

-- Block-shaped registers (keymap §9.3): a block yank/cut stores one slot per
-- row through the neutral store like any multi-cursor grab; its *shape* is a
-- package-private sidecar so paste can rebuild the rectangle. Refreshed on
-- every write, so a later non-block grab clears the flag.
local block_regs = {}  -- register name -> true when its last write was a block

local function is_upper(name)  -- an append target `"A`-`"Z`
  return name and #name == 1 and name >= "A" and name <= "Z"
end

-- Concatenate an existing grab with a new one slot-wise (uppercase append). A
-- linewise component makes the whole result linewise and joins with a newline;
-- an empty side is skipped so appending to an empty register is a plain set.
local function append_slots(old, old_line, new, new_line)
  local linewise = old_line or new_line
  local sep = linewise and "\n" or ""
  local out = {}
  for i = 1, math.max(#old, #new) do
    local a, b = old[i] or "", new[i] or ""
    if #a == 0 then out[i] = b
    elseif #b == 0 then out[i] = a
    else out[i] = a .. sep .. b end
  end
  return out, linewise
end

-- Write into register `name`, honoring the black hole (`"_`, discards) and
-- uppercase append (`"A` → append to `"a`). The block-shape sidecar rides along.
local function write_register(name, slots, linewise, blockwise)
  if name == "_" then return end
  -- System clipboard (P4-27/P4-22): "+/"* write through the wire, not the
  -- neutral store. Slots join with "\n"; a linewise grab carries the trailing
  -- "\n" sentinel so a later read recovers its shape (paste's read heuristic).
  -- Fire-and-forget (no yield); the unnamed-register mirror in store_cut/
  -- store_yank still lands locally, so `"+yy` then plain `p` works.
  if name == "+" or name == "*" then
    local joined = table.concat(slots, "\n")
    if linewise then joined = joined .. "\n" end
    iota.clipboard.write(joined, name)
    return
  end
  if is_upper(name) then
    local low = name:lower()
    local old, old_line = iota.register.get(low)
    if old then slots, linewise = append_slots(old, old_line, slots, linewise) end
    name = low
  end
  iota.register.set(name, slots, linewise)
  block_regs[name] = blockwise
end

-- Shift the delete ring `"9`←`"8`←…←`"1` (oldest drops) and land the new cut in
-- `"1`. Iterating high→low reads each source before it is overwritten.
local function shift_delete_ring(slots, linewise, blockwise)
  for i = 9, 2, -1 do
    local src, dst = tostring(i - 1), tostring(i)
    local s, lw = iota.register.get(src)
    if s then iota.register.set(dst, s, lw); block_regs[dst] = block_regs[src] end
  end
  iota.register.set("1", slots, linewise)
  block_regs["1"] = blockwise
end

-- Store a *cut* (delete / change / `x`) per vim's rules. A named target skips
-- the numbered registers (`:help quote1`); otherwise linewise/multi-line cuts
-- shift the ring and small (charwise, single-line) cuts go to `"-`. The unnamed
-- register always mirrors, except the black hole.
local function store_cut(name, slots, linewise, blockwise, multiline)
  local named = name and name ~= '"'
  if named then
    write_register(name, slots, linewise, blockwise)
    if name == "_" then return end
  end
  write_register('"', slots, linewise, blockwise)
  if not named then
    if linewise or multiline then shift_delete_ring(slots, linewise, blockwise)
    else write_register("-", slots, linewise, blockwise) end
  end
end

-- Store a *yank* per vim's rules: the unnamed register mirrors, and — unless a
-- register was named (`:help quote0`) — `"0` holds the last yank.
local function store_yank(name, slots, linewise, blockwise)
  local named = name and name ~= '"'
  if named then
    write_register(name, slots, linewise, blockwise)
    if name == "_" then return end
  end
  write_register('"', slots, linewise, blockwise)
  if not named then write_register("0", slots, linewise, blockwise) end
end

-- Gather each cursor's region text and route it into registers. `is_cut`
-- distinguishes delete/change (fills the numbered ring / small-delete) from
-- yank (fills `"0`); a linewise grab is normalized to bare line content so
-- paste can re-add newlines.
local function collect_register(ctx, regions, is_cut)
  local linewise = regions[1] and regions[1].linewise or false
  local blockwise = regions[1] and regions[1].blockwise or nil
  local slots, multiline = {}, blockwise ~= nil
  for i, r in ipairs(regions) do
    local s = ctx.buffer:slice(r.from, r.to)
    if linewise then s = (s:gsub("^\n", "")):gsub("\n$", "") end
    if s:find("\n") then multiline = true end
    slots[i] = s
  end
  if is_cut then store_cut(ctx.register, slots, linewise, blockwise, multiline)
  else store_yank(ctx.register, slots, linewise, blockwise) end
end

local function delete_edits(region)
  if region.from >= region.to then return {} end
  return { { op = "delete", start = region.from, ["end"] = region.to } }
end

-- ── Operators ───────────────────────────────────────────────────────────────
-- delete/change fill the register as cuts (vim's "delete is cut"); yank fills it
-- as a yank. The `collect` hook closes over which, so the register policy above
-- sees the distinction the operator name would otherwise carry.
local function cut_collect(ctx, regions) collect_register(ctx, regions, true) end
local function yank_collect(ctx, regions) collect_register(ctx, regions, false) end

iota.operator.define("delete", { after = "normal", collect = cut_collect, apply = delete_edits,
  desc = "Delete into the register" })
iota.operator.define("change", { after = "insert", collect = cut_collect, apply = delete_edits,
  desc = "Delete into the register and enter insert" })
iota.operator.define("yank",   { after = "normal", collect = yank_collect, apply = function() return {} end,
  desc = "Copy into the register" })

-- `>`/`<`/`=`/`g~`/`gu`/`gU` (docs/keybinding_packages.org §4): indent, reindent,
-- and case operators. None touch a register — `iota.op.run` only calls
-- `op.collect` when one is set, and these define none.

-- The line range `region`'s bytes touch, ignoring its own `linewise` flag: an
-- indent/reindent operator always works on whole lines however its region was
-- built (`>w`, `>>`, `>ip` all indent the same lines). An empty region (a
-- motion that held still, or an empty text object) touches nothing.
--
-- A linewise region covering the buffer's last line eats the *preceding*
-- newline instead of a following one that does not exist (`whole_lines`,
-- `line_span` above) — so `region.from` can land one byte into the line
-- before the true first line. Recognizable as not actually being that
-- line's start; charwise regions (`>w`, `gUiw`) never do this, so the check
-- is gated on `linewise`.
local function covering_lines(buf, region)
  if region.to <= region.from then return nil end
  local to_line = buf:byte_to_line(buf:prev_boundary(region.to) or region.from)
  local from_line = buf:byte_to_line(region.from)
  if region.linewise and region.from ~= buf:line_to_byte(from_line) then
    from_line = from_line + 1
  end
  return from_line, math.max(from_line, to_line)
end

-- `>`/`<`: shift each covered line by one `iota.syntax.indent_unit(buf)` —
-- inserted for `>`, or removed for `<` as up to that many leading blank bytes
-- (clipped to what the line actually has, vim's shiftwidth-removal rule). A
-- blank line is never given trailing whitespace by `>`.
local function indent_apply(dir)
  return function(region, ctx)
    local buf = ctx.buffer
    local from_line, to_line = covering_lines(buf, region)
    if not from_line then return {} end
    local unit = iota.syntax.indent_unit(buf)
    local edits = {}
    for line = from_line, to_line do
      local start = buf:line_to_byte(line)
      if dir > 0 then
        if buf:line_content_len(line) > 0 then
          edits[#edits + 1] = { op = "insert", at = start, text = unit }
        end
      else
        local stop = start + buf:line_content_len(line)
        local remove_to, budget = start, #unit
        while remove_to < stop and budget > 0 and blank(buf:char_at(remove_to)) do
          remove_to = buf:next_boundary(remove_to) or stop
          budget = budget - 1
        end
        if remove_to > start then
          edits[#edits + 1] = { op = "delete", start = start, ["end"] = remove_to }
        end
      end
    end
    return edits
  end
end

-- `=`: reindent each covered line through the same computation
-- `iota.syntax.reindent_line` uses, expressed as edit intents instead of the
-- helper's own direct mutation — `op.apply` must stay pure so multi-cursor
-- gather-then-apply sees a consistent pre-edit snapshot for every cursor. With
-- no language attached (or no opinion at a line) `indent_at` returns nil and
-- that line contributes no edits, so `=` is a no-op that preserves the text.
local function reindent_edits(buf, line)
  local level = iota.syntax.indent_at(buf, line)
  if not level then return {} end
  local want = iota.syntax.indent_unit(buf):rep(level)
  local start = buf:line_to_byte(line)
  local stop = start + buf:line_content_len(line)
  local anchor = start
  while anchor < stop and iota.text.is_space(buf:char_at(anchor)) do
    anchor = buf:next_boundary(anchor) or stop
  end
  if buf:slice(start, anchor) == want then return {} end
  local edits = {}
  if anchor > start then edits[#edits + 1] = { op = "delete", start = start, ["end"] = anchor } end
  if #want > 0 then edits[#edits + 1] = { op = "insert", at = start, text = want } end
  return edits
end
local function reindent_apply(region, ctx)
  local buf = ctx.buffer
  local from_line, to_line = covering_lines(buf, region)
  if not from_line then return {} end
  local edits = {}
  for line = from_line, to_line do
    for _, e in ipairs(reindent_edits(buf, line)) do edits[#edits + 1] = e end
  end
  return edits
end

-- `g~`/`gu`/`gU`: case over the exact region (charwise, unlike indent) — the
-- doubled forms (`guu`/`gUU`/`g~~`) go linewise the same way `dd`/`cc`/`yy`
-- do, through `rec_linewise`. ASCII-only, like the rest of the file's word
-- classifier: non-ASCII bytes pass through `string.upper`/`lower` unchanged.
local function case_apply(mode)
  return function(region, ctx)
    if region.to <= region.from then return {} end
    local text = ctx.buffer:slice(region.from, region.to)
    local out = text
    if mode == "upper" then out = text:upper()
    elseif mode == "lower" then out = text:lower()
    else out = text:gsub("%a", function(c) return c:match("%u") and c:lower() or c:upper() end) end
    if out == text then return {} end
    return {
      { op = "delete", start = region.from, ["end"] = region.to },
      { op = "insert", at = region.from, text = out },
    }
  end
end

-- Where these operators rest the caret (`iota.op.run`'s `rest`, read after
-- the edit landed). None of them adds or removes a line, so the pre-edit
-- region still names the right lines; an empty region leaves the caret
-- where it was. The indent operators rest on the first covered line's
-- first non-blank; the case operators at the region start — for a linewise
-- region the first covered line's start (`guu` goes to column 0), which
-- `region.from` is not when that line is the buffer's last.
local function rest_first_non_blank(ctx, regions)
  local buf = ctx.buffer
  local targets = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local from_line = covering_lines(buf, regions[i])
    targets[i] = from_line and iota.text.first_non_blank(buf, from_line) or cur.head
  end
  return targets
end
local function rest_region_start(ctx, regions)
  local buf = ctx.buffer
  local targets = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local region = regions[i]
    local from_line = covering_lines(buf, region)
    if not from_line then
      targets[i] = cur.head
    elseif region.linewise then
      targets[i] = buf:line_to_byte(from_line)
    else
      targets[i] = region.from
    end
  end
  return targets
end

iota.operator.define("indent-right", { after = "normal", apply = indent_apply(1), rest = rest_first_non_blank,
  desc = "Indent the lines one level" })
iota.operator.define("indent-left", { after = "normal", apply = indent_apply(-1), rest = rest_first_non_blank,
  desc = "Unindent the lines one level" })
iota.operator.define("reindent", { after = "normal", apply = reindent_apply, rest = rest_first_non_blank,
  desc = "Reindent the lines by the language's rules" })
iota.operator.define("case-toggle", { after = "normal", apply = case_apply("toggle"), rest = rest_region_start,
  desc = "Toggle the case of the text" })
iota.operator.define("case-lower", { after = "normal", apply = case_apply("lower"), rest = rest_region_start,
  desc = "Lowercase the text" })
iota.operator.define("case-upper", { after = "normal", apply = case_apply("upper"), rest = rest_region_start,
  desc = "Uppercase the text" })

-- The char-boundary-snapped byte offset of (line, col), clamped to the row.
local function row_pos(buf, line, col)
  local start = buf:line_to_byte(line)
  local limit = start + math.min(col, buf:line_content_len(line))
  local pos = start
  while pos < limit do
    local nb = buf:next_boundary(pos)
    if not nb or nb > limit then break end
    pos = nb
  end
  return pos
end

-- ── Page motions (G1-2/G1-3) ─────────────────────────────────────────────
-- `C-f`/`C-b`/`C-d`/`C-u` scroll by the view's height, which motions can't see
-- on their own signature (`buf, head, count`) — so these close over `ctx.view`
-- at bind time (the D-7 find-char seam) to read `view:viewport().height`.
-- That makes them ordinary motion closures, so they compose with operators
-- and visual selections through the neutral machinery above with no
-- find-specific (or page-specific) plumbing. Byte-column clamped like the
-- Rust vertical motions (`view.rs`'s `vertical`), reusing `row_pos`.

-- Step `lines` rows up/down from `head`, holding the byte column steady;
-- clamps to the first/last line rather than erroring off either end.
local function vertical_n(buf, head, lines, down)
  local line, col = buf:byte_to_line_col(head)
  local last = iota.vim.last_line(buf)
  local target = down and math.min(line + lines, last) or math.max(line - lines, 0)
  return row_pos(buf, target, col)
end

-- `j`/`k` as operator motions (`dj`, `dk`, `yj`): linewise over `vertical_n`.
-- The normal-state `j`/`k` bindings keep using `ctx.view:move` unchanged —
-- these exist only for operator-pending and visual (charwise extend).
iota.motion.define("j", function(buf, head, count)
  return vertical_n(buf, head, count, true), false, "linewise"
end, { desc = "Down a line (linewise)" })
iota.motion.define("k", function(buf, head, count)
  return vertical_n(buf, head, count, false), false, "linewise"
end, { desc = "Up a line (linewise)" })
-- `+`/`-`: a line down/up onto its first non-blank, linewise like `j`/`k`;
-- `<cr>` is vim's other spelling of `+`.
iota.motion.define("+", function(buf, head, count)
  local pos = vertical_n(buf, head, count, true)
  return iota.text.first_non_blank(buf, buf:byte_to_line(pos)), false, "linewise"
end, { desc = "Down a line, onto its first non-blank (linewise)" })
iota.motion.define("-", function(buf, head, count)
  local pos = vertical_n(buf, head, count, false)
  return iota.text.first_non_blank(buf, buf:byte_to_line(pos)), false, "linewise"
end, { desc = "Up a line, onto its first non-blank (linewise)" })

-- A page-motion closure for `C-f`/`C-b`: a full page scaled by `count` (vim:
-- count = number of pages, e.g. `3 C-f`).
local function page_motion(view, down)
  return function(buf, head, count)
    return vertical_n(buf, head, view:viewport().height * count, down), false
  end
end

-- `H`/`M`/`L`: viewport top/middle/bottom line, first non-blank — closures
-- over `ctx.view` like `page_motion`, since the target depends on the
-- viewport, not just the buffer. A count on `H`/`L` is the Nth line from the
-- top/bottom (clamped into the viewport); `M` ignores it. Linewise as
-- operator motions.
local function viewport_motion(view, which)
  return function(buf, _head, count)
    local vp = view:viewport()
    local last = iota.vim.last_line(buf)
    local top = vp.top_line
    local bottom = math.min(top + vp.height - 1, last)
    local line
    if which == "H" then line = math.min(top + count - 1, bottom)
    elseif which == "L" then line = math.max(bottom - count + 1, top)
    else line = top + (bottom - top) // 2 end
    return iota.text.first_non_blank(buf, line), false, "linewise"
  end
end

-- Counted `C-d`/`C-u` (vim's 'scroll' option): an explicit count sets this
-- view's half-page scroll size and persists it for later bare presses; with
-- no count, the persisted size (or half the viewport height, uninitialized).
-- A count reaching a *motion* has already lost the "absent vs 1" distinction
-- (`ctx.count or 1` upstream), so this reads the raw `ctx.count` itself at
-- bind time, like `G_motion` does for the same reason.
local scroll_size = {}  -- view id -> lines
iota.hook.add("view-closed", function(ev)
  if ev and ev.view then scroll_size[ev.view:id()] = nil end
end, { id = "vim.scroll-size.view-closed" })

local function half_page(ctx, down)
  local vid = ctx.view:id()
  if ctx.count then scroll_size[vid] = ctx.count end
  local lines = scroll_size[vid] or math.max(ctx.view:viewport().height // 2, 1)
  return function(buf, head, _count) return vertical_n(buf, head, lines, down), false end
end

-- Paste a block-shaped register (keymap §9.3): slot j lands at (caret line +
-- j, the caret's byte column clamped to that row) — each caret spawns the
-- whole rectangle. Rows past end-of-buffer are appended as one newline-joined
-- edit; short rows are not space-padded (v1). All offsets are computed against
-- the pre-edit snapshot; the engine's batch application orders them.
local function block_paste(ctx, slots, after)
  local buf = ctx.buffer
  local edits, carets = {}, {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local at = after and (buf:next_boundary(cur.head) or cur.head) or cur.head
    local line, col = buf:byte_to_line_col(at)
    carets[i] = at
    local overflow = {}
    for j, text in ipairs(slots) do
      local target = line + j - 1
      if target >= buf:len_lines() then
        overflow[#overflow + 1] = text
      elseif #text > 0 then
        edits[#edits + 1] = { op = "insert", at = row_pos(buf, target, col), text = text }
      end
    end
    if #overflow > 0 then
      edits[#edits + 1] =
        { op = "insert", at = buf:len_bytes(), text = "\n" .. table.concat(overflow, "\n") }
    end
  end
  ctx.view:apply_operator(edits, carets)
end

-- The byte length of the leading run of spaces/tabs in `s` — the paste
-- caret's "first non-blank" target lands `at` plus this many bytes into the
-- first pasted line, wherever `at` itself falls.
local function leading_blank_bytes(s)
  local n = 0
  while n < #s and blank(s:sub(n + 1, n + 1)) do n = n + 1 end
  return n
end

-- Paste the selected register (default `"`) at each cursor. Slot i → cursor i
-- when counts match (MC-5), else the slots are joined. Line-wise pastes open
-- lines below (`p`) or above (`P`); char-wise inserts after (`p`) or at (`P`)
-- the caret. A block-shaped register rebuilds its rectangle instead. Vim
-- rests the caret on the first non-blank of the first pasted line (linewise)
-- or the pasted text's last character (charwise) — `carets` above are
-- pre-edit insert points, so the true target is set in a second, edit-less
-- `apply_operator` once the insert has landed.
function iota.op.paste(ctx, after)
  local name = ctx.register or '"'
  local slots, linewise, blockwise
  if name == "%" then
    -- Read-only filename register: computed on demand, never stored.
    local path = ctx.buffer:file_path()
    slots, linewise = path and { path } or {}, false
  elseif name == "+" or name == "*" then
    -- System clipboard (P4-27): the read yields, so the command demotes and
    -- resumes with the clipboard text — or `nil` if the client has no clipboard
    -- or declined, in which case the operator aborts with a message and no edit.
    local text = iota.clipboard.read(name)
    if text == nil then
      iota.message("clipboard unavailable")
      return
    end
    -- Trailing "\n" ⇒ linewise, matching vim's own clipboard heuristic. Strip
    -- the sentinel so the linewise paste below re-adds it. The clipboard is one
    -- slot: every cursor pastes the same text (the one-slot rule).
    linewise = text:sub(-1) == "\n"
    if linewise then text = text:sub(1, -2) end
    slots = { text }
  else
    slots, linewise = iota.register.get(name)
    blockwise = block_regs[name]
  end
  if not slots or #slots == 0 then return end
  if blockwise then return block_paste(ctx, slots, after) end
  local cursors = ctx.view:cursors()
  -- Per cursor: the bytes its insert adds, and where within them the caret
  -- rests (vim: a linewise paste on the first pasted line's first non-blank,
  -- a charwise one on the pasted text's last character).
  local edits, carets, lengths, rests = {}, {}, {}, {}
  for i, cur in ipairs(cursors) do
    local text = slots[i]
    if text == nil or #slots ~= #cursors then
      text = table.concat(slots, linewise and "\n" or "")
    end
    if linewise then
      local line = ctx.buffer:byte_to_line(cur.head)
      local at
      if not after then
        at = ctx.buffer:line_to_byte(line)
        edits[#edits + 1] = { op = "insert", at = at, text = text .. "\n" }
        rests[i] = leading_blank_bytes(text)
      elseif line + 1 < ctx.buffer:len_lines() then
        at = ctx.buffer:line_to_byte(line + 1)
        edits[#edits + 1] = { op = "insert", at = at, text = text .. "\n" }
        rests[i] = leading_blank_bytes(text)
      else
        -- Last line: append below it. The caret is a *pre-edit* coordinate
        -- (`apply_operator` positions carets before applying edits), so it must
        -- be `at` (end of buffer), not `at + 1` — which only exists once the
        -- pasted "\n" lands and would be out of bounds pre-edit.
        at = ctx.buffer:len_bytes()
        edits[#edits + 1] = { op = "insert", at = at, text = "\n" .. text }
        rests[i] = 1 + leading_blank_bytes(text)
      end
      carets[i] = at
      lengths[i] = #text + 1
    else
      local at = after and (ctx.buffer:next_boundary(cur.head) or cur.head) or cur.head
      edits[#edits + 1] = { op = "insert", at = at, text = text }
      carets[i] = at
      lengths[i] = #text
      rests[i] = #text
    end
  end
  ctx.view:apply_operator(edits, carets)
  -- Each caret rode past its own inserted run (mark bias), so `head` minus
  -- that run's length is where the run landed in post-edit coordinates —
  -- after every earlier cursor's insert shifted it, which pre-edit
  -- arithmetic would miss. A charwise rest steps back onto the last pasted
  -- character, valid only once the insert has actually landed.
  local targets = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local base = cur.head - lengths[i]
    local t = base + rests[i]
    if not linewise and t > base then t = ctx.buffer:prev_boundary(t) or t end
    targets[i] = t
  end
  ctx.view:apply_operator({}, targets)
end

-- ── Replace mode type-over (vim's `R`, docs/keybinding_packages.org §4) ─────
-- Shared by the `replace` state (defined with the other states, below) and
-- its `.`-repeat replay: each character overwrites the one under the caret,
-- extending past the line's end instead of consuming the next line's
-- newline; a "\n" opens a line without consuming anything (vim's `<cr>`
-- rule). One delete+insert pair per cursor per character — the same
-- same-position shape docs/search.org's own replace uses, which the engine's
-- overlap rule keeps intact (equal spans never drop) — so every cursor steps
-- in lockstep for a multi-cursor paste or IME commit.
local function replace_step(ctx, ch)
  local buf = ctx.buffer
  local edits, carets = {}, {}
  -- A typed extender (a combining mark, a joiner) joins the character before
  -- the caret instead of overwriting the one under it — vim's rule for
  -- composing characters in Replace mode — so a mark typed after its base and
  -- a pasted base+mark leave the same text, and `.` replays a record built
  -- from keystrokes the way they were typed (docs/text-units.org TU-5).
  local attaches = iota.text.extends(ch)
  for i, cur in ipairs(ctx.view:cursors()) do
    local line = buf:byte_to_line(cur.head)
    local line_end = buf:line_to_byte(line) + buf:line_content_len(line)
    carets[i] = cur.head
    if not attaches and cur.head < line_end then
      edits[#edits + 1] =
        { op = "delete", start = cur.head, ["end"] = buf:next_boundary(cur.head) or line_end }
    end
    edits[#edits + 1] = { op = "insert", at = cur.head, text = ch }
  end
  ctx.view:apply_operator(edits, carets)
end

-- One typed grapheme cluster replaces one cluster under the caret: a pasted
-- `e` + combining acute overwrites one character, not two (TU-5).
local function type_over(ctx, text)
  for _, ch in ipairs(iota.text.graphemes(text)) do
    if ch == "\n" then ctx.view:insert("\n", { coalesce = true }) else replace_step(ctx, ch) end
  end
end

-- ── `.`-repeat (keymap-state-mode.org §9.1) ─────────────────────────────────
-- Pure-Lua, package-private. The per-view records are upvalues that persist
-- across keystrokes (this chunk loads once; the bindings below close over them).
-- A change stores a replay(ctx) closure rebuilt at the current cursor set; `.`
-- re-runs it. Yank is not a change. Insert sessions **accumulate** the text as it
-- is inserted (not a buffer slice), so caret motion or a sibling cursor's edit
-- during the session can never capture pre-existing buffer bytes.

local last = {}        -- view id -> { replay = fn }
local insert_rec = {}  -- view id -> { prefix = fn|nil, text = "", dirty = bool }
local replaying = {}   -- view id -> bool

-- ── Keyboard macros (K-14, docs/keybinding_packages.org §7) ──────────────────
-- `q{reg}` records every key until the next `q` into a register, `@{reg}`
-- replays it as ordinary input (`iota.keymap.inject`), `@@` repeats the last
-- register replayed, a count replays that many times, and `qA` appends like
-- `"Ayy`. The register holds the tokens space-joined — `"ap` shows a macro
-- and an edited register can be replayed — so the space key itself is spelled
-- `<space>` in it and parsed back. vim keeps one `@@` register, not one per
-- view; the recording target is per view because the recording is.
local recording = {}   -- view id -> the register being recorded into
local last_macro = nil -- the register `@@` repeats

local function macro_join(tokens)
  local out = {}
  for i, token in ipairs(tokens) do out[i] = token == " " and "<space>" or token end
  return table.concat(out, " ")
end

local function macro_split(text)
  local tokens = {}
  for word in text:gmatch("%S+") do tokens[#tokens + 1] = word == "<space>" and " " or word end
  return tokens
end

local function macro_start(ctx, reg)
  if not reg or not reg:match("^[%w]$") then
    iota.message("Invalid register for a macro: " .. tostring(reg))
    return
  end
  recording[ctx.view:id()] = reg
  iota.keymap.record(ctx.view, true)
  iota.status("recording @" .. reg)
end

local function macro_stop(ctx)
  local id = ctx.view:id()
  local reg = recording[id]
  recording[id] = nil
  local text = macro_join(iota.keymap.record(ctx.view, false) or {})
  if is_upper(reg) then
    reg = reg:lower()
    local old = iota.register.get(reg)
    local head = old and old[1] or ""
    if #head > 0 then text = #text > 0 and (head .. " " .. text) or head end
  end
  iota.register.set(reg, { text }, false)
  iota.status("")
end

local function macro_run(ctx, reg, count)
  if reg == "@" then reg = last_macro end
  if not reg then
    iota.message("No previously used register")
    return
  end
  local slots = iota.register.get(reg:lower())
  local text = slots and slots[1]
  if not text or #text == 0 then
    iota.message("Register " .. reg .. " is empty")
    return
  end
  last_macro = reg
  local tokens = macro_split(text)
  for _ = 1, count do
    local ok, err = iota.keymap.inject(ctx.view, tokens)
    if not ok then
      iota.message("Macro replay stopped: " .. tostring(err))
      break
    end
  end
end

-- Operators `.` replays; yank never becomes the record. Indent/case/reindent
-- join delete/change here (KS-4) — every edit-producing operator but yank.
local CHANGE_OP = {
  delete = true, change = true,
  ["indent-right"] = true, ["indent-left"] = true, reindent = true,
  ["case-toggle"] = true, ["case-lower"] = true, ["case-upper"] = true,
}

local function set_last(ctx, replay)
  local vid = ctx.view:id()
  if not replaying[vid] then last[vid] = { replay = replay }; insert_rec[vid] = nil end
end

-- The seam an extension records its own change through: `.` next replays
-- `replay(ctx)`, rebuilt against the cursors of the moment, as the package's
-- operators record themselves. A no-op during a replay, so a change that
-- records itself unconditionally does not clobber the record it is replaying.
function iota.vim.repeatable(ctx, replay)
  set_last(ctx, replay)
end

-- Open an insert-session record: `prefix` is the change that led into insert
-- (nil for a plain `i`); the text is accumulated by the insert hooks below.
-- `mode = "replace"` marks an `R` session, so its replay types over instead
-- of inserting (`finish_insert`).
local function begin_insert(ctx, prefix, mode)
  local vid = ctx.view:id()
  if not replaying[vid] then insert_rec[vid] = { prefix = prefix, text = "", dirty = false, mode = mode } end
end

-- Insert-session hooks (driven by the augmented insert state below).
local function rec_type(ctx, s)
  local r = insert_rec[ctx.view:id()]
  if r and not replaying[ctx.view:id()] and s and #s > 0 then r.text = r.text .. s end
end

-- The record drops exactly the bytes the buffer's <bs> removed (the primary
-- caret's retreat), not a re-segmentation of the record on its own: the
-- record's last cluster can differ from the buffer's when typed text joined
-- what was already there (a flag's second indicator), and `.` must replay
-- what was left (docs/text-units.org TU-5). A retreat past the record's
-- start is text the record never held.
local function primary_head(view)
  for _, cur in ipairs(view:cursors()) do
    if cur.primary then return cur.head end
  end
  return 0
end

local function rec_backspace(ctx, removed)
  local r = insert_rec[ctx.view:id()]
  if not r or replaying[ctx.view:id()] then return end
  if removed <= #r.text then r.text = r.text:sub(1, #r.text - removed) else r.dirty = true end
end

-- Caret motion / forward-delete mid-insert can't be replayed as a typed run;
-- mark the session non-repeatable rather than capture stale text.
local function rec_dirty(ctx)
  local r = insert_rec[ctx.view:id()]
  if r then r.dirty = true end
end

-- A completion accept replaces the typed prefix with the candidate without
-- passing through the insert hooks (docs/keybinding_packages.org K-6):
-- rewrite the record to match — drop the replaced text, append the inserted
-- one — when the record ends in exactly what was replaced. Otherwise the
-- replaced span reached before the session's own text (a server edit that
-- extends left, a session opened mid-word) and the run is no longer a pure
-- accumulation: mark it dirty, the rule every other unrepresentable insert
-- follows.
iota.hook.add("completion-accepted", function(ev)
  local vid = ev.view:id()
  local r = insert_rec[vid]
  if not r or replaying[vid] then return end
  local replaced = ev.replaced or ""
  if #replaced <= #r.text and r.text:sub(#r.text - #replaced + 1) == replaced then
    r.text = r.text:sub(1, #r.text - #replaced) .. ev.text
  else
    r.dirty = true
  end
end, { id = "vim.completion-accepted" })

local last_insert_mark = {}  -- buffer id -> mark handle
local function set_last_insert_mark(ctx, offset)
  local id = ctx.buffer:id()
  if last_insert_mark[id] then last_insert_mark[id]:free() end
  last_insert_mark[id] = ctx.buffer:create_mark(offset)
end

-- Leaving insert or replace steps each caret one character left unless it
-- is already at the start of its line (vim's rule), then returns to normal.
-- `gi`'s mark is where the primary caret actually stopped — *before* the
-- step — so typing resumes contiguously with what was just typed, not one
-- character short. A `.` replay of an insert ends the same way.
local function leave_insert(ctx)
  local buf = ctx.buffer
  local targets = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then set_last_insert_mark(ctx, cur.head) end
    local line_start = buf:line_to_byte(buf:byte_to_line(cur.head))
    targets[i] = cur.head > line_start and (buf:prev_boundary(cur.head) or cur.head) or cur.head
  end
  ctx.view:apply_operator({}, targets)
  ctx.view:set_state("normal")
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
  -- The read-only `".` register holds the last inserted text (§9.4), even if
  -- caret motion made the session non-repeatable for `.`.
  if #r.text > 0 then iota.register.set(".", { r.text }, false) end
  local text = (not r.dirty) and r.text or ""
  local prefix = r.prefix
  local mode = r.mode
  if not prefix and #text == 0 then return end
  last[vid] = { replay = function(c)
    c.view:begin_undo_group()
    if prefix then prefix(c) end
    if #text > 0 then
      if mode == "replace" then type_over(c, text) else c.view:insert(text) end
    end
    c.view:end_undo_group()
    leave_insert(c)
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

-- Bracket pairs bypass the named-registry seam (`rec_textobject`) because
-- `2i(` needs a count and a text object's signature is `(buf, head)` — no
-- count, unlike a motion's. `iota.op.complete` already computes the composed
-- count for its region_fn; the replay closure bakes in the value at record
-- time, matching `rec_motion`'s pattern.
local function rec_pair(ctx, open, close, inner)
  local p = iota.op.__pending[ctx.view:id()]
  local op_name = p and p.name
  local level = ((p and p.count) or 1) * (ctx.count or 1)
  begin_change_group(ctx, op_name)
  iota.op.complete(ctx, function(buf, cur, count) return pair_region(buf, cur.head, open, close, inner, count) end)
  record_change(ctx, op_name, function(buf, cur) return pair_region(buf, cur.head, open, close, inner, level) end)
end

local function rec_linewise(ctx)
  local p = iota.op.__pending[ctx.view:id()]
  local op_name = p and p.name
  local count = ((p and p.count) or 1) * (ctx.count or 1)
  begin_change_group(ctx, op_name)
  iota.op.complete_linewise(ctx)
  record_change(ctx, op_name, function(buf, cur) return iota.op.region_linewise(buf, cur, count) end)
end

-- `D`/`C`: vim's `d$`/`c$` as one key. The region, register routing and
-- `.` record are the two-key form's, but the operator applies directly
-- rather than through operator-pending, so no transient state flickers past
-- the router. A count rides the `$` motion, as in `d3$`.
local function rec_to_line_end(ctx, op_name)
  local count = ctx.count or 1
  local op = iota.operator.__defs[op_name]
  local function region(buf, cur) return iota.op.region_motion(buf, cur, "$", count) end
  begin_change_group(ctx, op_name)
  iota.op.run(ctx, op, region)
  record_change(ctx, op_name, region)
end

-- Single-shot changes (record their own effect). A counted `x` groups its
-- per-char deletes into one undo node, both live and on replay. `x` also fills
-- the register as a small delete (vim: `xp` transposes), grabbing the doomed
-- chars per cursor before deleting; a prefix register on `x` (or `.`) targets it.
local function rec_x(ctx)
  local count = ctx.count or 1
  local reg = ctx.register
  local function run(c)
    local slots = {}
    for i, cur in ipairs(c.view:cursors()) do
      local to = cur.head
      for _ = 1, count do to = c.buffer:next_boundary(to) or to end
      slots[i] = c.buffer:slice(cur.head, to)
    end
    store_cut(c.register or reg, slots, false, nil, false)
    c.view:begin_undo_group()
    for _ = 1, count do c.view:delete_forward() end
    c.view:end_undo_group()
  end
  run(ctx)
  set_last(ctx, run)
end

-- `X`: delete backward, vim's mirror of `x` — same count/register/`.` shape,
-- the other direction, and never past the line start: at column 0 it is a
-- no-op that leaves the register alone, and a count is clipped to the line.
local function rec_X(ctx)
  local count = ctx.count or 1
  local reg = ctx.register
  local function run(c)
    local buf = c.buffer
    local slots, edits, carets = {}, {}, {}
    for i, cur in ipairs(c.view:cursors()) do
      local line_start = buf:line_to_byte(buf:byte_to_line(cur.head))
      local from = cur.head
      for _ = 1, count do
        local pb = buf:prev_boundary(from)
        if not pb or pb < line_start then break end
        from = pb
      end
      slots[i] = buf:slice(from, cur.head)
      if from < cur.head then edits[#edits + 1] = { op = "delete", start = from, ["end"] = cur.head } end
      carets[i] = from
    end
    if #edits == 0 then return end
    store_cut(c.register or reg, slots, false, nil, false)
    c.view:apply_operator(edits, carets)
  end
  run(ctx)
  set_last(ctx, run)
end

-- `~`: toggle the case of the `count` characters under the caret (clamped to
-- the line, like `r`) and move past them — vim's single-key case flip, as
-- opposed to `g~`'s motion/text-object operator. Never touches a register.
local function rec_tilde(ctx)
  local count = ctx.count or 1
  local function run(c)
    local buf = c.buffer
    local edits, carets = {}, {}
    for i, cur in ipairs(c.view:cursors()) do
      local line = buf:byte_to_line(cur.head)
      local line_end = buf:line_to_byte(line) + buf:line_content_len(line)
      local to = cur.head
      for _ = 1, count do
        local nb = buf:next_boundary(to)
        if not nb or nb > line_end then break end
        to = nb
      end
      carets[i] = cur.head
      if to > cur.head then
        local text = buf:slice(cur.head, to)
        local out = text:gsub("%a", function(ch) return ch:match("%u") and ch:lower() or ch:upper() end)
        edits[#edits + 1] = { op = "delete", start = cur.head, ["end"] = to }
        edits[#edits + 1] = { op = "insert", at = cur.head, text = out }
      end
    end
    if #edits == 0 then return end
    c.view:apply_operator(edits, carets)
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

-- `gv` (docs/keybinding_packages.org §4): the last visual/visual-line region,
-- kept as two per-view marks (so it remaps across edits) plus its shape:
-- linewise, or a block, whose marks sit at the rectangle's corners. Saved
-- whenever a visual session of any shape ends — `<esc>`, toggling out, or
-- completing a verb — never on a `v`/`V` switch between the two shapes,
-- which continues the same session rather than ending it. The same record
-- is what the ex marks `'<`/`'>` read (`iota.vim.mark_position`).
--
-- `a`/`h` are caller-supplied, not read off the selection here: visual-line's
-- rendered selection endpoints are whole-line span boundaries (`line_span`'s
-- `to` is one line *past* the head line unless it hit the last-line special
-- case), not a position on the head line itself, so a vline caller passes a
-- byte inside each tracked line instead — the charwise caller passes the
-- selection's own anchor/head, which need no such translation.
local last_visual = {}  -- view id -> { buffer = id, anchor = mark, head = mark, linewise = bool, block = bool }

iota.hook.add("view-closed", function(ev)
  if not (ev and ev.view) then return end
  local v = last_visual[ev.view:id()]
  if v then v.anchor:free(); v.head:free() end
  last_visual[ev.view:id()] = nil
end, { id = "vim.last-visual.view-closed" })

local function save_last_visual(ctx, linewise, a, h, block)
  local vid = ctx.view:id()
  local old = last_visual[vid]
  if old then old.anchor:free(); old.head:free() end
  -- A charwise selection is half-open, so the mark at its end keeps right
  -- gravity: replacing the last selected character (`:'<,'>s` whose last
  -- match is that character) must leave the mark after the replacement,
  -- not before it, or the last line would drop out of the range.
  local charwise = not linewise and not block
  local a_bias = (charwise and a > h) and "after" or "before"
  local h_bias = (charwise and h > a) and "after" or "before"
  last_visual[vid] = {
    buffer = ctx.buffer:id(),
    anchor = ctx.buffer:create_mark(a, a_bias),
    head = ctx.buffer:create_mark(h, h_bias),
    linewise = linewise,
    block = block or nil,
  }
end

-- The record when it is about `ctx`'s buffer: a view that has since shown
-- another buffer keeps marks that mean nothing here.
local function last_visual_here(ctx)
  local v = last_visual[ctx.view:id()]
  if v and v.buffer == ctx.buffer:id() then return v end
  return nil
end

-- The primary cursor's own anchor/head, for visual's charwise callers.
local function primary_anchor_head(ctx)
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then return cur.anchor, cur.head end
  end
end

-- `<esc>`/`v` in visual: end the charwise selection, recording it.
local function visual_exit(ctx)
  local anchor, head = primary_anchor_head(ctx)
  if anchor then save_last_visual(ctx, false, anchor, head) end
  ctx.view:collapse_selections()
  ctx.view:set_state("normal")
end

-- Visual verbs: apply the operator to the selection and record it for `.` with
-- the primary selection's extent in characters (§9.2: vim's "same amount of
-- text" from the current cursor — exact for single-line selections, a
-- length-based approximation for multi-line ones). Mirrors rec_motion: the
-- change-group opens before a change-class operator so visual `c` melds with
-- its insert session; yank records nothing (record_change filters it).
local function rec_visual(ctx, op_name)
  local anchor, head = primary_anchor_head(ctx)
  if anchor then save_last_visual(ctx, false, anchor, head) end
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

-- ── Visual-block (keymap §9.3) ──────────────────────────────────────────────
-- A block is a cursor set, never a selection kind: the tracked rectangle is
-- decomposed into one char-wise selection per row and those selections *are*
-- the cursors, so operators, registers, undo, and `.` all work unchanged.

local block = {}         -- view id -> { anchor = {line,col}, head = {line,col}, to_eol = bool }
local block_insert = {}  -- view id -> true while a block change's insert session is open

-- Decompose the rectangle and apply vim's inclusivity: the column under the
-- caret is part of the block, so each row's right edge grows one char — unless
-- the row already ends at or before it (which is what makes rows shorter than
-- the block ragged, and short-row carets zero-width). After `$` the block is
-- ragged on purpose: every row runs to its own end, whatever the head's.
local function block_sels(buf, rect)
  local sels = iota.cursors.block_selections(buf, rect.anchor, rect.head)
  for _, s in ipairs(sels) do
    local line = buf:byte_to_line(s.anchor)
    local line_end = buf:line_to_byte(line) + buf:line_content_len(line)
    if rect.to_eol then
      s.head = line_end
    elseif s.head < line_end then
      s.head = buf:next_boundary(s.head) or s.head
    end
  end
  return sels
end

-- Rebuild the cursor set from the tracked rectangle; primary = the head row,
-- so the caret the user is steering stays the primary.
local function block_rebuild(ctx)
  local rect = block[ctx.view:id()]
  local top = math.min(rect.anchor.line, rect.head.line)
  ctx.view:set_selections(block_sels(ctx.buffer, rect), rect.head.line - top + 1)
end

-- `h`/`l`: step the head corner by chars *on its own row* (byte columns, like
-- the rest of the rectangle), clamped to the row.
local function block_step_col(ctx, dir)
  local rect = block[ctx.view:id()]
  local buf = ctx.buffer
  local start = buf:line_to_byte(rect.head.line)
  local line_end = start + buf:line_content_len(rect.head.line)
  local pos = row_pos(buf, rect.head.line, rect.head.col)
  for _ = 1, ctx.count or 1 do
    if dir > 0 then
      local nb = buf:next_boundary(pos)
      if nb and nb <= line_end then pos = nb end
    elseif pos > start then
      pos = buf:prev_boundary(pos) or start
    end
  end
  rect.head.col = pos - start
  rect.to_eol = nil
  block_rebuild(ctx)
end

-- `j`/`k`: move the head corner across rows, keeping its column (clamped per
-- row at decomposition time, so the column survives crossing short rows).
local function block_step_line(ctx, delta)
  local rect = block[ctx.view:id()]
  local target = rect.head.line + delta * (ctx.count or 1)
  if target < 0 then target = 0 end
  local last = ctx.buffer:len_lines() - 1
  if target > last then target = last end
  rect.head.line = target
  block_rebuild(ctx)
end

local function block_set_col(ctx, col, to_eol)
  local rect = block[ctx.view:id()]
  rect.head.col = col
  rect.to_eol = to_eol
  block_rebuild(ctx)
end

-- Record the rectangle for `gv` and `'<`/`'>`: its corners as byte
-- positions, which remap as marks and decompose back into rows and columns.
local function save_last_block(ctx, rect)
  local buf = ctx.buffer
  save_last_visual(ctx, false, row_pos(buf, rect.anchor.line, rect.anchor.col),
    row_pos(buf, rect.head.line, rect.head.col), true)
end

local function block_exit(ctx)
  local vid = ctx.view:id()
  if block[vid] then save_last_block(ctx, block[vid]) end
  block[vid] = nil
  ctx.view:collapse_cursors()
  ctx.view:collapse_selections()
  ctx.view:set_state("normal")
end

-- `C-v`: start a rectangle at the primary caret (a multi-caret set collapses
-- to the block — one rectangle, not one per caret).
local function block_enter(ctx)
  local head
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then head = cur.head end
  end
  local line, col = ctx.buffer:byte_to_line_col(head)
  block[ctx.view:id()] = {
    anchor = { line = line, col = col },
    head = { line = line, col = col },
  }
  block_rebuild(ctx)
  ctx.view:set_state("visual-block")
end

-- The region a block verb feeds the operator: each row's selection span,
-- tagged blockwise so collect_register records the register's shape.
local function block_region_fn(_buf, cur)
  return {
    from = math.min(cur.anchor, cur.head),
    to = math.max(cur.anchor, cur.head),
    blockwise = true,
  }
end

-- Block verbs: the decomposed selections are the cursors, so the operator
-- applies per row unchanged. After delete/yank the set collapses to the
-- block's top-left (vim's resting position); change keeps every caret for a
-- live multi-row insert — deliberately better than vim's replicate-on-escape —
-- and the `<esc>` that ends the session collapses it (block_insert flag).
-- `.` records the rectangle's *dimensions* and replays a same-size block at
-- each current caret: the blockwise analogue of §9.2's "same amount of text".
local function rec_block(ctx, op_name)
  local vid = ctx.view:id()
  local rect = block[vid]
  local height = math.abs(rect.head.line - rect.anchor.line)
  local width = math.abs(rect.head.col - rect.anchor.col)
  local to_eol = rect.to_eol
  local reg = ctx.register
  local op = iota.operator.__defs[op_name]
  save_last_block(ctx, rect)
  block[vid] = nil
  begin_change_group(ctx, op_name)
  iota.op.run(ctx, op, block_region_fn)
  if op.after == "insert" then
    block_insert[vid] = true
  else
    ctx.view:set_primary(1)
    ctx.view:collapse_cursors()
  end
  if not CHANGE_OP[op_name] then return end
  local replay = function(c)
    if c.register == nil then c.register = reg end
    local buf = c.buffer
    local sels, last = {}, buf:len_lines() - 1
    for _, cur in ipairs(c.view:cursors()) do
      local line, col = buf:byte_to_line_col(cur.head)
      local r = {
        anchor = { line = line, col = col },
        head = { line = math.min(line + height, last), col = col + width },
        to_eol = to_eol,
      }
      for _, s in ipairs(block_sels(buf, r)) do sels[#sels + 1] = s end
    end
    c.view:set_selections(sels)
    iota.op.run(c, op, block_region_fn)
    if op.after ~= "insert" then c.view:set_primary(1); c.view:collapse_cursors() end
  end
  if op.after == "insert" then begin_insert(ctx, replay) else set_last(ctx, replay) end
end

-- One caret per row for a block `I` (at the left edge) or `A` (after the
-- right edge), vim's rules for rows the block does not reach: `I` leaves a
-- row that ends before the edge alone, `A` pads it with spaces out to the
-- edge — or appends at the row's own end after `$`. Returns the caret
-- positions in the text as it stands plus the pad edits; the carets ride
-- the marks past the pads once both land. Falls back to the head corner
-- when no row qualifies, so the insert always has a caret.
local function block_insert_targets(buf, rects, append)
  local carets, edits = {}, {}
  for _, rect in ipairs(rects) do
    local top, bot = math.min(rect.anchor.line, rect.head.line), math.max(rect.anchor.line, rect.head.line)
    local left, right = math.min(rect.anchor.col, rect.head.col), math.max(rect.anchor.col, rect.head.col)
    local rows = {}
    for line = top, bot do
      local start, len = buf:line_to_byte(line), buf:line_content_len(line)
      if append then
        if rect.to_eol or len <= right then
          local pad = rect.to_eol and 0 or (right + 1 - len)
          if pad > 0 then edits[#edits + 1] = { op = "insert", at = start + len, text = string.rep(" ", pad) } end
          rows[#rows + 1] = start + len
        else
          local pos = row_pos(buf, line, right)
          rows[#rows + 1] = buf:next_boundary(pos) or pos
        end
      elseif len > left then
        rows[#rows + 1] = row_pos(buf, line, left)
      end
    end
    if #rows == 0 then rows[1] = row_pos(buf, rect.head.line, rect.head.col) end
    for _, pos in ipairs(rows) do carets[#carets + 1] = pos end
  end
  return carets, edits
end

-- The pads go through the operator primitive, not the raw buffer: a raw
-- edit carries no view stamp, so the held undo group would close before the
-- typed text and `u` would leave the padding behind.
local function place_block_carets(view, buf, rects, append)
  local carets, edits = block_insert_targets(buf, rects, append)
  local sels = {}
  for i, pos in ipairs(carets) do sels[i] = { anchor = pos, head = pos } end
  view:set_selections(sels)
  view:apply_operator(edits, carets)
end

-- `I`/`A` in block mode: a live multi-row insert on every row at once (the
-- `c` shape, §9.3), ended by the `<esc>` that collapses a block-born
-- session to one caret. `.` replays a same-size block at each caret and
-- then the typed text, as block `c` does.
local function block_insert_enter(ctx, append)
  local vid = ctx.view:id()
  local rect = block[vid]
  local height = math.abs(rect.head.line - rect.anchor.line)
  local width = math.abs(rect.head.col - rect.anchor.col)
  local to_eol = rect.to_eol
  save_last_block(ctx, rect)
  block[vid] = nil
  ctx.view:begin_undo_group()
  place_block_carets(ctx.view, ctx.buffer, { rect }, append)
  block_insert[vid] = true
  ctx.view:set_state("insert")
  begin_insert(ctx, function(c)
    local buf = c.buffer
    local rects, last = {}, buf:len_lines() - 1
    for _, cur in ipairs(c.view:cursors()) do
      local line, col = buf:byte_to_line_col(cur.head)
      rects[#rects + 1] = {
        anchor = { line = line, col = col },
        head = { line = math.min(line + height, last), col = col + width },
        to_eol = to_eol,
      }
    end
    place_block_carets(c.view, buf, rects, append)
  end)
end

-- `i`: enter insert and open an insert-session record. `prefix` (used by
-- `A`/`I`/`o`/`O` below) is the closure `.`-repeat replays before the typed
-- text — re-seeking the target at the *current* cursor, vim's rule that `.`
-- after those commands is not a fixed offset. The whole session is one undo
-- node (vim semantics): the group opened here is released by `<esc>`.
local function rec_insert(ctx, prefix)
  ctx.view:begin_undo_group()
  ctx.view:set_state("insert")
  begin_insert(ctx, prefix)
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
    insert_def.keymaps[key] = { run = function(ctx) base.run(ctx); after(ctx) end, desc = base.desc }
  end
  wrap("<cr>", function(ctx) rec_type(ctx, "\n") end)
  wrap("<tab>", function(ctx) rec_type(ctx, "\t") end)
  -- The recording wrap put <cr> in the *state* map, which outranks the
  -- completion layer — so with a popup row explicitly selected this
  -- binding declines and the key falls through to completion-accept
  -- (CP-6), exactly as base's bottom-ranked <cr> does naturally. The
  -- accepted text reaches the record through the `completion-accepted`
  -- hook above.
  insert_def.keymaps["<cr>"].when = function(ctx)
    return not (iota.completion and iota.completion.selected
      and iota.completion.selected(ctx.view))
  end
  do
    local base_bs = iota.keymap.base["<bs>"]
    insert_def.keymaps["<bs>"] = { run = function(ctx)
      local before = primary_head(ctx.view)
      base_bs.run(ctx)
      rec_backspace(ctx, before - primary_head(ctx.view))
    end, desc = base_bs.desc }
  end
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

  -- Mode indicator via state entry/exit hooks (§4.1): vim's `-- INSERT --`,
  -- shown on entry and cleared on exit. The first user-facing use of on_enter/
  -- on_exit; visual and visual-block carry their own below. The caret also
  -- narrows to a bar in insert and restores to a block on exit (P4-25) — which
  -- mode wears which shape is vim policy, not Rust's.
  insert_def.on_enter = function(ctx) iota.status("-- INSERT --"); iota.cursor_style(ctx.view, "bar") end
  insert_def.on_exit = function(ctx) iota.status(""); iota.cursor_style(ctx.view, "block") end
end

-- ── Single-key edits (docs/keybinding_packages.org §4) ──────────────────────

-- `A`/`I`: append at the line's end / insert at its first non-blank, each
-- cursor moving independently before the shared insert session opens.
local function move_targets(ctx, fn)
  local targets = {}
  for i, cur in ipairs(ctx.view:cursors()) do targets[i] = fn(ctx.buffer, cur) end
  return targets
end
local function line_end_targets(ctx)
  return move_targets(ctx, function(buf, cur)
    local line = buf:byte_to_line(cur.head)
    return buf:line_to_byte(line) + buf:line_content_len(line)
  end)
end
local function first_non_blank_targets(ctx)
  return move_targets(ctx, function(buf, cur) return iota.text.first_non_blank(buf, buf:byte_to_line(cur.head)) end)
end
local function rec_append(ctx)
  local function seek(c) c.view:apply_operator({}, line_end_targets(c)) end
  seek(ctx)
  rec_insert(ctx, seek)
end
local function rec_insert_first_non_blank(ctx)
  local function seek(c) c.view:apply_operator({}, first_non_blank_targets(c)) end
  seek(ctx)
  rec_insert(ctx, seek)
end

-- `gi`: insert at the position where insert was last left — a per-buffer
-- mark (vim's ``^``, buffer-scoped like every other named mark), updated
-- whenever insert or replace mode is actually left (the base `<esc>`
-- handler, below).
local function goto_last_insert(ctx)
  local mark = last_insert_mark[ctx.buffer:id()]
  if not mark then return end
  ctx.view:collapse_cursors()
  ctx.view:apply_operator({}, { mark:position() })
  rec_insert(ctx)
end

-- `o`/`O`: open a line below/above and insert there with the opened line's
-- indentation. The newline lands first and the fresh line then asks for
-- its own indent — the tree-sitter opinion for *that* line when a language
-- is attached (a blank line under an opener, IN-7), so `o` agrees with `==`
-- on the same line; else a copy of the leading whitespace of the line it
-- was opened from. The `.`-repeat prefix re-runs the open at the *current*
-- cursor before the typed text replays, so `o` + text + `.` opens and
-- fills a fresh line each time.
local function line_indent(buf, line, from_line)
  if buf:language() then
    local level = iota.syntax.indent_at(buf, line)
    if level then return iota.syntax.indent_unit(buf):rep(level) end
  end
  return buf:slice(buf:line_to_byte(from_line), iota.text.first_non_blank(buf, from_line))
end
local function open_line(ctx, below)
  local buf = ctx.buffer
  local edits, carets = {}, {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local line = buf:byte_to_line(cur.head)
    local at = below and (buf:line_to_byte(line) + buf:line_content_len(line)) or buf:line_to_byte(line)
    edits[#edits + 1] = { op = "insert", at = at, text = "\n" }
    carets[i] = at
  end
  ctx.view:apply_operator(edits, carets)
  -- Each caret rode past its newline: below, it sits on the fresh line;
  -- above, on the pushed-down original, one byte after the fresh line. The
  -- indent goes in as a second batch with the carets at the fresh line
  -- starts, so the engine's own remapping places every cursor after earlier
  -- cursors' inserts (pre-edit arithmetic would miss that shift) and rides
  -- each past its indent.
  edits, carets = {}, {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local start = below and cur.head or cur.head - 1
    local line = buf:byte_to_line(start)
    local indent = line_indent(buf, line, below and line - 1 or line + 1)
    if #indent > 0 then edits[#edits + 1] = { op = "insert", at = start, text = indent } end
    carets[i] = start
  end
  ctx.view:apply_operator(edits, carets)
end
local function rec_open(ctx, below)
  ctx.view:begin_undo_group()
  open_line(ctx, below)
  rec_insert(ctx, function(c) open_line(c, below) end)
end

-- `J`: join N+1 lines (vim's rule): drop the next line's leading blanks,
-- then join with one space unless the joined line starts with `)`, the
-- current line already ends with blank, or either side is empty.
local function join_once(buf, line)
  local line_start = buf:line_to_byte(line)
  local line_end = line_start + buf:line_content_len(line)
  local next_start = buf:line_to_byte(line + 1)
  local next_end = next_start + buf:line_content_len(line + 1)
  local content_start = next_start
  while content_start < next_end and blank(buf:char_at(content_start)) do
    content_start = buf:next_boundary(content_start) or next_end
  end
  local ends_blank = line_end > line_start and blank(buf:char_at(buf:prev_boundary(line_end) or line_start))
  local next_char = content_start < next_end and buf:char_at(content_start) or nil
  local empty = line_end == line_start or content_start == next_end
  local sep = (empty or ends_blank or next_char == ")") and "" or " "
  buf:delete(line_end, content_start)
  if #sep > 0 then buf:insert(line_end, sep) end
  return line_end
end

-- Join `joins` line-pairs starting at `line`, clamped at the buffer's last
-- text line (vim: joining past the end just stops there). Returns the last
-- join point — where vim rests the caret — or nil when nothing joined.
local function join_from(buf, line, joins)
  local last = iota.vim.last_line(buf)
  local at
  for _ = 1, joins do
    if line >= last then break end
    at = join_once(buf, line)
    last = iota.vim.last_line(buf)
  end
  return at
end

-- Rest every caret on its join point. `points` maps a line to the join
-- point of the run that started there (a mark, since a run on a lower line
-- shifts the join points above it); cursors on lines that joined nothing
-- stay put.
local function rest_on_joins(view, buf, points)
  local targets = {}
  for i, cur in ipairs(view:cursors()) do
    local mark = points[buf:byte_to_line(cur.head)]
    targets[i] = mark and mark:position() or cur.head
  end
  view:apply_operator({}, targets)
  for _, mark in pairs(points) do mark:free() end
end

-- Join `joins` line-pairs at `line`, recorded for `.` as "the same number of
-- joins, from the new primary caret" — the visual-repeat rule (§9.2)
-- specialized to whole lines. Shared by visual's and visual-line's `J`.
local function do_join(ctx, line, joins)
  local function run(c, from)
    c.view:begin_undo_group()
    local at = join_from(c.buffer, from, joins)
    c.view:end_undo_group()
    if at then c.view:apply_operator({}, { at }) end
  end
  run(ctx, line)
  set_last(ctx, function(c)
    local from
    for _, cur in ipairs(c.view:cursors()) do
      if cur.primary then from = c.buffer:byte_to_line(cur.head) end
    end
    run(c, from)
  end)
end

-- Normal `J`: count 1 or 2 both join two lines, `3J` joins three — one join
-- run per cursor's (deduplicated) line, highest line first so an earlier
-- join never renumbers a later one still to run.
local function rec_join(ctx)
  local joins = math.max((ctx.count or 1) - 1, 1)
  local function run(c)
    local buf = c.buffer
    local seen, lines = {}, {}
    for _, cur in ipairs(c.view:cursors()) do
      local line = buf:byte_to_line(cur.head)
      if not seen[line] then seen[line] = true; lines[#lines + 1] = line end
    end
    table.sort(lines, function(a, b) return a > b end)
    c.view:begin_undo_group()
    local points = {}
    for _, line in ipairs(lines) do
      local at = join_from(buf, line, joins)
      if at then points[line] = buf:create_mark(at) end
    end
    c.view:end_undo_group()
    rest_on_joins(c.view, buf, points)
  end
  run(ctx)
  set_last(ctx, run)
end

-- Visual `J`: joins every line the selection spans (at least two).
local function rec_visual_join(ctx)
  local buf = ctx.buffer
  local anchor, head = primary_anchor_head(ctx)
  if anchor then save_last_visual(ctx, false, anchor, head) end
  local from_line = buf:byte_to_line(math.min(anchor, head))
  local to_line = buf:byte_to_line(math.max(anchor, head))
  ctx.view:collapse_selections()
  ctx.view:set_state("normal")
  do_join(ctx, from_line, math.max(to_line - from_line, 1))
end

-- `r{char}`: replace `count` characters with one; a count past the line's
-- end leaves the line untouched. `r<cr>` splits the line there instead
-- (vim's documented special case). A private single-key capture state, not
-- the general engine capture (§6.1's `awaiting_arg`, used by `f`/marks):
-- that capture aborts on any multi-char token, so it cannot carry `<cr>` —
-- this mirrors `describe-key`'s own interactive capture
-- (runtime/core/introspect.lua) instead.
local function replace_chars(ctx, ch, count)
  local buf = ctx.buffer
  local newline = ch == "\n"
  local edits, carets, replaced = {}, {}, {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local line = buf:byte_to_line(cur.head)
    local line_end = buf:line_to_byte(line) + buf:line_content_len(line)
    local to, ok = cur.head, true
    for _ = 1, count do
      local nb = buf:next_boundary(to)
      if not nb or nb > line_end then ok = false; break end
      to = nb
    end
    carets[i] = cur.head
    if ok then
      edits[#edits + 1] = { op = "delete", start = cur.head, ["end"] = to }
      edits[#edits + 1] = { op = "insert", at = cur.head, text = newline and "\n" or ch:rep(count) }
      replaced[i] = true
    end
  end
  if #edits == 0 then return end
  ctx.view:apply_operator(edits, carets)
  if newline then return end
  -- vim rests the caret on the last replaced character, not past it.
  local back = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    back[i] = replaced[i] and (buf:prev_boundary(cur.head) or cur.head) or cur.head
  end
  ctx.view:apply_operator({}, back)
end

local pending_replace_count = {}  -- view id -> count, between `r` and its argument key

local function rec_r(ctx, key, count)
  local ch
  if key == "<cr>" then
    ch = "\n"
  elseif key:sub(1, 1) == "<" and key:sub(-1) == ">" then
    return  -- <esc> and every other special key: vim no-ops
  else
    ch = key
  end
  local function run(c) replace_chars(c, ch, count) end
  run(ctx)
  set_last(ctx, run)
end

iota.state.define("vim-replace-char", {
  cursor = "underline",
  exclusive = true,
  timeout = false,
  fallback = function(ctx)
    local vid = ctx.view:id()
    local count = pending_replace_count[vid]
    pending_replace_count[vid] = nil
    ctx.view:set_state("normal")
    rec_r(ctx, ctx.key, count)
  end,
})

local function begin_replace_char(ctx)
  pending_replace_count[ctx.view:id()] = ctx.count or 1
  ctx.view:set_state("vim-replace-char")
end

-- `R`: type-over (replace mode). `<bs>` moves the caret left without
-- restoring the overwritten character — a v1 simplification; real vim
-- remembers and restores it. The session records like an insert session
-- (§9.1) but replays as type-over, not a plain insert (`finish_insert`'s
-- `mode = "replace"`, set by `begin_insert` below).
local function rec_replace(ctx)
  ctx.view:begin_undo_group()
  ctx.view:set_state("replace")
  begin_insert(ctx, nil, "replace")
end

iota.state.define("replace", {
  cursor = "underline",
  on_enter = function() iota.status("-- REPLACE --") end,
  on_exit = function() iota.status("") end,
  fallback = function(ctx)
    if ctx.text and #ctx.text > 0 then type_over(ctx, ctx.text); rec_type(ctx, ctx.text) end
  end,
  -- `iota.keymap.commit_text` is wrapped once, globally, by the insert-state
  -- augmentation above (`rec_type` after whatever the state's own `commit`
  -- did) — so this only performs the edit; recording it twice would double
  -- the `.`-repeat text.
  commit = function(ctx)
    if ctx.text and #ctx.text > 0 then type_over(ctx, ctx.text) end
  end,
  keymaps = {
    ["<cr>"] = { run = function(ctx) ctx.view:insert("\n", { coalesce = true }); rec_type(ctx, "\n") end,
                 desc = "Insert a newline" },
    ["<bs>"] = { run = function(ctx)
      local buf = ctx.buffer
      local targets = {}
      local before = primary_head(ctx.view)
      for i, cur in ipairs(ctx.view:cursors()) do
        targets[i] = buf:prev_boundary(cur.head) or cur.head
      end
      ctx.view:apply_operator({}, targets)
      rec_backspace(ctx, before - primary_head(ctx.view))
    end, desc = "Delete the character before the caret" },
  },
})

-- ── Visual-line (`V`, docs/keybinding_packages.org §4) ──────────────────────
-- A visual-line session is a cursor set of one, like visual-block's rectangle
-- (§9.3): the tracked anchor/head *lines* are the source of truth, and the
-- selection — whole lines from the lower to the higher — is re-derived after
-- every motion rather than grown incrementally, through the same `line_span`
-- whole-line builder the `ip`/`ap` text objects use above.

local vline = {}  -- view id -> { anchor_line, head }  (head: a byte offset the underlying "cursor" moves through)

local function vline_rebuild(ctx)
  local v = vline[ctx.view:id()]
  local buf = ctx.buffer
  local head_line = buf:byte_to_line(v.head)
  local lo, hi = math.min(v.anchor_line, head_line), math.max(v.anchor_line, head_line)
  local span = line_span(buf, lo, hi)
  local anchor, head = span.from, span.to
  if head_line < v.anchor_line then anchor, head = span.to, span.from end
  ctx.view:set_selections({ { anchor = anchor, head = head } })
end

-- Any normal-mode motion moves the head; only the *line* it lands on matters
-- for the (always whole-line) selection.
local function vline_move(ctx, motion)
  local v = vline[ctx.view:id()]
  local fn = type(motion) == "function" and motion or iota.motion.__defs[motion]
  v.head = (fn(ctx.buffer, v.head, ctx.count or 1))
  vline_rebuild(ctx)
end

local function vline_enter(ctx)
  local head
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then head = cur.head end
  end
  vline[ctx.view:id()] = { anchor_line = ctx.buffer:byte_to_line(head), head = head }
  vline_rebuild(ctx)
  ctx.view:set_state("visual-line")
end

-- `V` from visual: keep the current selection's span, now as whole lines — a
-- shape switch, not an exit, so it does not update `gv`'s record.
local function vline_from_visual(ctx)
  local a, h
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then a, h = cur.anchor, cur.head end
  end
  vline[ctx.view:id()] = { anchor_line = ctx.buffer:byte_to_line(a), head = h }
  vline_rebuild(ctx)
  ctx.view:set_state("visual-line")
end

local function vline_exit(ctx)
  local v = vline[ctx.view:id()]
  local buf = ctx.buffer
  save_last_visual(ctx, true, buf:line_to_byte(v.anchor_line), buf:line_to_byte(buf:byte_to_line(v.head)))
  vline[ctx.view:id()] = nil
  ctx.view:collapse_selections()
  ctx.view:set_state("normal")
end

-- Verbs (§9.3-style): apply the pending operator to the tracked line span,
-- then record `.` as "the same number of lines, from the new caret" — the
-- visual-repeat rule (§9.2) specialized to whole lines.
local function rec_vline(ctx, op_name)
  local vid = ctx.view:id()
  local v = vline[vid]
  local buf = ctx.buffer
  local lo = math.min(v.anchor_line, buf:byte_to_line(v.head))
  local hi = math.max(v.anchor_line, buf:byte_to_line(v.head))
  local extent = hi - lo + 1
  save_last_visual(ctx, true, buf:line_to_byte(lo), buf:line_to_byte(hi))
  vline[vid] = nil
  local op = iota.operator.__defs[op_name]
  begin_change_group(ctx, op_name)
  iota.op.run(ctx, op, function(b, _cur) return line_span(b, lo, hi) end)
  record_change(ctx, op_name, function(b, cur)
    local line = b:byte_to_line(cur.head)
    return line_span(b, line, math.min(line + extent - 1, iota.vim.last_line(b)))
  end)
end

local function rec_vline_join(ctx)
  local vid = ctx.view:id()
  local v = vline[vid]
  local buf = ctx.buffer
  local lo = math.min(v.anchor_line, buf:byte_to_line(v.head))
  local hi = math.max(v.anchor_line, buf:byte_to_line(v.head))
  save_last_visual(ctx, true, buf:line_to_byte(lo), buf:line_to_byte(hi))
  vline[vid] = nil
  ctx.view:collapse_selections()
  ctx.view:set_state("normal")
  do_join(ctx, lo, math.max(hi - lo, 1))
end

iota.hook.add("view-closed", function(ev)
  if ev and ev.view then vline[ev.view:id()] = nil end
end, { id = "vim.vline.view-closed" })

-- `gv`: reselect the last visual, visual-line or visual-block region.
local function reselect_last_visual(ctx)
  local vid = ctx.view:id()
  local v = last_visual_here(ctx)
  if not v then return end
  local a, h = v.anchor:position(), v.head:position()
  if v.block then
    local al, ac = ctx.buffer:byte_to_line_col(a)
    local hl, hc = ctx.buffer:byte_to_line_col(h)
    block[vid] = { anchor = { line = al, col = ac }, head = { line = hl, col = hc } }
    block_rebuild(ctx)
    ctx.view:set_state("visual-block")
  elseif v.linewise then
    vline[vid] = { anchor_line = ctx.buffer:byte_to_line(a), head = h }
    vline_rebuild(ctx)
    ctx.view:set_state("visual-line")
  else
    ctx.view:set_selections({ { anchor = a, head = h } })
    ctx.view:set_state("visual")
  end
end

-- ── Find-char motions (keymap-state-mode.org §6.1) ────────────────────────────
-- `f`/`t`/`F`/`T` search the current line for a literal char — captured as
-- `ctx.arg` via the §6.1 capture rule, the same mechanism named marks use — and
-- `;`/`,` repeat the last find in the same / opposite direction. Charwise,
-- line-bounded, count-aware. Each resolves to a plain motion *closure* over the
-- captured char, so operators (`dfx`), visual (`vfx`), counts (`3fx`, `d2tx`),
-- and `.`-repeat compose through the neutral operator machinery — which accepts a
-- motion function as well as a name — with no find-specific plumbing.

local FIND = {
  f = { dir = 1,  inclusive = true,  till = false },  -- onto the char
  t = { dir = 1,  inclusive = true,  till = true  },  -- up to just before it
  F = { dir = -1, inclusive = false, till = false },  -- back onto the char
  T = { dir = -1, inclusive = false, till = true  },  -- back to just after it
}
local INVERT = { f = "F", F = "f", t = "T", T = "t" }  -- `,` flips the direction
local last_find = {}  -- view id -> { kind = "f"|"t"|"F"|"T", char = <string> }

-- Scan `[line_start, line_end)` for the `count`-th occurrence of `char` strictly
-- to one side of `from` (dir +1 forward / -1 backward). Byte offset, or nil when
-- the line holds fewer than `count`. Compares whole scalars, like is_space.
local function scan_char(buf, from, line_start, line_end, char, count, dir)
  local pos, remaining = from, count
  while true do
    if dir > 0 then
      pos = buf:next_boundary(pos)
      if not pos or pos >= line_end then return nil end
    else
      if pos <= line_start then return nil end
      pos = buf:prev_boundary(pos) or line_start
    end
    if buf:char_at(pos) == char then
      remaining = remaining - 1
      if remaining == 0 then return pos end
    end
  end
end

-- A find as a motion closure `(buf, head, count) -> to, inclusive, found`. A
-- `;`/`,` repeat of a *till* (`t`/`T`) steps the scan origin one char past the
-- caret first, so it clears the match it is already resting against and advances
-- (vim's classic "`;` after `tx` must move on"). Not found → hold still.
local function find_motion(kind, char, is_repeat)
  local spec = FIND[kind]
  return function(buf, head, count)
    local line = buf:byte_to_line(head)
    local line_start = buf:line_to_byte(line)
    local line_end = line_start + buf:line_content_len(line)
    local from = head
    if is_repeat and spec.till then
      if spec.dir > 0 then from = math.min(buf:next_boundary(head) or head, line_end)
      else from = math.max(buf:prev_boundary(head) or head, line_start) end
    end
    local target = scan_char(buf, from, line_start, line_end, char, count, spec.dir)
    if not target then return head, spec.inclusive, false end
    if spec.till then
      target = spec.dir > 0 and (buf:prev_boundary(target) or target)
                            or  (buf:next_boundary(target) or target)
    end
    return target, spec.inclusive, true
  end
end

-- Direct finds record themselves for `;`/`,`; repeats reuse the record without
-- rewriting it, so `,` does not flip the *stored* direction (vim). `comma`
-- inverts for this press only. No prior find → nil (a silent no-op).
local function record_find(ctx, kind, char) last_find[ctx.view:id()] = { kind = kind, char = char } end
local function repeat_find(ctx, comma)
  local lf = last_find[ctx.view:id()]
  if not lf then return nil end
  return (comma and INVERT[lf.kind] or lf.kind), lf.char
end

-- The three context runners: normal moves, visual extends, operator-pending
-- completes the pending operator (and records for `.`). Each records the find
-- unless it is a repeat, then routes the closure through the neutral entry point.
local function find_move(ctx, kind, char, is_repeat)
  if not char then return end
  if not is_repeat then record_find(ctx, kind, char) end
  iota.op.move(ctx, find_motion(kind, char, is_repeat))
end
-- Visual find can't route through `iota.op.extend`: that state grows each head
-- one boundary past the visually-highlighted caret (the vim `v` inclusivity
-- policy), and searching from the grown boundary would skip a match sitting
-- right under the caret (`vfx` on "axbx" would jump to the second `x`). So search
-- from the true caret — head-1 on a rightward selection, head on a leftward one —
-- then apply the same inclusive-grow the other visual motions get.
local function find_extend(ctx, kind, char, is_repeat)
  if not char then return end
  if not is_repeat then record_find(ctx, kind, char) end
  local buf = ctx.buffer
  local motion = find_motion(kind, char, is_repeat)
  local count = ctx.count or 1
  local targets = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local origin = (cur.head > cur.anchor) and (buf:prev_boundary(cur.head) or cur.head) or cur.head
    local to, inclusive, found = motion(buf, origin, count)
    if not found then
      to = cur.head
    elseif inclusive and to < buf:len_bytes() then
      to = buf:next_boundary(to) or to
    end
    targets[i] = to
  end
  ctx.view:extend(targets)
end

-- Does `motion` locate its target under the primary cursor at `count`? An
-- operator aborts on a failed find (vim: `dfz` with no `z` does nothing; a change
-- must *not* fall through into insert on the empty region a miss would produce).
local function find_hits(ctx, motion, count)
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then
      local _, _, found = motion(ctx.buffer, cur.head, count)
      return found
    end
  end
  return false
end
local function find_operate(ctx, kind, char, is_repeat)
  if not char then return end
  if not is_repeat then record_find(ctx, kind, char) end
  local p = iota.op.__pending[ctx.view:id()]
  local count = ((p and p.count) or 1) * (ctx.count or 1)
  local motion = find_motion(kind, char, is_repeat)
  if not find_hits(ctx, motion, count) then iota.op.cancel(ctx); return end
  rec_motion(ctx, motion)
end

-- Install `f`/`F`/`t`/`T` (each captures the target char as `ctx.arg`, §6.1) and
-- `;`/`,` (repeat, `,` inverting) into a state's keymap, all routed through
-- `run(ctx, kind, char, is_repeat)`. `on_empty` handles a repeat with no prior
-- find (operator-pending cancels; normal/visual no-op). Injected post-hoc like
-- the insert-state augmentation, so the four capture bindings stay DRY.
local FIND_DESC = {
  f = "Find the next occurrence of a character",
  F = "Find the previous occurrence of a character",
  t = "Move till before the next occurrence of a character",
  T = "Move till after the previous occurrence of a character",
}
local function install_find_keys(keymaps, run, on_empty)
  for _, kind in ipairs({ "f", "F", "t", "T" }) do
    keymaps[kind] = { capture = true, run = function(ctx) run(ctx, kind, ctx.arg, false) end,
      desc = FIND_DESC[kind] }
  end
  local function repeater(comma)
    return function(ctx)
      local kind, char = repeat_find(ctx, comma)
      if kind then run(ctx, kind, char, true)
      elseif on_empty then on_empty(ctx) end
    end
  end
  keymaps[";"] = { run = repeater(false), desc = "Repeat the last find" }
  keymaps[","] = { run = repeater(true), desc = "Repeat the last find in the opposite direction" }
end

-- ── Named marks (keymap-state-mode.org §9.5) ──────────────────────────────────
-- `m{a-z}` sets a mark, `` `{a-z} `` jumps to it exactly, `'{a-z}` to the first
-- non-blank of its line; `` `` ``/`''` jump back to the pre-jump position. A mark
-- is a core mark handle (`buffer:create_mark`), so it remaps across edits for
-- free (DESIGN §4.3) — the first user-facing use of the mark store. The `m`/
-- `` ` ``/`'` bindings carry the mark name in `ctx.arg` via the §6.1 capture rule.

local named_marks = {}   -- buffer id -> { [name] = mark handle }
local context_mark = {}  -- view id -> mark handle (the `` / '' pre-jump position)

local function marks_for(buf)
  local id = buf:id()
  local t = named_marks[id]
  if not t then t = {}; named_marks[id] = t end
  return t
end

local function primary_head(ctx)
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then return cur.head end
  end
  return 0
end

-- `'<`/`'>`: where the last visual selection in this buffer began and
-- ended, for the lines `'<,'>` addresses. A charwise selection is half-open,
-- so its end is the last byte inside it — a selection that took a line's
-- newline ends on that line, not the next.
local function visual_bound(ctx, name)
  local v = last_visual_here(ctx)
  if not v then return nil end
  local a, h = v.anchor:position(), v.head:position()
  local lo, hi = math.min(a, h), math.max(a, h)
  if name == "<" then return lo end
  if v.linewise or v.block or hi == lo then return hi end
  return ctx.buffer:prev_boundary(hi) or hi
end

-- The byte offset of mark `name` in `ctx`'s buffer, or nil: a named mark,
-- or `<`/`>` for the ends of the last visual selection. The ex range
-- grammar's `'a` and `'<,'>` (runtime/vim/ex.lua) read marks through this.
iota.vim = iota.vim or {}
function iota.vim.mark_position(ctx, name)
  if name == "<" or name == ">" then return visual_bound(ctx, name) end
  local mark = marks_for(ctx.buffer)[name]
  return mark and mark:position() or nil
end

-- Set mark `name` at the primary caret. Re-setting frees the old handle first
-- (marks are explicitly-freed buffer resources, §4.3).
local function set_mark(ctx, name)
  local marks = marks_for(ctx.buffer)
  if marks[name] then marks[name]:free() end
  marks[name] = ctx.buffer:create_mark(primary_head(ctx))
end

-- Collapse to one caret at `offset`, first recording the pre-jump position as
-- the context mark so `` `` `` returns here. Recording before the move makes
-- `` `` `` toggle between the two positions (vim).
local function jump_to(ctx, offset)
  local vid = ctx.view:id()
  if context_mark[vid] then context_mark[vid]:free() end
  context_mark[vid] = ctx.buffer:create_mark(primary_head(ctx))
  ctx.view:collapse_cursors()
  ctx.view:apply_operator({}, { offset })
end

-- Jump to mark `name`: exact position, or (linewise) the first non-blank of its
-- line. The special names `` ` ``/`'` mean the jump-back context mark. A missing
-- mark is a silent no-op (vim beeps; we hold still).
local function goto_mark(ctx, name, linewise)
  local target
  if name == "`" or name == "'" then
    local mark = context_mark[ctx.view:id()]
    target = mark and mark:position()
  else
    target = iota.vim.mark_position(ctx, name)
  end
  if not target then return end
  if linewise then target = iota.text.first_non_blank(ctx.buffer, ctx.buffer:byte_to_line(target)) end
  jump_to(ctx, target)
end

-- `*`/`#` (docs/search.org §11): whole-word search for the K-8 word (three-
-- class) under the caret, scanning forward to the next word when the caret
-- sits on whitespace (vim's rule). Seeds `iota.search.last` and steps once
-- via search-next, so `n`/`N` continue in the seeded direction.
local function word_search(ctx, direction)
  local head
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then head = cur.head end
  end
  local buf = ctx.buffer
  local line = buf:byte_to_line(head)
  local line_end = buf:line_to_byte(line) + buf:line_content_len(line)
  -- vim's two passes on the current line: the first identifier at or after
  -- the caret, else the first non-blank run there (`*` on `.` in `foo.bar`
  -- searches `bar`; on `.` alone, `.`).
  local function first_on_line(mode, want)
    local pos = head
    while pos < line_end and iota.text.class(buf:char_at(pos), mode) ~= want do
      pos = buf:next_boundary(pos) or line_end
    end
    return pos < line_end and pos or nil
  end
  local pos, mode = first_on_line("word", "word"), "word"
  if not pos then pos, mode = first_on_line("WORD", "word"), "WORD" end
  if not pos then
    iota.message("E348: No string under cursor")
    return
  end
  local from, to = iota.text.word_at(buf, pos, mode)
  -- vim moves onto the word before searching, so the occurrence under the
  -- caret is the one stepped past — a lone occurrence wraps to itself.
  if from ~= head then ctx.view:set_selections({ { anchor = from, head = from } }) end
  iota.search.last = {
    pattern = buf:slice(from, to),
    opts = { whole_word = true },
    direction = direction,
    select = false,
  }
  iota.command.run(ctx, "search-next", {})
end

-- ── States ──────────────────────────────────────────────────────────────────

-- Declines a normal-state binding when an active UI-category mode binds the
-- same key (a results window's `<cr>`): the state map outranks modes, and
-- the keys vim claims here are the ones such modes use.
local function not_ui_mode_key(ctx)
  local active = iota.mode and iota.mode.active and iota.mode.active(ctx.buffer)
  for _, name in ipairs(active or {}) do
    local def = iota.mode.__defs[name]
    if def and def.category == "ui" and def.keybindings and def.keybindings[ctx.key] then
      return false
    end
  end
  return true
end

iota.state.define("normal", {
  cursor = "block",
  count = "prefix",
  register = "prefix",
  fallback = function(_ctx) end,
  keymaps = {
    ["i"] = { run = function(ctx) rec_insert(ctx) end, desc = "Insert before the caret" },
    ["h"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("left") end end,
      desc = "Move the caret left" },
    ["l"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("right") end end,
      desc = "Move the caret right" },
    -- The keys the base map edits with never type in normal mode: `<bs>`
    -- and space are `h`/`l` that wrap across lines (vim's default
    -- `whichwrap`), `<del>` is `x`, `<cr>` is `+`, `<tab>` is `C-i`. Each
    -- yields to a UI mode's own binding of the key (a results window's
    -- `<cr>`), which the state map would otherwise outrank.
    ["<bs>"] = { run = function(ctx) iota.op.move(ctx, "h") end, when = not_ui_mode_key,
      desc = "Move the caret left, wrapping lines" },
    ["C-h"] = { run = function(ctx) iota.op.move(ctx, "h") end, when = not_ui_mode_key,
      desc = "Move the caret left, wrapping lines" },
    [" "] = { run = function(ctx) iota.op.move(ctx, "l") end, when = not_ui_mode_key,
      desc = "Move the caret right, wrapping lines" },
    ["<del>"] = { run = function(ctx) rec_x(ctx) end, when = not_ui_mode_key,
      desc = "Delete the character under the caret" },
    ["<cr>"] = { run = function(ctx) iota.op.move(ctx, "+") end, when = not_ui_mode_key,
      desc = "Move down to the first non-blank" },
    ["+"] = { run = function(ctx) iota.op.move(ctx, "+") end, desc = "Move down to the first non-blank" },
    ["-"] = { run = function(ctx) iota.op.move(ctx, "-") end, desc = "Move up to the first non-blank" },
    ["<tab>"] = { run = "jump-forward", when = not_ui_mode_key, desc = "Go forward in the jump list" },
    ["j"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("down") end end,
      desc = "Move the caret down" },
    ["k"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:move("up") end end,
      desc = "Move the caret up" },
    ["0"] = { run = function(ctx) ctx.view:move("line_start") end, desc = "Move to the start of the line" },
    ["$"] = { run = function(ctx) ctx.view:move("line_end") end, desc = "Move to the end of the line" },
    ["^"] = { run = function(ctx) iota.op.move(ctx, "^") end,
      desc = "Move to the first non-blank of the line" },
    ["{"] = { run = function(ctx) iota.op.move(ctx, "{") end, desc = "Move to the previous paragraph" },
    ["}"] = { run = function(ctx) iota.op.move(ctx, "}") end, desc = "Move to the next paragraph" },
    ["%"] = { run = function(ctx) iota.op.move(ctx, "%") end, desc = "Move to the matching bracket" },
    ["H"] = { run = function(ctx) iota.op.move(ctx, viewport_motion(ctx.view, "H")) end,
      desc = "Move to the top of the window" },
    ["M"] = { run = function(ctx) iota.op.move(ctx, viewport_motion(ctx.view, "M")) end,
      desc = "Move to the middle of the window" },
    ["L"] = { run = function(ctx) iota.op.move(ctx, viewport_motion(ctx.view, "L")) end,
      desc = "Move to the bottom of the window" },
    ["G"] = { run = function(ctx) iota.op.move(ctx, G_motion(ctx)) end,
      desc = "Go to the last line (or line N)" },
    ["x"] = { run = function(ctx) rec_x(ctx) end, desc = "Delete the character under the caret" },
    ["X"] = { run = function(ctx) rec_X(ctx) end, desc = "Delete before the caret" },
    ["~"] = { run = function(ctx) rec_tilde(ctx) end, desc = "Toggle the case of the character under the caret" },
    ["u"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:undo() end end, desc = "Undo" },
    ["C-r"] = { run = function(ctx) for _ = 1, (ctx.count or 1) do ctx.view:redo() end end, desc = "Redo" },
    ["d"] = { run = function(ctx) iota.op.enter(ctx, "delete") end,
      desc = "Delete with a motion or text object" },
    ["c"] = { run = function(ctx) iota.op.enter(ctx, "change") end,
      desc = "Change with a motion or text object" },
    ["y"] = { run = function(ctx) iota.op.enter(ctx, "yank") end,
      desc = "Yank with a motion or text object" },
    ["D"] = { run = function(ctx) rec_to_line_end(ctx, "delete") end,
      desc = "Delete to the end of the line" },
    ["C"] = { run = function(ctx) rec_to_line_end(ctx, "change") end,
      desc = "Change to the end of the line" },
    ["p"] = { run = function(ctx) rec_paste(ctx, true) end, desc = "Paste after the caret" },
    ["P"] = { run = function(ctx) rec_paste(ctx, false) end, desc = "Paste before the caret" },
    [">"] = { run = function(ctx) iota.op.enter(ctx, "indent-right") end,
      desc = "Indent with a motion or text object" },
    ["<"] = { run = function(ctx) iota.op.enter(ctx, "indent-left") end,
      desc = "Unindent with a motion or text object" },
    ["="] = { run = function(ctx) iota.op.enter(ctx, "reindent") end,
      desc = "Reindent with a motion or text object" },
    ["J"] = { run = function(ctx) rec_join(ctx) end, desc = "Join N+1 lines" },
    ["o"] = { run = function(ctx) rec_open(ctx, true) end, desc = "Open a new line below" },
    ["O"] = { run = function(ctx) rec_open(ctx, false) end, desc = "Open a new line above" },
    ["A"] = { run = function(ctx) rec_append(ctx) end, desc = "Append at the end of the line" },
    ["I"] = { run = function(ctx) rec_insert_first_non_blank(ctx) end,
      desc = "Insert at the first non-blank of the line" },
    ["R"] = { run = function(ctx) rec_replace(ctx) end, desc = "Replace characters from the caret" },
    ["r"] = { run = function(ctx) begin_replace_char(ctx) end, desc = "Replace N characters: r{char}" },
    ["V"] = { run = function(ctx) vline_enter(ctx) end, desc = "Enter visual line mode" },
    ["."] = { run = function(ctx) play(ctx) end, desc = "Repeat the last change" },
    -- Macros (§7): `q` takes a register name only while idle — armed, it
    -- stops at once — so its capture is a predicate rather than a flag. A
    -- results window's own `q` (close) still wins, like `<cr>` above.
    ["q"] = { capture = function(ctx) return recording[ctx.view:id()] == nil end,
      when = not_ui_mode_key,
      run = function(ctx)
        if recording[ctx.view:id()] then macro_stop(ctx) else macro_start(ctx, ctx.arg) end
      end,
      desc = "Record a macro into a register: q{reg} … q" },
    ["@"] = { capture = true, run = function(ctx) macro_run(ctx, ctx.arg, ctx.count or 1) end,
      desc = "Replay a macro: @{reg}, @@ repeats the last one" },
    -- Named marks (§9.5): the next key is the mark name (`ctx.arg`, §6.1 capture).
    ["m"] = { capture = true, run = function(ctx) set_mark(ctx, ctx.arg) end, desc = "Set a mark: m{a-z}" },
    ["`"] = { capture = true, run = function(ctx) goto_mark(ctx, ctx.arg, false) end,
      desc = "Jump to a mark's position: `{a-z}" },
    ["'"] = { capture = true, run = function(ctx) goto_mark(ctx, ctx.arg, true) end,
      desc = "Jump to a mark's line: '{a-z}" },
    ["w"] = { run = function(ctx) iota.op.move(ctx, "w") end, desc = "Move to the next word start" },
    ["b"] = { run = function(ctx) iota.op.move(ctx, "b") end, desc = "Move to the previous word start" },
    ["e"] = { run = function(ctx) iota.op.move(ctx, "e") end, desc = "Move to the end of the word" },
    ["W"] = { run = function(ctx) iota.op.move(ctx, "W") end, desc = "Move to the next WORD start" },
    ["B"] = { run = function(ctx) iota.op.move(ctx, "B") end, desc = "Move to the previous WORD start" },
    ["E"] = { run = function(ctx) iota.op.move(ctx, "E") end, desc = "Move to the end of the WORD" },
    ["K"] = { run = "lsp-hover", desc = "Show hover information" },
    ["g"] = {
      ["d"] = { run = "lsp-definition", desc = "Go to definition" },
      ["r"] = { run = "lsp-references", desc = "List references" },
      ["g"] = { run = function(ctx) iota.op.move(ctx, "gg") end, desc = "Go to the first line (or line N)" },
      ["~"] = { run = function(ctx) iota.op.enter(ctx, "case-toggle") end,
        desc = "Toggle case with a motion or text object" },
      ["u"] = { run = function(ctx) iota.op.enter(ctx, "case-lower") end,
        desc = "Lowercase with a motion or text object" },
      ["U"] = { run = function(ctx) iota.op.enter(ctx, "case-upper") end,
        desc = "Uppercase with a motion or text object" },
      ["v"] = { run = function(ctx) reselect_last_visual(ctx) end, desc = "Reselect the last visual selection" },
      ["i"] = { run = function(ctx) goto_last_insert(ctx) end, desc = "Insert where insert was last left" },
    },
    ["]"] = {
      ["f"] = { run = function(ctx) iota.op.move(ctx, "]f") end, desc = "Move to the next function start" },
      ["d"] = { run = "lsp-next-diagnostic", desc = "Go to the next diagnostic" },
    },
    ["["] = {
      ["f"] = { run = function(ctx) iota.op.move(ctx, "[f") end,
        desc = "Move to the previous function start" },
      ["d"] = { run = "lsp-prev-diagnostic", desc = "Go to the previous diagnostic" },
    },
    -- Page motions (G1-3): full page / half page, up/down.
    ["C-f"] = { run = function(ctx) iota.op.move(ctx, page_motion(ctx.view, true)) end,
      desc = "Scroll down a page" },
    ["C-b"] = { run = function(ctx) iota.op.move(ctx, page_motion(ctx.view, false)) end,
      desc = "Scroll up a page" },
    ["C-d"] = { run = function(ctx) iota.op.move(ctx, half_page(ctx, true)) end,
      desc = "Scroll down half a page (a count sets the size)" },
    ["C-u"] = { run = function(ctx) iota.op.move(ctx, half_page(ctx, false)) end,
      desc = "Scroll up half a page (a count sets the size)" },
    -- The jump list (KS-8) and the alternate buffer. `<tab>` stays unbound
    -- here so a mode's own `<tab>` reaches the walk (vim folds it into
    -- `C-i`; iota keeps the two tokens apart).
    ["C-o"] = { run = "jump-back", desc = "Go back in the jump list" },
    ["C-i"] = { run = "jump-forward", desc = "Go forward in the jump list" },
    ["C-^"] = { run = "buffer-alternate", desc = "Show the alternate buffer" },
    ["C-6"] = { run = "buffer-alternate", desc = "Show the alternate buffer" },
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
    end, desc = "Enter visual mode" },
    ["C-v"] = { run = function(ctx) block_enter(ctx) end, desc = "Enter visual block mode" },
    -- Window splits (G3-7): the classic `C-w` chords over the neutral
    -- `iota.window` split-tree. Multi-token trie (Slice B), like `]f`/`[f`.
    ["C-w"] = {
      ["s"] = { run = function(ctx) iota.window.split(ctx, "h") end, desc = "Split the window horizontally" },
      ["v"] = { run = function(ctx) iota.window.split(ctx, "v") end, desc = "Split the window vertically" },
      ["w"] = { run = function(ctx) iota.window.focus_next(ctx) end, desc = "Focus the next window" },
      ["q"] = { run = function(ctx) iota.window.close(ctx) end, desc = "Close the window" },
      -- Grow/shrink (W1-6) over the neutral resize primitive, 0.05 per
      -- count step (`3 C-w +`).
      ["+"] = { run = function(ctx) iota.window.resize(ctx, "height", 0.05 * (ctx.count or 1)) end,
        desc = "Increase the window's height" },
      ["-"] = { run = function(ctx) iota.window.resize(ctx, "height", -0.05 * (ctx.count or 1)) end,
        desc = "Decrease the window's height" },
      [">"] = { run = function(ctx) iota.window.resize(ctx, "width", 0.05 * (ctx.count or 1)) end,
        desc = "Increase the window's width" },
      ["<"] = { run = function(ctx) iota.window.resize(ctx, "width", -0.05 * (ctx.count or 1)) end,
        desc = "Decrease the window's width" },
      -- Directional focus and close-others over the neutral helpers.
      ["h"] = { run = function(ctx) iota.window.focus_direction(ctx, "left") end,
        desc = "Focus the window to the left" },
      ["j"] = { run = function(ctx) iota.window.focus_direction(ctx, "down") end,
        desc = "Focus the window below" },
      ["k"] = { run = function(ctx) iota.window.focus_direction(ctx, "up") end,
        desc = "Focus the window above" },
      ["l"] = { run = function(ctx) iota.window.focus_direction(ctx, "right") end,
        desc = "Focus the window to the right" },
      ["o"] = { run = function(ctx) iota.window.close_others(ctx) end, desc = "Close every other window" },
    },
    -- Ex command line (§9.7): `:` is vim policy over the neutral command-line
    -- state; the prompt prefix and ex-command vocabulary are this package's.
    -- The ex grammar (ranges, `:s`, `:N`) is the package's parse over the
    -- neutral line entry (runtime/vim/ex.lua, loaded after this chunk).
    [":"] = { run = "ex", desc = "Enter the ex command line" },
    -- Incremental search (Phase 7, docs/search.org §11): `/`/`?` over the
    -- neutral search state, landing a bare caret at the match start
    -- (`select = false` — the selection-first default is core policy, the
    -- collapsed caret is vim's). `n`/`N` honor counts like `;`/`,`.
    ["/"] = { run = function(ctx)
      iota.search.start(ctx, { direction = "forward", select = false, skip_current = true })
    end, desc = "Start incremental search forward" },
    ["?"] = { run = function(ctx)
      iota.search.start(ctx, { direction = "backward", select = false })
    end, desc = "Start incremental search backward" },
    ["n"] = { run = "search-next", desc = "Repeat the last search" },
    ["N"] = { run = "search-prev", desc = "Repeat the last search in the opposite direction" },
    -- `*`/`#`: whole-word search for the word under (or next after) the
    -- caret, seeding the shared last-search so `n`/`N` continue it.
    ["*"] = { run = function(ctx) word_search(ctx, "forward") end,
      desc = "Search for the word under the caret" },
    ["#"] = { run = function(ctx) word_search(ctx, "backward") end,
      desc = "Search backward for the word under the caret" },
  },
})

-- Ex-command aliases over existing commands (§9.7). `sp`/`vs` alias the neutral
-- window commands (G3-7); `close-window`/`focus-next` are reachable by name.
iota.command.alias("w", "save")
iota.command.alias("write", "save")
iota.command.alias("e", "edit")
iota.command.alias("q", "quit")
iota.command.alias("sp", "split")
iota.command.alias("vs", "vsplit")

-- Visual (char-wise selection) mode: motions *extend* the selection; an operator
-- applies to the selection (object→verb). This is vim's own selection-first
-- corner, and it exercises the engine's selection API end to end.
-- Leave whichever visual state the view is in, as its `<esc>` would —
-- recording the selection for `gv` and `'<`/`'>`, collapsing to one caret
-- in normal — and say whether there was one to leave. The ex line's `:`
-- (runtime/vim/ex.lua) uses it: from a visual state, vim opens the line as
-- `:'<,'>`, the selection ended and turned into the range.
function iota.vim.leave_visual(ctx)
  local state = ctx.view:state()
  if state == "visual" then visual_exit(ctx)
  elseif state == "visual-line" then vline_exit(ctx)
  elseif state == "visual-block" then block_exit(ctx)
  else return false end
  return true
end

iota.state.define("visual", {
  cursor = "block",
  count = "prefix",
  register = "prefix",
  fallback = function(_ctx) end,
  on_enter = function() iota.status("-- VISUAL --") end,
  on_exit = function() iota.status("") end,
  keymaps = {
    ["<esc>"] = { run = function(ctx) visual_exit(ctx) end, desc = "Exit visual mode" },
    ["v"]     = { run = function(ctx) visual_exit(ctx) end, desc = "Exit visual mode" },
    [":"] = { run = "ex", desc = "Enter the ex command line with the selected lines as the range" },
    ["V"] = { run = function(ctx) vline_from_visual(ctx) end, desc = "Switch to visual line mode" },
    ["h"] = { run = function(ctx) iota.op.extend(ctx, "h") end, desc = "Extend the selection left" },
    ["l"] = { run = function(ctx) iota.op.extend(ctx, "l") end, desc = "Extend the selection right" },
    -- The base map's editing keys, as in normal mode: motions or the
    -- selection's delete, never typing.
    ["<bs>"] = { run = function(ctx) iota.op.extend(ctx, "h") end, desc = "Extend the selection left" },
    [" "] = { run = function(ctx) iota.op.extend(ctx, "l") end, desc = "Extend the selection right" },
    ["<cr>"] = { run = function(ctx) iota.op.extend(ctx, "+") end,
      desc = "Extend the selection down to the first non-blank" },
    ["<del>"] = { run = function(ctx) rec_visual(ctx, "delete") end, desc = "Delete the selection" },
    ["<tab>"] = { run = function(_ctx) end, desc = "Nothing: Tab does not type in visual mode" },
    ["0"] = { run = function(ctx) iota.op.extend(ctx, "0") end,
      desc = "Extend the selection to the start of the line" },
    ["$"] = { run = function(ctx) iota.op.extend(ctx, "$") end,
      desc = "Extend the selection to the end of the line" },
    ["^"] = { run = function(ctx) iota.op.extend(ctx, "^") end,
      desc = "Extend the selection to the first non-blank" },
    ["{"] = { run = function(ctx) iota.op.extend(ctx, "{") end,
      desc = "Extend the selection to the previous paragraph" },
    ["}"] = { run = function(ctx) iota.op.extend(ctx, "}") end,
      desc = "Extend the selection to the next paragraph" },
    ["%"] = { run = function(ctx) iota.op.extend(ctx, "%") end,
      desc = "Extend the selection to the matching bracket" },
    ["H"] = { run = function(ctx) iota.op.extend(ctx, viewport_motion(ctx.view, "H")) end,
      desc = "Extend the selection to the top of the window" },
    ["M"] = { run = function(ctx) iota.op.extend(ctx, viewport_motion(ctx.view, "M")) end,
      desc = "Extend the selection to the middle of the window" },
    ["L"] = { run = function(ctx) iota.op.extend(ctx, viewport_motion(ctx.view, "L")) end,
      desc = "Extend the selection to the bottom of the window" },
    ["G"] = { run = function(ctx) iota.op.extend(ctx, G_motion(ctx)) end,
      desc = "Extend the selection to the last line (or line N)" },
    ["j"] = { run = function(ctx) iota.op.extend(ctx, "j") end, desc = "Extend the selection down" },
    ["k"] = { run = function(ctx) iota.op.extend(ctx, "k") end, desc = "Extend the selection up" },
    ["w"] = { run = function(ctx) iota.op.extend(ctx, "w") end,
      desc = "Extend the selection to the next word start" },
    ["b"] = { run = function(ctx) iota.op.extend(ctx, "b") end,
      desc = "Extend the selection to the previous word start" },
    ["e"] = { run = function(ctx) iota.op.extend(ctx, "e") end,
      desc = "Extend the selection to the end of the word" },
    ["W"] = { run = function(ctx) iota.op.extend(ctx, "W") end,
      desc = "Extend the selection to the next WORD start" },
    ["B"] = { run = function(ctx) iota.op.extend(ctx, "B") end,
      desc = "Extend the selection to the previous WORD start" },
    ["E"] = { run = function(ctx) iota.op.extend(ctx, "E") end,
      desc = "Extend the selection to the end of the WORD" },
    ["g"] = { ["g"] = { run = function(ctx) iota.op.extend(ctx, "gg") end,
      desc = "Extend the selection to the first line (or line N)" } },
    ["]"] = { ["f"] = { run = function(ctx) iota.op.extend(ctx, "]f") end,
      desc = "Extend the selection to the next function start" } },
    ["["] = { ["f"] = { run = function(ctx) iota.op.extend(ctx, "[f") end,
      desc = "Extend the selection to the previous function start" } },
    -- Page motions (G1-3): grow the selection a full/half page up/down.
    ["C-f"] = { run = function(ctx) iota.op.extend(ctx, page_motion(ctx.view, true)) end,
      desc = "Extend the selection down a page" },
    ["C-b"] = { run = function(ctx) iota.op.extend(ctx, page_motion(ctx.view, false)) end,
      desc = "Extend the selection up a page" },
    ["C-d"] = { run = function(ctx) iota.op.extend(ctx, half_page(ctx, true)) end,
      desc = "Extend the selection down half a page (a count sets the size)" },
    ["C-u"] = { run = function(ctx) iota.op.extend(ctx, half_page(ctx, false)) end,
      desc = "Extend the selection up half a page (a count sets the size)" },
    ["d"] = { run = function(ctx) rec_visual(ctx, "delete") end, desc = "Delete the selection" },
    ["c"] = { run = function(ctx) rec_visual(ctx, "change") end, desc = "Change the selection" },
    ["y"] = { run = function(ctx) rec_visual(ctx, "yank") end, desc = "Yank the selection" },
    [">"] = { run = function(ctx) rec_visual(ctx, "indent-right") end, desc = "Indent the selection" },
    ["<"] = { run = function(ctx) rec_visual(ctx, "indent-left") end, desc = "Unindent the selection" },
    ["="] = { run = function(ctx) rec_visual(ctx, "reindent") end, desc = "Reindent the selection" },
    ["~"] = { run = function(ctx) rec_visual(ctx, "case-toggle") end, desc = "Toggle the case of the selection" },
    ["u"] = { run = function(ctx) rec_visual(ctx, "case-lower") end, desc = "Lowercase the selection" },
    ["U"] = { run = function(ctx) rec_visual(ctx, "case-upper") end, desc = "Uppercase the selection" },
    ["J"] = { run = function(ctx) rec_visual_join(ctx) end, desc = "Join the selected lines" },
  },
})

-- Visual-line mode (`V`): a whole-line selection over the tracked
-- anchor/head lines above — every motion moves the underlying head and
-- rebuilds the (always whole-line) selection from its line.
iota.state.define("visual-line", {
  cursor = "block",
  count = "prefix",
  register = "prefix",
  fallback = function(_ctx) end,
  on_enter = function() iota.status("-- VISUAL LINE --") end,
  on_exit = function() iota.status("") end,
  keymaps = {
    ["<esc>"] = { run = function(ctx) vline_exit(ctx) end, desc = "Exit visual line mode" },
    ["V"]     = { run = function(ctx) vline_exit(ctx) end, desc = "Exit visual line mode" },
    [":"] = { run = "ex", desc = "Enter the ex command line with the selected lines as the range" },
    ["h"] = { run = function(ctx) vline_move(ctx, "h") end, desc = "Move the head left" },
    ["l"] = { run = function(ctx) vline_move(ctx, "l") end, desc = "Move the head right" },
    ["<bs>"] = { run = function(ctx) vline_move(ctx, "h") end, desc = "Move the head left" },
    [" "] = { run = function(ctx) vline_move(ctx, "l") end, desc = "Move the head right" },
    ["<cr>"] = { run = function(ctx) vline_move(ctx, "j") end, desc = "Move the head down" },
    ["<del>"] = { run = function(ctx) rec_vline(ctx, "delete") end, desc = "Delete the selected lines" },
    ["<tab>"] = { run = function(_ctx) end, desc = "Nothing: Tab does not type in visual line mode" },
    ["0"] = { run = function(ctx) vline_move(ctx, "0") end, desc = "Move the head to the start of the line" },
    ["$"] = { run = function(ctx) vline_move(ctx, "$") end, desc = "Move the head to the end of the line" },
    ["^"] = { run = function(ctx) vline_move(ctx, "^") end,
      desc = "Move the head to the first non-blank of the line" },
    ["{"] = { run = function(ctx) vline_move(ctx, "{") end, desc = "Move the head to the previous paragraph" },
    ["}"] = { run = function(ctx) vline_move(ctx, "}") end, desc = "Move the head to the next paragraph" },
    ["%"] = { run = function(ctx) vline_move(ctx, "%") end, desc = "Move the head to the matching bracket" },
    ["j"] = { run = function(ctx) vline_move(ctx, "j") end, desc = "Move the head down" },
    ["k"] = { run = function(ctx) vline_move(ctx, "k") end, desc = "Move the head up" },
    ["w"] = { run = function(ctx) vline_move(ctx, "w") end, desc = "Move the head to the next word start" },
    ["b"] = { run = function(ctx) vline_move(ctx, "b") end, desc = "Move the head to the previous word start" },
    ["e"] = { run = function(ctx) vline_move(ctx, "e") end, desc = "Move the head to the end of the word" },
    ["W"] = { run = function(ctx) vline_move(ctx, "W") end, desc = "Move the head to the next WORD start" },
    ["B"] = { run = function(ctx) vline_move(ctx, "B") end, desc = "Move the head to the previous WORD start" },
    ["E"] = { run = function(ctx) vline_move(ctx, "E") end, desc = "Move the head to the end of the WORD" },
    ["g"] = { ["g"] = { run = function(ctx) vline_move(ctx, "gg") end,
      desc = "Move the head to the first line (or line N)" } },
    ["G"] = { run = function(ctx) vline_move(ctx, G_motion(ctx)) end,
      desc = "Move the head to the last line (or line N)" },
    ["H"] = { run = function(ctx) vline_move(ctx, viewport_motion(ctx.view, "H")) end,
      desc = "Move the head to the top of the window" },
    ["M"] = { run = function(ctx) vline_move(ctx, viewport_motion(ctx.view, "M")) end,
      desc = "Move the head to the middle of the window" },
    ["L"] = { run = function(ctx) vline_move(ctx, viewport_motion(ctx.view, "L")) end,
      desc = "Move the head to the bottom of the window" },
    ["C-f"] = { run = function(ctx) vline_move(ctx, page_motion(ctx.view, true)) end,
      desc = "Move the head down a page" },
    ["C-b"] = { run = function(ctx) vline_move(ctx, page_motion(ctx.view, false)) end,
      desc = "Move the head up a page" },
    ["C-d"] = { run = function(ctx) vline_move(ctx, half_page(ctx, true)) end,
      desc = "Move the head down half a page (a count sets the size)" },
    ["C-u"] = { run = function(ctx) vline_move(ctx, half_page(ctx, false)) end,
      desc = "Move the head up half a page (a count sets the size)" },
    ["d"] = { run = function(ctx) rec_vline(ctx, "delete") end, desc = "Delete the selected lines" },
    ["c"] = { run = function(ctx) rec_vline(ctx, "change") end, desc = "Change the selected lines" },
    ["y"] = { run = function(ctx) rec_vline(ctx, "yank") end, desc = "Yank the selected lines" },
    [">"] = { run = function(ctx) rec_vline(ctx, "indent-right") end, desc = "Indent the selected lines" },
    ["<"] = { run = function(ctx) rec_vline(ctx, "indent-left") end, desc = "Unindent the selected lines" },
    ["="] = { run = function(ctx) rec_vline(ctx, "reindent") end, desc = "Reindent the selected lines" },
    ["~"] = { run = function(ctx) rec_vline(ctx, "case-toggle") end,
      desc = "Toggle the case of the selected lines" },
    ["u"] = { run = function(ctx) rec_vline(ctx, "case-lower") end, desc = "Lowercase the selected lines" },
    ["U"] = { run = function(ctx) rec_vline(ctx, "case-upper") end, desc = "Uppercase the selected lines" },
    ["J"] = { run = function(ctx) rec_vline_join(ctx) end, desc = "Join the selected lines" },
  },
})

-- Visual-block mode (keymap §9.3): motions steer the rectangle's head corner
-- and rebuild the per-row cursor set; the verbs are the same operators applied
-- to that set. `$` is a fixed-width block to the head row's end (rows shorter
-- than the block are ragged incidentally; vim's per-row ragged `$` is a v1 gap).
iota.state.define("visual-block", {
  cursor = "block",
  count = "prefix",
  register = "prefix",
  fallback = function(_ctx) end,
  on_enter = function() iota.status("-- VISUAL BLOCK --") end,
  on_exit = function() iota.status("") end,
  keymaps = {
    ["<esc>"] = { run = function(ctx) block_exit(ctx) end, desc = "Exit visual block mode" },
    ["C-v"]   = { run = function(ctx) block_exit(ctx) end, desc = "Exit visual block mode" },
    [":"] = { run = "ex", desc = "Enter the ex command line with the block's lines as the range" },
    ["h"] = { run = function(ctx) block_step_col(ctx, -1) end, desc = "Move the block's head corner left" },
    ["l"] = { run = function(ctx) block_step_col(ctx, 1) end, desc = "Move the block's head corner right" },
    ["<bs>"] = { run = function(ctx) block_step_col(ctx, -1) end, desc = "Move the block's head corner left" },
    [" "] = { run = function(ctx) block_step_col(ctx, 1) end, desc = "Move the block's head corner right" },
    ["<cr>"] = { run = function(ctx) block_step_line(ctx, 1) end, desc = "Move the block's head corner down" },
    ["<del>"] = { run = function(ctx) rec_block(ctx, "delete") end, desc = "Delete the block" },
    ["<tab>"] = { run = function(_ctx) end, desc = "Nothing: Tab does not type in visual block mode" },
    ["j"] = { run = function(ctx) block_step_line(ctx, 1) end, desc = "Move the block's head corner down" },
    ["k"] = { run = function(ctx) block_step_line(ctx, -1) end, desc = "Move the block's head corner up" },
    ["0"] = { run = function(ctx) block_set_col(ctx, 0) end,
      desc = "Move the block's head corner to the start of the line" },
    ["$"] = { run = function(ctx)
      local rect = block[ctx.view:id()]
      block_set_col(ctx, ctx.buffer:line_content_len(rect.head.line), true)
    end, desc = "Extend the block to the end of every row" },
    ["d"] = { run = function(ctx) rec_block(ctx, "delete") end, desc = "Delete the block" },
    ["x"] = { run = function(ctx) rec_block(ctx, "delete") end, desc = "Delete the block" },
    ["c"] = { run = function(ctx) rec_block(ctx, "change") end, desc = "Change the block" },
    ["s"] = { run = function(ctx) rec_block(ctx, "change") end, desc = "Change the block" },
    ["y"] = { run = function(ctx) rec_block(ctx, "yank") end, desc = "Yank the block" },
    ["I"] = { run = function(ctx) block_insert_enter(ctx, false) end,
      desc = "Insert at the block's left edge on every row" },
    ["A"] = { run = function(ctx) block_insert_enter(ctx, true) end,
      desc = "Append after the block's right edge on every row" },
  },
})

iota.state.define("operator-pending", {
  cursor = "underline",
  count = "prefix",
  fallback = function(_ctx) end,
  keymaps = {
    ["<esc>"] = { run = function(ctx) iota.op.cancel(ctx) end, desc = "Cancel the pending operator" },
    ["h"] = { run = function(ctx) rec_motion(ctx, "h") end, desc = "Move the caret left" },
    ["l"] = { run = function(ctx) rec_motion(ctx, "l") end, desc = "Move the caret right" },
    -- The base map's editing keys: `<bs>`/space are the wrapping `h`/`l`,
    -- `<cr>` is `+`; `<del>` and `<tab>` are no motion, so they cancel.
    ["<bs>"] = { run = function(ctx) rec_motion(ctx, "h") end, desc = "Move the caret left, wrapping lines" },
    [" "] = { run = function(ctx) rec_motion(ctx, "l") end, desc = "Move the caret right, wrapping lines" },
    ["<cr>"] = { run = function(ctx)
      if ctx.buffer:byte_to_line(primary_head(ctx)) >= iota.vim.last_line(ctx.buffer) then
        iota.op.cancel(ctx)
      else
        rec_motion(ctx, "+")
      end
    end, desc = "Move down to the first non-blank" },
    ["+"] = { run = function(ctx)
      if ctx.buffer:byte_to_line(primary_head(ctx)) >= iota.vim.last_line(ctx.buffer) then
        iota.op.cancel(ctx)
      else
        rec_motion(ctx, "+")
      end
    end, desc = "Move down to the first non-blank" },
    ["-"] = { run = function(ctx)
      if ctx.buffer:byte_to_line(primary_head(ctx)) == 0 then
        iota.op.cancel(ctx)
      else
        rec_motion(ctx, "-")
      end
    end, desc = "Move up to the first non-blank" },
    ["<del>"] = { run = function(ctx) iota.op.cancel(ctx) end, desc = "Cancel the pending operator" },
    ["<tab>"] = { run = function(ctx) iota.op.cancel(ctx) end, desc = "Cancel the pending operator" },
    ["0"] = { run = function(ctx) rec_motion(ctx, "0") end, desc = "Move to the start of the line" },
    ["$"] = { run = function(ctx) rec_motion(ctx, "$") end, desc = "Move to the end of the line" },
    ["^"] = { run = function(ctx) rec_motion(ctx, "^") end,
      desc = "Move to the first non-blank of the line" },
    ["{"] = { run = function(ctx) rec_motion(ctx, "{") end, desc = "Move to the previous paragraph" },
    ["}"] = { run = function(ctx) rec_motion(ctx, "}") end, desc = "Move to the next paragraph" },
    ["%"] = { run = function(ctx) rec_motion(ctx, "%") end, desc = "Move to the matching bracket" },
    ["H"] = { run = function(ctx) rec_motion(ctx, viewport_motion(ctx.view, "H")) end,
      desc = "Move to the top of the window" },
    ["M"] = { run = function(ctx) rec_motion(ctx, viewport_motion(ctx.view, "M")) end,
      desc = "Move to the middle of the window" },
    ["L"] = { run = function(ctx) rec_motion(ctx, viewport_motion(ctx.view, "L")) end,
      desc = "Move to the bottom of the window" },
    ["G"] = { run = function(ctx) rec_motion(ctx, G_motion(ctx)) end,
      desc = "Go to the last line (or line N)" },
    -- A vertical motion that cannot move at all aborts the operator (vim:
    -- `dj` on the last line and `dk` on the first delete nothing); one that
    -- can move part of a count goes as far as it can.
    ["j"] = { run = function(ctx)
      if ctx.buffer:byte_to_line(primary_head(ctx)) >= iota.vim.last_line(ctx.buffer) then
        iota.op.cancel(ctx)
      else
        rec_motion(ctx, "j")
      end
    end, desc = "Move down a line" },
    ["k"] = { run = function(ctx)
      if ctx.buffer:byte_to_line(primary_head(ctx)) == 0 then
        iota.op.cancel(ctx)
      else
        rec_motion(ctx, "k")
      end
    end, desc = "Move up a line" },
    ["w"] = { run = function(ctx) rec_motion(ctx, "w") end, desc = "Move to the next word start" },
    ["b"] = { run = function(ctx) rec_motion(ctx, "b") end, desc = "Move to the previous word start" },
    ["e"] = { run = function(ctx) rec_motion(ctx, "e") end, desc = "Move to the end of the word" },
    ["W"] = { run = function(ctx) rec_motion(ctx, "W") end, desc = "Move to the next WORD start" },
    ["B"] = { run = function(ctx) rec_motion(ctx, "B") end, desc = "Move to the previous WORD start" },
    ["E"] = { run = function(ctx) rec_motion(ctx, "E") end, desc = "Move to the end of the WORD" },
    ["g"] = { ["g"] = { run = function(ctx) rec_motion(ctx, "gg") end,
      desc = "Go to the first line (or line N)" } },
    ["d"] = { run = function(ctx) rec_linewise(ctx) end,
      desc = "Apply the pending operator to whole line(s)" },
    ["c"] = { run = function(ctx) rec_linewise(ctx) end,
      desc = "Apply the pending operator to whole line(s)" },
    ["y"] = { run = function(ctx) rec_linewise(ctx) end,
      desc = "Apply the pending operator to whole line(s)" },
    [">"] = { run = function(ctx) rec_linewise(ctx) end,
      desc = "Apply the pending operator to whole line(s)" },
    ["<"] = { run = function(ctx) rec_linewise(ctx) end,
      desc = "Apply the pending operator to whole line(s)" },
    ["="] = { run = function(ctx) rec_linewise(ctx) end,
      desc = "Apply the pending operator to whole line(s)" },
    ["u"] = { run = function(ctx) rec_linewise(ctx) end,
      desc = "Apply the pending operator to whole line(s)" },
    ["U"] = { run = function(ctx) rec_linewise(ctx) end,
      desc = "Apply the pending operator to whole line(s)" },
    ["~"] = { run = function(ctx) rec_linewise(ctx) end,
      desc = "Apply the pending operator to whole line(s)" },
    ["]"] = { ["f"] = { run = function(ctx) rec_motion(ctx, "]f") end,
      desc = "Move to the next function start" } },
    ["["] = { ["f"] = { run = function(ctx) rec_motion(ctx, "[f") end,
      desc = "Move to the previous function start" } },
    -- Page motions (G1-3): fall out of the same motion seam, so `d C-f` etc.
    -- compose for free — no page-specific operator plumbing.
    ["C-f"] = { run = function(ctx) rec_motion(ctx, page_motion(ctx.view, true)) end,
      desc = "Scroll down a page" },
    ["C-b"] = { run = function(ctx) rec_motion(ctx, page_motion(ctx.view, false)) end,
      desc = "Scroll up a page" },
    ["C-d"] = { run = function(ctx) rec_motion(ctx, half_page(ctx, true)) end,
      desc = "Scroll down half a page (a count sets the size)" },
    ["C-u"] = { run = function(ctx) rec_motion(ctx, half_page(ctx, false)) end,
      desc = "Scroll up half a page (a count sets the size)" },
    ["i"] = {
      ["w"] = { run = function(ctx) rec_textobject(ctx, "iw") end, desc = "Inner word" },
      ["f"] = { run = function(ctx) rec_textobject(ctx, "if") end, desc = "Inner function" },
    },
    ["a"] = {
      ["w"] = { run = function(ctx) rec_textobject(ctx, "aw") end, desc = "A word" },
      ["f"] = { run = function(ctx) rec_textobject(ctx, "af") end, desc = "A function" },
    },
  },
})

-- Wire the find-char keys into each state: normal moves, visual extends,
-- operator-pending completes the operator (and cancels a repeat with no prior
-- find). The three states' keymap tables already exist, so this augments them.
install_find_keys(iota.state.__defs.normal.keymaps, find_move)
install_find_keys(iota.state.__defs.visual.keymaps, find_extend)
install_find_keys(iota.state.__defs["operator-pending"].keymaps, find_operate, iota.op.cancel)

-- Set each cursor's selection to a registered text object's region (visual
-- object→verb, §4: "so `viw`, `vi(` work"), keeping the primary index.
local function select_textobject(ctx, name)
  local fn = iota.textobject.__defs[name]
  local sels, primary = {}, 1
  for i, cur in ipairs(ctx.view:cursors()) do
    local r = fn(ctx.buffer, cur.head)
    sels[i] = { anchor = r.from, head = r.to }
    if cur.primary then primary = i end
  end
  ctx.view:set_selections(sels, primary)
end

-- Every text-object key vim exposes after an operator or in visual (§4): the
-- existing `w`/`f` plus this slice's `W`/`p`/brackets/quotes. Operator-
-- pending records through `rec_textobject` (brackets get the count-aware
-- `rec_pair` for `2i(`); visual selects through the same names.
local OBJECT_KEYS = { "w", "W", "f", "p" }
for key in pairs(PAIR_KEYS) do OBJECT_KEYS[#OBJECT_KEYS + 1] = key end
for key in pairs(QUOTE_KEYS) do OBJECT_KEYS[#OBJECT_KEYS + 1] = key end

-- A human-readable noun for a text-object key, shared by every place below
-- that binds `i`/`a` in a loop (operator-pending and visual).
local OBJECT_NOUNS = { w = "word", W = "WORD", f = "function", p = "paragraph" }
local function object_desc(inner, key)
  local noun = OBJECT_NOUNS[key]
  if noun then return (inner and "Inner " or "A ") .. noun end
  local pair = PAIR_KEYS[key]
  if pair then return (inner and "Inner " or "Around ") .. pair[1] .. "…" .. pair[2] .. " pair" end
  local quote = QUOTE_KEYS[key]
  return (inner and "Inner " or "Around ") .. quote .. "…" .. quote .. " string"
end

do
  local op_keymaps = iota.state.__defs["operator-pending"].keymaps
  for _, key in ipairs({ "W", "p" }) do
    op_keymaps.i[key] = { run = function(ctx) rec_textobject(ctx, "i" .. key) end,
      desc = object_desc(true, key) }
    op_keymaps.a[key] = { run = function(ctx) rec_textobject(ctx, "a" .. key) end,
      desc = object_desc(false, key) }
  end
  for key in pairs(QUOTE_KEYS) do
    op_keymaps.i[key] = { run = function(ctx) rec_textobject(ctx, "i" .. key) end,
      desc = object_desc(true, key) }
    op_keymaps.a[key] = { run = function(ctx) rec_textobject(ctx, "a" .. key) end,
      desc = object_desc(false, key) }
  end
  for key, p in pairs(PAIR_KEYS) do
    op_keymaps.i[key] = { run = function(ctx) rec_pair(ctx, p[1], p[2], true) end,
      desc = object_desc(true, key) }
    op_keymaps.a[key] = { run = function(ctx) rec_pair(ctx, p[1], p[2], false) end,
      desc = object_desc(false, key) }
  end

  local vis_keymaps = iota.state.__defs.visual.keymaps
  vis_keymaps.i, vis_keymaps.a = {}, {}
  for _, key in ipairs(OBJECT_KEYS) do
    vis_keymaps.i[key] = { run = function(ctx) select_textobject(ctx, "i" .. key) end,
      desc = object_desc(true, key) }
    vis_keymaps.a[key] = { run = function(ctx) select_textobject(ctx, "a" .. key) end,
      desc = object_desc(false, key) }
  end
end

-- Claim the engine's default view state (G5-1): the core baseline is
-- "insert", right for base/cua but wrong for vim — a freshly opened session
-- has no prior view to inherit from (the G-3 split fix only copies state
-- between an existing view and its new sibling), so nothing else fixes the
-- *first* view without this.
iota.state.set_default("normal")

-- Enter normal from anywhere; `i` returns to insert. Leaving insert finalizes an
-- in-progress `.`-repeat insert record and releases the session's undo group
-- (`<esc>` is unbound in the insert state, so this base binding handles it;
-- end_undo_group is a no-op when no session opened one).
iota.keymap.base["<esc>"] = { run = function(ctx)
  local from_state = ctx.view:state()
  finish_insert(ctx)
  ctx.view:end_undo_group()
  -- A block change's live multi-row insert ends here: collapse to the top
  -- caret, restoring vim's single-cursor exit (§9.3).
  local vid = ctx.view:id()
  if block_insert[vid] then
    block_insert[vid] = nil
    ctx.view:set_primary(1)
    ctx.view:collapse_cursors()
  end
  if from_state == "insert" or from_state == "replace" then
    leave_insert(ctx)
  else
    ctx.view:set_state("normal")
  end
end, desc = "Return to normal mode" }

-- Search policy (docs/search.org §11): vim keeps match highlights up after an
-- accepted search (hlsearch); `:noh` (runtime/vim/ex.lua) clears it through
-- `search-clear`. Smart-case mirrors vim's `ignorecase` +
-- `smartcase` pairing.
iota.search.config.keep_highlight = true
iota.search.config.smart_case = true

-- `/` searches for text, so regex, case and whole-word matching are
-- switched from inside the prompt: M-r, M-c and M-w, the cua package's
-- chords — vim has no in-prompt toggles of its own (`\c` and `\v` live in
-- the pattern), and the engine's flags show in the prompt as `[riw]`.
do
  local search = iota.state.keymap("search")
  search["M-r"] = { run = "search-toggle-regex" }
  search["M-c"] = { run = "search-toggle-case" }
  search["M-w"] = { run = "search-toggle-word" }
end
