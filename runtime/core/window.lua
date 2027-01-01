-- iota standard library (core): the neutral window / split-tree manager.
--
-- Mechanism/policy split (docs/tui.org): *which* views exist, how rects
-- reach the client, and what renders are the server's job. *How* windows are
-- arranged (the split-tree shape, even-split geometry, and focus cycling) is
-- paradigm policy and is defined here. This is a neutral tool
-- (docs/keymap-state-mode.org): vim binds `C-w s`/`C-w v`/etc. to the commands
-- below, the emacs package binds `C-x 2`, and both drive the same tree.
--
-- Per-client trees: windows are independent per connection by default
-- (DESIGN §3.2), so every tree keys on `ctx.client`. A client's tree is seeded
-- lazily from `ctx.view` (its focused view) as the sole leaf on first use.
--
-- The tree has two shapes of node:
--   leaf     = { view = <ViewHandle> }
--   internal = { dir = "h"|"v", children = { <node>, ... }, weights = { <n>, ... } }
-- `dir` "h" stacks children (divides height); "v" places them side by side
-- (divides width). `weights` parallels `children`: child i's share of
-- the parent's axis is weights[i] / sum. An absent array means all-1s, the
-- even split every tree starts with.

iota.window = iota.window or {}  -- `__emit` is installed in Rust (ui::install)

iota.hook.declare("view-closed", {
  desc = "A view was closed; snapshot (its path and cursors) is present when its last position is known",
  payload = { "view", "snapshot" },
})

-- client id -> { root = <node>, focus = <leaf>, owner = <workspace> }
local trees = {}
local alternate = {}  -- view id -> the buffer handle that view's window showed before

local function is_leaf(node)
  return node.view ~= nil
end

