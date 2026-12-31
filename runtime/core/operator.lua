-- iota standard library (core): the operator / motion / text-object framework.
--
-- This is the *toolbox* (keymap-state-mode.org §9, §13), not a paradigm. It
-- provides the registries and the per-cursor gather-then-apply mechanism
-- (multiple-cursor-semantics.org §4.1); a package (e.g. runtime/vim) supplies the
-- concrete motions/operators/states and decides the verb/object order. A
-- selection-first package may ignore the operator-pending pieces entirely and
-- build verbs over selections instead.

-- Each registry keeps a `desc` beside its values, never inside them (the K-3
-- rule that commands and bindings follow), in `__meta[name] = { desc }`.
-- `describe(name)` reads it, returning `{ desc }` or nil. `opts.desc` on
-- `define` sets it, and the help pages and the manual's tables read it.
local function describe_in(meta, name)
  local m = meta[name]
  return m and { desc = m.desc } or nil
end

iota.motion = iota.motion or {}
iota.motion.__defs = iota.motion.__defs or {}
iota.motion.__meta = iota.motion.__meta or {}
-- A motion is `function(buf, head, count) -> to, inclusive[, "linewise"]`;
-- `opts`: `{ desc }`.
function iota.motion.define(name, fn, opts)
  iota.motion.__defs[name] = fn
  iota.motion.__meta[name] = { desc = opts and opts.desc or nil }
end
function iota.motion.describe(name) return describe_in(iota.motion.__meta, name) end

iota.textobject = iota.textobject or {}
iota.textobject.__defs = iota.textobject.__defs or {}
iota.textobject.__meta = iota.textobject.__meta or {}
-- A text object is `function(buf, head) -> region`; `opts`: `{ desc }`.
function iota.textobject.define(name, fn, opts)
  iota.textobject.__defs[name] = fn
  iota.textobject.__meta[name] = { desc = opts and opts.desc or nil }
end
function iota.textobject.describe(name) return describe_in(iota.textobject.__meta, name) end

iota.operator = iota.operator or {}
iota.operator.__defs = iota.operator.__defs or {}
iota.operator.__meta = iota.operator.__meta or {}
-- An operator is { apply = function(region, ctx, regions) -> edits, after =
-- state, collect?, rest?, desc? }, `regions` being every cursor's; `desc` is lifted out of the def into the meta.
function iota.operator.define(name, def)
  iota.operator.__defs[name] = def
  iota.operator.__meta[name] = { desc = def.desc }
end
function iota.operator.describe(name) return describe_in(iota.operator.__meta, name) end

iota.op = iota.op or {}
iota.op.__pending = iota.op.__pending or {}   -- view id -> { operator, collect, after, rest, count, register, name }

