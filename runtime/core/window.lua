-- iota standard library (core): the neutral window / split-tree manager.
--
-- Mechanism/policy split (docs/tui.org G3-1): *which* views exist, how rects
-- reach the client, and what renders are the server's job; *how* windows arrange
-- — the split-tree shape, even-split geometry, and focus cycling — is paradigm
-- policy and lives here. This is a neutral tool (keymap-state-mode.org §13): vim
-- binds `C-w s`/`C-w v`/etc. to the commands below, a future emacs package would
-- bind `C-x 2`, and both drive the same tree.
--
-- Per-client trees (G3-2): windows are independent per connection by default
-- (DESIGN §3.2), so every tree keys on `ctx.client`. A client's tree is seeded
-- lazily from `ctx.view` (its focused view) as the sole leaf on first use.
--
-- The tree is nodes of two shapes:
--   leaf     = { view = <ViewHandle> }
--   internal = { dir = "h"|"v", children = { <node>, ... }, weights = { <n>, ... } }
-- `dir` "h" stacks children (divides height); "v" places them side by side
-- (divides width). `weights` parallels `children` (W1-1): child i's share of
-- the parent's axis is weights[i] / sum. An absent array means all-1s — the
-- even split every tree starts with.

iota.window = iota.window or {}  -- `__emit` is installed in Rust (ui::install)

-- client id -> { root = <node>, focus = <leaf> }
local trees = {}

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
-- weights (W1-1), appending one `{ view, fx, fy, fw, fh }` window per leaf.
-- Fractions of the drawable area in 0..1 (G3-1): the server multiplies them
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

-- Seed a client's tree from its focused view on first use, returning the tree.
local function tree_for(ctx)
  local t = trees[ctx.client]
  if not t then
    local leaf = { view = ctx.view }
    t = { root = leaf, focus = leaf }
    trees[ctx.client] = t
  end
  return t
end

-- Recompute the fractional layout and hand it to the server (G3-3). Called after
-- every mutation; the server diffs visibility, closes orphaned views, and paints.
local function emit(ctx, t)
  local windows = layout_windows(t.root, 0, 0, 1, 1, {})
  iota.window.__emit(ctx.client, t.focus.view, windows)
end

