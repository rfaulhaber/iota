-- iota vim package: a verb→object modal model over the neutral core.
--
-- Opt-in (docs/keymap-state-mode.org): loaded on top of runtime/core + runtime/base
-- when a user wants vim-style editing. It adds the `normal` and `operator-pending`
-- states, concrete WORD motions / text objects / operators, and the bindings,
-- all written in terms of the core toolbox with no changes to Rust. An emacs
-- or kakoune package is a sibling that does *not* load this.
--
-- One simplification: `cw` deletes the trailing space (no special case that
-- turns `cw` into `ce`, docs/keybinding_packages.org).

-- ── Motions: function(buf, head, count) -> to_offset, inclusive[, "linewise"] ─

-- The start and end of the line holding `pos` — the end being where its
-- newline is, one past its last character — and the line's index.
local function line_bounds(buf, pos)
  local line = buf:byte_to_line(pos)
  local start = buf:line_to_byte(line)
  return start, start + buf:line_content_len(line), line
end

-- `h` and `l` stay on their line. `l` stops on the line's end rather than
-- its last character, so `dl` there deletes that character and visual can
-- take the newline; the normal state moves its own caret back (`settle`).
iota.motion.define("l", function(buf, head, count)
  local pos, _, stop = head, line_bounds(buf, head)
  for _ = 1, count do
    if pos >= stop then break end
    pos = buf:next_boundary(pos) or stop
  end
  return pos, false
end, { desc = "Right one character" })
iota.motion.define("h", function(buf, head, count)
  local pos, start = head, (line_bounds(buf, head))
  for _ = 1, count do
    if pos <= start then break end
    pos = buf:prev_boundary(pos) or start
  end
  return pos, false
end, { desc = "Left one character" })

-- `<space>` and `<bs>`/`C-h`: `l` and `h` that go on to the next line (vim's
-- default `whichwrap`). To an operator and in visual the newline is a
-- character of its own to stop on and take; a normal caret passes over it.
local function wrap_motion(dir, over_newline)
  return function(buf, head, count)
    local pos = head
    for _ = 1, count do
      local nxt = dir > 0 and buf:next_boundary(pos) or dir < 0 and buf:prev_boundary(pos)
      if not nxt then break end
      pos = nxt
      if over_newline then
        local start, stop = line_bounds(buf, pos)
        if pos == stop and stop > start then
          pos = dir > 0 and buf:next_boundary(pos) or dir < 0 and buf:prev_boundary(pos) or pos
        end
      end
    end
    -- The empty line a final newline leaves is not a line to wrap onto.
    if dir > 0 and buf:byte_to_line(pos) > iota.vim.last_line(buf) then
      local _, stop = line_bounds(buf, buf:line_to_byte(iota.vim.last_line(buf)))
      pos = math.max(head, stop)
    end
    return pos, false
  end
end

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

-- Word motions: `w`/`b`/`e` use the three-class scanner ("word");
-- `W`/`B`/`E` use the two-class one ("WORD"). The scanner is in
-- runtime/core/text.lua so that vim and cua share one implementation.
-- `e`/`E` are inclusive. vim's `w`/`W`/`b`/`B` stop on an empty line ("an
-- empty line is also a word"); `e`/`E` do not. The scanner leaves that to the
-- caller, so a modeless package's word hop does not behave like vim's.
local WORD_OPTS = { stop_at_empty_line = true }
local function word_motion(scan, mode, inclusive, opts)
  return function(buf, head, count)
    local pos = head
    for _ = 1, count do
      local nxt = scan(buf, pos, mode, opts)
      if nxt == pos then break end
      pos = nxt
    end
    -- With no further word, the scan runs to the end of the buffer, past a
    -- final newline. vim's caret stays on the last line, and for an inclusive
    -- motion it stays on that line's last character, which the motion
    -- includes.
    local start, stop = line_bounds(buf, buf:line_to_byte(iota.vim.last_line(buf)))
    if inclusive and stop > start then stop = buf:prev_boundary(stop) or start end
    if head <= stop then pos = math.min(pos, stop) end
    return pos, inclusive
  end
end

-- `w`/`W` after an operator: the last word counted ends the region at the end
-- of its own line, so `dw` on a line's last word leaves the newline and the
-- next line's indentation alone. From an empty line it reaches the next.
local function operator_word(mode)
  local step = word_motion(iota.text.next_word_start, mode, false, WORD_OPTS)
  return function(buf, head, count)
    local pos = count > 1 and step(buf, head, count - 1) or head
    local start, stop, line = line_bounds(buf, pos)
    if start == stop and line < iota.vim.last_line(buf) then return buf:line_to_byte(line + 1), false end
    local first = pos < stop and iota.text.class(buf:char_at(pos), mode)
    while pos < stop and first ~= "space" and iota.text.class(buf:char_at(pos), mode) == first do
      pos = buf:next_boundary(pos) or stop
    end
    while pos < stop and iota.text.class(buf:char_at(pos), mode) == "space" do
      pos = buf:next_boundary(pos) or stop
    end
    return pos, false
  end
end
local OPERATOR_WORDS = { w = operator_word("word"), W = operator_word("WORD") }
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
-- names share this: `gg` with no count and `G` with an explicit count are
-- the same "go to line N" computation. Only bare `G` (no count at all)
-- differs, and the binding resolves that case (see `G_motion` below), since
-- by the time a count reaches a motion function it has already been defaulted
-- to 1 and "no count" cannot be told apart from "count 1".
local function goto_line_motion(buf, _head, count)
  local last = iota.vim.last_line(buf)
  local line = math.min(math.max(count - 1, 0), last)
  return iota.text.first_non_blank(buf, line), false, "linewise"
end
iota.motion.define("gg", goto_line_motion, { desc = "To the first line, or line N (linewise)" })
iota.motion.define("G", goto_line_motion, { desc = "To the last line, or line N (linewise)" })

-- vim's last line: the rope counts the empty line after a trailing newline
-- as a line of its own, and vim does not. `G` and the ex `$` both stop on the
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
-- (`3dG`) has already been taken by it, so the pending operator's count is
-- checked too; `iota.op.complete` composes the two for the motion.
local function G_motion(ctx)
  local pending = iota.op.__pending[ctx.view:id()]
  local counted = ctx.count or (pending and pending.count)
  return counted and "G" or last_line_motion
end

