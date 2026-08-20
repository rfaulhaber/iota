-- iota standard library (core): the state + keymap registries and the trie walk.
--
-- This is the neutral resolution mechanism (keymap-state-mode.org §6, §13). It
-- defines *how* keys resolve against tries; it imposes no paradigm. Packages
-- (vim, emacs, …) supply states, keymaps, and fallbacks over it.

iota.state = iota.state or {}
iota.state.__defs = iota.state.__defs or {}
function iota.state.define(name, def)
  assert(type(name) == "string", "state name must be a string")
  assert(type(def) == "table", "state definition must be a table")
  iota.state.__defs[name] = def
end

-- The state every freshly opened view starts in (G5-1). The core baseline is
-- "insert" (right for base/cua); a modal package calls this once, after
-- defining its own states, to claim the default instead — e.g. vim wants
-- "normal" so the session's first view doesn't start in insert mode with no
-- prior split to inherit from.
function iota.state.set_default(name)
  assert(type(name) == "string", "state name must be a string")
  assert(iota.state.__defs[name], "unknown state: " .. tostring(name))
  iota.__set_default_state(name)
end

iota.keymap = iota.keymap or {}
iota.keymap.base = iota.keymap.base or {}

-- Walk the candidate maps (the active state's keymap, then the base map) for the
-- full token sequence and report facts for the Rust router to act on:
--   run      = the complete binding at this node, resolved through `when`
--              fallthrough (highest-priority map whose predicate passes), or nil
--   more     = whether some candidate has a longer binding (a continuation)
--   capture  = whether the resolved binding wants the next key as a literal
--              argument (§6.1: `m`, `` ` ``, `'`) — delivered as `ctx.arg`
--   fallback = the active state's fallback function, or nil
-- A node may carry both `run` and child tokens (an ambiguous prefix like `d`
-- vs `dd`): then `run` and `more` are both set and the router arms the timeout.
function iota.keymap.walk(ctx, tokens)
  local state = iota.state.__defs[ctx.state]
  local candidates = {}
  if state and state.keymaps then candidates[#candidates + 1] = state.keymaps end
  -- Active modes contribute keymaps below the state map and above base, in
  -- category-priority order (DESIGN §8.1 step 2). Guarded so a runtime without
  -- the mode framework loaded still walks (the base install always loads it).
  if iota.mode then
    for _, map in ipairs(iota.mode.candidate_keymaps(ctx.buffer)) do
      candidates[#candidates + 1] = map
    end
  end
  candidates[#candidates + 1] = iota.keymap.base

  local run, more, capture = nil, false, false
  for _, map in ipairs(candidates) do
    local node = map
    for _, tok in ipairs(tokens) do
      if type(node) ~= "table" then node = nil break end
      node = node[tok]
      if node == nil then break end
    end
    if type(node) == "function" then
      -- bare-function leaf binding: complete, no continuation
      if run == nil then run = node end
    elseif type(node) == "table" then
      -- `capture` is metadata like `run`/`when`/`desc`, not a continuation key.
      for k in pairs(node) do
        if k ~= "run" and k ~= "when" and k ~= "desc" and k ~= "capture" then more = true break end
      end
      if run == nil and node.run ~= nil then
        local r, guard = node.run, node.when
        if type(r) == "string" then r = iota.command.__defs[r] end
        -- A `when` predicate selects; a false one falls through to the next
        -- candidate map rather than swallowing the key.
        if type(r) == "function" and (guard == nil or guard(ctx)) then
          run = r
          capture = node.capture == true
        end
      end
    end
  end
  return { run = run, more = more, capture = capture, fallback = state and state.fallback or nil }
end

-- Committed text bypasses key resolution and self-inserts as one batch (§3).
-- It is a self-insert, so it coalesces into the pending undo group like the
-- insert-state fallback does (DESIGN §7, decision 16).
--
-- A state may intercept committed text with a `commit` handler (§9.7): the
-- `command-line` state routes it to its line accumulator rather than the
-- buffer, so pasted/committed text edits the prompt, not the document.
function iota.keymap.commit_text(ctx)
  local state = iota.state.__defs[ctx.state]
  if state and type(state.commit) == "function" then
    state.commit(ctx)
    return
  end
  if ctx.text and #ctx.text > 0 then
    ctx.view:insert(ctx.text, { coalesce = true })
  end
end