-- Split the focused window, showing a new view on `buffer` (the focused
-- window's buffer when omitted). `dir` is "h" (stacked, `:split`) or "v"
-- (side by side, `:vsplit`). The new window is inserted as the focused
-- leaf's sibling and becomes focused (vim behaviour). Returns the new view,
-- so callers that split onto another buffer (the project-search results
-- window) can keep driving it.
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
    -- split. New window first, so it lands above (`h`) / left (`v`) like vim.
    t.root = { dir = dir, children = { leaf, t.focus }, weights = { 1, 1 } }
  elseif parent.dir == dir then
    -- New sibling just before the old; the two halve the focused window's
    -- share (W1-2) so the neighbours' sizes do not move.
    local weights = weights_of(parent)
    local half = weights[idx] / 2
    table.insert(parent.children, idx, leaf)
    table.insert(weights, idx, half)
    weights[idx + 1] = half
  else
    -- Axis change: replace the focused leaf with a nested split of the two.
    -- The nested node sits in the focused child's weight slot (W1-2).
    parent.children[idx] = { dir = dir, children = { leaf, t.focus }, weights = { 1, 1 } }
  end
  t.focus = leaf
  emit(ctx, t)
  return leaf.view
end

-- Focus the window showing `view_id` in this client's tree, if any. Returns
-- whether such a window exists — callers use the false case to learn a view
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

-- Close the focused window, refocusing a neighbour. A sole window is a no-op
-- with a message (there is nothing to fall back to). Lua never closes the view
-- itself (G3-4): dropping it from the layout is the whole of the close — the
-- server reaps the now-invisible view.
function iota.window.close(ctx)
  local t = tree_for(ctx)
  local leaves = collect_leaves(t.root)
  if #leaves <= 1 then
    iota.message("cannot close the last window")
    return
  end
  local i = 1
  for j, leaf in ipairs(leaves) do
    if leaf == t.focus then i = j break end
  end
  local neighbour = leaves[i - 1] or leaves[i + 1]

  local parent, idx = find_parent(t.root, t.focus)
  table.remove(parent.children, idx)
  if parent.weights then table.remove(parent.weights, idx) end
  -- The dropped weight simply leaves the sum: survivors renormalize, so the
  -- space gives back proportionally (W1-2).
  if #parent.children == 1 then
    -- A split with one child left collapses into that child, in its grandparent
    -- (or as the new root) — no degenerate single-child internal nodes survive.
    -- The survivor keeps the parent's weight slot (positional in the
    -- grandparent's array), so the collapsed subtree's share is undisturbed.
    local only = parent.children[1]
    local grand, gidx = find_parent(t.root, parent)
    if grand then grand.children[gidx] = only else t.root = only end
  end
  t.focus = neighbour
  emit(ctx, t)
end

-- No window's share of its split may drop below this fraction (W1-3): a
-- zero-cell rect draws nothing and traps focus, so resizing clamps here
-- rather than raising.
local FLOOR = 0.05

-- Resize the focused window along `dim` ("width" or "height") by `delta`, a
-- signed fraction of the nearest enclosing split's extent (W1-3). The walk
-- climbs to the nearest ancestor whose axis divides that dimension — so
-- growing a nested window grows its whole subtree slot, vim's rule — and the
-- space comes from (returns to) the siblings proportionally. Returns whether
-- the layout changed; false when no split divides `dim`. Bad arguments raise;
-- user-facing spellings live in the `resize-window` command.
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
-- views exactly as `close` relies on (G3-4). A sole window is a no-op.
function iota.window.close_others(ctx)
  local t = tree_for(ctx)
  if t.root == t.focus then return end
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

-- Snapshot helper for `save` (W1-4): internal nodes as `{ dir, weights,
-- children }`, leaves as `{ path, focused }` — no userdata, so the result can
-- be held in a variable, edited, serialized by caller policy, or fed back to
-- `restore`. `path` is nil for pathless buffers.
local function snapshot(node, focus)
  if is_leaf(node) then
    local out = { path = node.view:buffer():file_path() }
    if node == focus then out.focused = true end
    return out
  end
  local weights = weights_of(node)
  local children, ws = {}, {}
  for i, child in ipairs(node.children) do
    children[i] = snapshot(child, focus)
    ws[i] = weights[i]
  end
  return { dir = node.dir, children = children, weights = ws }
end

-- This client's layout as a plain table (W1-4).
function iota.window.save(ctx)
  local t = tree_for(ctx)
  return snapshot(t.root, t.focus)
end

-- Rebuild this client's layout from a `save`-shaped table (W1-4). Leaf paths
-- resolve against already-open buffers; an unresolved or path-less leaf gets
-- a fresh empty scratch buffer — never a stamped path, which would make its
-- first save truncate the real file — and the unresolved paths are returned
-- so caller policy can load them (restore itself does no IO). New views
-- inherit the acting view's state (the G-3 rule); focus lands on the first
-- `focused` leaf, else the first leaf. Replaced views leave via the server's
-- visibility diff (G3-4). Malformed tables raise.
function iota.window.restore(ctx, layout)
  assert(type(layout) == "table", "restore: layout must be a table")
  local by_path = {}
  for _, buf in ipairs(iota.buffers()) do
    local p = buf:file_path()
    if p and not by_path[p] then by_path[p] = buf end
  end
  local state = ctx.view:state()
  local unresolved, focus = {}, nil

  local function build(node)
    assert(type(node) == "table", "restore: every node must be a table")
    if node.dir == nil then
      local buffer = node.path and by_path[node.path]
      if node.path and not buffer then unresolved[#unresolved + 1] = node.path end
      local view = iota.open_view(buffer or iota.create_buffer("", { workspace = ctx.workspace }))
      view:set_state(state)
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
  local t = tree_for(ctx)
  t.root = root
  t.focus = focus or collect_leaves(root)[1]
  emit(ctx, t)
  return unresolved
end

-- Click-to-caret (G4-4). The server resolves the wire `view` from the mouse
-- event and feeds this through the ordinary command seam, so `ctx.view` IS
-- the clicked view (not necessarily the tree's current focus) and the usual
-- fresh-coroutine/undo-boundary/render machinery applies for free.
--
-- Focus follows the click, but only when it actually changes a window: a
-- click in the already-focused window must not emit a layout (no layout
-- traffic for the common case of clicking where you're already typing). A
-- clicked view outside the tree entirely (e.g. a mirrored view no window
-- here shows) skips the focus step but still places the caret.
function iota.window.mouse_click(ctx)
  local row, col = tonumber(ctx.args and ctx.args[1]) or 0, tonumber(ctx.args and ctx.args[2]) or 0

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

  -- The viewport's top_line is the server-authoritative scroll (G1-2), not a
  -- client-cached guess — row is relative to it. position_to_offset (G4-5)
  -- clamps rather than raising, since a click is a gesture at wherever the
  -- user aimed. set_selections both breaks undo coalescing and normalizes.
  local vp = ctx.view:viewport()
  local off = ctx.buffer:position_to_offset(vp.top_line + row, col)
  ctx.view:set_selections({ { anchor = off, head = off } })
end

-- Neutral window commands (G3-7, G4-4). Packages bind keys to these (or call
-- the functions directly); `:sp`/`:vs` etc. are package aliases over them.
iota.command.define("split", function(ctx) iota.window.split(ctx, "h") end, { desc = "Split the window horizontally" })
iota.command.define("vsplit", function(ctx) iota.window.split(ctx, "v") end, { desc = "Split the window vertically" })
iota.command.define("close-window", function(ctx) iota.window.close(ctx) end, { desc = "Close the focused window" })
iota.command.define("focus-next", function(ctx) iota.window.focus_next(ctx) end, { desc = "Focus the next window" })
iota.command.define("close-others", function(ctx) iota.window.close_others(ctx) end, { desc = "Close every window but this one" })
iota.command.define("focus-direction", function(ctx)
  local dir = ctx.args and ctx.args[1]
  if not (dir == "left" or dir == "right" or dir == "up" or dir == "down") then
    iota.message("usage: focus-direction left|right|up|down")
    return
  end
  iota.window.focus_direction(ctx, dir)
end, { desc = "Focus the window in a direction: focus-direction <dir>" })
iota.command.define("mouse-click", iota.window.mouse_click, { desc = "Move the caret to where the mouse clicked" })
-- `resize-window width|height <delta>` (W1-6): the command-line spelling of
-- the resize primitive. Args are user input, so nonsense messages rather
-- than raising.
iota.command.define("resize-window", function(ctx)
  local dim = ctx.args and ctx.args[1]
  local delta = tonumber(ctx.args and ctx.args[2])
  if (dim ~= "width" and dim ~= "height") or not delta then
    iota.message("usage: resize-window width|height <delta>")
    return
  end
  if not iota.window.resize(ctx, dim, delta) then
    iota.message("cannot resize: no split along " .. dim)
  end
end, { desc = "Resize the focused window: resize-window width|height <delta>" })

-- ── What a window shows: the navigation contract (plan item 79) ─────────────
-- A window can change the buffer it shows without touching the buffer it
-- showed before: the leaf gets a fresh view on the target, the old view is
-- left to the server's visibility diff (G3-4, which keeps a session's
-- primary view alive), and the old buffer's caret is kept as a mark so
-- switching back lands where it left. Buffers therefore keep their
-- identity, unsaved text, undo history and diagnostics across navigation;
-- `edit` opens a file into a *new* buffer unless it is already open (then it
-- switches), and cross-file jumps ride the same path. `reload` is the old
-- in-place load, for what `:e!` means.

iota.buffer = iota.buffer or {}

local last_pos = {}   -- buffer id -> mark at the caret when a window last left it
local alternate = {}  -- view id -> the buffer handle that view's window showed before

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

-- Whether `buf` is a results surface (the `search-results` mode): filled by
-- inserts, so `is_modified` reads true, yet nothing in it is the user's
-- work. Counts of unsaved buffers and refusals that protect them skip these.
function iota.buffer.is_transient(buf)
  if not (iota.mode and iota.mode.active) then return false end
  for _, name in ipairs(iota.mode.active(buf)) do
    if name == "search-results" then return true end
  end
  return false
end

-- A buffer's display name: its path, or `[No Name]`.
function iota.buffer.name(buf)
  return buf:file_path() or "[No Name]"
end

local function resolve(path)
  if iota.io and iota.io.resolve then return iota.io.resolve(path) end
  return path
end

-- The open buffer whose file is `path` (compared absolute and normalized),
-- or nil.
function iota.buffer.find(path)
  local want = resolve(path)
  for _, b in ipairs(iota.buffers()) do
    local p = b:file_path()
    if p and resolve(p) == want then return b end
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

local function remember_position(view)
  local buf = view:buffer()
  local id = buf:id()
  if last_pos[id] then pcall(function() last_pos[id]:free() end) end
  last_pos[id] = buf:create_mark(primary_head_of(view))
end

local function restore_position(view, buf)
  local mark = last_pos[buf:id()]
  if not mark then return end
  last_pos[buf:id()] = nil
  local ok, at = pcall(function() return mark:position() end)
  pcall(function() mark:free() end)
  if ok and at then view:set_selections({ { anchor = at, head = at } }) end
end

-- Swap a leaf's view for a fresh view on `buf`, inheriting the state; the
-- previous view's caret is remembered on its buffer, and the new view's
-- caret restored from any earlier visit. Returns the new view (the old
-- handle stays valid only until the server's diff runs).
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
  iota.window.__emit(client, t.focus.view, layout_windows(t.root, 0, 0, 1, 1, {}))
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

-- Open `path` in the focused window [yields]: an already-open buffer is
-- shown (a switch); an untouched unnamed scratch buffer (the startup buffer)
-- is loaded in place, vim's rule, so the first `:e` leaves no empty buffer
-- behind; otherwise the file loads into a new buffer that is then shown.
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
  if cur:file_path() == nil and not cur:is_modified() and cur:len_bytes() == 0 then
    local status, err = iota.io.edit(view, path)
    if not status then return nil, err end
    iota.workspace.place(cur, path, ctx.workspace)
    return view, status, "loaded"
  end
  local buf = iota.create_buffer("", { workspace = ctx.workspace })
  local token = buf:stage_read(path)
  local ok, why = coroutine.yield({ __effect = "io", token = token })
  if not ok then
    buf:close()
    return nil, { code = "io_read", message = why }
  end
  local status, lerr = buf:apply_load(token)
  if not status then
    buf:close()
    return nil, lerr
  end
  -- The file's workspace, now that it has a path (WS-3): the one whose root
  -- is the longest prefix, else the acting one as a loose file.
  iota.workspace.place(buf, path, ctx.workspace)
  return iota.buffer.show(ctx, buf), status, "loaded"
end

-- Every open buffer in editor order, as `{ index, buffer, name, modified }`.
function iota.buffer.list()
  local out = {}
  for i, b in ipairs(iota.buffers()) do
    out[i] = { index = i, buffer = b, name = iota.buffer.name(b), modified = b:is_modified() }
  end
  return out
end

-- Resolve `what` — a 1-based index, an exact name, or a unique substring of
-- a name — to an open buffer; `nil, message` otherwise.
function iota.buffer.resolve(what)
  local entries = iota.buffer.list()
  local n = tonumber(what)
  if n then
    local e = entries[n]
    if e then return e.buffer end
    return nil, "no buffer " .. tostring(what)
  end
  for _, e in ipairs(entries) do
    if e.name == what then return e.buffer end
  end
  local hits = {}
  for _, e in ipairs(entries) do
    if e.name:find(what, 1, true) then hits[#hits + 1] = e end
  end
  if #hits == 1 then return hits[1].buffer end
  if #hits == 0 then return nil, "no buffer matches " .. tostring(what) end
  return nil, "more than one buffer matches " .. tostring(what)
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

-- Close `buf` (item 79's `kill-buffer`): every window in every client that
-- shows it first switches to that window's alternate, else the next open
-- buffer, else a fresh scratch buffer — a window never shows a dead view.
-- A modified buffer is refused unless `force`.
function iota.buffer.kill(ctx, buf, force)
  if not is_open(buf) then return nil, "buffer already closed" end
  if buf:is_modified() and not force then
    return nil, "E89: No write since last change for buffer " .. iota.buffer.name(buf)
  end
  local id = buf:id()
  local fallback
  local function fallback_for(view)
    local alt = alternate[view:id()]
    if is_open(alt) and alt:id() ~= id then return alt end
    local next_buf = neighbour(buf, 1)
    if next_buf and next_buf:id() ~= id then return next_buf end
    if not fallback then
      fallback = iota.create_buffer("", { workspace = iota.workspace.of(buf) })
    end
    return fallback
  end
  for client, t in pairs(trees) do
    local changed = false
    for _, leaf in ipairs(collect_leaves(t.root)) do
      -- A departed client's tree is never pruned, and its views are gone:
      -- a leaf whose view raises is left alone rather than taking the kill
      -- down with it.
      local alive, shown = pcall(function() return leaf.view:buffer():id() end)
      if alive and shown == id then
        local target = fallback_for(leaf.view)
        local old = leaf.view
        local view = iota.open_view(target)
        view:set_state(old:state())
        restore_position(view, target)
        leaf.view = view
        changed = true
      end
    end
    if changed then
      iota.window.__emit(client, t.focus.view, layout_windows(t.root, 0, 0, 1, 1, {}))
    end
  end
  if last_pos[id] then
    pcall(function() last_pos[id]:free() end)
    last_pos[id] = nil
  end
  buf:close()
  return true
end

-- ── Commands ────────────────────────────────────────────────────────────────

iota.command.define("buffer", function(ctx)
  local what = ctx.args and ctx.args[1]
  if not what then
    local alt = iota.buffer.alternate_of(ctx)
    if not alt then iota.message("no alternate buffer"); return end
    iota.buffer.show(ctx, alt)
    return
  end
  local buf, err = iota.buffer.resolve(what)
  if not buf then iota.message(err); return end
  iota.buffer.show(ctx, buf)
  iota.status(iota.buffer.name(buf))
end, { desc = "Show a buffer by number or name: buffer <n|name>" })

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

iota.command.define("kill-buffer", function(ctx)
  local what = ctx.args and ctx.args[1]
  local buf, err
  if what == nil or what == "!" then
    buf = tree_for(ctx).focus.view:buffer()
  else
    buf, err = iota.buffer.resolve(what)
    if not buf then iota.message(err); return end
  end
  local force = what == "!" or (ctx.args and ctx.args[2] == "!")
  local name = iota.buffer.name(buf)
  local ok, kerr = iota.buffer.kill(ctx, buf, force)
  if not ok then iota.message(kerr); return end
  iota.status("closed " .. name)
end, { desc = "Close a buffer, its windows showing another: kill-buffer [n|name] [!]" })

-- `list-buffers`: one row per buffer in the results window — index, a `+`
-- for unsaved changes, name; `<cr>` shows that buffer in the window the list
-- came from.
iota.command.define("list-buffers", function(ctx)
  local lines = {}
  for _, e in ipairs(iota.buffer.list()) do
    lines[#lines + 1] = string.format("%3d %s %s", e.index, e.modified and "+" or " ", e.name)
  end
  local session = iota.project.results_session(ctx, { on_select = function(sctx, s, line)
    local index = tonumber(line:match("^%s*(%d+)"))
    local buf = index and iota.buffer.list()[index] and iota.buffer.list()[index].buffer
    if not buf then iota.message("no buffer on this line"); return end
    if s.origin_view and iota.window.focus_view(sctx, s.origin_view:id()) then
      iota.buffer.show(sctx, buf)
    else
      iota.buffer.show(sctx, buf)
    end
  end })
  local buf = session.buffer
  buf:sync()
  buf:insert(0, table.concat(lines, "\n") .. "\n")
  session.view:set_selections({ { anchor = 0, head = 0 } })
  iota.status(#lines .. (#lines == 1 and " buffer" or " buffers"))
end, { desc = "List the open buffers; <cr> shows one" })

-- ── The jump list (KS-8, docs/keybinding_packages.org §8) ────────────────────
-- A per-window ring of positions a window has been at: entries are
-- `{ buffer, mark }` (a mark, so the position follows edits), pushed by
-- whatever a package calls a jump (a buffer switch pushes here itself;
-- search accepts push; vim's `G`/`n`/`%` and emacs's mark ring are policy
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

-- Append a position of `view` (its caret unless `at` is given) to `ring` —
-- replacing the newest entry when it is this exact position (so a jump
-- from where the last one landed does not stutter; vim dedupes by line,
-- but a same-line search would then eat its own origin) — and park the
-- walk past the live end.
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

-- Land the focused window on `entry`: switch buffers if needed, then place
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
-- index — for tests and browsers; closed buffers' entries are dropped.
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

iota.command.define("jump-back", function(ctx)
  if not iota.jumps.back(ctx) then iota.message("at the oldest position") end
end, { desc = "Go back to the previous position in the jump list" })
iota.command.define("jump-forward", function(ctx)
  if not iota.jumps.forward(ctx) then iota.message("at the newest position") end
end, { desc = "Go forward in the jump list" })