-- `{`/`}`: to the next/previous EMPTY line (content length 0; by vim's rule a
-- whitespace-only line is not a boundary) or the buffer start/end; exclusive;
-- a count repeats the step.
local function is_empty_line(buf, line) return buf:line_content_len(line) == 0 end
-- A paragraph boundary is the empty line *after a paragraph*: the motion
-- first leaves any run of blank lines and then the paragraph that follows, so
-- consecutive blank lines are one boundary (vim's `did_skip`). With no blank
-- line after the last paragraph, `}` lands at the end of its last line; `{`
-- at the buffer start. The rope's empty line after a trailing newline is not
-- a line.
iota.motion.define("}", function(buf, head, count)
  local pos, last = head, iota.vim.last_line(buf)
  for _ = 1, count do
    local l, from = buf:byte_to_line(pos), pos
    if l > last then break end
    while l <= last and is_empty_line(buf, l) do l = l + 1 end
    while l <= last and not is_empty_line(buf, l) do l = l + 1 end
    if l > last then
      pos = buf:line_to_byte(last) + buf:line_content_len(last)
    else
      pos = buf:line_to_byte(l)
    end
    if pos == from then break end
  end
  return pos, false
end, { desc = "To the next paragraph boundary" })
iota.motion.define("{", function(buf, head, count)
  local pos = head
  for _ = 1, count do
    local l = math.min(buf:byte_to_line(pos), iota.vim.last_line(buf))
    while l > 0 and is_empty_line(buf, l) do l = l - 1 end
    while l > 0 and not is_empty_line(buf, l) do l = l - 1 end
    local start = buf:line_to_byte(l)
    if start == pos then break end
    pos = start
  end
  return pos, false
end, { desc = "To the previous paragraph boundary" })

-- ── Structural motions: next/prev function start ────────────────────────────
-- Built on the neutral `iota.syntax` toolbox; with no language attached the
-- helpers return nil and the motion does not move (feature-testable, no
-- error).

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
-- buffer (quotes/comments are not special). Shared with the pair text
-- objects below.

local BRACKET_OPEN = { ["("] = ")", ["["] = "]", ["{"] = "}" }
local BRACKET_CLOSE = { [")"] = "(", ["]"] = "[", ["}"] = "{" }

local function match_forward(buf, from, open, close)
  return buf:find_unmatched(open, close, from, "forward")
end

-- The scan starts one boundary *before* `pos`, so a closer sitting at `pos`
-- is never counted: whether `pos` is that closer or ordinary content inside
-- the pair, the first unmatched opener met going back is the one wanted.
local function match_backward(buf, pos, open, close)
  return buf:find_unmatched(open, close, pos, "backward")
end

-- The first place in `text`, from its 1-based index `init` on, where a byte of
-- the Lua character set `set` starts a character of the buffer; `text` is the
-- buffer's text starting at offset `base`. The set is ASCII. A byte from it
-- that follows an ASCII byte always starts a character. After anything else it
-- may belong to a cluster already begun, so the buffer is asked.
local function find_delimiter(buf, base, text, set, init)
  while true do
    local i = text:find(set, init)
    if not i then return nil end
    local at = base + i - 1
    if i > 1 and text:byte(i - 1) < 0x80 or buf:snap_to_boundary(at) == at then return i end
    init = i + 1
  end
end

-- Scan forward on the caret's line for the first of `( ) [ ] { }`; jump to
-- its match. With no bracket on the line, the caret does not move. Inclusive
-- (the target bracket itself is covered, so `d%` deletes through it).
iota.motion.define("%", function(buf, head, _count)
  local line = buf:byte_to_line(head)
  local line_end = buf:line_to_byte(line) + buf:line_content_len(line)
  local text = buf:slice(head, math.max(head, line_end))
  local i = find_delimiter(buf, head, text, "[%(%)%[%]{}]", 1)
  if not i then return head, false end
  local pos, ch = head + i - 1, text:sub(i, i)
  local target
  if BRACKET_OPEN[ch] then target = match_forward(buf, pos, ch, BRACKET_OPEN[ch])
  else target = match_backward(buf, pos, BRACKET_CLOSE[ch], ch) end
  if not target then return head, false end
  return target, true
end, { desc = "To the bracket matching the first one on the line (inclusive)" })

-- ── Text objects: function(buf, head) -> { from, to } ───────────────────────

-- `iw`/`iW`: the run under the caret (the word/WORD classes). `aw`/`aW`
-- add the trailing blanks on the line or, with none, the leading blanks,
-- unless those are the line's indentation. The blanks never include the
-- newline, so `daw` on a line's last word does not join the next line. A run
-- stops at the ends of the caret's line: a newline is whitespace to the
-- scanner, and an empty line has no inner word. On whitespace, `aw` is that
-- run plus the word after it, which vim looks for on the lines below too, as
-- far as an empty one; with no word to reach there is no object.
local function blank(c) return c == " " or c == "\t" end
local function inner_word(buf, head, mode)
  local from, to = iota.text.word_at(buf, head, mode)
  local start, stop = line_bounds(buf, head)
  from = math.max(from, start)
  return from, math.max(from, math.min(to, stop))
end
local function around_word(buf, head, mode)
  local from, to = inner_word(buf, head, mode)
  local len = buf:len_bytes()
  if from == to or iota.text.class(buf:char_at(from), mode) == "space" then
    local own_line = buf:byte_to_line(head)
    while to < len and iota.text.is_space(buf:char_at(to)) do
      local start, stop, line = line_bounds(buf, to)
      if line > own_line and start == stop then return { from = from, to = to } end
      to = buf:next_boundary(to) or len
    end
    if to >= len then return { from = head, to = head } end
    local _, word_to = iota.text.word_at(buf, to, mode)
    return { from = from, to = word_to }
  end
  local added = false
  while to < len and blank(buf:char_at(to)) do
    to = buf:next_boundary(to) or len
    added = true
  end
  if added then return { from = from, to = to } end
  local start, lead = (line_bounds(buf, from)), from
  while lead > start do
    local pb = buf:prev_boundary(lead) or start
    if not blank(buf:char_at(pb)) then break end
    lead = pb
  end
  return { from = lead > start and lead or from, to = to }
end
iota.textobject.define("iw", function(buf, head)
  local from, to = inner_word(buf, head, "word")
  return { from = from, to = to }
end, { desc = "Inner word" })
iota.textobject.define("aw", function(buf, head) return around_word(buf, head, "word") end,
  { desc = "A word, with its trailing blanks" })
iota.textobject.define("iW", function(buf, head)
  local from, to = inner_word(buf, head, "WORD")
  return { from = from, to = to }
end, { desc = "Inner WORD" })
iota.textobject.define("aW", function(buf, head) return around_word(buf, head, "WORD") end,
  { desc = "A WORD, with its trailing blanks" })

-- Function text objects: `af` is the whole enclosing function, `if`
-- its body's contents. Outside any function (or with no tree) the object is
-- the empty region at the caret, so the operator applies to nothing.
local function fn_object(inner)
  return function(buf, head)
    return iota.syntax.object_region(buf, head, "function", inner)
      or { from = head, to = head }
  end
end
iota.textobject.define("af", fn_object(false), { desc = "A function (the whole definition)" })
iota.textobject.define("if", fn_object(true), { desc = "Inner function (its body)" })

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
-- run of empty lines, or the preceding run when none follows (buffer end);
-- on a blank run, `ap` adds the paragraph that follows it (vim). The rope's
-- empty line after a trailing newline is never part of a run.
iota.textobject.define("ip", function(buf, head)
  local line = math.min(buf:byte_to_line(head), iota.vim.last_line(buf))
  local from, to = paragraph_run(buf, line, line_empty(buf, line))
  return iota.op.region_lines(buf, from, to)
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
  return iota.op.region_lines(buf, from, to)
end, { desc = "A paragraph, with the blank lines after it" })

-- ── Bracket and quote text objects ──────────────────────────────────────────
-- Pair keys map to their two delimiter characters, plus vim's `b`/`B` aliases.
local PAIR_KEYS = {
  ["("] = { "(", ")" }, [")"] = { "(", ")" }, b = { "(", ")" },
  ["["] = { "[", "]" }, ["]"] = { "[", "]" },
  ["{"] = { "{", "}" }, ["}"] = { "{", "}" }, B = { "{", "}" },
  ["<"] = { "<", ">" }, [">"] = { "<", ">" },
}
local QUOTE_KEYS = { ['"'] = '"', ["'"] = "'", ["`"] = "`" }

-- The innermost `open`/`close` pair enclosing `pos`, `level` levels out
-- (`2i(`): the caret on an opener or closer counts as inside that pair. With
-- no such level, nil (the operator applies to nothing, the `if`/`af` rule).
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
  local text, set = buf:slice(start, stop), "[\\" .. quote .. "]"
  local spans, open = {}, nil
  local i = find_delimiter(buf, start, text, set, 1)
  while i do
    local pos, nxt = start + i - 1, i + 1
    if text:sub(i, i) == quote then
      if open then spans[#spans + 1] = { open, pos }; open = nil
      else open = pos end
    else
      -- Past the backslash's own cluster and the one it escapes, a byte each
      -- unless something outside ASCII extends them.
      local escaped, following = text:byte(i + 1, i + 2)
      if escaped and escaped < 0x80 and (following or 0) < 0x80 then
        nxt = i + 2
      else
        local after = buf:next_boundary(pos) or stop
        nxt = (buf:next_boundary(after) or stop) - start + 1
      end
    end
    i = find_delimiter(buf, start, text, set, nxt)
  end
  return spans
end

-- vim's quote rule: current line only. A caret inside a span (counting quotes
-- from the line start) gets that span; else the first span after the caret;
-- else nil.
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

-- ── Registers: the vim register model (docs/keybinding_packages.org) ──────────
-- The store (`iota.register`) is neutral core; everything here is vim policy:
-- the special registers (black hole `"_`, numbered `"0`/`"1`-`"9`, small-delete
-- `"-`, uppercase append `"A`-`"Z`) and the unnamed-register mirroring rule.

-- Block-shaped registers (docs/keybinding_packages.org): a block yank/cut
-- stores one slot per row through the neutral store like any multi-cursor
-- grab; its *shape* is recorded in a package-private sidecar so paste can
-- rebuild the rectangle. The sidecar is updated on every write, so a later
-- non-block grab clears the flag.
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
-- uppercase append (`"A` appends to `"a`). The block-shape sidecar is written
-- with it.
local function write_register(name, slots, linewise, blockwise)
  if name == "_" then return end
  -- System clipboard: "+/"* are written over the wire, not to the neutral
  -- store. Slots join with "\n"; a linewise grab has the trailing "\n"
  -- sentinel so a later read recovers its shape (paste's read heuristic).
  -- Fire-and-forget (no yield); the unnamed-register mirror in store_cut/
  -- store_yank is still stored locally, so `"+yy` then plain `p` works.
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

-- Shift the delete ring `"9`←`"8`←…←`"1` (oldest drops) and put the new cut in
-- `"1`. Iterating from high to low reads each source before it is overwritten.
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
-- yank (fills `"0`). A linewise grab is held as bare line content, and every
-- line break as "\n" whatever the buffer uses, so paste can write them in the
-- target's own way. A cut that takes nothing leaves the registers as they
-- were.
local function collect_register(ctx, regions, is_cut)
  local buf = ctx.buffer
  local linewise = regions[1] and regions[1].linewise or false
  local blockwise = regions[1] and regions[1].blockwise or nil
  local slots, multiline, taken, seen = {}, blockwise ~= nil, false, {}
  for _, r in ipairs(regions) do
    local from, to = r.from, r.to
    if r.linewise then
      local from_line, to_line = iota.op.lines_of(buf, r)
      if from_line then
        from = buf:line_to_byte(from_line)
        to = buf:line_to_byte(to_line) + buf:line_content_len(to_line)
      end
    end
    -- Cursors sharing one region took it once, so it gets one slot.
    local span = from .. ":" .. to
    if blockwise or not seen[span] then
      seen[span] = true
      local s = buf:slice(from, to):gsub("\r\n?", "\n")
      if s:find("\n") then multiline = true end
      if r.to > r.from then taken = true end
      slots[#slots + 1] = s
    end
  end
  if is_cut then
    if taken then store_cut(ctx.register, slots, linewise, blockwise, multiline) end
  else
    store_yank(ctx.register, slots, linewise, blockwise)
  end
end

-- What `delete` removes. Deleting the buffer's last line also deletes the
-- newline before it; when other cursors delete the lines above, the newline
-- taken is the one before *theirs*.
local function delete_edits(region, ctx, regions)
  local buf = ctx.buffer
  local from = region.from
  if region.from_line and region.to == buf:len_bytes() then
    local first = region.from_line
    for i = #regions, 1, -1 do
      local r = regions[i]
      if r.from_line and r.from_line < first and r.to_line >= first - 1 then first = r.from_line end
    end
    from = iota.op.region_lines(buf, first, region.to_line).from
    region.unterminated = from < buf:line_to_byte(first)
  end
  if from >= region.to then return {} end
  return { { op = "delete", start = from, ["end"] = region.to } }
end

-- What `change` removes. For whole lines it removes only their text, so one
-- empty line is left to type on.
local function change_edits(region, ctx, regions)
  if not region.linewise then return delete_edits(region, ctx, regions) end
  local buf = ctx.buffer
  local from_line, to_line = iota.op.lines_of(buf, region)
  if not from_line then return {} end
  local from = buf:line_to_byte(from_line)
  local to = buf:line_to_byte(to_line) + buf:line_content_len(to_line)
  if from >= to then return {} end
  return { { op = "delete", start = from, ["end"] = to } }
end

-- The region behind cursor `i` once the edit has landed. Carets that met have
-- merged into one cursor by then, so the region list no longer lines up with
-- the cursor list. The regions of one operator mostly share a shape, so the
-- first one is then used for every cursor.
local function region_after(ctx, regions, i)
  return #ctx.view:cursors() == #regions and regions[i] or regions[1]
end

-- `dd` and every other linewise delete rests on the first non-blank of the
-- line that took the deleted ones' place, or of the last line when they were
-- at the end. When the deleted lines had no final newline, the line that is
-- now last has none either, so an empty line there counts as a line and not
-- as the end of the text.
local function rest_after_delete(ctx, regions)
  local buf, targets = ctx.buffer, {}
  for i, cur in ipairs(ctx.view:cursors()) do
    targets[i] = cur.head
    local region = region_after(ctx, regions, i)
    if region.linewise then
      local last = region.unterminated and buf:len_lines() - 1 or iota.vim.last_line(buf)
      local line = math.min(buf:byte_to_line(cur.head), last)
      targets[i] = iota.text.first_non_blank(buf, line)
    end
  end
  return targets
end

-- A yank rests at the start of what it took. For whole lines reached by a
-- motion, that is the upper end of the motion, including its column (`yj` and
-- `yy` do not move the caret). The region records that position as `caret`.
local function rest_after_yank(ctx, regions)
  local targets = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    targets[i] = region_after(ctx, regions, i).caret or cur.head
  end
  return targets
end

-- ── Operators ───────────────────────────────────────────────────────────────
-- delete/change fill the register as cuts (vim's "delete is cut"); yank fills it
-- as a yank. Each `collect` hook closes over which kind it is, so the register
-- policy above can tell a cut from a yank without the operator name.
local function cut_collect(ctx, regions) collect_register(ctx, regions, true) end
local function yank_collect(ctx, regions) collect_register(ctx, regions, false) end

iota.operator.define("delete", { after = "normal", collect = cut_collect, apply = delete_edits,
  rest = rest_after_delete, desc = "Delete into the register" })
iota.operator.define("change", { after = "insert", collect = cut_collect, apply = change_edits,
  desc = "Delete into the register and enter insert" })
iota.operator.define("yank",   { after = "normal", collect = yank_collect, apply = function() return {} end,
  rest = rest_after_yank, desc = "Copy into the register" })

-- `>`/`<`/`=`/`g~`/`gu`/`gU` (docs/keybinding_packages.org): indent, reindent,
-- and case operators. None of them touches a register, because `iota.op.run`
-- only calls `op.collect` when one is set, and these define none.

-- The indent/reindent operators work on `iota.op.lines_of` a region: they take
-- whole lines however the region was built, by a charwise motion or a linewise
-- object alike, and an empty region (a motion that did not move, or an empty
-- text object) changes nothing.

-- `>`/`<`: shift each covered line by one `iota.syntax.indent_unit(buf)`.
-- `>` inserts it. `<` removes up to that many leading blank bytes (clipped to
-- what the line has, vim's shiftwidth-removal rule). `>` leaves an empty line
-- alone, so it gains no trailing whitespace.
local function indent_apply(dir)
  return function(region, ctx)
    local buf = ctx.buffer
    local from_line, to_line = iota.op.lines_of(buf, region)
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
-- `iota.syntax.reindent_line` uses, but returned as edit intents, where the
-- helper mutates the buffer directly. `op.apply` must stay pure so that
-- multi-cursor gather-then-apply sees a consistent pre-edit snapshot for every
-- cursor. With no language attached (or no indent level for a line),
-- `indent_at` returns nil and that line contributes no edits, so `=` leaves
-- the text unchanged.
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
  local from_line, to_line = iota.op.lines_of(buf, region)
  if not from_line then return {} end
  local edits = {}
  for line = from_line, to_line do
    for _, e in ipairs(reindent_edits(buf, line)) do edits[#edits + 1] = e end
  end
  return edits
end

-- `g~`/`gu`/`gU`: case over the exact region (charwise, unlike indent). The
-- doubled forms (`guu`/`gUU`/`g~~`) go linewise the same way `dd`/`cc`/`yy`
-- do, through `rec_linewise`. ASCII-only: non-ASCII bytes pass through
-- `string.upper`/`lower` unchanged.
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
-- first non-blank; the case operators at the region start. For a linewise
-- region that is the first covered line's start (`guu` goes to column 0),
-- which differs from `region.from` when that line is the buffer's last.
local function rest_first_non_blank(ctx, regions)
  local buf = ctx.buffer
  local targets = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local from_line = iota.op.lines_of(buf, regions[i])
    targets[i] = from_line and iota.text.first_non_blank(buf, from_line) or cur.head
  end
  return targets
end
local function rest_region_start(ctx, regions)
  local buf = ctx.buffer
  local targets = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local region = regions[i]
    local from_line = iota.op.lines_of(buf, region)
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

-- The byte offset of (line, col), clamped to the row and snapped to a grapheme
-- cluster boundary.
local function row_pos(buf, line, col)
  local start = buf:line_to_byte(line)
  return buf:snap_to_boundary(start + math.min(col, buf:line_content_len(line)))
end

-- ── Page motions ─────────────────────────────────────────────────────────
-- `C-f`/`C-b`/`C-d`/`C-u` scroll by the view's height, which the motion
-- signature (`buf, head, count`) does not include. They therefore close over
-- `ctx.view` at bind time (as the find-char motions do) to read
-- `view:viewport().height`. They are ordinary motion closures, so they compose
-- with operators and visual selections through the neutral machinery above,
-- with no find-specific (or page-specific) code. The byte column is clamped as
-- in the Rust vertical motions (`view.rs`'s `vertical`), reusing `row_pos`.

-- Step `lines` rows up/down from `head`, holding the byte column steady;
-- clamps to the first/last line rather than erroring off either end.
local function vertical_n(buf, head, lines, down)
  local line, col = buf:byte_to_line_col(head)
  -- A caret on the empty line after a final newline (typed there, not reached
  -- by a motion) is already below the last line, and stays.
  local last = math.max(line, iota.vim.last_line(buf))
  local target = down and math.min(line + lines, last) or math.max(line - lines, 0)
  if target == line then return head end
  return row_pos(buf, target, col)
end

-- `j`/`k`: linewise as operator motions (`dj`, `dk`, `yj`), over `vertical_n`.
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
  if pos == head then return head, false, "linewise" end
  return iota.text.first_non_blank(buf, buf:byte_to_line(pos)), false, "linewise"
end, { desc = "Down a line, onto its first non-blank (linewise)" })
iota.motion.define("-", function(buf, head, count)
  local pos = vertical_n(buf, head, count, false)
  if pos == head then return head, false, "linewise" end
  return iota.text.first_non_blank(buf, buf:byte_to_line(pos)), false, "linewise"
end, { desc = "Up a line, onto its first non-blank (linewise)" })

-- The motion for a view whose lines wrap, where a page is not a number of
-- them, or nil: a whole page, or `lines` of it. `head` is `opts.head` there.
local function wrapped_page(ctx, down, head, lines)
  return iota.op.page_motion(ctx, down, { lines = lines, last = iota.vim.last_line, on_char = true, head = head })
end

-- A page-motion closure for `C-f`/`C-b`: a full page scaled by `count` (vim:
-- count = number of pages, e.g. `3 C-f`).
local function page_motion(ctx, down, head)
  local view = ctx.view
  return wrapped_page(ctx, down, head) or function(buf, head, count)
    return vertical_n(buf, head, view:viewport().height * count, down), false
  end
end

-- `H`/`M`/`L`: viewport top/middle/bottom line, first non-blank. They close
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
-- no count, it uses the persisted size, or half the viewport height if none
-- has been set.
-- A count reaching a *motion* has already lost the "absent vs 1" distinction
-- (`ctx.count or 1` upstream), so this reads the raw `ctx.count` itself at
-- bind time, like `G_motion` does for the same reason.
local scroll_size = {}  -- view id -> lines
iota.hook.add("view-closed", function(ev)
  if ev and ev.view then scroll_size[ev.view:id()] = nil end
end, { id = "vim.scroll-size.view-closed" })

local function half_page(ctx, down, head)
  local vid = ctx.view:id()
  if ctx.count then scroll_size[vid] = ctx.count end
  local lines = scroll_size[vid] or math.max(ctx.view:viewport().height // 2, 1)
  return wrapped_page(ctx, down, head, lines)
    or function(buf, head, _count) return vertical_n(buf, head, lines, down), false end
end

-- The line break `line` ends in, or the one before it when it is the last.
-- Text added there should use it for its line breaks.
function iota.vim.line_ending(buf, line)
  for l = line, math.max(line - 1, 0), -1 do
    if l + 1 < buf:len_lines() then
      return buf:slice(buf:line_to_byte(l) + buf:line_content_len(l), buf:line_to_byte(l + 1))
    end
  end
  return "\n"
end

-- Where `p` (`after`) or `P` puts characters: past the one under the caret,
-- but never past the newline. On an empty line that is at the caret.
local function paste_point(buf, head, after)
  local _, stop = line_bounds(buf, head)
  if after and head < stop then return buf:next_boundary(head) or stop end
  return head
end

-- Paste a block-shaped register (docs/keybinding_packages.org): slot j goes to
-- (caret line + j - 1, the paste point's byte column clamped to that row), so
-- each caret produces the whole rectangle. Rows past end-of-buffer are
-- appended as one newline-joined edit; short rows are not space-padded. All
-- offsets are computed against the pre-edit snapshot; the engine's batch
-- application orders them.
local function block_paste(ctx, slots, after)
  local buf = ctx.buffer
  local edits, carets = {}, {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local at = paste_point(buf, cur.head, after)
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

-- The byte length of the leading run of spaces/tabs in `s`. The paste caret's
-- "first non-blank" target is `at` plus this many bytes into the first pasted
-- line, wherever `at` itself falls.
local function leading_blank_bytes(s)
  local n = 0
  while n < #s and blank(s:sub(n + 1, n + 1)) do n = n + 1 end
  return n
end

-- Paste the selected register (default `"`) at each cursor. Slot i goes to
-- cursor i when counts match, else the slots are joined. Line-wise
-- pastes open lines below (`p`) or above (`P`); char-wise inserts after (`p`)
-- or at (`P`) the caret. A block-shaped register rebuilds its rectangle
-- instead. Vim rests the caret on the first non-blank of the first pasted line
-- (linewise) or the pasted text's last character (charwise; its first when the
-- text spans lines). `carets` are pre-edit insert points, so the final target
-- is set in a second, edit-less `apply_operator` once the insert has landed.
function iota.op.paste(ctx, after)
  local name = ctx.register or '"'
  local slots, linewise, blockwise
  if name == "%" then
    -- Read-only filename register: computed on demand, never stored.
    local path = ctx.buffer:file_path()
    slots, linewise = path and { path } or {}, false
  elseif name == "+" or name == "*" then
    -- System clipboard: the read yields, so the command demotes and
    -- resumes with the clipboard text — or `nil` if the client has no clipboard
    -- or declined, in which case the operator aborts with a message and no edit.
    local text = iota.clipboard.read(name)
    if text == nil then
      iota.message("clipboard unavailable")
      return
    end
    -- A trailing "\n" means linewise, matching vim's own clipboard heuristic.
    -- Strip the sentinel because the linewise paste below adds it back. The
    -- clipboard is one slot, so every cursor pastes the same text (the
    -- one-slot rule).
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
  -- a charwise one on the pasted text's last character, or its first when it
  -- spans lines).
  local edits, carets, lengths, rests = {}, {}, {}, {}
  for i, cur in ipairs(cursors) do
    local text = slots[i]
    if text == nil or #slots ~= #cursors then
      text = table.concat(slots, linewise and "\n" or "")
    end
    local buf = ctx.buffer
    local line = buf:byte_to_line(cur.head)
    local eol = iota.vim.line_ending(buf, line)
    local multiline = text:find("\n", 1, true) ~= nil
    text = text:gsub("\r?\n", eol)
    if linewise then
      local at, insert, lead
      if not after then
        at, insert, lead = buf:line_to_byte(line), text .. eol, 0
      elseif line + 1 < buf:len_lines() then
        at, insert, lead = buf:line_to_byte(line + 1), text .. eol, 0
      else
        -- Last line: append below it. The caret is a *pre-edit* coordinate
        -- (`apply_operator` positions carets before applying edits), so it must
        -- be `at` (end of buffer), not past the line break the paste itself
        -- adds. An empty last line has no text that lacked a final newline,
        -- so what is pasted below it gets one.
        at, insert, lead = buf:len_bytes(), eol .. text, #eol
        if buf:line_content_len(line) == 0 then insert = insert .. eol end
      end
      edits[#edits + 1] = { op = "insert", at = at, text = insert }
      carets[i], lengths[i], rests[i] = at, #insert, lead + leading_blank_bytes(text)
    else
      -- Nothing to paste leaves the caret where it is.
      local at = paste_point(buf, cur.head, after and #text > 0)
      edits[#edits + 1] = { op = "insert", at = at, text = text }
      carets[i], lengths[i], rests[i] = at, #text, multiline and 0 or #text
    end
  end
  ctx.view:apply_operator(edits, carets)
  -- Mark bias moved each caret past its own inserted run, so `head` minus
  -- that run's length is where the run starts in post-edit coordinates. That
  -- includes the shift from every earlier cursor's insert, which pre-edit
  -- arithmetic would miss. A charwise rest steps back onto the last pasted
  -- character, which is valid only once the insert has landed.
  local targets = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local base = cur.head - lengths[i]
    local t = base + rests[i]
    if not linewise and t > base then t = ctx.buffer:prev_boundary(t) or t end
    targets[i] = t
  end
  ctx.view:apply_operator({}, targets)
end

-- ── Replace mode type-over (vim's `R`, docs/keybinding_packages.org) ────────
-- Shared by the `replace` state (defined with the other states, below) and
-- its `.`-repeat replay: each character overwrites the one under the caret,
-- extending past the line's end instead of consuming the next line's
-- newline; a "\n" opens a line without consuming anything (vim's `<cr>`
-- rule). Each cursor gets one delete+insert pair per character, at the same
-- position, as docs/search.org's own replace does. The engine's overlap rule
-- keeps such pairs intact (equal spans never drop), so every cursor advances
-- together for a multi-cursor paste or IME commit.
local function replace_step(ctx, ch)
  local buf = ctx.buffer
  local edits, carets = {}, {}
  -- A typed extender (a combining mark, a joiner) joins the character before
  -- the caret instead of overwriting the one under it (vim's rule for
  -- composing characters in Replace mode). So a mark typed after its base and
  -- a pasted base+mark leave the same text, and `.` replays a record built
  -- from keystrokes the way they were typed (docs/text-units.org).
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
-- `e` + combining acute overwrites one character, not two.
local function type_over(ctx, text)
  for _, ch in ipairs(iota.text.graphemes(text)) do
    if ch == "\n" then ctx.view:insert("\n", { coalesce = true }) else replace_step(ctx, ch) end
  end
end

-- ── `.`-repeat (docs/keybinding_packages.org) ───────────────────────────────
-- Pure-Lua, package-private. The per-view records are upvalues that persist
-- across keystrokes (this chunk loads once; the bindings below close over them).
-- A change stores a replay(ctx) closure rebuilt at the current cursor set; `.`
-- re-runs it. Yank is not a change. Insert sessions **accumulate** the text as it
-- is inserted (not a buffer slice), so caret motion or a sibling cursor's edit
-- during the session can never capture pre-existing buffer bytes.

local last = {}        -- view id -> { replay = fn }
-- view id -> { prefix = fn|nil, text = "", deletes = { … }, dirty = bool, mode }
local insert_rec = {}
local replaying = {}   -- view id -> bool

-- ── Keyboard macros (docs/keybinding_packages.org) ───────────────────────────
-- `q{reg}` records every key until the next `q` into a register, `@{reg}`
-- replays it as ordinary input (`iota.keymap.inject`), `@@` repeats the last
-- register replayed, a count replays that many times, and `qA` appends like
-- `"Ayy`. The register holds the tokens space-joined (`"ap` shows a macro, and
-- an edited register can be replayed), so the space key itself is spelled
-- `<space>` in it and parsed back. vim keeps one `@@` register, not one per
-- view; the recording target is per client because the recording is.
local macro = {
  recording = {}, -- client id -> the register being recorded into
  last = nil,     -- the register `@@` repeats
}

function macro.join(tokens)
  local out = {}
  for i, token in ipairs(tokens) do out[i] = token == " " and "<space>" or token end
  return table.concat(out, " ")
end

function macro.split(text)
  local tokens = {}
  for word in text:gmatch("%S+") do tokens[#tokens + 1] = word == "<space>" and " " or word end
  return tokens
end

function macro.start(ctx, reg)
  if not reg or not reg:match("^[%w]$") then
    iota.message("Invalid register for a macro: " .. tostring(reg))
    return
  end
  macro.recording[ctx.client] = reg
  iota.keymap.record(ctx, true)
  iota.status("recording @" .. reg)
end

function macro.stop(ctx)
  local reg = macro.recording[ctx.client]
  macro.recording[ctx.client] = nil
  local text = macro.join(iota.keymap.record(ctx, false) or {})
  if is_upper(reg) then
    reg = reg:lower()
    local old = iota.register.get(reg)
    local head = old and old[1] or ""
    if #head > 0 then text = #text > 0 and (head .. " " .. text) or head end
  end
  iota.register.set(reg, { text }, false)
  iota.status("")
end

function macro.run(ctx, reg, count)
  if reg == "@" then reg = macro.last end
  if not reg then
    iota.message("No previously used register")
    return
  end
  local slots = iota.register.get(reg:lower())
  local tokens = macro.split(slots and slots[1] or "")
  if #tokens == 0 then
    iota.message("Register " .. reg .. " is empty")
    return
  end
  macro.last = reg
  for _ = 1, count do
    local ok, err = iota.keymap.inject(ctx.view, tokens)
    if not ok then
      iota.message("Macro replay stopped: " .. tostring(err))
      break
    end
  end
end

-- Operators `.` replays: every edit-producing operator, indent/case/reindent
-- as well as delete/change. Yank never becomes the record.
local CHANGE_OP = {
  delete = true, change = true,
  ["indent-right"] = true, ["indent-left"] = true, reindent = true,
  ["case-toggle"] = true, ["case-lower"] = true, ["case-upper"] = true,
}

local function set_last(ctx, replay)
  local vid = ctx.view:id()
  if not replaying[vid] then last[vid] = { replay = replay }; insert_rec[vid] = nil end
end

-- How an extension records its own change: the next `.` replays
-- `replay(ctx)`, rebuilt against the cursors at that time, the way the
-- package's operators record themselves. A no-op during a replay, so a change
-- that records itself unconditionally does not overwrite the record it is
-- replaying.
function iota.vim.repeatable(ctx, replay)
  set_last(ctx, replay)
end

-- Open an insert-session record: `prefix` is the change that led into insert
-- (nil for a plain `i`); the text is accumulated by the insert hooks below.
-- `mode = "replace"` marks an `R` session, so its replay types over instead
-- of inserting (`finish_insert`).
local function begin_insert(ctx, prefix, mode)
  local vid = ctx.view:id()
  if not replaying[vid] then
    insert_rec[vid] = { prefix = prefix, text = "", deletes = {}, dirty = false, mode = mode }
  end
end

-- Insert-session hooks (driven by the augmented insert state below).
local function rec_type(ctx, s)
  local r = insert_rec[ctx.view:id()]
  if r and not replaying[ctx.view:id()] and s and #s > 0 then r.text = r.text .. s end
end

-- Drop the last `n` bytes of the record's text. A forward delete made after
-- them keeps its place at the new end.
local function rec_cut(r, n)
  r.text = r.text:sub(1, #r.text - n)
  for i, at in ipairs(r.deletes) do r.deletes[i] = math.min(at, #r.text) end
end

-- The record drops exactly as many bytes as the buffer's <bs> removed (the
-- distance the primary caret moved back), not a re-segmentation of the record
-- on its own: the record's last cluster can differ from the buffer's when
-- typed text joined what was already there (a flag's second indicator), and
-- `.` must replay what was left (docs/text-units.org). If the caret moved
-- back past the record's start, some of the deleted text was never in the
-- record.
local function primary_head(view)
  for _, cur in ipairs(view:cursors()) do
    if cur.primary then return cur.head end
  end
  return 0
end

local function rec_backspace(ctx, removed)
  local r = insert_rec[ctx.view:id()]
  if not r or replaying[ctx.view:id()] then return end
  if removed <= #r.text then rec_cut(r, removed) else r.dirty = true end
end

-- Caret motion mid-insert can't be replayed as a typed run; mark the session
-- non-repeatable rather than capture stale text.
local function rec_dirty(ctx)
  local r = insert_rec[ctx.view:id()]
  if r then r.dirty = true end
end

-- What a key does beneath the state's own map: a context with no state limits
-- the walk to the buffer's modes (when a buffer is given) and base.
local function beneath(key, view, buffer)
  return iota.keymap.walk({ view = view, buffer = buffer }, { key }).run
end

-- Bind the keys insert and replace share. `<del>` deletes forward and records
-- how much had been typed by then, so that a replay deletes at the same point.
-- A caret motion starts a new undo point (vim ins-special-special): the forced
-- boundary splits the session's held group at the motion.
local function bind_typing_keys(keymaps)
  keymaps["<del>"] = { run = function(ctx)
    local length = ctx.buffer:len_bytes()
    beneath("<del>", ctx.view)(ctx)
    local r = insert_rec[ctx.view:id()]
    if r and not replaying[ctx.view:id()] and ctx.buffer:len_bytes() < length then
      r.deletes[#r.deletes + 1] = #r.text
    end
  end, desc = iota.keymap.base["<del>"].desc }
  for _, key in ipairs({ "<left>", "<right>", "<up>", "<down>", "<home>", "<end>" }) do
    local base = iota.keymap.base[key]
    keymaps[key] = { run = function(ctx)
      base.run(ctx)
      ctx.view:undo_boundary()
      rec_dirty(ctx)
    end, desc = base.desc }
  end
end

-- A completion accept replaces the typed prefix with the candidate without
-- passing through the insert hooks (docs/keybinding_packages.org):
-- rewrite the record to match (drop the replaced text, append the inserted
-- one) when the record ends in exactly what was replaced. Otherwise the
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
    rec_cut(r, #replaced)
    r.text = r.text .. ev.text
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
-- `gi`'s mark is where the primary caret stopped, *before* the step, so
-- typing resumes right after what was just typed, not one character short. A
-- `.` replay of an insert ends the same way.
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
  -- The read-only `".` register holds the last inserted text, even if
  -- caret motion made the session non-repeatable for `.`.
  if #r.text > 0 then iota.register.set(".", { r.text }, false) end
  local text = (not r.dirty) and r.text or ""
  local deletes = (not r.dirty) and r.deletes or {}
  local prefix = r.prefix
  local mode = r.mode
  if not prefix and #text == 0 and #deletes == 0 then return end
  last[vid] = { replay = function(c)
    c.view:begin_undo_group()
    if prefix and prefix(c) == false then
      c.view:end_undo_group()
      return
    end
    local function type_run(run)
      if #run == 0 then return end
      if mode == "replace" then type_over(c, run) else c.view:insert(run) end
    end
    local typed = 0
    for _, at in ipairs(deletes) do
      type_run(text:sub(typed + 1, at))
      beneath("<del>", c.view)(c)
      typed = at
    end
    type_run(text:sub(typed + 1))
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
  -- A replay that raised mid-group must not leave the hold open (no-op if the
  -- replay closed it or never opened one).
  ctx.view:end_undo_group()
  if not ok then error(err) end
end

-- A region builder here returns nil when its motion fails (`dfz` with no `z`,
-- `dj` on the last line), which is not the same as covering nothing. The
-- primary cursor decides for the operator: if its motion fails, the operator
-- is dropped, and a `c` does not reach insert. Any other cursor whose motion
-- fails is skipped.
local function primary_applies(ctx, region_fn)
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then return region_fn(ctx.buffer, cur) ~= nil end
  end
  return false
end
local function or_nothing(region_fn)
  return function(buf, cur)
    return region_fn(buf, cur) or { from = cur.head, to = cur.head, caret = cur.head }
  end
end

-- Record a change for `.` after its edit ran: a delete-class op finalizes now; a
-- change (after = insert) defers, finalizing the inserted text on <esc>. Yank
-- and other non-change ops record nothing. The register selection is part of
-- the record; a prefix on `.` itself overrides it (vim's `["x].`). The replay
-- returns false when the motion fails where it is replayed, so the text typed
-- after a change is not typed there either.
local function record_change(ctx, op_name, region_fn)
  if not (op_name and CHANGE_OP[op_name]) then return end
  local op = iota.operator.__defs[op_name]
  local reg = ctx.register
  local replay = function(c)
    if not primary_applies(c, region_fn) then return false end
    if c.register == nil then c.register = reg end
    iota.op.run(c, op, or_nothing(region_fn))
  end
  if op.after == "insert" then begin_insert(ctx, replay) else set_last(ctx, replay) end
end

-- A change operator (after = insert) combines its delete with the insert
-- session that follows into one undo node (vim: `cw` + typed text undoes
-- together).
-- Called before the operator applies; the group ends on <esc>.
local function begin_change_group(ctx, op_name)
  local op = op_name and iota.operator.__defs[op_name]
  if op and op.after == "insert" then ctx.view:begin_undo_group() end
end

-- The region an operator takes with `motion`: the neutral builder's, plus
-- vim's rules for a characterwise motion that crosses lines
-- (`:help exclusive-linewise`). An exclusive one that ends at column 0 stops
-- at the end of the line before, and takes whole lines if it also began at or
-- before its line's first non-blank (`d}` from a line's start). A delete that
-- began there and leaves only blanks after its end is linewise too. Nil when
-- the motion fails.
local MUST_MOVE = { b = true, B = true, ["%"] = true }
local LINE_STEP = { j = true, k = true, ["+"] = true, ["-"] = true }
local function motion_region(buf, cur, motion, count, op_name)
  local head = cur.head
  local fn = OPERATOR_WORDS[motion] or type(motion) == "function" and motion or iota.motion.__defs[motion]
  local to, inclusive, shape = fn(buf, head, count)
  -- A find-char closure's third value is whether it found its character.
  if shape == false or (MUST_MOVE[motion] and to == head) then return nil end
  local lo, hi = math.min(head, to), math.max(head, to)
  local first, last = buf:byte_to_line(lo), buf:byte_to_line(hi)
  local function lines(from_line, to_line)
    local region = iota.op.region_lines(buf, from_line, to_line)
    region.caret = lo
    return region
  end
  if shape == "linewise" then
    if LINE_STEP[motion] and first == last then return nil end
    return lines(first, last)
  end
  if inclusive then
    -- With no word left on it, `e` rests on an empty last line, whose newline
    -- is the buffer's final one and not a character to include.
    local _, stop = line_bounds(buf, buf:line_to_byte(iota.vim.last_line(buf)))
    if hi ~= stop then hi = buf:next_boundary(hi) or hi end
  elseif last > first and hi == buf:line_to_byte(last) then
    last = last - 1
    if lo <= iota.text.first_non_blank(buf, first) then return lines(first, last) end
    hi = buf:line_to_byte(last) + buf:line_content_len(last)
  end
  if op_name == "delete" and last > first and lo <= iota.text.first_non_blank(buf, first) then
    local rest = buf:slice(hi, math.max(hi, buf:line_to_byte(last) + buf:line_content_len(last)))
    if not rest:find("[^ \t]") then return lines(first, last) end
  end
  return { from = lo, to = hi }
end

-- `dd`, `cc`, `yy` over `count` lines, clipped to the ones there are; on the
-- last line a count that asks for more fails, as `dj` does there.
local function lines_region(buf, cur, count)
  local line = buf:byte_to_line(cur.head)
  if count > 1 and line >= iota.vim.last_line(buf) then return nil end
  local region = iota.op.region_linewise(buf, cur, count)
  region.caret = cur.head
  return region
end

-- Operator-pending completions that also record. `region_fn(buf, cur, count,
-- op_name)` is captured with the composed count, so replay reconstructs the
-- region at the current cursor.
local function rec_operator(ctx, region_fn)
  local p = iota.op.pending(ctx)
  if not p then return iota.op.cancel(ctx) end
  local count = (p.count or 1) * (ctx.count or 1)
  local function region(buf, cur) return region_fn(buf, cur, count, p.name) end
  if not primary_applies(ctx, region) then return iota.op.cancel(ctx) end
  begin_change_group(ctx, p.name)
  iota.op.complete(ctx, or_nothing(region))
  record_change(ctx, p.name, region)
end

local function rec_motion(ctx, motion)
  rec_operator(ctx, function(buf, cur, count, op_name) return motion_region(buf, cur, motion, count, op_name) end)
end

-- `<space>` and `<bs>` as operator motions. A `d<bs>` or `c<bs>` that comes to
-- rest on the newline of a line with text takes that newline, exempt from the
-- rule that stops an exclusive motion at the line before (vim's own exception).
local function rec_wrap(ctx, dir)
  rec_operator(ctx, function(buf, cur, count, op_name)
    if dir < 0 and (op_name == "delete" or op_name == "change") then
      local region = iota.op.region_motion(buf, cur, wrap_motion(-1, false), count)
      if not line_empty(buf, buf:byte_to_line(region.from)) then return region end
    end
    return motion_region(buf, cur, wrap_motion(dir, dir < 0), count, op_name)
  end)
end

local function rec_textobject(ctx, name)
  rec_operator(ctx, function(buf, cur) return iota.op.region_textobject(buf, cur, name) end)
end

-- Bracket pairs do not go through the named registry (`rec_textobject`),
-- because `2i(` needs a count and a text object's signature, `(buf, head)`,
-- has none, unlike a motion's.
local function rec_pair(ctx, open, close, inner)
  rec_operator(ctx, function(buf, cur, count) return pair_region(buf, cur.head, open, close, inner, count) end)
end

-- The doubled operator key: `dd`, `cc`, `>>`, and the last key again for the
-- `g` operators (`guu`). After another operator the key means nothing (`dc`,
-- `yd`), and cancels.
local DOUBLED = {
  d = "delete", c = "change", y = "yank", [">"] = "indent-right", ["<"] = "indent-left",
  ["="] = "reindent", u = "case-lower", U = "case-upper", ["~"] = "case-toggle",
}
local function rec_linewise(ctx, key)
  local p = iota.op.pending(ctx)
  if not p or p.name ~= DOUBLED[key] then return iota.op.cancel(ctx) end
  rec_operator(ctx, lines_region)
end

-- `D`/`C`: vim's `d$`/`c$` as one key. The region, register routing and
-- `.` record are the two-key form's, but the operator applies directly
-- rather than through operator-pending, so the router never sees a transient
-- state. A count applies to the `$` motion, as in `d3$`.
local function rec_to_line_end(ctx, op_name)
  local count = ctx.count or 1
  local op = iota.operator.__defs[op_name]
  local function region(buf, cur) return motion_region(buf, cur, "$", count, op_name) end
  begin_change_group(ctx, op_name)
  iota.op.run(ctx, op, region)
  record_change(ctx, op_name, region)
end

-- Single-shot changes (record their own effect). `x` deletes `count`
-- characters from the caret, never past the line's end, as one batch. It also
-- fills the register as a small delete (vim: `xp` transposes); on an empty
-- line it deletes nothing and leaves the register alone. A cursor's run stops
-- at the next cursor, whose own run goes on from there. A register prefix on
-- `x` (or `.`) selects the register written.
local function rec_x(ctx)
  local count = ctx.count or 1
  local reg = ctx.register
  local function run(c)
    local buf = c.buffer
    local cursors = c.view:cursors()
    local slots, edits, carets = {}, {}, {}
    for i, cur in ipairs(cursors) do
      local _, stop = line_bounds(buf, cur.head)
      local following = cursors[i + 1]
      if following and following.head > cur.head then stop = math.min(stop, following.head) end
      local to = cur.head
      for _ = 1, count do
        if to >= stop then break end
        to = buf:next_boundary(to) or stop
      end
      slots[i], carets[i] = buf:slice(cur.head, to), cur.head
      if to > cur.head then edits[#edits + 1] = { op = "delete", start = cur.head, ["end"] = to } end
    end
    if #edits == 0 then return end
    store_cut(c.register or reg, slots, false, nil, false)
    c.view:apply_operator(edits, carets)
  end
  run(ctx)
  set_last(ctx, run)
end

-- `X`: delete backward, vim's mirror of `x`, with the same count, register and
-- `.` behavior in the other direction. It never passes the line start: at
-- column 0 it is a no-op that leaves the register alone, and a count is
-- clipped to the line.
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
-- the line, like `r`) and move past them. This is vim's single-key case flip,
-- as opposed to `g~`'s motion/text-object operator. Never touches a register.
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

-- `gv` (docs/keybinding_packages.org): the last visual/visual-line region,
-- kept as two per-view marks (so it remaps across edits) plus its shape:
-- linewise, or a block, whose marks sit at the rectangle's corners. Saved
-- whenever a visual session of any shape ends (`<esc>`, toggling out, or
-- completing a verb), but not on a `v`/`V` switch between the two shapes,
-- which continues the same session rather than ending it. The same record
-- is what the ex marks `'<`/`'>` read (`iota.vim.mark_position`).
--
-- The caller supplies `a`/`h` because visual-line's rendered selection
-- endpoints are whole-line span boundaries (a line region's `to` is one line
-- *past* the head line unless it hit the last-line special case) and are not
-- positions on the head line. A vline caller therefore passes a byte inside
-- each tracked line. The charwise caller passes the selection's own
-- anchor/head, which need no such translation.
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

-- The record, when it belongs to `ctx`'s buffer. A view that has since shown
-- another buffer still holds marks that do not apply here.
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

-- Visual is inclusive: the characters under both its ends belong to it. The
-- engine's selections are half-open, so the later end is stored one boundary
-- past its character, and which end that is changes when the caret crosses the
-- anchor. `visual_ends` reads the two characters back from a cursor and
-- `visual_span` stores them; everything that moves or asks about the caret in
-- visual goes through this pair.
local function visual_ends(buf, cur)
  local anchor, head = cur.anchor, cur.head
  if head > anchor then head = buf:prev_boundary(head) or head
  elseif head < anchor then anchor = buf:prev_boundary(anchor) or anchor end
  return anchor, head
end
local function visual_head(buf, cur) return select(2, visual_ends(buf, cur)) end
local function visual_span(buf, anchor, head)
  if head < anchor then return { anchor = buf:next_boundary(anchor) or anchor, head = head } end
  return { anchor = anchor, head = buf:next_boundary(head) or head }
end

-- Rewrite every selection through `fn(buf, cur) -> { anchor, head }`.
local function map_selections(ctx, fn)
  local sels, primary = {}, 1
  for i, cur in ipairs(ctx.view:cursors()) do
    sels[i] = fn(ctx.buffer, cur)
    if cur.primary then primary = i end
  end
  ctx.view:set_selections(sels, primary)
end

local function visual_enter(ctx)
  map_selections(ctx, function(buf, cur) return visual_span(buf, cur.head, cur.head) end)
  ctx.view:set_state("visual")
end

-- A visual motion runs from the character under the caret. `$`, `l` and the
-- vertical motions may rest on a newline and so take it; `}` with no blank
-- line below rests on the last character of the buffer's last line.
local function visual_move(ctx, motion)
  local fn = type(motion) == "function" and motion or iota.motion.__defs[motion]
  map_selections(ctx, function(buf, cur)
    local anchor, head = visual_ends(buf, cur)
    local to = fn(buf, head, ctx.count or 1)
    if motion == "}" then
      local start, stop = line_bounds(buf, to)
      if to == stop and stop > start then to = buf:prev_boundary(stop) or start end
    end
    return visual_span(buf, anchor, to)
  end)
end

-- End the selection with every caret on the character it was on.
local function visual_collapse(ctx)
  map_selections(ctx, function(buf, cur)
    local _, head = visual_ends(buf, cur)
    return { anchor = head, head = head }
  end)
  ctx.view:set_state("normal")
end

-- `<esc>`/`v` in visual: end the charwise selection, recording it.
local function visual_exit(ctx)
  local anchor, head = primary_anchor_head(ctx)
  if anchor then save_last_visual(ctx, false, anchor, head) end
  visual_collapse(ctx)
end

-- The region of a characterwise selection. The buffer's final newline ends its
-- last line rather than separating it from another, so a selection that
-- reaches it (`v$` there) does not take it.
local function visual_region(buf, from, to)
  if to == buf:len_bytes() then
    local _, stop = line_bounds(buf, buf:line_to_byte(iota.vim.last_line(buf)))
    to = math.max(from, math.min(to, stop))
  end
  return { from = from, to = to }
end

-- Visual verbs: apply the operator to the selection and record it for `.` with
-- the primary selection's extent in characters (vim's "same amount of text"
-- from the current cursor, exact for single-line selections and a
-- length-based approximation for multi-line ones). Mirrors rec_motion: the
-- change-group opens before a change-class operator so that visual `c` and its
-- insert session are one undo node; yank records nothing (record_change
-- filters it).
local function rec_visual(ctx, op_name)
  local anchor, head = primary_anchor_head(ctx)
  if anchor then save_last_visual(ctx, false, anchor, head) end
  -- A selection covers at least the place it is on, even with no character.
  local extent, one_line = 0, true
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then
      local pos, to = math.min(cur.anchor, cur.head), math.max(cur.anchor, cur.head)
      local _, stop = line_bounds(ctx.buffer, pos)
      one_line = to <= stop
      while pos < to do
        pos = ctx.buffer:next_boundary(pos) or to
        extent = extent + 1
      end
    end
  end
  extent = math.max(extent, 1)
  begin_change_group(ctx, op_name)
  iota.op.run(ctx, iota.operator.__defs[op_name], function(buf, cur)
    return visual_region(buf, math.min(cur.anchor, cur.head), math.max(cur.anchor, cur.head))
  end)
  record_change(ctx, op_name, function(buf, cur)
    local to, len = cur.head, buf:len_bytes()
    local _, stop = line_bounds(buf, to)
    for i = 1, extent do
      if to >= len then break end
      -- Visual can rest on a line's newline and take it, and so can its
      -- repeat; a selection that would run on from there does not fit on
      -- this line, and fails.
      if one_line and to == stop and i < extent then return nil end
      to = buf:next_boundary(to) or len
    end
    return visual_region(buf, cur.head, to)
  end)
end

-- ── Visual-block (docs/keybinding_packages.org) ─────────────────────────────
-- A block is a cursor set, never a selection kind: the tracked rectangle is
-- decomposed into one char-wise selection per row and those selections *are*
-- the cursors, so operators, registers, undo, and `.` all work unchanged.

local block = {}         -- view id -> { anchor = {line,col}, head = {line,col}, to_eol = bool }
local block_insert = {}  -- view id -> true while a block change's insert session is open

-- Decompose the rectangle and apply vim's inclusivity: the column under the
-- caret is part of the block, so each row's right edge grows one char, unless
-- the row already ends at or before it. That is why rows shorter than the
-- block are ragged, and short-row carets zero-width. After `$` the block is
-- ragged by design: every row runs to its own end, whatever the head row's.
local function block_sels(buf, rect)
  local sels = iota.cursors.block_selections(buf, rect.anchor, rect.head)
  for _, s in ipairs(sels) do
    if rect.to_eol then
      s.head = s.stop
    elseif s.head < s.stop then
      s.head = buf:next_boundary(s.head) or s.head
    end
  end
  return sels
end

-- Rebuild the cursor set from the tracked rectangle; primary = the head row,
-- so the caret the user is moving stays the primary.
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
      if not nb or nb > line_end then break end
      pos = nb
    else
      if pos <= start then break end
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
-- to the block: one rectangle, not one per caret).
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

-- The region a block verb passes to the operator: each row's selection span,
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
-- live multi-row insert (a deliberate departure from vim, which replicates the
-- text on escape), and the `<esc>` that ends the session collapses it
-- (block_insert flag).
-- `.` records the rectangle's *dimensions* and replays a same-size block at
-- each current caret: the blockwise analogue of visual repeat's "same amount
-- of text".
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
-- right edge), following vim's rules for rows the block does not reach: `I`
-- leaves a row that ends before the edge alone, and `A` pads it with spaces
-- out to the edge (after `$`, `A` appends at the row's own end). Returns the
-- caret positions in the text as it stands plus the pad edits; mark remapping
-- moves the carets past the pads once both are applied. Falls back to the head
-- corner when no row qualifies, so the insert always has a caret.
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
-- edit has no view stamp, so the held undo group would close before the
-- typed text and `u` would leave the padding behind.
local function place_block_carets(view, buf, rects, append)
  local carets, edits = block_insert_targets(buf, rects, append)
  local sels = {}
  for i, pos in ipairs(carets) do sels[i] = { anchor = pos, head = pos } end
  view:set_selections(sels)
  view:apply_operator(edits, carets)
end

-- `I`/`A` in block mode: a live multi-row insert on every row at once (as
-- block `c` does), ended by `<esc>`, which collapses a session started
-- from a block to one caret. `.` replays a same-size block at each caret and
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
-- text. It finds the target again at the *current* cursor, following vim's
-- rule that `.` after those commands is not a fixed offset. The whole session
-- is one undo node (vim semantics): the group opened here is released by
-- `<esc>`.
local function rec_insert(ctx, prefix)
  ctx.view:begin_undo_group()
  ctx.view:set_state("insert")
  begin_insert(ctx, prefix)
end

-- Augment the neutral `insert` state (from runtime/base) so an open `.`-repeat
-- session observes every text change. vim adds recording keymaps to the
-- insert state (base leaves that keymap empty, so these take precedence over
-- the base map) and wraps the self-insert fallback + commit_text. Each calls
-- the base behavior, then records. The base files stay neutral; this is vim
-- policy when loaded. With no session open, the hooks are no-ops.
do
  local insert_def = iota.state.__defs.insert
  insert_def.keymaps = insert_def.keymaps or {}
  -- These two do what they do beneath this state. A language mode's own
  -- binding is recorded as the text it put before the primary caret; the base
  -- one as the key's character, so that a replayed `<cr>` reads the same.
  local function type_key(key, char)
    insert_def.keymaps[key] = { run = function(ctx)
      local bound = beneath(key, ctx.view, ctx.buffer)
      if bound == beneath(key, ctx.view) then
        bound(ctx)
        rec_type(ctx, char)
        return
      end
      local start = ctx.buffer:create_mark(primary_head(ctx.view), "before")
      bound(ctx)
      local from, to = start:position(), primary_head(ctx.view)
      start:free()
      if to > from then rec_type(ctx, ctx.buffer:slice(from, to)) else rec_dirty(ctx) end
    end, desc = iota.keymap.base[key].desc }
  end
  type_key("<cr>", "\n")
  type_key("<tab>", "\t")
  -- The recording wrap put <cr> in the *state* map, which outranks the
  -- completion layer. So with a popup row explicitly selected, this binding
  -- declines and the key falls through to completion-accept, as base's
  -- bottom-ranked <cr> does. The accepted text reaches the record through the
  -- `completion-accepted` hook above.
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
  bind_typing_keys(insert_def.keymaps)

  local base_fallback = insert_def.fallback
  insert_def.fallback = function(ctx) base_fallback(ctx); rec_type(ctx, ctx.text) end

  local base_commit = iota.keymap.commit_text
  iota.keymap.commit_text = function(ctx) base_commit(ctx); rec_type(ctx, ctx.text) end

  -- Mode indicator via the on_enter/on_exit state hooks: vim's
  -- `-- INSERT --`, shown on entry and cleared on exit. The visual and
  -- visual-block states have their own below. The caret's shape is each
  -- state's `cursor` declaration (bar here, block in normal), which the engine
  -- pushes on entry.
  insert_def.on_enter = function(ctx) iota.status("-- INSERT --") end
  insert_def.on_exit = function(ctx) iota.status("") end
end

-- ── Single-key edits (docs/keybinding_packages.org) ─────────────────────────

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

-- `gi`: insert at the position where insert was last left. This is a
-- per-buffer mark (vim's ``^``, buffer-scoped like every other named mark),
-- updated whenever insert or replace mode is left (by the base `<esc>`
-- handler, below).
local function goto_last_insert(ctx)
  local mark = last_insert_mark[ctx.buffer:id()]
  if not mark then return end
  ctx.view:collapse_cursors()
  ctx.view:apply_operator({}, { mark:position() })
  rec_insert(ctx)
end

-- `o`/`O`: open a line below/above and insert there with the opened line's
-- indentation. The newline is inserted first, and the fresh line's indent is
-- then computed: the tree-sitter indent level for *that* line when a language
-- is attached (a blank line under an opener), so `o` agrees with `==`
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
  -- Each caret moved past its newline: below, it is on the fresh line;
  -- above, on the pushed-down original, one byte after the fresh line. The
  -- indent goes in as a second batch with the carets at the fresh line
  -- starts, so the engine's own remapping places every cursor after earlier
  -- cursors' inserts (pre-edit arithmetic would miss that shift) and moves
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

-- One join of `J` (vim's rule): drop the next line's leading blanks, then join
-- with one space unless the joined line starts with `)`, the current line
-- already ends with blank, or either side is empty.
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
-- join point, where vim rests the caret, or nil when nothing joined.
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
-- joins, from the new primary caret", which is the visual-repeat rule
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

-- Normal `J`: count 1 or 2 both join two lines, `3J` joins three. There is
-- one join run per cursor's (deduplicated) line, highest line first so an
-- earlier join never renumbers a later one still to run.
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
  local first, final = visual_ends(buf, { anchor = anchor, head = head })
  local from_line = buf:byte_to_line(math.min(first, final))
  local to_line = buf:byte_to_line(math.max(first, final))
  local start = math.min(first, final)
  ctx.view:set_selections({ { anchor = start, head = start } })
  ctx.view:set_state("normal")
  do_join(ctx, from_line, math.max(to_line - from_line, 1))
end

-- `r{char}`: replace each of `count` characters with `char`; a count past the
-- line's end leaves the line untouched. `r<cr>` replaces them with one line
-- break instead (vim's documented special case). This uses a private
-- single-key capture state instead of the general engine capture (the router's
-- `awaiting_arg`, used by `f`/marks), which aborts on any multi-char token and
-- so cannot accept `<cr>`. The state mirrors `describe-key`'s own interactive
-- capture (runtime/core/introspect.lua).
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
-- restoring the overwritten character, a simplification; vim itself
-- remembers and restores it. The session records like an insert session but
-- replays as type-over, not a plain insert (`finish_insert`'s
-- `mode = "replace"`, set by `begin_insert` below).
local function rec_replace(ctx)
  ctx.view:begin_undo_group()
  ctx.view:set_state("replace")
  begin_insert(ctx, nil, "replace")
end

do
  local replace_keys = {
    ["<cr>"] = { run = function(ctx) ctx.view:insert("\n", { coalesce = true }); rec_type(ctx, "\n") end,
                 desc = "Insert a newline" },
    ["<tab>"] = { run = function(ctx) type_over(ctx, "\t"); rec_type(ctx, "\t") end,
                  desc = "Replace the character under the caret with a tab" },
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
  }
  bind_typing_keys(replace_keys)

  iota.state.define("replace", {
    cursor = "underline",
    on_enter = function() iota.status("-- REPLACE --") end,
    on_exit = function() iota.status("") end,
    fallback = function(ctx)
      if ctx.text and #ctx.text > 0 then type_over(ctx, ctx.text); rec_type(ctx, ctx.text) end
    end,
    -- `iota.keymap.commit_text` is wrapped once, globally, by the insert-state
    -- augmentation above (`rec_type` after whatever the state's own `commit`
    -- did), so this only performs the edit; recording it twice would double
    -- the `.`-repeat text.
    commit = function(ctx)
      if ctx.text and #ctx.text > 0 then type_over(ctx, ctx.text) end
    end,
    keymaps = replace_keys,
  })
end

-- ── Visual-line (`V`, docs/keybinding_packages.org) ─────────────────────────
-- A visual-line session is a cursor set of one. As with visual-block's
-- rectangle, the tracked anchor/head *lines* are the source of truth, and the
-- selection (whole lines from the lower to the higher) is derived again after
-- every motion rather than grown incrementally, using the same whole-line
-- builder (`iota.op.region_lines`) as the `ip`/`ap` text objects.

local vline = {}  -- view id -> { anchor_line, head }  (head: a byte offset the underlying "cursor" moves through)

-- The lines of `ctx`'s view, or nil after leaving for normal: a window that
-- goes on with another buffer keeps its state but not these lines, and a key
-- must not act on text the user never selected.
local function vline_or_leave(ctx)
  local v = vline[ctx.view:id()]
  if not v then ctx.view:set_state("normal") end
  return v
end

local function vline_rebuild(ctx)
  local v = vline[ctx.view:id()]
  local buf = ctx.buffer
  local head_line = buf:byte_to_line(v.head)
  local lo, hi = math.min(v.anchor_line, head_line), math.max(v.anchor_line, head_line)
  local span = iota.op.region_lines(buf, lo, hi)
  local anchor, head = span.from, span.to
  if head_line < v.anchor_line then anchor, head = span.to, span.from end
  ctx.view:set_selections({ { anchor = anchor, head = head } })
end

-- Any normal-mode motion moves the head; only the *line* it lands on matters
-- for the (always whole-line) selection.
local function vline_move(ctx, motion)
  local v = vline_or_leave(ctx)
  if not v then return end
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

-- `V` from visual: keep the current selection's span, as whole lines. This is
-- a shape switch, not an exit, so it does not update `gv`'s record.
local function vline_from_visual(ctx)
  local anchor, head = primary_anchor_head(ctx)
  local a, h = visual_ends(ctx.buffer, { anchor = anchor, head = head })
  vline[ctx.view:id()] = { anchor_line = ctx.buffer:byte_to_line(a), head = h }
  vline_rebuild(ctx)
  ctx.view:set_state("visual-line")
end

local function vline_exit(ctx)
  local v = vline_or_leave(ctx)
  if not v then return end
  local buf = ctx.buffer
  save_last_visual(ctx, true, buf:line_to_byte(v.anchor_line), buf:line_to_byte(buf:byte_to_line(v.head)))
  vline[ctx.view:id()] = nil
  ctx.view:set_selections({ { anchor = v.head, head = v.head } })
  ctx.view:set_state("normal")
end

-- Verbs: apply the pending operator to the tracked line span, then record `.`
-- as "the same number of lines, from the new caret", which is the
-- visual-repeat rule specialized to whole lines.
local function rec_vline(ctx, op_name)
  local vid = ctx.view:id()
  local v = vline_or_leave(ctx)
  if not v then return end
  local buf = ctx.buffer
  local lo = math.min(v.anchor_line, buf:byte_to_line(v.head))
  local hi = math.max(v.anchor_line, buf:byte_to_line(v.head))
  local extent = hi - lo + 1
  save_last_visual(ctx, true, buf:line_to_byte(lo), buf:line_to_byte(hi))
  vline[vid] = nil
  local op = iota.operator.__defs[op_name]
  begin_change_group(ctx, op_name)
  iota.op.run(ctx, op, function(b, _cur)
    local region = iota.op.region_lines(b, lo, hi)
    region.caret = math.min(b:line_to_byte(v.anchor_line), v.head)
    return region
  end)
  record_change(ctx, op_name, function(b, cur)
    local line = b:byte_to_line(cur.head)
    return iota.op.region_lines(b, line, line + extent - 1)
  end)
end

local function rec_vline_join(ctx)
  local vid = ctx.view:id()
  local v = vline_or_leave(ctx)
  if not v then return end
  local buf = ctx.buffer
  local lo = math.min(v.anchor_line, buf:byte_to_line(v.head))
  local hi = math.max(v.anchor_line, buf:byte_to_line(v.head))
  save_last_visual(ctx, true, buf:line_to_byte(lo), buf:line_to_byte(hi))
  vline[vid] = nil
  local start = buf:line_to_byte(lo)
  ctx.view:set_selections({ { anchor = start, head = start } })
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

-- ── Find-char motions (docs/keybinding_packages.org) ──────────────────────────
-- `f`/`t`/`F`/`T` search the current line for a literal char — captured as
-- `ctx.arg` by a `capture` binding, the same mechanism named marks use — and
-- `;`/`,` repeat the last find in the same / opposite direction. Charwise,
-- line-bounded, count-aware. Each resolves to a plain motion *closure* over the
-- captured char, so operators (`dfx`), visual (`vfx`), counts (`3fx`, `d2tx`),
-- and `.`-repeat compose through the neutral operator machinery (which accepts
-- a motion function as well as a name), with no find-specific code.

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
-- (vim's classic "`;` after `tx` must move on"). When the character is not
-- found, the caret does not move.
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
-- inverts for this press only. With no prior find, nil (a silent no-op).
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
local function find_extend(ctx, kind, char, is_repeat)
  if not char then return end
  if not is_repeat then record_find(ctx, kind, char) end
  visual_move(ctx, find_motion(kind, char, is_repeat))
end
-- A find that misses fails the operator (`motion_region`): `dfz` with no `z`
-- does nothing, and `cfz` does not reach insert.
local function find_operate(ctx, kind, char, is_repeat)
  if not char then return end
  if not is_repeat then record_find(ctx, kind, char) end
  rec_motion(ctx, find_motion(kind, char, is_repeat))
end

-- Install `f`/`F`/`t`/`T` (each captures the target char as `ctx.arg`) and
-- `;`/`,` (repeat, `,` inverting) into a state's keymap, all routed through
-- `run(ctx, kind, char, is_repeat)`. `on_empty` handles a repeat with no prior
-- find (operator-pending cancels; normal/visual no-op). The keys are added
-- after the states are defined, as in the insert-state augmentation, so the
-- four capture bindings are written only once.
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

-- ── Named marks (docs/keybinding_packages.org) ────────────────────────────────
-- `m{a-z}` sets a mark, `` `{a-z} `` jumps to it exactly, `'{a-z}` to the first
-- non-blank of its line; `` `` ``/`''` jump back to the pre-jump position. A mark
-- is a core mark handle (`buffer:create_mark`), so it remaps across edits with
-- no extra code (DESIGN §4.3). The `m`/`` ` ``/`'` bindings are `capture`
-- bindings, so the mark name arrives in `ctx.arg`.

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
-- so its end is the last byte inside it: a selection that took a line's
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
-- (marks are explicitly-freed buffer resources, DESIGN §4.3).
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
-- mark is a silent no-op (vim beeps instead).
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

-- `*`/`#` (docs/search.org): whole-word search for the identifier under the
-- caret or after it on the line, else for the run of punctuation there (vim's
-- rule). Seeds `iota.search.last` and steps once via
-- search-next, so `n`/`N` continue in the seeded direction.
local function word_search(ctx, direction)
  local head
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then head = cur.head end
  end
  local buf = ctx.buffer
  local line = buf:byte_to_line(head)
  local line_end = buf:line_to_byte(line) + buf:line_content_len(line)
  -- vim's two passes on the current line: the first identifier at or after
  -- the caret, else the first punctuation there (`*` on `.` in `foo.bar`
  -- searches `bar`; on `.` alone, `.`).
  local function first_on_line(class)
    local pos = head
    while pos < line_end and iota.text.class(buf:char_at(pos), "word") ~= class do
      pos = buf:next_boundary(pos) or line_end
    end
    return pos < line_end and pos or nil
  end
  local word = first_on_line("word")
  local pos = word or first_on_line("punct")
  if not pos then
    iota.message("E348: No string under cursor")
    return
  end
  local from, to = iota.text.word_at(buf, pos, "word")
  -- vim moves onto the word before searching, so the occurrence under the
  -- caret is the one stepped past, and a lone occurrence wraps to itself.
  if from ~= head then ctx.view:set_selections({ { anchor = from, head = from } }) end
  iota.search.last = {
    pattern = buf:slice(from, to),
    -- Punctuation is found wherever it stands, against a word or not.
    opts = { whole_word = word ~= nil },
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

-- Where a normal-state caret put at `pos` settles: on the last character of
-- its line when `pos` is past it, else where it was put.
local function resting_place(buf, pos)
  local start, stop = line_bounds(buf, pos)
  if pos < stop or start == stop then return pos end
  return buf:prev_boundary(stop) or start
end

-- A normal-state caret sits on a character: on a line that has any, the last
-- one is as far right as it goes. A command can leave it past that (a motion
-- to the line's end, a delete of the last character, an undo), and the caret
-- is moved back here, so no command has to do it itself. A selection something
-- else made is left alone, as is a caret on an empty line, including the one
-- after a final newline: `<esc>` after a typed `<cr>` stays where it was
-- typed.
local function rest_on_character(ctx)
  local buf, past_end = ctx.buffer, false
  local function settled(cur)
    if cur.anchor ~= cur.head then return nil end
    local pos = resting_place(buf, cur.head)
    return pos ~= cur.head and pos or nil
  end
  for _, cur in ipairs(ctx.view:cursors()) do
    if settled(cur) then past_end = true; break end
  end
  if not past_end then return end
  map_selections(ctx, function(_, cur)
    local pos = settled(cur)
    return { anchor = pos or cur.anchor, head = pos or cur.head }
  end)
end

-- `u` and `C-r`: `count` steps, or as many as the history has.
local function history_step(ctx, step)
  for _ = 1, ctx.count or 1 do
    if not ctx.view[step](ctx.view) then break end
  end
end

iota.state.define("normal", {
  settle = rest_on_character,
  cursor = "block",
  count = "prefix",
  register = "prefix",
  fallback = function(_ctx) end,
  keymaps = {
    ["i"] = { run = function(ctx) rec_insert(ctx) end, desc = "Insert before the caret" },
    ["h"] = { run = function(ctx) iota.op.move(ctx, "h") end,
      desc = "Move the caret left" },
    ["l"] = { run = function(ctx) iota.op.move(ctx, "l") end,
      desc = "Move the caret right" },
    -- The keys the base map edits with never type in normal mode: `<bs>`
    -- and space are `h`/`l` that wrap across lines (vim's default
    -- `whichwrap`), `<del>` is `x`, `<cr>` is `+`, `<tab>` is `C-i`. Each
    -- yields to a UI mode's own binding of the key (a results window's
    -- `<cr>`), which the state map would otherwise outrank.
    ["<bs>"] = { run = function(ctx) iota.op.move(ctx, wrap_motion(-1, true)) end, when = not_ui_mode_key,
      desc = "Move the caret left, wrapping lines" },
    ["C-h"] = { run = function(ctx) iota.op.move(ctx, wrap_motion(-1, true)) end, when = not_ui_mode_key,
      desc = "Move the caret left, wrapping lines" },
    [" "] = { run = function(ctx) iota.op.move(ctx, wrap_motion(1, true)) end, when = not_ui_mode_key,
      desc = "Move the caret right, wrapping lines" },
    ["<del>"] = { run = function(ctx) rec_x(ctx) end, when = not_ui_mode_key,
      desc = "Delete the character under the caret" },
    ["<cr>"] = { run = function(ctx) iota.op.move(ctx, "+") end, when = not_ui_mode_key,
      desc = "Move down to the first non-blank" },
    ["+"] = { run = function(ctx) iota.op.move(ctx, "+") end, desc = "Move down to the first non-blank" },
    ["-"] = { run = function(ctx) iota.op.move(ctx, "-") end, desc = "Move up to the first non-blank" },
    ["<tab>"] = { run = "jump-forward", when = not_ui_mode_key, desc = "Go forward in the jump list" },
    ["j"] = { run = function(ctx) iota.op.move(ctx, "j") end,
      desc = "Move the caret down" },
    ["k"] = { run = function(ctx) iota.op.move(ctx, "k") end,
      desc = "Move the caret up" },
    ["0"] = { run = function(ctx) iota.op.move(ctx, "0") end, desc = "Move to the start of the line" },
    ["$"] = { run = function(ctx) iota.op.move(ctx, "$") end, desc = "Move to the end of the line" },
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
    ["&"] = { run = function(ctx) iota.command.run(ctx, "s", {}) end,
      desc = "Repeat the last :s on this line, without its flags" },
    ["u"] = { run = function(ctx) history_step(ctx, "undo") end, desc = "Undo" },
    ["C-r"] = { run = function(ctx) history_step(ctx, "redo") end, desc = "Redo" },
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
    -- Macros: `q` takes a register name only while idle (while
    -- recording, it stops at once), so its capture is a predicate rather
    -- than a flag. A results window's own `q` (close) takes precedence, like
    -- `<cr>` above.
    ["q"] = { capture = function(ctx) return macro.recording[ctx.client] == nil end,
      when = not_ui_mode_key,
      run = function(ctx)
        if macro.recording[ctx.client] then macro.stop(ctx) else macro.start(ctx, ctx.arg) end
      end,
      desc = "Record a macro into a register: q{reg} … q" },
    ["@"] = { capture = true, run = function(ctx) macro.run(ctx, ctx.arg, ctx.count or 1) end,
      desc = "Replay a macro: @{reg}, @@ repeats the last one" },
    -- Named marks: the next key is the mark name, captured into `ctx.arg`.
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
    -- Page motions: full page / half page, up/down.
    ["C-f"] = { run = function(ctx) iota.op.move(ctx, page_motion(ctx, true)) end,
      desc = "Scroll down a page" },
    ["C-b"] = { run = function(ctx) iota.op.move(ctx, page_motion(ctx, false)) end,
      desc = "Scroll up a page" },
    ["C-d"] = { run = function(ctx) iota.op.move(ctx, half_page(ctx, true)) end,
      desc = "Scroll down half a page (a count sets the size)" },
    ["C-u"] = { run = function(ctx) iota.op.move(ctx, half_page(ctx, false)) end,
      desc = "Scroll up half a page (a count sets the size)" },
    -- The jump list and the alternate buffer. A terminal sends `C-i` as
    -- `<tab>`, which is bound above and yields to a UI mode's own `<tab>`.
    ["C-o"] = { run = "jump-back", desc = "Go back in the jump list" },
    ["C-i"] = { run = "jump-forward", desc = "Go forward in the jump list" },
    ["C-^"] = { run = "buffer-alternate", desc = "Show the alternate buffer" },
    ["C-6"] = { run = "buffer-alternate", desc = "Show the alternate buffer" },
    ["v"] = { run = function(ctx) visual_enter(ctx) end, desc = "Enter visual mode" },
    ["C-v"] = { run = function(ctx) block_enter(ctx) end, desc = "Enter visual block mode" },
    -- Window splits: the classic `C-w` chords over the neutral `iota.window`
    -- split-tree. Multi-token trie, like `]f`/`[f`.
    ["C-w"] = {
      ["s"] = { run = function(ctx) iota.window.split(ctx, "h") end, desc = "Split the window horizontally" },
      ["v"] = { run = function(ctx) iota.window.split(ctx, "v") end, desc = "Split the window vertically" },
      ["w"] = { run = function(ctx) iota.window.focus_next(ctx) end, desc = "Focus the next window" },
      ["q"] = { run = function(ctx) iota.window.close(ctx) end, desc = "Close the window" },
      -- Grow/shrink over the neutral resize primitive, 0.05 per count step
      -- (`3 C-w +`).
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
    -- Ex command line: `:` is vim policy over the neutral command-line
    -- state; the prompt prefix and the ex commands are this package's.
    -- The ex grammar (ranges, `:s`, `:N`) is the package's parse over the
    -- neutral line entry (runtime/vim/ex.lua, loaded after this chunk).
    [":"] = { run = "ex", desc = "Enter the ex command line" },
    -- Incremental search (docs/search.org): `/`/`?` over the neutral search
    -- state, leaving a bare caret at the match start (`select = false`: selecting
    -- the match is the core default, and the collapsed caret is vim's policy).
    -- `n`/`N` honor counts like `;`/`,`.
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

-- Ex-command aliases over existing commands. `sp`/`vs` alias the neutral
-- window commands; `close-window`/`focus-next` are reachable by name.
iota.command.alias("w", "save")
iota.command.alias("write", "save")
iota.command.alias("e", "edit")
iota.command.alias("q", "quit")
iota.command.alias("sp", "split")
iota.command.alias("vs", "vsplit")

-- Visual (char-wise selection) mode: motions *extend* the selection; an operator
-- applies to the selection (object→verb). This is the selection-first part of
-- vim, and it exercises the engine's selection API end to end.
-- Leave whichever visual state the view is in, as its `<esc>` would —
-- recording the selection for `gv` and `'<`/`'>`, collapsing to one caret
-- in normal — and return whether there was one to leave. The ex line's `:`
-- (runtime/vim/ex.lua) uses it: from a visual state, vim opens the line as
-- `:'<,'>`, with the selection ended and turned into the range.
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
    ["h"] = { run = function(ctx) visual_move(ctx, "h") end, desc = "Extend the selection left" },
    ["l"] = { run = function(ctx) visual_move(ctx, "l") end, desc = "Extend the selection right" },
    -- The base map's editing keys, as in normal mode: motions or the
    -- selection's delete, never typing.
    ["<bs>"] = { run = function(ctx) visual_move(ctx, wrap_motion(-1, false)) end, desc = "Extend the selection left" },
    [" "] = { run = function(ctx) visual_move(ctx, wrap_motion(1, false)) end, desc = "Extend the selection right" },
    ["<cr>"] = { run = function(ctx) visual_move(ctx, "+") end,
      desc = "Extend the selection down to the first non-blank" },
    ["<del>"] = { run = function(ctx) rec_visual(ctx, "delete") end, desc = "Delete the selection" },
    ["<tab>"] = { run = function(_ctx) end, desc = "Nothing: Tab does not type in visual mode" },
    ["0"] = { run = function(ctx) visual_move(ctx, "0") end,
      desc = "Extend the selection to the start of the line" },
    ["$"] = { run = function(ctx) visual_move(ctx, "$") end,
      desc = "Extend the selection to the end of the line" },
    ["^"] = { run = function(ctx) visual_move(ctx, "^") end,
      desc = "Extend the selection to the first non-blank" },
    ["{"] = { run = function(ctx) visual_move(ctx, "{") end,
      desc = "Extend the selection to the previous paragraph" },
    ["}"] = { run = function(ctx) visual_move(ctx, "}") end,
      desc = "Extend the selection to the next paragraph" },
    ["%"] = { run = function(ctx) visual_move(ctx, "%") end,
      desc = "Extend the selection to the matching bracket" },
    ["H"] = { run = function(ctx) visual_move(ctx, viewport_motion(ctx.view, "H")) end,
      desc = "Extend the selection to the top of the window" },
    ["M"] = { run = function(ctx) visual_move(ctx, viewport_motion(ctx.view, "M")) end,
      desc = "Extend the selection to the middle of the window" },
    ["L"] = { run = function(ctx) visual_move(ctx, viewport_motion(ctx.view, "L")) end,
      desc = "Extend the selection to the bottom of the window" },
    ["G"] = { run = function(ctx) visual_move(ctx, G_motion(ctx)) end,
      desc = "Extend the selection to the last line (or line N)" },
    ["j"] = { run = function(ctx) visual_move(ctx, "j") end, desc = "Extend the selection down" },
    ["k"] = { run = function(ctx) visual_move(ctx, "k") end, desc = "Extend the selection up" },
    ["w"] = { run = function(ctx) visual_move(ctx, "w") end,
      desc = "Extend the selection to the next word start" },
    ["b"] = { run = function(ctx) visual_move(ctx, "b") end,
      desc = "Extend the selection to the previous word start" },
    ["e"] = { run = function(ctx) visual_move(ctx, "e") end,
      desc = "Extend the selection to the end of the word" },
    ["W"] = { run = function(ctx) visual_move(ctx, "W") end,
      desc = "Extend the selection to the next WORD start" },
    ["B"] = { run = function(ctx) visual_move(ctx, "B") end,
      desc = "Extend the selection to the previous WORD start" },
    ["E"] = { run = function(ctx) visual_move(ctx, "E") end,
      desc = "Extend the selection to the end of the WORD" },
    ["g"] = { ["g"] = { run = function(ctx) visual_move(ctx, "gg") end,
      desc = "Extend the selection to the first line (or line N)" } },
    ["]"] = { ["f"] = { run = function(ctx) visual_move(ctx, "]f") end,
      desc = "Extend the selection to the next function start" } },
    ["["] = { ["f"] = { run = function(ctx) visual_move(ctx, "[f") end,
      desc = "Extend the selection to the previous function start" } },
    -- Page motions: grow the selection a full/half page up/down.
    ["C-f"] = { run = function(ctx) visual_move(ctx, page_motion(ctx, true, visual_head)) end,
      desc = "Extend the selection down a page" },
    ["C-b"] = { run = function(ctx) visual_move(ctx, page_motion(ctx, false, visual_head)) end,
      desc = "Extend the selection up a page" },
    ["C-d"] = { run = function(ctx) visual_move(ctx, half_page(ctx, true, visual_head)) end,
      desc = "Extend the selection down half a page (a count sets the size)" },
    ["C-u"] = { run = function(ctx) visual_move(ctx, half_page(ctx, false, visual_head)) end,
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
-- anchor/head lines above. Every motion moves the underlying head and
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
    ["<bs>"] = { run = function(ctx) vline_move(ctx, wrap_motion(-1, false)) end, desc = "Move the head left" },
    [" "] = { run = function(ctx) vline_move(ctx, wrap_motion(1, false)) end, desc = "Move the head right" },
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
    ["C-f"] = { run = function(ctx) vline_move(ctx, page_motion(ctx, true)) end,
      desc = "Move the head down a page" },
    ["C-b"] = { run = function(ctx) vline_move(ctx, page_motion(ctx, false)) end,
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

-- Visual-block mode (docs/keybinding_packages.org): motions move the
-- rectangle's head corner and rebuild the per-row cursor set; the verbs are the
-- same operators applied to that set. `$` makes every row run to its own end,
-- until a horizontal motion sets a column again.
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
    -- `<cr>` is `+`; `<del>` and `<tab>` are not motions, so they cancel.
    ["<bs>"] = { run = function(ctx) rec_wrap(ctx, -1) end, desc = "Move the caret left, wrapping lines" },
    [" "] = { run = function(ctx) rec_wrap(ctx, 1) end, desc = "Move the caret right, wrapping lines" },
    ["<cr>"] = { run = function(ctx) rec_motion(ctx, "+") end, desc = "Move down to the first non-blank" },
    ["+"] = { run = function(ctx) rec_motion(ctx, "+") end, desc = "Move down to the first non-blank" },
    ["-"] = { run = function(ctx) rec_motion(ctx, "-") end, desc = "Move up to the first non-blank" },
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
    ["j"] = { run = function(ctx) rec_motion(ctx, "j") end, desc = "Move down a line" },
    ["k"] = { run = function(ctx) rec_motion(ctx, "k") end, desc = "Move up a line" },
    ["w"] = { run = function(ctx) rec_motion(ctx, "w") end, desc = "Move to the next word start" },
    ["b"] = { run = function(ctx) rec_motion(ctx, "b") end, desc = "Move to the previous word start" },
    ["e"] = { run = function(ctx) rec_motion(ctx, "e") end, desc = "Move to the end of the word" },
    ["W"] = { run = function(ctx) rec_motion(ctx, "W") end, desc = "Move to the next WORD start" },
    ["B"] = { run = function(ctx) rec_motion(ctx, "B") end, desc = "Move to the previous WORD start" },
    ["E"] = { run = function(ctx) rec_motion(ctx, "E") end, desc = "Move to the end of the WORD" },
    ["g"] = { ["g"] = { run = function(ctx) rec_motion(ctx, "gg") end,
      desc = "Go to the first line (or line N)" } },
    ["d"] = { run = function(ctx) rec_linewise(ctx, "d") end,
      desc = "Apply the pending operator to whole line(s)" },
    ["c"] = { run = function(ctx) rec_linewise(ctx, "c") end,
      desc = "Apply the pending operator to whole line(s)" },
    ["y"] = { run = function(ctx) rec_linewise(ctx, "y") end,
      desc = "Apply the pending operator to whole line(s)" },
    [">"] = { run = function(ctx) rec_linewise(ctx, ">") end,
      desc = "Apply the pending operator to whole line(s)" },
    ["<"] = { run = function(ctx) rec_linewise(ctx, "<") end,
      desc = "Apply the pending operator to whole line(s)" },
    ["="] = { run = function(ctx) rec_linewise(ctx, "=") end,
      desc = "Apply the pending operator to whole line(s)" },
    ["u"] = { run = function(ctx) rec_linewise(ctx, "u") end,
      desc = "Apply the pending operator to whole line(s)" },
    ["U"] = { run = function(ctx) rec_linewise(ctx, "U") end,
      desc = "Apply the pending operator to whole line(s)" },
    ["~"] = { run = function(ctx) rec_linewise(ctx, "~") end,
      desc = "Apply the pending operator to whole line(s)" },
    ["]"] = { ["f"] = { run = function(ctx) rec_motion(ctx, "]f") end,
      desc = "Move to the next function start" } },
    ["["] = { ["f"] = { run = function(ctx) rec_motion(ctx, "[f") end,
      desc = "Move to the previous function start" } },
    -- Page motions are motion closures like the others, so `d C-f` etc.
    -- compose with no page-specific operator code.
    ["C-f"] = { run = function(ctx) rec_motion(ctx, page_motion(ctx, true)) end,
      desc = "Scroll down a page" },
    ["C-b"] = { run = function(ctx) rec_motion(ctx, page_motion(ctx, false)) end,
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
-- object→verb, so `viw` and `vi(` work), found from the character under the
-- caret. An object that is not there leaves the selection as it was; one made
-- of whole lines (`vip`) switches to visual-line, which tracks a single
-- cursor, so a multi-cursor set keeps the lines as characterwise selections.
local function select_textobject(ctx, name)
  local fn = iota.textobject.__defs[name]
  local cursors = ctx.view:cursors()
  if #cursors == 1 then
    local _, head = visual_ends(ctx.buffer, cursors[1])
    local r = fn(ctx.buffer, head)
    if r.linewise and r.from_line then
      vline[ctx.view:id()] = { anchor_line = r.from_line, head = ctx.buffer:line_to_byte(r.to_line) }
      vline_rebuild(ctx)
      ctx.view:set_state("visual-line")
      return
    end
  end
  map_selections(ctx, function(buf, cur)
    local _, head = visual_ends(buf, cur)
    local r = fn(buf, head)
    if r.to <= r.from then return { anchor = cur.anchor, head = cur.head } end
    return { anchor = r.from, head = r.to }
  end)
end

-- Every text-object key vim has after an operator or in visual: `w`, `f`,
-- `W`, `p`, brackets and quotes. Operator-pending records through
-- `rec_textobject` (brackets get the count-aware `rec_pair` for `2i(`); visual
-- selects through the same names.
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

-- Set the engine's default view state. The core baseline is "insert", which is
-- right for base/cua and wrong for vim. A freshly opened session has no prior
-- view to inherit from (a split only copies state from an existing view to its
-- new sibling), so nothing else sets the *first* view's state.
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
  -- caret, restoring vim's single-cursor exit.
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

-- Search policy (docs/search.org): vim keeps match highlights up after an
-- accepted search (hlsearch); `:noh` (runtime/vim/ex.lua) clears it through
-- `search-clear`. Smart-case mirrors vim's `ignorecase` +
-- `smartcase` pairing.
iota.search.config.keep_highlight = true
iota.search.config.smart_case = true
iota.search.config.rest = resting_place

-- `/` searches for text, so regex, case and whole-word matching are
-- switched from inside the prompt: M-r, M-c and M-w, the cua package's
-- chords. vim has no in-prompt toggles of its own (`\c` and `\v` go in
-- the pattern), and the engine's flags show in the prompt as `[riw]`.
do
  local search = iota.state.keymap("search")
  search["M-r"] = { run = "search-toggle-regex" }
  search["M-c"] = { run = "search-toggle-case" }
  search["M-w"] = { run = "search-toggle-word" }
end
