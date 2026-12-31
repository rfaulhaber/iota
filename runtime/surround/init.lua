-- iota package: surround — add, change and delete the pair around text.
--
-- A requirable package (`require("surround")`) and the manual's worked example
-- of an extension (docs/manual/extending.org). It is written against the
-- public API alone (a test checks that every `iota.*` call in this file has an
-- entry in the Lua API reference) and it binds no keys: the guide gives a
-- recipe for each keybinding package, and a user's `init.lua` binds what it
-- likes. Its paradigm-neutral interface is three commands (`surround-add`,
-- `surround-change`, `surround-delete`), the functions they wrap, text objects
-- `i<key>` / `a<key>` for every registered pair, a registry for user pairs, and
-- a one-key reader that a recipe uses to read the pair's name.

iota.surround = iota.surround or {}

-- ── The pair registry ───────────────────────────────────────────────────────
-- key → { open, close, desc } or, for `t`, { tag = true, desc }. A pair is
-- named by a key in a command argument or a recipe's keystroke; the built-in
-- brackets can be named by either half, and parentheses and braces also by
-- vim's `b` / `B` aliases.

local registry = {}

local function check_text(value, what)
  assert(type(value) == "string" and #value > 0, "surround: " .. what .. " must be a non-empty string")
end

-- A pair spec, as the finders and editors below take it: `{ open, close }`
-- for text halves, `{ tag = true, name? }` for the enclosing tag (any, or one
-- name). What `register` stores and what the commands resolve their
-- arguments to.
local function describe(spec)
  if spec.tag then return spec.name and ("<" .. spec.name .. ">") or "tag" end
  return spec.open .. "…" .. spec.close
end

-- ── Finding the enclosing pair ──────────────────────────────────────────────
-- `enclosing` and `tag_halves` return `{ from, to, open_len, close_len }` (the
-- span of the whole pair, closer included, and the width of each half) or nil;
-- the finders for plain pairs return where the two halves start. Offsets are
-- the buffer's (0-based); the scans run over Lua strings, whose indices are
-- 1-based, so each hit is converted once.

-- Every start of `needle` in `s`, 1-based, non-overlapping, as plain text.
local function occurrences(s, needle)
  local out, init = {}, 1
  while true do
    local i, j = s:find(needle, init, true)
    if not i then return out end
    out[#out + 1] = i
    init = j + 1
  end
end

-- A pair whose halves are identical (quotes, backticks, `**`) cannot nest,
-- so it follows vim's quote rule: the current line only, its occurrences
-- paired off left to right, a backslash escaping whatever follows it. The
-- span the caret is in is chosen (a caret on either half counts), else the
-- first span after the caret on the line.
local function same_halves(buf, head, delim)
  local line = buf:byte_to_line(head)
  local start = buf:line_to_byte(line)
  local text = buf:line(line)
  local spans, open, i = {}, nil, 1
  while i <= #text do
    if text:sub(i, i) == "\\" then
      i = i + 2
    elseif text:sub(i, i + #delim - 1) == delim then
      local at = start + i - 1
      if open then spans[#spans + 1] = { open, at }; open = nil else open = at end
      i = i + #delim
    else
      i = i + 1
    end
  end
  for _, s in ipairs(spans) do
    if head >= s[1] and head < s[2] + #delim then return s[1], s[2] end
  end
  for _, s in ipairs(spans) do
    if s[1] > head then return s[1], s[2] end
  end
  return nil
end

-- A pair with distinct halves nests, so its occurrences over the whole
-- buffer are paired off with a stack, and the innermost pair enclosing the
-- caret (a caret on either half counts) is returned.
local function distinct_halves(buf, head, open, close)
  local s = buf:text()
  local opens, closes = occurrences(s, open), occurrences(s, close)
  local stack, oi, ci = {}, 1, 1
  local best_from, best_at
  while opens[oi] or closes[ci] do
    local o, c = opens[oi], closes[ci]
    if o and (not c or o < c) then
      stack[#stack + 1] = o - 1
      oi = oi + 1
    else
      local from, at = table.remove(stack), c - 1
      if from and from <= head and head < at + #close and (not best_from or from > best_from) then
        best_from, best_at = from, at
      end
      ci = ci + 1
    end
  end
  return best_from, best_at
end

-- Tags: `<name …>` opens, `</name>` closes, paired per name over the whole
-- buffer, so in `<a><b>x</b></a>` the innermost tag around `x` is `b`. A
-- self-closing `<br/>` opens nothing. `want` restricts the result to one tag
-- name.
local TAG = "<(/?)([%w:_%-]+)[^>]*>"
local function tag_halves(buf, head, want)
  local s = buf:text()
  local stacks, init = {}, 1
  local best
  while true do
    local i, j, slash, name = s:find(TAG, init)
    if not i then break end
    if slash == "" then
      if s:sub(j - 1, j - 1) ~= "/" then
        local stack = stacks[name]
        if not stack then stack = {}; stacks[name] = stack end
        stack[#stack + 1] = { from = i - 1, open_len = j - i + 1 }
      end
    else
      local stack = stacks[name]
      local opener = stack and table.remove(stack)
      if opener and (want == nil or want == name) and opener.from <= head and head < j
        and (not best or opener.from > best.from) then
        best = { from = opener.from, to = j, open_len = opener.open_len, close_len = j - i + 1 }
      end
    end
    init = j + 1
  end
  return best
end

local function enclosing(buf, head, spec)
  if spec.tag then return tag_halves(buf, head, spec.name) end
  local from, at
  if spec.open == spec.close then
    from, at = same_halves(buf, head, spec.open)
  else
    from, at = distinct_halves(buf, head, spec.open, spec.close)
  end
  if not from then return nil end
  return { from = from, to = at + #spec.close, open_len = #spec.open, close_len = #spec.close }
end

-- The region builder the change and delete operators run over: the enclosing
-- pair, or an empty region at the caret flagged `missing` so the batch
-- still runs for the cursors that have one (the `if`/`af` rule: an operator
-- applied to nothing edits nothing).
local function region_of(spec)
  return function(buf, cur)
    return enclosing(buf, cur.head, spec) or { from = cur.head, to = cur.head, missing = true }
  end
end

-- ── Text objects ────────────────────────────────────────────────────────────
-- `i<key>` is the text between the halves, `a<key>` the pair and its
-- contents. A name a package already defines is left alone: vim's own `i"`
-- keeps vim's semantics whether surround loads before or after it.

local function define_objects(key, spec, desc)
  local inner, around = "i" .. key, "a" .. key
  if not iota.textobject.describe(inner) then
    iota.textobject.define(inner, function(buf, head)
      local r = enclosing(buf, head, spec)
      if not r then return { from = head, to = head } end
      return { from = r.from + r.open_len, to = r.to - r.close_len }
    end, { desc = "Inside the enclosing " .. desc })
  end
  if not iota.textobject.describe(around) then
    iota.textobject.define(around, function(buf, head)
      local r = enclosing(buf, head, spec)
      if not r then return { from = head, to = head } end
      return { from = r.from, to = r.to }
    end, { desc = "The enclosing " .. desc .. " and its contents" })
  end
end

-- Register the pair `open` … `close` under `opts.keys` (default: each half,
-- once) with `opts.desc` for help, and define its text objects.
function iota.surround.register(open, close, opts)
  check_text(open, "open")
  check_text(close, "close")
  opts = opts or {}
  local keys = opts.keys
  if keys == nil then
    keys = { open }
    if close ~= open then keys[2] = close end
  end
  local spec = { open = open, close = close }
  local desc = opts.desc or (open .. "…" .. close)
  for _, key in ipairs(keys) do
    check_text(key, "key")
    registry[key] = { open = open, close = close, desc = desc }
    define_objects(key, spec, desc)
  end
end

-- Every registered pair, sorted by key: `{ key, open, close, desc }` rows,
-- the tag entry with `tag = true` and no halves.
function iota.surround.pairs()
  local keys = {}
  for key in pairs(registry) do keys[#keys + 1] = key end
  table.sort(keys)
  local out = {}
  for i, key in ipairs(keys) do
    local r = registry[key]
    out[i] = { key = key, open = r.open, close = r.close, desc = r.desc, tag = r.tag }
  end
  return out
end

-- ── Resolving a pair argument ───────────────────────────────────────────────
-- A pair can be named by a registered key; by a tag written out
-- (`<div class="x">`, closed by `</div>`); by `t`, which means the enclosing
-- tag when finding and the tag asked for at the prompt when adding; or by a
-- spec table already resolved. A replay passes that table back so that the
-- user is not prompted twice.

local function tag_name(literal)
  return literal:match("^<%s*([%w:_%-]+)")
end

local function bad(message)
  return nil, { code = "no_pair", message = message }
end

-- `adding` says which side of the edit the pair is on: text to insert, which
-- a tag must spell out, or text to find, where `t` means any tag.
local function resolve(name, adding)
  if type(name) == "table" then return name end
  if type(name) ~= "string" or name == "" then return bad("surround: a pair is required") end
  local reg = registry[name]
  if reg and not reg.tag then return { open = reg.open, close = reg.close } end
  if reg and not adding then return { tag = true } end
  if reg then
    local typed = iota.prompt("Tag: ")
    if typed == nil or typed == "" then return nil end
    local bare = typed:gsub("^<", ""):gsub(">$", "")
    name = "<" .. bare .. ">"
  end
  local tag = tag_name(name)
  if tag and name:sub(1, 1) == "<" and name:sub(-1) == ">" then
    if adding then return { open = name, close = "</" .. tag .. ">" } end
    return { tag = true, name = tag }
  end
  return bad("surround: no pair named " .. name)
end

-- ── The edits ───────────────────────────────────────────────────────────────
-- Each runs through `iota.op.run`: one region per cursor against the pre-edit
-- text, one batch, one undo node. A delete and an insert at one offset are
-- listed delete first, which is the order the batch keeps for edits starting
-- at the same place. Carets collapse to each region's start and are moved by
-- the edits, so they end up on the first character inside the pair in every
-- case: after the opener when one is added or changed, and where the opener
-- was when it is deleted.
-- Failures are reported here, not by the commands, so a recipe calling the
-- functions directly gets the same message a command gives.

-- The region `add` surrounds when the caller gives none: the selection, else
-- the word under a collapsed caret, as `iw` would select it.
local function selection_or_word(buf, cur)
  if cur.anchor ~= cur.head then
    return { from = math.min(cur.anchor, cur.head), to = math.max(cur.anchor, cur.head) }
  end
  local from, to = iota.text.word_at(buf, cur.head, "word")
  return { from = from, to = to }
end

local function failed(err)
  if err then iota.message(err.message) end
  return nil, err
end

-- Report the cursors that had no enclosing pair; the batch still ran for
-- the others. Returns the error when no cursor had one.
local function report(spec, regions)
  local missing = 0
  for _, r in ipairs(regions) do
    if r.missing then missing = missing + 1 end
  end
  if missing == 0 then return nil end
  local what = "surround: no enclosing " .. describe(spec)
  if missing == #regions then return { code = "no_pair", message = what } end
  iota.message(("%s at %d of %d cursors"):format(what, missing, #regions))
  return nil
end

-- Surround each cursor's region — `region_fn(buf, cursor)`, default the
-- selection or the word — with `pair`. Returns the resolved pair, which a
-- replay passes back; `nil, err` for a pair that does not resolve, and nil
-- alone when a tag prompt was canceled.
function iota.surround.add(ctx, pair, region_fn)
  local spec, err = resolve(pair, true)
  if not spec then return failed(err) end
  iota.op.run(ctx, {
    apply = function(region)
      local from, to = region.from, region.to
      -- A linewise region ends after its last line's newline, or begins on
      -- the newline before its first; the halves go around the text itself.
      if region.linewise then
        local buf = ctx.buffer
        local from_line, to_line = iota.op.lines_of(buf, region)
        if from_line then
          from = buf:line_to_byte(from_line)
          to = buf:line_to_byte(to_line) + buf:line_content_len(to_line)
        end
      end
      return {
        { op = "insert", at = from, text = spec.open },
        { op = "insert", at = to, text = spec.close },
      }
    end,
  }, region_fn or selection_or_word)
  return spec
end

-- Replace the halves of the pair `from` enclosing each cursor with those of
-- `to`. Returns the resolved `to`; `nil, err` when `from` or `to` does not
-- resolve or no cursor is inside a `from` pair.
function iota.surround.change(ctx, from, to)
  local old, err = resolve(from, false)
  if not old then return failed(err) end
  local new, err2 = resolve(to, true)
  if not new then return failed(err2) end
  local regions
  iota.op.run(ctx, {
    apply = function(region)
      if region.missing then return {} end
      local close_at = region.to - region.close_len
      return {
        { op = "delete", start = region.from, ["end"] = region.from + region.open_len },
        { op = "insert", at = region.from, text = new.open },
        { op = "delete", start = close_at, ["end"] = region.to },
        { op = "insert", at = close_at, text = new.close },
      }
    end,
    collect = function(_ctx, found) regions = found end,
  }, region_of(old))
  local missing = report(old, regions)
  if missing then return failed(missing) end
  return new
end

-- Remove the halves of the pair enclosing each cursor. Returns true; `nil,
-- err` when the pair does not resolve or no cursor is inside one.
function iota.surround.delete(ctx, pair)
  local spec, err = resolve(pair, false)
  if not spec then return failed(err) end
  local regions
  iota.op.run(ctx, {
    apply = function(region)
      if region.missing then return {} end
      return {
        { op = "delete", start = region.from, ["end"] = region.from + region.open_len },
        { op = "delete", start = region.to - region.close_len, ["end"] = region.to },
      }
    end,
    collect = function(_ctx, found) regions = found end,
  }, region_of(spec))
  local missing = report(spec, regions)
  if missing then return failed(missing) end
  return true
end

-- ── Reading a pair as one key ───────────────────────────────────────────────
-- A recipe that takes the pair as a keystroke (`ds"`) needs the key after
-- the binding, whatever it is: the `surround-pair` state takes exactly one,
-- restores the state it was entered from, and passes the key to the
-- continuation. The state is exclusive, so a mode's or base's binding cannot
-- take the key, and it has no timeout, so it waits.

local reading = {}  -- view id → { fn, resting }

local function finish_read(ctx)
  local vid = ctx.view:id()
  local read = reading[vid]
  reading[vid] = nil
  -- A window that goes on with another buffer keeps the state without the read.
  ctx.view:set_state(read and read.resting or iota.state.__default)
  return read
end

iota.state.define("surround-pair", {
  exclusive = true,
  timeout = false,
  resting = function(view)
    local read = reading[view:id()]
    return read and read.resting
  end,
  keymaps = {
    ["<esc>"] = { run = function(ctx) finish_read(ctx) end, desc = "Cancel: no pair" },
    ["C-g"] = { run = function(ctx) finish_read(ctx) end, desc = "Cancel: no pair" },
  },
  fallback = function(ctx)
    local read = finish_read(ctx)
    if read then read.fn(ctx, ctx.key) end
  end,
})

-- Read the next key as a pair name and call `fn(ctx, key)` with it, back in
-- the state the view is in now (or `opts.resting`); <esc> cancels and calls
-- nothing. The vim recipe's `ds` and `cs` read their pairs with this.
function iota.surround.read(ctx, fn, opts)
  assert(type(fn) == "function", "surround.read: fn must be a function")
  reading[ctx.view:id()] = { fn = fn, resting = opts and opts.resting or iota.state.resting(ctx.view) }
  ctx.view:set_state("surround-pair")
end

-- ── The commands ────────────────────────────────────────────────────────────
-- Each takes its pairs as declared parameters, so a package that binds the
-- command name alone gets the prompts with no extra code.

iota.command.define("surround-add", function(ctx, pair)
  iota.surround.add(ctx, pair)
end, {
  desc = "Surround each selection, or the word at each caret, with a pair",
  params = { { "pair", prompt = "Pair: " } },
})

iota.command.define("surround-change", function(ctx, from, to)
  iota.surround.change(ctx, from, to)
end, {
  desc = "Change the pair enclosing each caret to another",
  params = { { "from", prompt = "From: " }, { "to", prompt = "To: " } },
})

iota.command.define("surround-delete", function(ctx, pair)
  iota.surround.delete(ctx, pair)
end, {
  desc = "Delete the pair enclosing each caret",
  params = { { "pair", prompt = "Pair: " } },
})

-- ── The shipped pairs ───────────────────────────────────────────────────────
iota.surround.register("(", ")", { keys = { "(", ")", "b" }, desc = "parentheses" })
iota.surround.register("[", "]", { desc = "brackets" })
iota.surround.register("{", "}", { keys = { "{", "}", "B" }, desc = "braces" })
iota.surround.register("<", ">", { desc = "angle brackets" })
iota.surround.register('"', '"', { desc = "double quotes" })
iota.surround.register("'", "'", { desc = "single quotes" })
iota.surround.register("`", "`", { desc = "backticks" })
registry["t"] = { tag = true, desc = "tag" }
define_objects("t", { tag = true }, "tag")
