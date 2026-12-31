-- iota standard library (core): the neutral word/line scanner (K-8,
-- docs/keybinding_packages.org §4.1).
--
-- The scanner describes the text and implies no paradigm. Vim's `w`/`W`, an
-- emacs `M-f` and cua's `C-<right>` are policies over the same two scans:
-- "word" (three classes: space / word / punct) and "WORD" (two: space / word,
-- punctuation counting as a word character). It is pure over a buffer handle
-- and byte offsets, with no cursors and no package state, so every caller
-- composes it with its own motion/text-object machinery. Every scan steps with
-- `buf:next_boundary`/`prev_boundary`, so it moves in the editing unit, the
-- grapheme cluster (docs/text-units.org), and never splits a scalar or a
-- cluster.
--
-- `iota.text.graphemes(s)` (Rust) splits a detached string into clusters;
-- `iota.text.drop_last(s)` is the string-side twin of `buf:prev_boundary`.

iota.text = iota.text or {}

-- True when `s` begins with a scalar that extends the cluster before it (a
-- combining mark, a joiner, a spacing mark). The test is that a probe base
-- followed by `s` starts with a cluster longer than the base.
function iota.text.extends(s)
  if s == "" then return false end
  return iota.text.graphemes("a" .. s)[1] ~= "a"
end

-- `s` without its last grapheme cluster ("" stays ""), for a prompt line
-- whose <bs> must drop what the buffer's <bs> would (TU-5).
function iota.text.drop_last(s)
  local clusters = iota.text.graphemes(s)
  local last = clusters[#clusters]
  if not last then return s end
  return s:sub(1, #s - #last)
end

function iota.text.is_space(c)
  return c == " " or c == "\t" or c == "\n" or c == "\r"
end

-- `mode`: "word" (space / word / punct) or "WORD" (space / word only, with
-- punctuation counting as a word character). A byte ≥ 0x80 is a word
-- character in both (ASCII-only classification for now).
function iota.text.class(c, mode)
  if iota.text.is_space(c) then return "space" end
  if mode == "WORD" then return "word" end
  local b = c:byte(1) or 0
  if b >= 0x80
    or (b >= 48 and b <= 57)   -- 0-9
    or (b >= 65 and b <= 90)   -- A-Z
    or (b >= 97 and b <= 122)  -- a-z
    or b == 95                 -- _
  then
    return "word"
  end
  return "punct"
end

local function class_at(buf, pos, mode)
  return iota.text.class(buf:char_at(pos), mode)
end

-- Is `pos` the start of an EMPTY line (content length 0; a whitespace-only
-- line does not count, vim's rule for `w`/`}`)?
local function empty_line_at(buf, pos)
  local line = buf:byte_to_line(pos)
  return buf:line_content_len(line) == 0 and pos == buf:line_to_byte(line)
end

-- The next word start: on a non-space run, skip to its end; then skip
-- whitespace to the first non-space character. `opts.stop_at_empty_line`
-- makes the start of an empty line a stop as well. That is vim's `w`/`W` rule
-- ("an empty line is also a word"), and a modeless word hop leaves it off.
function iota.text.next_word_start(buf, pos, mode, opts)
  local len = buf:len_bytes()
  if len == 0 or pos >= len then return len end
  local stop_empty = opts and opts.stop_at_empty_line
  local cls = class_at(buf, pos, mode)
  if cls ~= "space" then
    repeat
      local nb = buf:next_boundary(pos)
      if not nb or nb >= len then pos = len; break end
      pos = nb
    until class_at(buf, pos, mode) ~= cls
  else
    pos = buf:next_boundary(pos) or len
  end
  while pos < len and iota.text.is_space(buf:char_at(pos)) do
    if stop_empty and empty_line_at(buf, pos) then break end
    pos = buf:next_boundary(pos) or len
  end
  return pos
end

-- vim `e`/`E`: advance at least one boundary, skip whitespace, then land on
-- the last character of the run reached, which is an inclusive target.
function iota.text.next_word_end(buf, pos, mode)
  local len = buf:len_bytes()
  if len == 0 or pos >= len then return pos end
  pos = buf:next_boundary(pos) or len
  while pos < len and iota.text.is_space(buf:char_at(pos)) do
    pos = buf:next_boundary(pos) or len
  end
  if pos >= len then return len end
  local cls = class_at(buf, pos, mode)
  while true do
    local nb = buf:next_boundary(pos)
    if not nb or nb >= len or class_at(buf, nb, mode) ~= cls then break end
    pos = nb
  end
  return pos
end

-- The previous word start: step back at least one boundary, skip whitespace
-- backward, then land on the start of the run reached. With
-- `opts.stop_at_empty_line` the start of an empty line is a stop (vim's `b`).
function iota.text.prev_word_start(buf, pos, mode, opts)
  if buf:len_bytes() == 0 then return 0 end
  local stop_empty = opts and opts.stop_at_empty_line
  pos = buf:prev_boundary(pos) or 0
  while pos > 0 and iota.text.is_space(buf:char_at(pos)) do
    if stop_empty and empty_line_at(buf, pos) then return pos end
    pos = buf:prev_boundary(pos) or 0
  end
  if stop_empty and empty_line_at(buf, pos) then return pos end
  local cls = class_at(buf, pos, mode)
  while pos > 0 do
    local pb = buf:prev_boundary(pos) or 0
    if class_at(buf, pb, mode) ~= cls then break end
    pos = pb
  end
  return pos
end

-- The run under `pos`, half-open `[from, to)`. On whitespace it is the
-- whitespace run. Used by `iw`/`aw`/`iW`/`aW` and `*`/`#`.
function iota.text.word_at(buf, pos, mode)
  local len = buf:len_bytes()
  if len == 0 then return 0, 0 end
  -- A caret at the end of the buffer reads the last character, at its start
  -- boundary. `len - 1` could split a multibyte scalar.
  if pos >= len then pos = buf:prev_boundary(len) or 0 end
  local cls = class_at(buf, pos, mode)
  local from = pos
  while from > 0 do
    local pb = buf:prev_boundary(from) or 0
    if class_at(buf, pb, mode) ~= cls then break end
    from = pb
  end
  local to = buf:next_boundary(pos) or len
  while to < len and class_at(buf, to, mode) == cls do
    to = buf:next_boundary(to) or len
  end
  return from, to
end

-- Byte offset of the first non-blank of `line` (the line start when the
-- whole line is blank).
function iota.text.first_non_blank(buf, line)
  local start = buf:line_to_byte(line)
  local stop = start + buf:line_content_len(line)
  local pos = start
  while pos < stop and iota.text.is_space(buf:char_at(pos)) do
    pos = buf:next_boundary(pos) or stop
  end
  return pos
end