-- A motion is referenced by registered name *or* supplied directly as a closure.
-- Parameterized motions (vim's find-char, which captures its target char) have no
-- static name, so the functions below that take a motion resolve either form.
-- This is paradigm-neutral: any package with argument-bearing motions can use
-- it without a special case.
--
-- A motion may return a third value, `"linewise"` (vim's `gg`/`G`/`H`/`M`/`L`/
-- `j`/`k`): `region_motion` below expands it to whole lines; `move`/`extend`
-- simply ignore the extra return, since a plain movement or a selection head
-- has no use for whole-line bounds.
local function motion_fn(motion)
  return type(motion) == "function" and motion or iota.motion.__defs[motion]
end

-- Whole lines `[from_line, to_line]` as a linewise region. The region spans
-- from the start of `from_line` to the start of the line after `to_line`. When
-- `to_line` is the buffer's last line there is no following newline, so the
-- region takes the newline *before* `from_line` and the line count still drops
-- by the right amount. `to_line` may run past the end: the region stops at the
-- last line, and the empty line after a final newline does not count as one,
-- so an over-long count takes the text and leaves that newline.
--
-- The region records its lines (`from_line`, `to_line`) beside its bytes,
-- because the bytes alone are ambiguous: a `from` on a newline is either the
-- newline taken before the first line or an empty first line of the region's
-- own.
function iota.op.region_lines(buf, from_line, to_line)
  local last = buf:len_lines() - 1
  if from_line < last and buf:line_content_len(last) == 0 then last = last - 1 end
  to_line = math.min(to_line, last)
  local from = buf:line_to_byte(from_line)
  local to
  if to_line + 1 < buf:len_lines() then
    to = buf:line_to_byte(to_line + 1)
  else
    -- One boundary, not one byte: the newline may be a CRLF.
    if from > 0 then from = buf:prev_boundary(from) or 0 end
    to = buf:len_bytes()
  end
  return { from = from, to = to, linewise = true, from_line = from_line, to_line = to_line }
end

-- The lines a region touches, first and last, or nil for a region that holds
-- nothing. A linewise region returns the lines it records. For one built by
-- hand from bytes alone, a `from` that is not a line start is taken to be the
-- newline before its first line.
function iota.op.lines_of(buf, region)
  if region.from_line then return region.from_line, region.to_line end
  if region.to <= region.from then return nil end
  local from_line = buf:byte_to_line(region.from)
  local to_line = buf:byte_to_line(buf:prev_boundary(region.to) or region.from)
  if region.linewise and region.from ~= buf:line_to_byte(from_line) then
    from_line = from_line + 1
  end
  return from_line, math.max(from_line, to_line)
end

-- Where a caret collapsed onto `region` rests: its start. For a linewise
-- region that is the start of its first line, which differs from `from` when
-- the region takes in the newline before it.
local function region_rest(buf, region)
  local from_line = region.linewise and iota.op.lines_of(buf, region)
  return from_line and buf:line_to_byte(from_line) or region.from
end

-- Overlapping deletes as their union; a batch that also inserts is returned
-- as it came. The engine keeps one of two overlapping edits, which is right
-- for replacements but would leave behind text a delete was asked to remove.
local function union_deletes(edits)
  for _, e in ipairs(edits) do
    if e.op ~= "delete" then return edits end
  end
  table.sort(edits, function(a, b) return a.start < b.start end)
  local out = {}
  for _, e in ipairs(edits) do
    local prev = out[#out]
    if prev and e.start < prev["end"] then
      prev["end"] = math.max(prev["end"], e["end"])
    else
      out[#out + 1] = { op = "delete", start = e.start, ["end"] = e["end"] }
    end
  end
  return out
end

-- The shared per-cursor gather-then-apply core. `op` is an operator def
-- ({ apply, collect?, after? }); `region_fn(buf, cur)` yields the region for one
-- cursor. Gathers every cursor's region against the *pre-edit* snapshot, runs
-- `op.apply` per cursor, applies the whole batch in one undo node, and (if set)
-- runs `op.collect(ctx, regions, region_fn)` once on the pre-edit regions (so
-- yank/cut can grab text before a delete applies). `region_fn` is passed to
-- `collect` for an operator that defers its edit past this call: surround's
-- add gathers its region here, asks for the pair, and only then edits. It
-- re-gathers through the same builder, so a later replay finds the region at
-- wherever the cursor is then. Used by operator-pending completion and by
-- selection (visual) verbs alike, so verb-object and object-verb order both go
-- through it.
--
-- `after` is the resting state to switch to (a package concern); it is honored
-- only when set, so the neutral core imposes no paradigm's resting state. A
-- modeless package omits it and the state is left unchanged.
--
-- Carets rest at each region's start (for whole lines, the start of the first
-- one), remapped across the batch. An operator whose caret rests elsewhere
-- sets `rest(ctx, regions) -> targets`: run once the batch has landed, it
-- returns post-edit positions per cursor (vim's `>>` rests on the first
-- non-blank).
--
-- Cursors whose regions coincide (two in one word, or inside one pair) are
-- one application of the operator, not two: an `apply` that inserts would
-- otherwise insert once per cursor at the same place. Deletes that overlap
-- without coinciding remove everything any of them covers.
function iota.op.run(ctx, op, region_fn)
  local regions, edits, carets, applied = {}, {}, {}, {}
  for i, cur in ipairs(ctx.view:cursors()) do
    regions[i] = region_fn(ctx.buffer, cur)
    carets[i] = region_rest(ctx.buffer, regions[i])
  end
  for _, region in ipairs(regions) do
    local span = region.from .. ":" .. region.to
    if not applied[span] then
      applied[span] = true
      for _, e in ipairs(op.apply(region, ctx, regions)) do edits[#edits + 1] = e end
    end
  end
  edits = union_deletes(edits)
  if op.collect then op.collect(ctx, regions, region_fn) end
  ctx.view:apply_operator(edits, carets)
  if op.rest then ctx.view:apply_operator({}, op.rest(ctx, regions)) end
  if op.after then ctx.view:set_state(op.after) end
end

-- The operator pending on `ctx`'s view, read-only: `{ name, count, register }`,
-- or nil when none is. For a key that completes the pending operator in a way
-- the operator-pending map does not know (an extension's object), or that
-- means something different after each operator (surround's `s` after `y`,
-- `c` and `d`).
function iota.op.pending(ctx)
  local p = iota.op.__pending[ctx.view:id()]
  if not p then return nil end
  return { name = p.name, count = p.count, register = p.register }
end

-- Complete the pending operator (set by `enter`) with `region_fn(buf, cur,
-- count)`. Composes operator count × motion count, and copies the operator's
-- register selection into the completing keystroke's ctx (`"adw`: the register
-- arrived with `d`, the region arrives with `w`), then defers to `run`.
function iota.op.complete(ctx, region_fn)
  local pending = iota.op.__pending[ctx.view:id()]
  if not pending then return end
  local count = (pending.count or 1) * (ctx.count or 1)
  if ctx.register == nil then ctx.register = pending.register end
  local op = { apply = pending.operator, collect = pending.collect, after = pending.after, rest = pending.rest }
  iota.op.__pending[ctx.view:id()] = nil
  -- A motion or an operator that raises must not leave the view waiting for a
  -- motion with no operator to give it to.
  local ok, err = pcall(iota.op.run, ctx, op,
    function(buf, cur) return region_fn(buf, cur, count) end)
  if not ok then
    iota.op.cancel(ctx)
    error(err, 0)
  end
end

-- Apply operator `op_name` to each cursor's *selection* (object→verb, as in vim
-- visual or kakoune). Selections are half-open `[min(anchor,head), max)`: the
-- head is a boundary, as everywhere else. A package that wants vim's behavior,
-- where the selection includes the character at the head, grows the head a
-- char when it enters its selection state (see the vim `v` binding), so the
-- inclusivity policy stays in the package.
function iota.op.apply_selection(ctx, op_name)
  local op = iota.operator.__defs[op_name]
  iota.op.run(ctx, op, function(_buf, cur)
    return { from = math.min(cur.anchor, cur.head), to = math.max(cur.anchor, cur.head) }
  end)
end

-- Region builders (pure): map one cursor to the region a motion / text object /
-- linewise count covers. Exposed so callers (operator completion, `.`-repeat
-- replay) reconstruct the region at the current cursor without duplicating this.
function iota.op.region_motion(buf, cur, motion, count)
  local to, inclusive, linewise = motion_fn(motion)(buf, cur.head, count)
  -- The sentinel is the literal string, not mere truthiness: some motions
  -- (vim's find-char) already return a third value of their own (`found`,
  -- a boolean) with no relation to whole-line bounds.
  if linewise == "linewise" then
    local from_line = buf:byte_to_line(math.min(cur.head, to))
    local to_line = buf:byte_to_line(math.max(cur.head, to))
    return iota.op.region_lines(buf, from_line, to_line)
  end
  local lo, hi = math.min(cur.head, to), math.max(cur.head, to)
  if inclusive and hi < buf:len_bytes() then hi = buf:next_boundary(hi) or hi end
  return { from = lo, to = hi }
end

function iota.op.region_textobject(buf, cur, name)
  return iota.textobject.__defs[name](buf, cur.head)
end

-- The doubled operator key (`dd`, `cc`, `yy`): linewise over `count` lines. The
-- `linewise` flag is set on the region so `collect`/paste can treat it as
-- lines.
function iota.op.region_linewise(buf, cur, count)
  local line = buf:byte_to_line(cur.head)
  return iota.op.region_lines(buf, line, line + count - 1)
end

function iota.op.complete_motion(ctx, motion)
  iota.op.complete(ctx, function(buf, cur, count)
    return iota.op.region_motion(buf, cur, motion, count)
  end)
end

function iota.op.complete_textobject(ctx, name)
  iota.op.complete(ctx, function(buf, cur, _count)
    return iota.op.region_textobject(buf, cur, name)
  end)
end

function iota.op.complete_linewise(ctx)
  iota.op.complete(ctx, function(buf, cur, count)
    return iota.op.region_linewise(buf, cur, count)
  end)
end

function iota.op.enter(ctx, op_name)
  local op = iota.operator.__defs[op_name]
  iota.op.__pending[ctx.view:id()] = {
    operator = op.apply,
    collect = op.collect,
    after = op.after,
    rest = op.rest,
    count = ctx.count,
    register = ctx.register,
    name = op_name,
  }
  ctx.view:set_state("operator-pending")
end

function iota.op.cancel(ctx)
  iota.op.__pending[ctx.view:id()] = nil
  ctx.view:set_state("normal")
end

-- Plain (non-operator) movement: collapse every cursor to the motion target.
function iota.op.move(ctx, motion)
  local fn = motion_fn(motion)
  local targets = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    targets[i] = (fn(ctx.buffer, cur.head, ctx.count or 1))
  end
  ctx.view:apply_operator({}, targets)
end

-- Selection-extending movement: move every cursor's head to the motion target,
-- leaving anchors in place (visual mode / selection grow). An *inclusive* motion
-- (e.g. vim `e`) lands on its last char; since selections are half-open, grow the
-- head one boundary past it so that char is covered, as complete_motion does.
function iota.op.extend(ctx, motion)
  local fn = motion_fn(motion)
  local targets = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local to, inclusive = fn(ctx.buffer, cur.head, ctx.count or 1)
    if inclusive and to < ctx.buffer:len_bytes() then to = ctx.buffer:next_boundary(to) or to end
    targets[i] = to
  end
  ctx.view:extend(targets)
end

-- Turn `count` pages of a view whose lines wrap, `step` lines at a time or whole
-- ones, with the caret on `line`. Returns the caret's line, the end of it to be
-- at ("start", "end" or nil for any column) and the line to show the text from.
-- `first` and `height` are of the page to turn.
--
-- No row may be passed over, and all that is known here is which lines have any
-- row in the window. The last of them can be cut off, so a page down begins with
-- it. The caret goes to its start, because the window has to show the caret and
-- could not begin there for one many rows into the line. The first line can be
-- cut off too, by any number of rows, so a page up ends with it. The caret goes
-- to its end, because a window asked to begin far above comes down to the caret
-- and stops, with the whole line in it.
--
-- That is known of the page on screen. For the ones after it, a count takes
-- every page to have as many lines.
local function turn_page(first, height, line, last, down, step, count)
  -- The empty line at the end of the text can be on screen, even alone, and
  -- vim's `last` is the one before it.
  local bottom = first + height - 1
  local by = step or height
  local at, from
  for _ = 1, count do
    line = math.max(first, math.min(line, bottom))
    if down and bottom >= last then
      line = math.min(line + by, last)
      return line, line == last and "end" or nil, first
    elseif down then
      first = first == bottom and first + 1 or math.min(first + by, bottom)
      line = math.max(first, math.min(line + by, bottom))
      bottom = first + height - 1
      at, from = line == first and "start" or nil, first
    elseif first == 0 then
      line = math.max(line - by, 0)
      return line, line == 0 and "start" or nil, 0
    else
      -- One line that fills the window has had its turn.
      local stop = first == bottom and first - 1 or first
      line = math.max(line - by, stop)
      at = line == stop and "end" or nil
      from = step and math.max(first - step, 0) or 0
      bottom = step and from + height - 1 or stop
      first = step and from or math.max(stop - height + 1, 0)
    end
  end
  return line, at, from
end

-- The motion that pages through a view whose lines wrap, or nil when they do
-- not: a page is a number of lines then, which is for the package to choose.
-- `opts.lines` scrolls by so many lines instead, `opts.last(buf)` names the last
-- line the caret may be on, and with `opts.on_char` the end of a line is its last
-- character, not the place after it. The primary cursor turns the page and the
-- others move by as many lines. `opts.head(buf, cur)` is the `head` the motion
-- is given for a cursor, when that is not `cur.head`.
--
-- Unlike other motions it scrolls the windows, unless an operator is pending:
-- that takes the text up to where the caret would go and leaves the caret. Going
-- up it takes the whole of the line that would be last on the page, so it stops
-- at the start of that and not at the end, and a caret that is there already
-- takes the line above.
function iota.op.page_motion(ctx, down, opts)
  opts = opts or {}
  local view = ctx.view
  if not view:viewport().wraps then return nil end
  local scrolls = iota.op.pending(ctx) == nil

  -- Turn the page for the press that gives one of `cursors` the head `head`.
  local function press(buf, head, count)
    local cursors = view:cursors()
    local lead, caret = head, nil
    for _, cur in ipairs(cursors) do
      if cur.primary then
        caret = cur.head
        if #cursors > 1 then lead = opts.head and opts.head(buf, cur) or cur.head end
      end
    end
    local lead_line = buf:byte_to_line(lead)
    local last = opts.last and opts.last(buf) or buf:len_lines() - 1
    last = math.max(last, lead_line)

    local shown = view:viewport()
    local first, height = shown.next_top_line, shown.height
    -- A selection of whole lines has its caret on the line after the head. When
    -- there is nothing else on screen, the caret is at the bottom already, and
    -- the head's line has had its turn.
    local below = buf:byte_to_line(caret)
    if not down and below > lead_line and first >= lead_line and first + height - 1 == below then
      first, height = lead_line, 1
    end
    local line, at, from = turn_page(first, height, lead_line, last, down, opts.lines, opts.lines and 1 or count)
    if scrolls then
      view:show_from(from)
    elseif not down then
      if at == "end" then at = "start" end
      -- From there itself it would take nothing.
      if at == "start" and line > 0 and lead == buf:line_to_byte(line) then line = line - 1 end
    end
    return {
      lead = lead, line = line, at = at, by = line - lead_line, last = last,
      left = #cursors, thread = coroutine.running(),
    }
  end

  -- A motion is called for one cursor after the other, and the first call turns
  -- the page for all of them. `.` calls the one it kept again, in a command of its
  -- own, and a command can run one twice.
  local turned
  return function(buf, head, count)
    if not turned or turned.left == 0 or turned.thread ~= coroutine.running() then
      turned = press(buf, head, count)
    end
    turned.left = turned.left - 1
    local line, at = turned.line, turned.at
    local head_line = buf:byte_to_line(head)
    if head ~= turned.lead then
      line, at = math.max(0, math.min(head_line + turned.by, math.max(turned.last, head_line))), nil
    end
    local start, len = buf:line_to_byte(line), buf:line_content_len(line)
    if at == "start" then return start, false end
    if at == "end" and opts.on_char and scrolls and len > 0 then
      return buf:prev_boundary(start + len), false
    end
    local col = at == "end" and len or math.min(head - buf:line_to_byte(head_line), len)
    return buf:snap_to_boundary(start + col), false
  end
end
