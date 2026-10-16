-- iota standard library (core): the operator / motion / text-object framework.
--
-- This is the *toolbox* (keymap-state-mode.org §9, §13), not a paradigm. It
-- provides the registries and the per-cursor gather-then-apply mechanism
-- (multiple-cursor-semantics.org §4.1); a package (e.g. runtime/vim) supplies the
-- concrete motions/operators/states and decides the verb/object order. A
-- selection-first package may ignore the operator-pending pieces entirely and
-- build verbs over selections instead.

-- Each registry keeps a `desc` beside its values, never inside them (the K-3
-- rule commands and bindings follow), in `__meta[name] = { desc }`, read by
-- `describe(name)` → `{ desc }` or nil. `opts.desc` on `define` sets it; the
-- help pages and the manual's tables are its consumers.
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
-- An operator is { apply = function(region, ctx) -> edits, after = state,
-- collect?, rest?, desc? }; `desc` is lifted out of the def into the meta.
function iota.operator.define(name, def)
  iota.operator.__defs[name] = def
  iota.operator.__meta[name] = { desc = def.desc }
end
function iota.operator.describe(name) return describe_in(iota.operator.__meta, name) end

iota.op = iota.op or {}
iota.op.__pending = iota.op.__pending or {}   -- view id -> { operator, collect, after, rest, count, register, name }

-- A motion is referenced by registered name *or* supplied directly as a closure.
-- Parameterized motions (vim's find-char, which captures its target char) have no
-- static name, so the motion-consuming seams below resolve either form. Neutral:
-- any package with argument-bearing motions rides this without a special case.
--
-- A motion may return a third value, `"linewise"` (vim's `gg`/`G`/`H`/`M`/`L`/
-- `j`/`k`): `region_motion` below expands it to whole lines; `move`/`extend`
-- simply ignore the extra return, since a plain movement or a selection head
-- has no use for line-shaped bounds.
local function motion_fn(motion)
  return type(motion) == "function" and motion or iota.motion.__defs[motion]
end

-- Whole lines `[from_line, to_line]` as a linewise region: the region spans
-- the start of `from_line` to the start of the line after `to_line`, or, when
-- `to_line` is the buffer's last line, eats the newline *before* `from_line`
-- instead (there being no following one to eat) so the line count still
-- drops by the right amount. Shared by `region_linewise` and `region_motion`.
local function whole_lines(buf, from_line, to_line)
  local from = buf:line_to_byte(from_line)
  local after = to_line + 1
  if after < buf:len_lines() then
    return { from = from, to = buf:line_to_byte(after), linewise = true }
  end
  if from > 0 then from = from - 1 end
  return { from = from, to = buf:len_bytes(), linewise = true }
end

-- The shared per-cursor gather-then-apply core. `op` is an operator def
-- ({ apply, collect?, after? }); `region_fn(buf, cur)` yields the region for one
-- cursor. Gathers every cursor's region against the *pre-edit* snapshot, runs
-- `op.apply` per cursor, applies the whole batch in one undo node, and (if set)
-- runs `op.collect(ctx, regions, region_fn)` once on the pre-edit regions (so
-- yank/cut can grab text before a delete applies). `region_fn` rides along for
-- an operator that defers its edit past this call — surround's add gathers its
-- region here, asks for the pair, and only then edits, re-gathering through
-- the same builder so a later replay finds the region at the cursor of the
-- moment. Used by operator-pending completion and by selection (visual) verbs
-- alike — verb→object and object→verb share it.
--
-- `after` is the resting state to switch to (a package concern); it is honored
-- only when set, so the neutral core imposes no paradigm's resting state — a
-- modeless package omits it and the state is left unchanged.
--
-- Carets rest at each region's start, remapped across the batch. An operator
-- whose caret rests elsewhere sets `rest(ctx, regions) -> targets`: run once
-- the batch has landed, it returns post-edit positions per cursor (vim's
-- `>>` rests on the first non-blank; a linewise region on the buffer's last
-- line starts on the preceding newline, which is the wrong line to rest on).
function iota.op.run(ctx, op, region_fn)
  local regions, edits, carets = {}, {}, {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local region = region_fn(ctx.buffer, cur)
    regions[i] = region
    carets[i] = region.from
    for _, e in ipairs(op.apply(region, ctx)) do edits[#edits + 1] = e end
  end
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
-- count)`. Composes operator count × motion count, and carries the operator's
-- register selection into the completing keystroke's ctx (`"adw`: the register
-- arrived with `d`, the region arrives with `w`), then defers to `run`.
function iota.op.complete(ctx, region_fn)
  local pending = iota.op.__pending[ctx.view:id()]
  if not pending then return end
  local count = (pending.count or 1) * (ctx.count or 1)
  if ctx.register == nil then ctx.register = pending.register end
  local op = { apply = pending.operator, collect = pending.collect, after = pending.after, rest = pending.rest }
  iota.op.__pending[ctx.view:id()] = nil
  iota.op.run(ctx, op, function(buf, cur) return region_fn(buf, cur, count) end)
end

-- Apply operator `op_name` to each cursor's *selection* (object→verb, as in vim
-- visual or kakoune). Selections are half-open `[min(anchor,head), max)`: the
-- head is a boundary, as everywhere else. A package that wants vim's
-- inclusive-of-the-head feel grows the head a char when it enters its selection
-- state (see the vim `v` binding), so the inclusivity policy stays in the package.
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
  -- a boolean) with no relation to line-shaped bounds.
  if linewise == "linewise" then
    local from_line = buf:byte_to_line(math.min(cur.head, to))
    local to_line = buf:byte_to_line(math.max(cur.head, to))
    return whole_lines(buf, from_line, to_line)
  end
  local lo, hi = math.min(cur.head, to), math.max(cur.head, to)
  if inclusive and hi < buf:len_bytes() then hi = buf:next_boundary(hi) or hi end
  return { from = lo, to = hi }
end

function iota.op.region_textobject(buf, cur, name)
  return iota.textobject.__defs[name](buf, cur.head)
end

-- The doubled operator key (`dd`, `cc`, `yy`): linewise over `count` lines. The
-- `linewise` flag rides the region so `collect`/paste can treat it as lines.
function iota.op.region_linewise(buf, cur, count)
  local line = buf:byte_to_line(cur.head)
  return whole_lines(buf, line, line + count - 1)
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
-- head one boundary past it so that char is covered — mirroring complete_motion.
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
