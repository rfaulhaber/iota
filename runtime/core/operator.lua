-- iota standard library (core): the operator / motion / text-object framework.
--
-- This is the *toolbox* (keymap-state-mode.md §9, §13), not a paradigm. It
-- provides the registries and the per-cursor gather-then-apply mechanism
-- (multiple-cursor-semantics.md §4.1); a package (e.g. runtime/vim) supplies the
-- concrete motions/operators/states and decides the verb/object order. A
-- selection-first package may ignore the operator-pending pieces entirely and
-- build verbs over selections instead.

iota.motion = iota.motion or {}
iota.motion.__defs = iota.motion.__defs or {}
function iota.motion.define(name, fn) iota.motion.__defs[name] = fn end

iota.textobject = iota.textobject or {}
iota.textobject.__defs = iota.textobject.__defs or {}
function iota.textobject.define(name, fn) iota.textobject.__defs[name] = fn end

iota.operator = iota.operator or {}
iota.operator.__defs = iota.operator.__defs or {}
-- An operator is { apply = function(region, ctx) -> edits, after = state }.
function iota.operator.define(name, def) iota.operator.__defs[name] = def end

iota.op = iota.op or {}
iota.op.__pending = iota.op.__pending or {}   -- view id -> { operator, after, count }

-- Gather `region_fn` per cursor, run the pending operator, apply as one batch
-- (one undo node). Contract: __pending[view] holds { operator, after, count,
-- collect? }. If present, `collect(ctx, regions)` runs once on the *pre-edit*
-- regions (so yank/cut can grab text before a delete applies).
function iota.op.complete(ctx, region_fn)
  local pending = iota.op.__pending[ctx.view:id()]
  if not pending then return end
  local count = (pending.count or 1) * (ctx.count or 1)
  local regions, edits, carets = {}, {}, {}
  for i, cur in ipairs(ctx.view:cursors()) do
    local region = region_fn(ctx.buffer, cur, count)
    regions[i] = region
    carets[i] = region.from
    for _, e in ipairs(pending.operator(region, ctx)) do edits[#edits + 1] = e end
  end
  if pending.collect then pending.collect(ctx, regions) end
  ctx.view:apply_operator(edits, carets)
  iota.op.__pending[ctx.view:id()] = nil
  ctx.view:set_state(pending.after or "normal")
end

function iota.op.complete_motion(ctx, motion_name)
  iota.op.complete(ctx, function(buf, cur, count)
    local to, inclusive = iota.motion.__defs[motion_name](buf, cur.head, count)
    local lo, hi = math.min(cur.head, to), math.max(cur.head, to)
    if inclusive and hi < buf:len_bytes() then hi = buf:next_boundary(hi) or hi end
    return { from = lo, to = hi }
  end)
end

function iota.op.complete_textobject(ctx, name)
  iota.op.complete(ctx, function(buf, cur, _count)
    return iota.textobject.__defs[name](buf, cur.head)
  end)
end

-- The doubled operator key (`dd`, `cc`, `yy`): linewise over `count` lines. The
-- `linewise` flag rides the region so `collect`/paste can treat it as lines.
function iota.op.complete_linewise(ctx)
  iota.op.complete(ctx, function(buf, cur, count)
    local line = buf:byte_to_line(cur.head)
    local from = buf:line_to_byte(line)
    local last = line + count
    if last < buf:len_lines() then
      return { from = from, to = buf:line_to_byte(last), linewise = true }
    end
    if from > 0 then from = from - 1 end
    return { from = from, to = buf:len_bytes(), linewise = true }
  end)
end

function iota.op.enter(ctx, op_name)
  local op = iota.operator.__defs[op_name]
  iota.op.__pending[ctx.view:id()] = {
    operator = op.apply,
    collect = op.collect,
    after = op.after,
    count = ctx.count,
    name = op_name,
  }
  ctx.view:set_state("operator-pending")
end

function iota.op.cancel(ctx)
  iota.op.__pending[ctx.view:id()] = nil
  ctx.view:set_state("normal")
end

-- Plain (non-operator) movement: collapse every cursor to the motion target.
function iota.op.move(ctx, motion_name)
  local targets = {}
  for i, cur in ipairs(ctx.view:cursors()) do
    targets[i] = (iota.motion.__defs[motion_name](ctx.buffer, cur.head, ctx.count or 1))
  end
  ctx.view:apply_operator({}, targets)
end