-- Collect every leaf under `node` in tree order (children left to right), the
-- order both the geometry walk and focus cycling follow.
local function collect_leaves(node, out)
  out = out or {}
  if is_leaf(node) then
    out[#out + 1] = node
  else
    for _, child in ipairs(node.children) do collect_leaves(child, out) end
  end
  return out
end

-- The parent of `node` within `root` plus its index in the parent's children,
-- or nil when `node` is the root itself.
local function find_parent(root, node)
  if is_leaf(root) then return nil end
  for i, child in ipairs(root.children) do
    if child == node then return root, i end
    local p, idx = find_parent(child, node)
    if p then return p, idx end
  end
  return nil
end

-- A node's weights, materialized to parallel `children` (all-1s when absent)
-- so mutations can index them without nil checks.
local function weights_of(node)
  local w = node.weights
  if not w then
    w = {}
    for i = 1, #node.children do w[i] = 1 end
    node.weights = w
  end
  return w
end

-- Walk the tree, dividing each node's rect along its axis by normalized
-- weights, appending one `{ view, fx, fy, fw, fh }` window per leaf.
-- Fractions of the drawable area in 0..1: the server multiplies them
-- by the client's cell size.
local function layout_windows(node, fx, fy, fw, fh, out)
  if is_leaf(node) then
    out[#out + 1] = { view = node.view, fx = fx, fy = fy, fw = fw, fh = fh }
    return out
  end
  local weights = node.weights
  local total = 0
  for i = 1, #node.children do total = total + (weights and weights[i] or 1) end
  local at = 0
  for i, child in ipairs(node.children) do
    local share = (weights and weights[i] or 1) / total
    if node.dir == "v" then
      layout_windows(child, fx + at * fw, fy, share * fw, fh, out)
    else
      layout_windows(child, fx, fy + at * fh, fw, share * fh, out)
    end
    at = at + share
  end
  return out
end

-- Clients `__forget_client` has dropped. A command of theirs still parked
-- across the detach resumes into `tree_for`, which would seed a new tree and
-- open views that the server, having no session for them, never closes.
-- Connection ids are not reused, so a departed client stays departed.
local departed = {}

function iota.window.is_departed(client)
  return departed[client] == true
end

-- Each client's latest layout emit, as a sequence number, which tells the
-- latest windows of a workspace, and the client whose command came last.
local laid_out = {}
local layout_sequence = 0

-- The workspace whose windows `t` holds: the one its client switched to last,
-- else the one of the buffer it began with. Opening another project's file in a
-- window does not change it, or that one window would count as the other
-- project's layout.
local function owner_of(t)
  if not iota.workspace then return nil end
  if t.owner then
    for _, ws in ipairs(iota.workspace.list()) do
      if ws == t.owner then return ws end
    end
  end
  local view = t.focus.view
  t.owner = view:is_open() and iota.workspace.of(view:buffer()) or nil
  return t.owner
end

-- The last window tree each workspace had, per workspace id (`shown_in`) and
-- per client and workspace id (`shown_by`): what its session records when no
-- client has it on screen, and what a client gets back when it returns to it. A
-- node is `{ dir, children, weights }` or `{ buffer, leaf }`, with `leaf` the
-- window's own node. Buffers rather than paths, because a window's file can be
-- loaded into the buffer it already shows. The root also has `workspace`,
-- `focus` (a leaf) and `sequence`, when its client was laid out.
local shown_in = {}
local shown_by = {}

local function buffers_in(node)
  if is_leaf(node) then
    return { leaf = node, buffer = node.view:is_open() and node.view:buffer() or nil }
  end
  local weights, children, copied = weights_of(node), {}, {}
  for i, child in ipairs(node.children) do
    children[i] = buffers_in(child)
    copied[i] = weights[i]
  end
  return { dir = node.dir, children = children, weights = copied }
end

-- Record `t` as the windows of its workspace, and return the record. A tree
-- that was only `seeded` has never been laid out, so it does not displace what
-- the workspace last had.
local function remember_shown(client, t, seeded)
  local ws = owner_of(t)
  if not ws then return nil end
  local tree = buffers_in(t.root)
  tree.workspace, tree.focus, tree.sequence = ws, t.focus, laid_out[client] or 0
  local id = ws:id()
  if not (seeded and shown_in[id]) then shown_in[id] = tree end
  shown_by[client] = shown_by[client] or {}
  shown_by[client][id] = tree
  return tree
end

-- Give `client` the one window `view`, returning its tree.
local function seed(client, view)
  local leaf = { view = view }
  local t = { root = leaf, focus = leaf }
  trees[client] = t
  remember_shown(client, t, true)
  return t
end

-- Seed a client's tree from its focused view on first use, returning the tree.
-- Raises for a departed client.
local function tree_for(ctx)
  local t = trees[ctx.client]
  if not t then
    if departed[ctx.client] then
      error("window: client " .. tostring(ctx.client) .. " has departed", 0)
    end
    t = seed(ctx.client, ctx.view)
  end
  return t
end

-- This module loads before `core/session.lua`, so its hooks are optional.
local function touch_session(ws)
  if iota.session then iota.session.__touch(ws) end
end

-- Recompute `client`'s fractional layout and hand it to the server. Used
-- by itself for windows whose buffer closes, which does not make their client the
-- one laid out most recently.
local function send_layout(client, t)
  iota.window.__emit(client, t.focus.view, layout_windows(t.root, 0, 0, 1, 1, {}))
end

-- Called after every mutation; the server diffs visibility, closes orphaned
-- views, and paints.
local function emit_tree(client, t)
  layout_sequence = layout_sequence + 1
  laid_out[client] = layout_sequence
  remember_shown(client, t)
  touch_session(owner_of(t))
  send_layout(client, t)
end

local function emit(ctx, t)
  emit_tree(ctx.client, t)
end

-- ── Cursor sets: layout snapshots and the position store ────────────────────
-- A cursor set is passed around as rows shaped like `view:cursors()`'s,
-- without the `false` flags: `{ anchor, head, kind, primary = true }`. A
-- layout snapshot includes them (`save` with `cursors`), and the position
-- store keeps them:
-- when a window stops showing a view its buffer's cursor set is held as
-- marks, so edits made through other views remap it, and the next window to
-- show the buffer starts from it.

local function cursor_rows(view)
  local rows = {}
  for i, cur in ipairs(view:cursors()) do
    rows[i] = { anchor = cur.anchor, head = cur.head, kind = cur.kind, primary = cur.primary or nil }
  end
  return rows
end
iota.window.__cursor_rows = cursor_rows

-- `rows` as selections valid in `buf` as it is now, and the primary's index;
-- nil when no row was usable. They may describe an older text than the buffer
-- holds (a session's, a closed window's, the text before a reload), so each
-- offset is clamped to the buffer and moved back to a character boundary,
-- which `set_selections` requires.
local function place_rows(buf, rows)
  buf:sync()
  local len = buf:len_bytes()
  local function place(offset)
    if math.type(offset) ~= "integer" then return nil end
    offset = math.max(0, math.min(offset, len))
    while offset > 0 and not buf:is_char_boundary(offset) do offset = offset - 1 end
    return offset
  end
  local selections, primary = {}, 1
  for _, row in ipairs(rows) do
    local anchor, head = place(row.anchor), place(row.head)
    if anchor and head then
      selections[#selections + 1] = { anchor = anchor, head = head, kind = row.kind }
      if row.primary then primary = #selections end
    end
  end
  if #selections == 0 then return nil end
  return selections, primary
end

-- view id -> `{ wanted, placed, version }` for a view whose text was too short
-- for the rows it was given: those rows, the ones it got, and the buffer version
-- they were placed at.
local displaced = {}

iota.hook.add("view-closed", function(ev)
  if ev and ev.view then displaced[ev.view:id()] = nil end
end, { id = "window.displaced.view-closed" })

local function same_rows(a, b)
  if #a ~= #b then return false end
  for i, row in ipairs(a) do
    if row.anchor ~= b[i].anchor or row.head ~= b[i].head then return false end
  end
  return true
end

-- Put `rows` on `view`, placed as above. Returns whether any row was usable.
local function apply_cursors(view, rows)
  local buf = view:buffer()
  local selections, primary = place_rows(buf, rows)
  if not selections then return false end
  view:set_selections(selections, primary)
  displaced[view:id()] = not same_rows(selections, rows)
      and { wanted = rows, placed = cursor_rows(view), version = buf:version() }
    or nil
  return true
end
iota.window.__apply_cursors = apply_cursors

-- The rows `view` was last given when the text could not hold them and neither
-- it nor the cursors have changed since; otherwise the cursors as they are. A
-- recovery puts back the longer text a session's positions were taken in, and
-- the file on disk has only cut them short.
function iota.window.__wanted_cursors(view)
  local now, held = cursor_rows(view), displaced[view:id()]
  if held and held.version == view:buffer():version() and same_rows(held.placed, now) then
    return held.wanted
  end
  return now
end

-- buffer id -> the cursor set a window last left it with:
-- `{ primary = <index>, cursors = { { anchor = <mark>, head = <mark>, kind } } }`.
local last_pos = {}

local function free_held(held)
  for _, cur in ipairs(held.cursors) do
    pcall(function() cur.anchor:free() end)
    pcall(function() cur.head:free() end)
  end
end

-- The held set as rows at the marks' current offsets, or nil when one no
-- longer resolves.
local function held_rows(held)
  local rows = {}
  for i, cur in ipairs(held.cursors) do
    local ok_anchor, anchor = pcall(function() return cur.anchor:position() end)
    local ok_head, head = pcall(function() return cur.head:position() end)
    if not (ok_anchor and ok_head) then return nil end
    rows[i] = { anchor = anchor, head = head, kind = cur.kind, primary = i == held.primary or nil }
  end
  return rows
end

-- The rows held for `buf`, left in place: what a session save reads for a
-- buffer no window shows.
function iota.window.__held_cursors(buf)
  local held = last_pos[buf:id()]
  return held and held_rows(held) or nil
end

-- Hold `rows` (offsets valid in `buf` now) as the buffer's remembered cursor
-- set, freeing the marks of the set it replaces.
local function hold_rows(buf, rows)
  local id = buf:id()
  if last_pos[id] then free_held(last_pos[id]) end
  local held = { primary = 1, cursors = {} }
  for i, row in ipairs(rows) do
    local head = buf:create_mark(row.head)
    -- A collapsed caret needs one mark for both ends.
    local anchor = row.anchor == row.head and head or buf:create_mark(row.anchor)
    held.cursors[i] = { anchor = anchor, head = head, kind = row.kind }
    if row.primary then held.primary = i end
  end
  last_pos[id] = held
end

local function remember_position(view)
  hold_rows(view:buffer(), view:cursors())
end

-- Start `view`, new on `buf`, from where a window last left `buf`: the held
-- marks first, else the session's position for the buffer's file.
local function restore_position(view, buf)
  local id = buf:id()
  local held = last_pos[id]
  local rows
  if held then
    last_pos[id] = nil
    rows = held_rows(held)
    free_held(held)
  elseif iota.session then
    local path = buf:file_path()
    rows = path and iota.session.positions.lookup(path)
  end
  if rows then apply_cursors(view, rows) end
end

-- Split the focused window, showing a new view on `buffer` (the focused
-- window's buffer when omitted). `dir` is "h" (stacked, `:split`) or "v"
-- (side by side, `:vsplit`). The new window is inserted as the focused
-- leaf's sibling and becomes focused (vim behavior). Returns the new view,
-- so callers that split onto another buffer (the project-search results
-- window) can keep using it.
function iota.window.split(ctx, dir, buffer)
  local t = tree_for(ctx)
  local leaf = { view = iota.open_view(buffer or ctx.buffer) }
  -- A fresh view starts in the core default state; the new window should feel
  -- like the one it split from (vim: normal stays normal; cua: insert stays
  -- insert). State inheritance is the paradigm-neutral rule.
  leaf.view:set_state(ctx.view:state())
  local parent, idx = find_parent(t.root, t.focus)
  if not parent then
    -- The focused leaf is the whole tree: wrap it and the newcomer in a fresh
    -- split. New window first, so it is above (`h`) / left (`v`) as in vim.
    t.root = { dir = dir, children = { leaf, t.focus }, weights = { 1, 1 } }
  elseif parent.dir == dir then
    -- New sibling just before the old; the two halve the focused window's
    -- share so the neighbors' sizes do not change.
    local weights = weights_of(parent)
    local half = weights[idx] / 2
    table.insert(parent.children, idx, leaf)
    table.insert(weights, idx, half)
    weights[idx + 1] = half
  else
    -- Axis change: replace the focused leaf with a nested split of the two.
    -- The nested node sits in the focused child's weight slot.
    parent.children[idx] = { dir = dir, children = { leaf, t.focus }, weights = { 1, 1 } }
  end
  t.focus = leaf
  emit(ctx, t)
  return leaf.view
end

-- Focus the window showing `view_id` in this client's tree, if any. Returns
-- whether such a window exists; callers use the false case to learn a view
-- is no longer on screen (the project-search jump's origin-window probe). An
-- already-focused hit emits no layout, like the mouse-click rule.
function iota.window.focus_view(ctx, view_id)
  local t = tree_for(ctx)
  for _, leaf in ipairs(collect_leaves(t.root)) do
    if leaf.view:id() == view_id then
      if leaf ~= t.focus then
        t.focus = leaf
        emit(ctx, t)
      end
      return true
    end
  end
  return false
end

-- Take `leaf`, one of several, out of the tree. A neighbor gets the focus if
-- `leaf` had it.
local function drop_leaf(t, leaf)
  if leaf == t.focus then
    local leaves = collect_leaves(t.root)
    local i = 1
    for j, other in ipairs(leaves) do
      if other == leaf then i = j break end
    end
    t.focus = leaves[i - 1] or leaves[i + 1]
  end

  local parent, idx = find_parent(t.root, leaf)
  table.remove(parent.children, idx)
  if parent.weights then table.remove(parent.weights, idx) end
  -- The dropped weight leaves the sum and the survivors renormalize, so they
  -- get the space back in proportion.
  if #parent.children == 1 then
    -- A split with one child left collapses into that child, in its
    -- grandparent (or as the new root), so no degenerate single-child internal
    -- node is left.
    -- The survivor keeps the parent's weight slot (positional in the
    -- grandparent's array), so the collapsed subtree's share is undisturbed.
    local only = parent.children[1]
    local grand, gidx = find_parent(t.root, parent)
    if grand then grand.children[gidx] = only else t.root = only end
  end
end

-- Close the focused window, refocusing a neighbor. A sole window is a no-op
-- with a message (there is nothing to fall back to). Lua never closes the view
-- itself: dropping it from the layout is all that closing takes, and the
-- server reaps the now-invisible view.
function iota.window.close(ctx)
  local t = tree_for(ctx)
  if t.root == t.focus then
    iota.message("cannot close the last window")
    return
  end
  remember_position(t.focus.view)
  drop_leaf(t, t.focus)
  emit(ctx, t)
end

-- No window's share of its split may drop below this fraction: a
-- zero-cell rect draws nothing and traps focus, so resizing clamps here
-- rather than raising.
local FLOOR = 0.05

-- Resize the focused window along `dim` ("width" or "height") by `delta`, a
-- signed fraction of the nearest enclosing split's extent. The walk
-- climbs to the nearest ancestor whose axis divides that dimension, so
-- growing a nested window grows its whole subtree slot (vim's rule), and the
-- space comes from (returns to) the siblings proportionally. Returns whether
-- the layout changed; false when no split divides `dim`. Bad arguments raise;
-- user-facing spellings are in the `resize-window` command.
function iota.window.resize(ctx, dim, delta)
  assert(dim == "width" or dim == "height", 'resize: dim must be "width" or "height"')
  assert(type(delta) == "number", "resize: delta must be a number")
  local t = tree_for(ctx)
  local want = dim == "width" and "v" or "h"
  local node = t.focus
  local parent, idx = find_parent(t.root, node)
  while parent and parent.dir ~= want do
    node = parent
    parent, idx = find_parent(t.root, node)
  end
  if not parent then return false end

  local weights = weights_of(parent)
  local total = 0
  for _, w in ipairs(weights) do total = total + w end
  local share = weights[idx] / total
  local target = share + delta
  if target < FLOOR then target = FLOOR end

  -- Siblings scale by (1-target)/(1-share) to absorb the shift. When growing,
  -- the smallest sibling's share must stay above the floor; the shift clamps
  -- to however much room the siblings actually have.
  local scale = (1 - target) / (1 - share)
  if scale < 1 then
    local min_sibling = math.huge
    for i, w in ipairs(weights) do
      if i ~= idx and w / total < min_sibling then min_sibling = w / total end
    end
    local floor_scale = math.min(FLOOR / min_sibling, 1)
    if scale < floor_scale then
      scale = floor_scale
      target = 1 - (1 - share) * scale
    end
  end
  if math.abs(target - share) < 1e-9 then return false end

  -- Store normalized shares as the new weights: sums stay 1, so repeated
  -- resizes never drift the numbers.
  for i = 1, #weights do
    if i == idx then
      weights[i] = target
    else
      weights[i] = (weights[i] / total) * scale
    end
  end
  emit(ctx, t)
  return true
end

-- Close every window but the focused one (emacs's `C-x 1`): the tree
-- collapses to that single leaf, and the server reaps the now-invisible
-- views, as `close` relies on it to do. A sole window is a no-op.
function iota.window.close_others(ctx)
  local t = tree_for(ctx)
  if t.root == t.focus then return end
  for _, leaf in ipairs(collect_leaves(t.root)) do
    if leaf ~= t.focus then remember_position(leaf.view) end
  end
  t.root = t.focus
  emit(ctx, t)
end

-- Focus the nearest window in `dir` ("left" / "right" / "up" / "down") of
-- the focused one (vim's `C-w h/j/k/l`): among the leaves whose rect lies
-- beyond the focused rect's edge on that axis and overlaps it on the other,
-- the closest edge wins, ties broken by the larger overlap. No such window
-- is a no-op. Returns whether the focus moved.
function iota.window.focus_direction(ctx, dir)
  assert(dir == "left" or dir == "right" or dir == "up" or dir == "down",
    'focus_direction: dir must be "left", "right", "up" or "down"')
  local t = tree_for(ctx)
  local windows = layout_windows(t.root, 0, 0, 1, 1, {})
  local me
  for _, w in ipairs(windows) do
    if w.view == t.focus.view then me = w break end
  end
  if not me then return false end
  local eps = 1e-6
  local best, best_dist, best_overlap
  for _, w in ipairs(windows) do
    if w.view ~= me.view then
      local dist, overlap
      if dir == "left" and w.fx + w.fw <= me.fx + eps then
        dist = me.fx - (w.fx + w.fw)
        overlap = math.min(me.fy + me.fh, w.fy + w.fh) - math.max(me.fy, w.fy)
      elseif dir == "right" and w.fx >= me.fx + me.fw - eps then
        dist = w.fx - (me.fx + me.fw)
        overlap = math.min(me.fy + me.fh, w.fy + w.fh) - math.max(me.fy, w.fy)
      elseif dir == "up" and w.fy + w.fh <= me.fy + eps then
        dist = me.fy - (w.fy + w.fh)
        overlap = math.min(me.fx + me.fw, w.fx + w.fw) - math.max(me.fx, w.fx)
      elseif dir == "down" and w.fy >= me.fy + me.fh - eps then
        dist = w.fy - (me.fy + me.fh)
        overlap = math.min(me.fx + me.fw, w.fx + w.fw) - math.max(me.fx, w.fx)
      end
      if dist and overlap > eps
        and (not best or dist < best_dist - eps
             or (math.abs(dist - best_dist) <= eps and overlap > best_overlap)) then
        best, best_dist, best_overlap = w, dist, overlap
      end
    end
  end
  if not best then return false end
  for _, leaf in ipairs(collect_leaves(t.root)) do
    if leaf.view == best.view then
      t.focus = leaf
      emit(ctx, t)
      return true
    end
  end
  return false
end

-- Focus the next window in tree order, wrapping around.
function iota.window.focus_next(ctx)
  local t = tree_for(ctx)
  local leaves = collect_leaves(t.root)
  for i, leaf in ipairs(leaves) do
    if leaf == t.focus then
      t.focus = leaves[i % #leaves + 1]
      break
    end
  end
  emit(ctx, t)
end

-- Snapshot helper for `save`: internal nodes as `{ dir, weights,
-- children }`, leaves as `{ path, focused }`, with no userdata, so the result
-- can be held in a variable, edited, serialized by caller policy, or fed back
-- to `restore`. `path` is nil for pathless buffers; `cursors` adds each leaf's
-- cursor rows.
local function snapshot(node, focus, cursors)
  if is_leaf(node) then
    local out = { path = node.view:buffer():file_path() }
    if node == focus then out.focused = true end
    if cursors then out.cursors = cursor_rows(node.view) end
    return out
  end
  local weights = weights_of(node)
  local children, ws = {}, {}
  for i, child in ipairs(node.children) do
    children[i] = snapshot(child, focus, cursors)
    ws[i] = weights[i]
  end
  return { dir = node.dir, children = children, weights = ws }
end

-- Keep what `client` needs to get `t`'s windows back, before others replace
-- them: the tree, and for each window its cursors and its alternate buffer.
-- The focused window's position is held last, so a file shown twice reopens
-- where the user was.
local function leave(client, t)
  local function keep(node)
    if node.dir then
      for _, child in ipairs(node.children) do keep(child) end
    elseif node.buffer then
      local view = node.leaf.view
      node.cursors, node.version = cursor_rows(view), node.buffer:version()
      node.alternate = alternate[view:id()]
      if node.leaf ~= t.focus then remember_position(view) end
    end
  end
  local tree = remember_shown(client, t)
  if tree then keep(tree) end
  if t.focus.view:is_open() then remember_position(t.focus.view) end
end

-- This client's layout as a plain table. `opts.cursors` adds each
-- leaf's cursor set, which `restore` applies; without it the leaves have no
-- cursor rows.
function iota.window.save(ctx, opts)
  local t = tree_for(ctx)
  return snapshot(t.root, t.focus, opts and opts.cursors)
end

-- Put `layout` on the client's screen, as `restore` describes, making the
-- windows `owner`'s when one is given.
local function rebuild(ctx, layout, owner)
  assert(type(layout) == "table", "restore: layout must be a table")
  local t = tree_for(ctx)
  local state = t.focus.view:state()
  local unresolved, focus = {}, nil
  leave(ctx.client, t)

  local function build(node)
    assert(type(node) == "table", "restore: every node must be a table")
    if node.dir == nil then
      local buffer = node.path and iota.buffer.find(node.path)
      if node.path and not buffer then unresolved[#unresolved + 1] = node.path end
      local target = buffer or iota.create_buffer("", { workspace = ctx.workspace })
      local view = iota.open_view(target)
      view:set_state(state)
      if type(node.cursors) == "table" then
        apply_cursors(view, node.cursors)
      else
        restore_position(view, target)
      end
      local leaf = { view = view }
      if node.focused and not focus then focus = leaf end
      return leaf
    end
    assert(node.dir == "h" or node.dir == "v", 'restore: dir must be "h" or "v"')
    assert(type(node.children) == "table" and #node.children >= 1,
      "restore: children must be a non-empty array")
    if #node.children == 1 then
      -- A degenerate single-child split collapses on the way in, keeping the
      -- close rule's invariant that no such node exists in a live tree.
      return build(node.children[1])
    end
    local children, weights = {}, {}
    for i, child in ipairs(node.children) do
      children[i] = build(child)
      local w = (node.weights and node.weights[i]) or 1
      assert(type(w) == "number" and w > 0, "restore: weights must be positive numbers")
      weights[i] = w
    end
    return { dir = node.dir, children = children, weights = weights }
  end

  local root = build(layout)
  t.root = root
  t.focus = focus or collect_leaves(root)[1]
  t.owner = owner or t.owner
  emit(ctx, t)
  return unresolved
end

-- Rebuild this client's layout from a `save`-shaped table. Leaf paths
-- resolve against already-open buffers; an unresolved or path-less leaf gets
-- a fresh empty scratch buffer. That buffer is never given the leaf's path,
-- which would make its first save truncate the real file. The unresolved
-- paths are returned so caller policy can load them (restore itself does no
-- IO). New views inherit the focused window's state; a leaf's `cursors` are
-- applied to its view, else the view starts where a window last left its
-- buffer. Focus goes to the first `focused` leaf, else the first leaf.
-- Replaced views are removed by the server's visibility diff.
-- Malformed tables raise.
function iota.window.restore(ctx, layout)
  return rebuild(ctx, layout)
end

-- `restore` for the session of `ctx.workspace`, whose windows they become.
function iota.window.__restore_session(ctx, layout)
  return rebuild(ctx, layout, ctx.workspace)
end

-- The view in this client's focused window.
function iota.window.focused(ctx)
  return tree_for(ctx).focus.view
end

-- The focused view of `client`, or nil when it has no tree. Unlike `focused`,
-- it never seeds one.
function iota.window.__focus_of(client)
  local t = trees[client]
  return t and t.focus.view
end

-- The views this client's windows show, in tree order.
function iota.window.views(ctx)
  local views = {}
  for i, leaf in ipairs(collect_leaves(tree_for(ctx).root)) do views[i] = leaf.view end
  return views
end

-- `preferred` when that client has a tree, else the client laid out most
-- recently, else nil. A tree seeded but never
-- emitted counts as laid out before all others.
function iota.window.layout_client(preferred)
  if preferred ~= nil and trees[preferred] then return preferred end
  local best, best_sequence
  for client in pairs(trees) do
    local sequence = laid_out[client] or 0
    if not departed[client] and (best_sequence == nil or sequence > best_sequence) then
      best, best_sequence = client, sequence
    end
  end
  return best
end

-- The workspace of the client laid out most recently, or nil.
function iota.window.__acting_workspace()
  local client = iota.window.layout_client()
  return client and owner_of(trees[client])
end

-- The cursors `buf` was last seen with: those held when a window left it, else
-- those of a window that shows it.
local function last_cursors(buf)
  local rows = iota.window.__held_cursors(buf)
  if rows then return rows end
  local view = buf:views()[1]
  return view and cursor_rows(view)
end

-- The layout a session of `ws` records, in `save`'s form with cursors, or nil:
-- `preferred`'s when it is on the workspace's windows, else the workspace's
-- latest, whether a client still has it on screen or not. A workspace that no
-- client ever switched to has neither, and is given the windows in which one of
-- its buffers is focused.
function iota.window.__session_layout(ws, preferred)
  local live = preferred ~= nil and trees[preferred] or nil
  if live and owner_of(live) ~= ws then live = nil end
  local tree = shown_in[ws:id()]
  if not live then
    local latest = tree and tree.sequence or -1
    for client, t in pairs(trees) do
      local sequence = laid_out[client] or 0
      if owner_of(t) == ws and (sequence > latest or (sequence == latest and not live)) then
        live, latest = t, sequence
      end
    end
  end
  if not (live or tree) then
    local t = trees[iota.window.layout_client(preferred)]
    local view = t and t.focus.view
    if not (view and view:is_open() and iota.workspace.of(view:buffer()) == ws) then return nil end
    live = t
  end
  if live then return snapshot(live.root, live.focus, true) end
  local function plain(node)
    if node.dir then
      local children = {}
      for i, child in ipairs(node.children) do children[i] = plain(child) end
      return { dir = node.dir, children = children, weights = node.weights }
    end
    local buf = node.buffer
    if not iota.buffer.is_open(buf) then return {} end
    return {
      path = buf:file_path(),
      cursors = node.version == buf:version() and node.cursors or last_cursors(buf),
      focused = node.leaf == tree.focus or nil,
    }
  end
  return plain(tree)
end

-- Make `client`'s windows the ones their workspace remembers.
function iota.window.__remember_layout(client)
  if trees[client] then remember_shown(client, trees[client]) end
end

-- New windows for the remembered `tree`, as a root and the leaf to focus, or nil
-- when there are none to bring back. Windows whose buffer has closed are left
-- out, and so are results windows, whose rows lead nowhere once the view they
-- were made in is gone. Each comes back with the cursors it was left with, or
-- with the buffer's held ones if the text has changed since.
-- `own` says that the tree is the client's own and brings its jump lists.
local function revive(tree, state, own)
  local focus
  local function plan(node)
    if node.dir then
      local children, weights = {}, {}
      for i, child in ipairs(node.children) do
        local kept = plan(child)
        if kept then
          children[#children + 1] = kept
          weights[#weights + 1] = node.weights[i]
        end
      end
      if #children <= 1 then return children[1] end
      return { dir = node.dir, children = children, weights = weights }
    end
    local buf = node.buffer
    if not iota.buffer.is_open(buf) or iota.buffer.is_transient(buf) then return nil end
    if not focus or node.leaf == tree.focus then focus = node end
    return node
  end
  local planned = plan(tree)
  if not planned then return nil end

  local focused
  local function build(node)
    if node.dir then
      local children = {}
      for i, child in ipairs(node.children) do children[i] = build(child) end
      return { dir = node.dir, children = children, weights = node.weights }
    end
    local buf = node.buffer
    local view = iota.open_view(buf)
    view:set_state(state)
    restore_position(view, buf)
    if node.cursors and node.version == buf:version() then apply_cursors(view, node.cursors) end
    alternate[view:id()] = node.alternate
    local leaf = { view = view, jumps = own and node.leaf.jumps or nil }
    if node == focus then focused = leaf end
    return leaf
  end
  return build(planned), focused
end

-- Replace `client`'s windows with those of `ws`: the ones it had there, else
-- the workspace's latest, else one window on the buffer `landing(ws)` returns.
local function show_workspace(client, t, ws, landing)
  local state = t.focus.view:state()
  leave(client, t)
  local own = shown_by[client] and shown_by[client][ws:id()]
  local tree = own or shown_in[ws:id()]
  local root, focus
  if tree then root, focus = revive(tree, state, own ~= nil) end
  if not root then
    local buf = landing(ws)
    local view = iota.open_view(buf)
    view:set_state(state)
    restore_position(view, buf)
    root = { view = view }
    focus = root
  end
  t.root, t.focus, t.owner = root, focus, ws
  emit_tree(client, t)
end

-- Switch this client's windows to `ws`, unless they are its own already.
function iota.window.__show_workspace(ctx, ws, landing)
  local t = tree_for(ctx)
  if owner_of(t) ~= ws then show_workspace(ctx.client, t, ws, landing) end
end

-- `ws` is about to close: every client on its windows goes back to the
-- workspace it was on before, else to the default one.
function iota.window.__leave_workspace(ws, landing)
  local clients, open = {}, {}
  for client in pairs(trees) do clients[#clients + 1] = client end
  table.sort(clients)
  for _, other in ipairs(iota.workspace.list()) do open[other:id()] = other ~= ws end
  for _, client in ipairs(clients) do
    local t = trees[client]
    if owner_of(t) == ws then
      local back
      for id, tree in pairs(shown_by[client] or {}) do
        if open[id] and (not back or tree.sequence > back.sequence) then back = tree end
      end
      show_workspace(client, t, back and back.workspace or iota.workspace.current(), landing)
    end
  end
  shown_in[ws:id()] = nil
  for _, trees_of in pairs(shown_by) do trees_of[ws:id()] = nil end
end

-- Click-to-caret. The server resolves the wire `view` from the mouse
-- event and feeds this through the ordinary command seam, so `ctx.view` IS
-- the clicked view (not necessarily the tree's current focus) and the usual
-- fresh-coroutine/undo-boundary/render machinery applies for free. `ctx.args`
-- is the clicked buffer line and character column, both 0-based; which line
-- a window row shows is the client's to know.
--
-- Focus follows the click, but only when it actually changes a window: a
-- click in the already-focused window must not emit a layout (no layout
-- traffic for the common case of clicking where you're already typing). A
-- clicked view outside the tree entirely (e.g. a mirrored view no window
-- here shows) skips the focus step but still places the caret.
function iota.window.mouse_click(ctx)
  local line, col = tonumber(ctx.args and ctx.args[1]) or 0, tonumber(ctx.args and ctx.args[2]) or 0

  local t = tree_for(ctx)
  local clicked
  for _, leaf in ipairs(collect_leaves(t.root)) do
    -- Leaf views and ctx.view are separate userdata instances over the same
    -- core view, so identity must compare ids, not the handles themselves.
    if leaf.view:id() == ctx.view:id() then
      clicked = leaf
      break
    end
  end
  if clicked and clicked ~= t.focus then
    t.focus = clicked
    emit(ctx, t)
  end

  -- position_to_offset clamps rather than raising, since a click is a
  -- gesture at wherever the user aimed. set_selections both breaks undo
  -- coalescing and normalizes.
  local off = ctx.buffer:position_to_offset(line, col)
  ctx.view:set_selections({ { anchor = off, head = off } })
end

-- Neutral window commands. Packages bind keys to these (or call
-- the functions directly); `:sp`/`:vs` etc. are package aliases over them.
iota.command.define("split", function(ctx) iota.window.split(ctx, "h") end, { desc = "Split the window horizontally" })
iota.command.define("vsplit", function(ctx) iota.window.split(ctx, "v") end, { desc = "Split the window vertically" })
iota.command.define("close-window", function(ctx) iota.window.close(ctx) end, { desc = "Close the focused window" })
iota.command.define("focus-next", function(ctx) iota.window.focus_next(ctx) end, { desc = "Focus the next window" })
iota.command.define("close-others", function(ctx) iota.window.close_others(ctx) end, { desc = "Close every window but this one" })
iota.command.define("focus-direction", function(ctx, dir)
  iota.window.focus_direction(ctx, dir)
end, {
  desc = "Focus the window in a direction",
  params = { { "dir", type = "choice", choices = { "left", "right", "up", "down" }, prompt = "Direction: " } },
})
iota.command.define("mouse-click", iota.window.mouse_click, { desc = "Move the caret to where the mouse clicked" })
-- `resize-window width|height <delta>`: the command-line form of
-- the resize primitive; the declaration validates both arguments.
iota.command.define("resize-window", function(ctx, dim, delta)
  if not iota.window.resize(ctx, dim, delta) then
    iota.message("cannot resize: no split along " .. dim)
  end
end, {
  desc = "Resize the focused window",
  params = {
    { "dim", type = "choice", choices = { "width", "height" }, prompt = "Dimension: " },
    { "delta", type = "number", prompt = "Delta: " },
  },
})

-- ── What a window shows: the navigation contract ────────────────────────────
-- A window can change the buffer it shows without touching the buffer it
-- showed before: the leaf gets a fresh view on the target, the old view is
-- left to the server's visibility diff (which keeps a session's
-- primary view alive), and the old buffer's cursors are kept as marks so
-- switching back returns to the same place. Buffers therefore keep their
-- identity, unsaved text, undo history and diagnostics across navigation;
-- `edit` opens a file into a *new* buffer unless it is already open (then it
-- switches), and cross-file jumps use the same path. `reload` loads in place,
-- which is what `:e!` means.

iota.buffer = iota.buffer or {}

iota.hook.add("view-closed", function(ev)
  if ev and ev.view then alternate[ev.view:id()] = nil end
end, { id = "window.buffer.view-closed" })

-- Whether `buf` is still an open buffer (handles to closed buffers raise on
-- most methods, so membership is checked by id).
local function is_open(buf)
  if buf == nil then return false end
  local id = buf:id()
  for _, b in ipairs(iota.buffers()) do
    if b:id() == id then return true end
  end
  return false
end
iota.buffer.is_open = is_open

-- Whether `buf` is a results buffer (the `search-results` mode): filled by
-- inserts, so `is_modified` reads true, yet nothing in it is the user's
-- work. Counts of unsaved buffers and refusals that protect them skip these.
-- A buffer with a file is never one, whatever its mode: saving results to a
-- file makes them the user's.
function iota.buffer.is_transient(buf)
  if not (iota.mode and iota.mode.active) then return false end
  for _, name in ipairs(iota.mode.active(buf)) do
    if name == "search-results" then return is_open(buf) and buf:file_path() == nil end
  end
  return false
end

-- What to call a buffer when talking about it: the name it was given, its
-- path, or `[No Name]`. Not a path to open: that is `buf:file_path()`.
function iota.buffer.name(buf)
  return buf:name() or buf:file_path() or "[No Name]"
end

local function resolve(path)
  if iota.io and iota.io.resolve then return iota.io.resolve(path) end
  return path
end

-- The open buffer whose file is `path`, or nil. Paths are compared absolute and
-- normalized, and when that finds none, with symlinks followed: two buffers on
-- one file would overwrite each other's saves.
function iota.buffer.find(path)
  local want = resolve(path)
  for _, b in ipairs(iota.buffers()) do
    local p = b:file_path()
    if p and resolve(p) == want then return b end
  end
  local canonical = iota.io and iota.io.canonical
  want = canonical and canonical(path)
  if not want then return nil end
  for _, b in ipairs(iota.buffers()) do
    local p = b:file_path()
    if p and canonical(p) == want then return b end
  end
  return nil
end

local function primary_head_of(view)
  local cursors = view:cursors()
  for _, cur in ipairs(cursors) do
    if cur.primary then return cur.head end
  end
  return cursors[1] and cursors[1].head or 0
end

-- Swap a leaf's view for a fresh view on `buf`, inheriting the state; the
-- previous view's cursors are remembered on its buffer, and the new view's
-- restored from any earlier visit. Returns the new view (the old handle stays
-- valid only until the server's diff runs).
local function swap_leaf(client, t, leaf, buf)
  local old = leaf.view
  local old_buf = old:buffer()
  if old_buf:id() == buf:id() then return old end
  remember_position(old)
  local view = iota.open_view(buf)
  view:set_state(old:state())
  restore_position(view, buf)
  alternate[view:id()] = old_buf
  leaf.view = view
  if t.focus == leaf then t.focus = leaf end
  emit_tree(client, t)
  return view
end

-- Show `buf` in the focused window (a jump: the position left is pushed on
-- the window's jump list). Returns the view now showing it.
function iota.buffer.show(ctx, buf)
  local t = tree_for(ctx)
  if t.focus.view:buffer():id() ~= buf:id() and iota.jumps then iota.jumps.push(ctx) end
  return swap_leaf(ctx.client, t, t.focus, buf)
end

-- The buffer the focused window showed before the current one, if still
-- open.
function iota.buffer.alternate_of(ctx)
  local t = tree_for(ctx)
  local buf = alternate[t.focus.view:id()]
  if is_open(buf) then return buf end
  return nil
end

-- Load `path` into a new buffer no window shows [yields]. Returns `buf,
-- status`, or `nil, { code, message }` after closing the buffer again. The
-- buffer is placed in the file's workspace: the one whose root is the
-- longest prefix of the path, else the acting one as a loose file.
function iota.buffer.load(ctx, path)
  assert(type(path) == "string", "iota.buffer.load: path must be a string")
  local buf = iota.create_buffer("", { workspace = ctx.workspace })
  local token = buf:stage_read(path)
  local ok, why = coroutine.yield({ __effect = "io", token = token })
  if not ok then
    buf:close()
    return nil, { code = "io_read", message = why }
  end
  local status, err = buf:apply_load(token)
  if not status then
    buf:close()
    return nil, err
  end
  -- A command resumed from the yield sees the load as an edit it has not
  -- acknowledged; accepting it keeps later positional calls on this buffer
  -- from raising E_STALE.
  buf:sync()
  iota.workspace.place(buf, path, ctx.workspace)
  return buf, status
end

-- Open `path` in the focused window [yields]: an already-open buffer is
-- shown (a switch); an untouched unnamed scratch buffer (the startup buffer)
-- is loaded in place, vim's rule, so the first `:e` leaves no empty buffer
-- behind; otherwise the file loads into a new buffer that is then shown. An
-- empty results buffer is not such a scratch: whichever command fills the
-- results next would clear the file out of it.
-- Returns `view, status, kind` with `kind` = "switched" | "loaded", or
-- `nil, err`.
function iota.buffer.open(ctx, path)
  assert(type(path) == "string", "iota.buffer.open: path must be a string")
  local existing = iota.buffer.find(path)
  if existing then
    local view = iota.buffer.show(ctx, existing)
    return view, "switched to " .. iota.buffer.name(existing), "switched"
  end
  local t = tree_for(ctx)
  local view = t.focus.view
  local cur = view:buffer()
  if cur:file_path() == nil and not cur:is_modified() and cur:len_bytes() == 0
      and not iota.buffer.is_transient(cur) then
    local status, err = iota.io.edit(view, path)
    if not status then return nil, err end
    iota.workspace.place(cur, path, ctx.workspace)
    return view, status, "loaded"
  end
  local buf, status = iota.buffer.load(ctx, path)
  if not buf then return nil, status end
  return iota.buffer.show(ctx, buf), status, "loaded"
end

-- Load `opts.path` (default: the buffer's own file) into `buf` in place
-- [yields], replacing its content as one undo node with every window's carets
-- kept: those of every view on the buffer, wherever it is shown, and the
-- position store's held set. Without `opts.force` a buffer with
-- unsaved changes is refused, both before the read and again after it, since
-- the user may have typed while the read ran. `opts.guard`, a function, is
-- asked after the read whether the load is still wanted; false discards it
-- (`superseded`). `ctx` may be nil (the external change policy reloads from a
-- spawned command); it only picks which view the re-fired `buffer-open`
-- names. Returns the load's status, or `nil, { code, message }` with the
-- buffer left as it was. The code is `no_path`, `modified`, `io_read`,
-- `closed`, `superseded`, or the load's own refusal (`not_found` when the
-- buffer's own file is gone: a reload that finds nothing must not empty the
-- buffer).
function iota.buffer.reload(ctx, buf, opts)
  opts = opts or {}
  local force = opts.force == true
  local path = opts.path or buf:file_path()
  if path == nil then
    return nil, { code = "no_path", message = "reload: the buffer has no file" }
  end
  local name = iota.buffer.name(buf)
  local function modified()
    return nil, { code = "modified", message = name .. " has unsaved changes" }
  end
  if not force and buf:is_modified() then return modified() end

  local token = buf:stage_read(path)
  local ok, why = coroutine.yield({ __effect = "io", token = token })
  if not ok then
    return nil, { code = "io_read", message = why }
  end

  -- Everything from here is one non-yielding segment: what was checked
  -- cannot change before the load applies.
  if not is_open(buf) then
    iota.io.__discard(token)
    return nil, { code = "closed", message = name .. " was closed" }
  end
  if opts.guard and not opts.guard() then
    iota.io.__discard(token)
    return nil, { code = "superseded", message = "a newer reload of " .. name .. " replaced this one" }
  end
  if not force and buf:is_modified() then
    iota.io.__discard(token)
    return modified()
  end

  -- Snapshot after the read, so carets moved meanwhile are the ones kept.
  local views = buf:views()
  local snapshots = {}
  for i, view in ipairs(views) do snapshots[i] = cursor_rows(view) end
  local held = last_pos[buf:id()]
  local held_at = held and held_rows(held)

  -- Only a load of the buffer's own file must find it; `reload <path>` of
  -- another adopts that path, as a new file if need be.
  local own = buf:file_path()
  local must_exist = own ~= nil and resolve(path) == resolve(own)
  local status, err = buf:apply_load(token, { must_exist = must_exist })
  if not status then return nil, err end
  buf:sync()
  for i, view in ipairs(views) do apply_cursors(view, snapshots[i]) end
  if held_at then
    local selections, primary = place_rows(buf, held_at)
    if selections then
      for i, sel in ipairs(selections) do sel.primary = i == primary or nil end
      hold_rows(buf, selections)
    end
  end

  local shown = ctx and ctx.view
  if not (shown and shown:buffer():id() == buf:id()) then shown = views[1] end
  iota.hook.run("buffer-open", { view = shown, buffer = buf, path = path })
  return status
end

-- Every open buffer in editor order, as `{ index, buffer, name, modified }`.
function iota.buffer.list()
  local out = {}
  for i, b in ipairs(iota.buffers()) do
    out[i] = { index = i, buffer = b, name = iota.buffer.name(b), modified = b:is_modified() }
  end
  return out
end

-- The buffers in `entries` that `test(name, path)` accepts, each tried with
-- both of what it may be called.
local function called(entries, test)
  local hits = {}
  for _, e in ipairs(entries) do
    local path = e.buffer:file_path()
    if test(e.name) or (path and test(path)) then hits[#hits + 1] = e.buffer end
  end
  return hits
end

local function trimmed(text) return text:match("^%s*(.-)%s*$") end

-- The buffers whose whole name or path is `text`. Blanks around either do not
-- tell two apart, since a command line drops the ones typed.
local function named(entries, text)
  local want = trimmed(text)
  return called(entries, function(name) return trimmed(name) == want end)
end

-- The buffers with `text` in their name or path.
local function containing(entries, text)
  return called(entries, function(name) return name:find(text, 1, true) ~= nil end)
end

local function ambiguous(what)
  return nil, "more than one buffer matches " .. tostring(what)
end

-- Resolve `what` to an open buffer; `nil, message` otherwise. A buffer handle
-- or a number is that buffer. Text is a 1-based index, a name or a path, and
-- only when no buffer is called that, a part of one buffer's name or path.
-- Text that fits several buffers is refused rather than guessed at. A results
-- buffer is found by all of its name only: the name repeats what the user
-- asked about, and the buffer outlives its window, so a part of it would come
-- between the user and the file they mean.
function iota.buffer.resolve(what)
  if type(what) == "userdata" then
    if is_open(what) then return what end
    return nil, "the buffer was closed"
  end
  local entries = iota.buffer.list()
  if type(what) == "number" then
    local e = entries[what]
    if e then return e.buffer end
    return nil, "no buffer " .. tostring(what)
  end
  local index = tonumber(what:match("^%s*(%d+)%s*$") or "")
  local hits = named(entries, what)
  local indexed = index and entries[index]
  if indexed and not (#hits == 1 and hits[1]:id() == indexed.buffer:id()) then
    hits[#hits + 1] = indexed.buffer
  end
  if #hits == 0 and index then return nil, "no buffer " .. what end
  if #hits == 0 then
    local lasting = {}
    for _, e in ipairs(entries) do
      if not iota.buffer.is_transient(e.buffer) then lasting[#lasting + 1] = e end
    end
    hits = containing(lasting, what)
  end
  if #hits == 0 then return nil, "no buffer matches " .. what end
  if #hits > 1 then return ambiguous(what) end
  return hits[1]
end

-- The buffer after/before `buf` in editor order, wrapping.
local function neighbour(buf, step)
  local all = iota.buffers()
  if #all == 0 then return nil end
  for i, b in ipairs(all) do
    if b:id() == buf:id() then
      return all[((i - 1 + step) % #all) + 1]
    end
  end
  return all[1]
end

-- Whether `leaf` shows the buffer with `id`. A departed client's tree outlives
-- its views until `client-detach` prunes it, so a view that raises shows nothing.
local function shows(leaf, id)
  local alive, shown = pcall(function() return leaf.view:buffer():id() end)
  return alive and shown == id
end

-- For the windows that show `buf`, which is about to close: a function from the
-- view of one to the view it goes on with, on the window's alternate buffer,
-- else the next open one, else a fresh scratch buffer. `replaced` (view id ->
-- view) holds the answers, so clients that mirror one view go on mirroring the
-- one that replaces it.
local function successors(buf, replaced)
  local id = buf:id()
  local scratch
  local function target_for(view)
    local alt = alternate[view:id()]
    if is_open(alt) and alt:id() ~= id then return alt end
    local next_buf = neighbour(buf, 1)
    if next_buf and next_buf:id() ~= id then return next_buf end
    if not scratch then
      scratch = iota.create_buffer("", { workspace = iota.workspace.of(buf) })
    end
    return scratch
  end
  return function(old)
    local view = replaced[old:id()]
    if not view then
      local target = target_for(old)
      remember_position(old)
      view = iota.open_view(target)
      view:set_state(old:state())
      restore_position(view, target)
      replaced[old:id()] = view
    end
    return view
  end
end

-- Close `buf` (what `kill-buffer` does): every window in every client that
-- shows it first switches to that window's alternate, else the next open
-- buffer, else a fresh scratch buffer, so a window never shows a dead view.
-- A modified buffer is refused unless `force`.
function iota.buffer.kill(ctx, buf, force)
  if not is_open(buf) then return nil, "buffer already closed" end
  if buf:is_modified() and not force then
    return nil, "E89: No write since last change for buffer " .. iota.buffer.name(buf)
  end
  local id = buf:id()
  local successor = successors(buf, {})
  for client, t in pairs(trees) do
    local changed = false
    for _, leaf in ipairs(collect_leaves(t.root)) do
      if shows(leaf, id) then
        leaf.view = successor(leaf.view)
        changed = true
      end
    end
    if changed then
      touch_session(owner_of(t))
      send_layout(client, t)
    end
  end
  touch_session(iota.workspace.of(buf))
  buf:close()
  return true
end

-- `Buffer:close` calls this while `buf` is still open. After a `kill` no window
-- shows it. A script can close any buffer, though, and a client whose window
-- lost its view could do nothing more, not even quit. A split gives such a
-- window's space to the rest of it, and a window that is alone goes on to
-- another buffer.
function iota.window.__closing(buf)
  local id = buf:id()
  local replaced = {}
  local successor = successors(buf, replaced)
  local clients, alone = {}, {}
  for client in pairs(trees) do clients[#clients + 1] = client end
  table.sort(clients)
  for _, client in ipairs(clients) do
    local t = trees[client]
    local dropped = {}
    local function drop(leaf)
      remember_position(leaf.view)
      dropped[#dropped + 1] = leaf.view
      drop_leaf(t, leaf)
    end
    -- The focused window comes last: it stays if they all show the buffer.
    for _, leaf in ipairs(collect_leaves(t.root)) do
      if leaf ~= t.focus and shows(leaf, id) then drop(leaf) end
    end
    if shows(t.focus, id) then
      if t.root ~= t.focus then
        drop(t.focus)
      elseif #dropped > 0 then
        t.focus.view = successor(t.focus.view)
      else
        alone[#alone + 1] = client
      end
    end
    for _, view in ipairs(dropped) do replaced[view:id()] = t.focus.view end
    if #dropped > 0 then
      touch_session(owner_of(t))
      send_layout(client, t)
    end
  end
  -- After the splits, so that a client mirroring a window of one goes where the
  -- split's client looks.
  for _, client in ipairs(alone) do
    local t = trees[client]
    t.focus.view = successor(t.focus.view)
    touch_session(owner_of(t))
    send_layout(client, t)
  end
  if next(replaced) then touch_session(iota.workspace.of(buf)) end

  -- The buffer's marks are invalidated when it closes, so a file's cursors are
  -- handed to the session as offsets, kept by path: reopening the file starts
  -- from them.
  local held = last_pos[id]
  if held then
    last_pos[id] = nil
    local rows, path = held_rows(held), buf:file_path()
    free_held(held)
    if rows and path and iota.session then iota.session.positions.record_cursors(path, rows) end
  end
end

-- ── Commands ────────────────────────────────────────────────────────────────

-- Bare `buffer` reads the name with completion over the open buffers; the
-- alternate buffer is the default, so an empty answer switches to it. That is
-- the `:b<cr>` behavior, provided by the reader (docs/commands.org).
iota.command.define("buffer", function(ctx, what)
  local buf, err = iota.buffer.resolve(what)
  if not buf then iota.message(err); return end
  iota.buffer.show(ctx, buf)
  iota.status(iota.buffer.name(buf))
end, {
  desc = "Show a buffer by number or name",
  params = {
    { "name", type = "buffer", prompt = "Buffer: ",
      default = function(ctx)
        local alt = iota.buffer.alternate_of(ctx)
        if alt then return iota.buffer.name(alt), alt end
      end },
  },
})

iota.command.define("buffer-alternate", function(ctx)
  local alt = iota.buffer.alternate_of(ctx)
  if not alt then iota.message("E23: No alternate file"); return end
  iota.buffer.show(ctx, alt)
  iota.status(iota.buffer.name(alt))
end, { desc = "Show the buffer this window showed before" })

iota.command.define("buffer-next", function(ctx)
  local t = tree_for(ctx)
  local next_buf = neighbour(t.focus.view:buffer(), 1)
  if next_buf then iota.buffer.show(ctx, next_buf); iota.status(iota.buffer.name(next_buf)) end
end, { desc = "Show the next buffer" })

iota.command.define("buffer-prev", function(ctx)
  local t = tree_for(ctx)
  local prev_buf = neighbour(t.focus.view:buffer(), -1)
  if prev_buf then iota.buffer.show(ctx, prev_buf); iota.status(iota.buffer.name(prev_buf)) end
end, { desc = "Show the previous buffer" })

-- `kill-buffer [name] [!]`: nothing is prompted, the focused buffer being what
-- closes when no name is given, and vim's `:bd!` passes `!` in the name's
-- place.
iota.command.define("kill-buffer", function(ctx, what, bang)
  local buf, err
  if what == nil or what == "!" then
    buf = tree_for(ctx).focus.view:buffer()
  else
    buf, err = iota.buffer.resolve(what)
    -- `git !` may also be a name, or a part of one. If another buffer is
    -- called that, the line reads two ways. If the one found has it, none of
    -- the text asks to discard changes.
    if buf and bang == "!" and type(what) == "string" then
      local text = trimmed(what) .. " !"
      local found = { { name = iota.buffer.name(buf), buffer = buf } }
      if #containing(found, text) > 0 then bang = nil end
      if #named(iota.buffer.list(), text) > #named(found, text) then
        buf, err = ambiguous(what)
      end
    end
    if not buf then iota.message(err); return end
  end
  local force = what == "!" or bang == "!"
  local name = iota.buffer.name(buf)
  local ok, kerr = iota.buffer.kill(ctx, buf, force)
  if not ok then iota.message(kerr); return end
  iota.status("closed " .. name)
end, {
  desc = "Close a buffer, its windows showing another",
  params = {
    { "name", type = "buffer", optional = true },
    { "force", type = "choice", choices = { "!" }, optional = true },
  },
})

-- `list-buffers`: one row per buffer in the results window — index, a `+`
-- for unsaved changes, name; `<cr>` shows that buffer in the window the list
-- came from. The buffer that the list is about to fill has no row.
iota.command.define("list-buffers", function(ctx)
  local results = iota.project.__results_buffer(ctx)
  local lines = {}
  for _, e in ipairs(iota.buffer.list()) do
    if not (results and results:id() == e.buffer:id()) then
      -- A given name may hold a newline, and `<cr>` reads the index off its row.
      local name = e.name:gsub("%c", " ")
      lines[#lines + 1] = string.format("%3d %s %s", e.index, e.modified and "+" or " ", name)
    end
  end
  iota.project.results_fill(ctx, lines, { name = "Buffers", on_select = function(sctx, s, line)
    local index = tonumber(line:match("^%s*(%d+)"))
    local buf = index and iota.buffer.list()[index] and iota.buffer.list()[index].buffer
    if not buf then iota.message("no buffer on this line"); return end
    if s.origin_view and iota.window.focus_view(sctx, s.origin_view:id()) then
      iota.buffer.show(sctx, buf)
    else
      iota.buffer.show(sctx, buf)
    end
  end })
  iota.status(#lines .. (#lines == 1 and " buffer" or " buffers"))
end, { desc = "List the open buffers; <cr> shows one" })

-- ── The jump list (docs/keybinding_packages.org) ─────────────────────────────
-- A per-window ring of positions a window has been at: entries are
-- `{ buffer, mark }` (a mark, so the position follows edits), pushed by
-- whatever a package calls a jump (a buffer switch pushes here itself;
-- accepting a search pushes; vim's `G`/`n`/`%` and emacs's mark ring are policy
-- over `push`). The ring belongs to the window's leaf, not its view, so it
-- survives the leaf swap a buffer switch performs. Walking back from the
-- live end first records the current position so `forward` can return; an
-- entry whose buffer has closed is dropped when the walk reaches it.

iota.jumps = iota.jumps or {}
local JUMP_CAP = 100

local function ring_of(leaf)
  if not leaf.jumps then leaf.jumps = { entries = {}, index = 1 } end
  return leaf.jumps
end

local function free_entry(entry)
  pcall(function() entry.mark:free() end)
end

local function drop_entry(ring, i)
  free_entry(ring.entries[i])
  table.remove(ring.entries, i)
  if ring.index > i then ring.index = ring.index - 1 end
end

-- Append a position of `view` (its caret unless `at` is given) to `ring` and
-- park the walk past the live end. The newest entry is replaced when it is
-- this exact position, so a jump from where the last one landed does not
-- record it twice. vim dedupes by line, but that would make a same-line
-- search discard its own origin.
local function record(ring, view, at)
  local buf = view:buffer()
  at = at or primary_head_of(view)
  local newest = ring.entries[#ring.entries]
  if newest and is_open(newest.buffer) and newest.buffer:id() == buf:id() then
    local ok, pos = pcall(function() return newest.mark:position() end)
    if ok and pos == at then drop_entry(ring, #ring.entries) end
  end
  ring.entries[#ring.entries + 1] = { buffer = buf, mark = buf:create_mark(at) }
  while #ring.entries > JUMP_CAP do drop_entry(ring, 1) end
  ring.index = #ring.entries + 1
end

-- Record the focused window's current position (or byte offset `at` in its
-- buffer, for a jump whose origin the caret has already left): call before
-- a jump.
function iota.jumps.push(ctx, at)
  local t = tree_for(ctx)
  record(ring_of(t.focus), t.focus.view, at)
end

-- Move the focused window to `entry`: switch buffers if needed, then place
-- the caret at the entry's mark.
local function land(ctx, entry)
  local t = tree_for(ctx)
  local view = t.focus.view
  if view:buffer():id() ~= entry.buffer:id() then
    view = swap_leaf(ctx.client, t, t.focus, entry.buffer)
  end
  local ok, at = pcall(function() return entry.mark:position() end)
  if ok and at then view:set_selections({ { anchor = at, head = at } }) end
  return view
end

-- Walk the ring `step` entries (-1 back, +1 forward) from the walk position,
-- dropping entries whose buffer has closed. Returns the view landed in, or
-- nil at either end.
local function walk(ctx, step)
  local t = tree_for(ctx)
  local ring = ring_of(t.focus)
  if step < 0 and ring.index > #ring.entries then
    -- Leaving the live end: remember it, so `forward` comes back here.
    record(ring, t.focus.view)
    ring.index = #ring.entries
  end
  local i = ring.index + step
  while i >= 1 and i <= #ring.entries do
    local entry = ring.entries[i]
    if is_open(entry.buffer) then
      ring.index = i
      return land(ctx, entry)
    end
    drop_entry(ring, i)
    if step > 0 then i = i - 1 end  -- the drop shifted the rest down
    i = i + step
  end
  return nil
end

function iota.jumps.back(ctx) return walk(ctx, -1) end
function iota.jumps.forward(ctx) return walk(ctx, 1) end

-- The ring's entries as `{ buffer, position }`, oldest first, and the walk
-- index, for tests and browsers; closed buffers' entries are dropped.
function iota.jumps.list(ctx)
  local t = tree_for(ctx)
  local ring = ring_of(t.focus)
  local i = 1
  while i <= #ring.entries do
    if is_open(ring.entries[i].buffer) then i = i + 1 else drop_entry(ring, i) end
  end
  local out = {}
  for j, entry in ipairs(ring.entries) do
    local ok, at = pcall(function() return entry.mark:position() end)
    out[j] = { buffer = entry.buffer, position = ok and at or nil }
  end
  return out, ring.index
end

local function free_ring(leaf)
  if leaf.jumps then
    for _, entry in ipairs(leaf.jumps.entries) do free_entry(entry) end
    leaf.jumps = nil
  end
end

local function free_jumps(t)
  for _, leaf in ipairs(collect_leaves(t.root)) do free_ring(leaf) end
end

-- The server has shown `client` the one view `view`: on connecting, and on
-- mirroring another client. Its tree cannot wait for its first command, since
-- another client may close the buffer it is looking at before that.
function iota.window.__seed(client, view)
  if departed[client] then return end
  if trees[client] then free_jumps(trees[client]) end
  seed(client, view)
end

-- Drop a departed client's trees, and the jump marks its windows hold, and
-- refuse it a new tree. Its views are closed with the client, so a later
-- command using the tree would raise on them. What it was shown stays with the
-- workspaces, behind anything a client still here has on screen.
function iota.window.__forget_client(client)
  departed[client] = true
  local function release(node)
    if node.leaf then return free_ring(node.leaf) end
    for _, child in ipairs(node.children) do release(child) end
  end
  for _, tree in pairs(shown_by[client] or {}) do
    release(tree)
    tree.sequence = -1
  end
  shown_by[client] = nil
  local t = trees[client]
  if not t then return end
  free_jumps(t)
  trees[client] = nil
  laid_out[client] = nil
end

iota.command.define("jump-back", function(ctx)
  if not iota.jumps.back(ctx) then iota.message("at the oldest position") end
end, { desc = "Go back to the previous position in the jump list" })
iota.command.define("jump-forward", function(ctx)
  if not iota.jumps.forward(ctx) then iota.message("at the newest position") end
end, { desc = "Go forward in the jump list" })
