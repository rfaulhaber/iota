-- iota standard library (core): the neutral window / split-tree manager.
--
-- Mechanism/policy split (docs/tui.md G3-1): *which* views exist, how rects
-- reach the client, and what renders are the server's job; *how* windows arrange
-- — the split-tree shape, even-split geometry, and focus cycling — is paradigm
-- policy and lives here. This is a neutral tool (keymap-state-mode.md §13): vim
-- binds `C-w s`/`C-w v`/etc. to the commands below, a future emacs package would
-- bind `C-x 2`, and both drive the same tree.
--
-- Per-client trees (G3-2): windows are independent per connection by default
-- (DESIGN §3.2), so every tree keys on `ctx.client`. A client's tree is seeded
-- lazily from `ctx.view` (its focused view) as the sole leaf on first use.
--
-- The tree is nodes of two shapes:
--   leaf     = { view = <ViewHandle> }
--   internal = { dir = "h"|"v", children = { <node>, ... } }
-- `dir` "h" stacks children (divides height); "v" places them side by side
-- (divides width). v1 is even splits only — each level divides its axis equally,
-- no ratios and no interactive resize.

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

-- Walk the tree, dividing each node's rect evenly along its axis, appending one
-- `{ view, fx, fy, fw, fh }` window per leaf. Fractions of the drawable area in
-- 0..1 (G3-1): the server multiplies them by the client's cell size.
local function layout_windows(node, fx, fy, fw, fh, out)
  if is_leaf(node) then
    out[#out + 1] = { view = node.view, fx = fx, fy = fy, fw = fw, fh = fh }
    return out
  end
  local n = #node.children
  if node.dir == "v" then
    local w = fw / n
    for i, child in ipairs(node.children) do
      layout_windows(child, fx + (i - 1) * w, fy, w, fh, out)
    end
  else
    local h = fh / n
    for i, child in ipairs(node.children) do
      layout_windows(child, fx, fy + (i - 1) * h, fw, h, out)
    end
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

-- Split the focused window, showing a new view on the same buffer. `dir` is
-- "h" (stacked, `:split`) or "v" (side by side, `:vsplit`). The new window is
-- inserted as the focused leaf's sibling and becomes focused (vim behaviour).
function iota.window.split(ctx, dir)
  local t = tree_for(ctx)
  local leaf = { view = iota.open_view(ctx.buffer) }
  -- A fresh view starts in the core default state; the new window should feel
  -- like the one it split from (vim: normal stays normal; cua: insert stays
  -- insert). State inheritance is the paradigm-neutral rule.
  leaf.view:set_state(ctx.view:state())
  local parent, idx = find_parent(t.root, t.focus)
  if not parent then
    -- The focused leaf is the whole tree: wrap it and the newcomer in a fresh
    -- split. New window first, so it lands above (`h`) / left (`v`) like vim.
    t.root = { dir = dir, children = { leaf, t.focus } }
  elseif parent.dir == dir then
    table.insert(parent.children, idx, leaf)  -- new sibling just before the old
  else
    -- Axis change: replace the focused leaf with a nested split of the two.
    parent.children[idx] = { dir = dir, children = { leaf, t.focus } }
  end
  t.focus = leaf
  emit(ctx, t)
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
  if #parent.children == 1 then
    -- A split with one child left collapses into that child, in its grandparent
    -- (or as the new root) — no degenerate single-child internal nodes survive.
    local only = parent.children[1]
    local grand, gidx = find_parent(t.root, parent)
    if grand then grand.children[gidx] = only else t.root = only end
  end
  t.focus = neighbour
  emit(ctx, t)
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

-- Neutral window commands (G3-7). Packages bind keys to these (or call the
-- functions directly); `:sp`/`:vs` etc. are package aliases over them.
iota.command.define("split", function(ctx) iota.window.split(ctx, "h") end)
iota.command.define("vsplit", function(ctx) iota.window.split(ctx, "v") end)
iota.command.define("close-window", function(ctx) iota.window.close(ctx) end)
iota.command.define("focus-next", function(ctx) iota.window.focus_next(ctx) end)
