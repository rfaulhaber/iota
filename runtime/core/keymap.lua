-- iota standard library (core): the state + keymap registries and the trie walk.
--
-- This is the neutral resolution mechanism (docs/keymap-state-mode.org). It
-- defines *how* keys resolve against tries; it imposes no paradigm. Packages
-- (vim, emacs, …) supply states, keymaps, and fallbacks over it.

iota.state = iota.state or {}
iota.state.__defs = iota.state.__defs or {}
function iota.state.define(name, def)
  assert(type(name) == "string", "state name must be a string")
  assert(type(def) == "table", "state definition must be a table")
  iota.state.__defs[name] = def
end

-- The live keymap trie of a defined state. Bind into it the way you bind into
-- `iota.keymap.base`: an extension or a user's `init.lua` adds a key to a
-- package's state with `iota.state.keymap("normal")["g"] = { … }` rather than
-- redefining the state. The router walks the trie on every key, so a binding
-- added here is live at once. nil for an unknown state.
function iota.state.keymap(name)
  local def = iota.state.__defs[name]
  if def == nil then return nil end
  if def.keymaps == nil then def.keymaps = {} end
  return def.keymaps
end

-- The state every freshly opened view starts in. The core baseline is
-- "insert" (right for base/cua). A modal package calls this once, after
-- defining its own states, to set a different default. Vim sets "normal" so
-- that the session's first view, which has no prior split to inherit from,
-- does not start in insert mode.
function iota.state.set_default(name)
  assert(type(name) == "string", "state name must be a string")
  assert(iota.state.__defs[name], "unknown state: " .. tostring(name))
  iota.__set_default_state(name)
  iota.state.__default = name
end
iota.state.__default = iota.state.__default or "insert"

-- The state a view goes back to when what it is doing now is over. A state
-- that takes over the keyboard for a while (a prompt, a key capture) defines
-- `resting(view)`, which says what it was entered from. For every other state
-- the answer is the view's state itself. Such a state records where to return
-- with this function, not `view:state()`, so that one can open over another.
-- With `view:state()`, the second would return into the first, whose session
-- is gone by then.
function iota.state.resting(view)
  local name = view:state()
  local def = iota.state.__defs[name]
  if def == nil or def.resting == nil then return name end
  return def.resting(view) or iota.state.__default
end

iota.keymap = iota.keymap or {}
iota.keymap.base = iota.keymap.base or {}

-- The candidate maps for a key in `ctx`, highest priority first: the active
-- state's keymap, then each active mode's map in category order (DESIGN §8.1
-- step 2), then base. A state marked `exclusive = true` consults only its own
-- map, so every unbound key reaches its fallback. A state that reads raw keys
-- (`describe-key`'s capture) needs this, since modes and base would otherwise
-- take keys like <tab> from it. The `iota.mode` check lets a runtime without
-- the mode framework loaded still walk (the base install always loads it).
local function candidate_maps(ctx)
  local state = iota.state.__defs[ctx.state]
  local candidates = {}
  if state and state.keymaps then candidates[#candidates + 1] = state.keymaps end
  if state and state.exclusive then return candidates end
  if iota.mode then
    for _, map in ipairs(iota.mode.candidate_keymaps(ctx.buffer)) do
      candidates[#candidates + 1] = map
    end
  end
  candidates[#candidates + 1] = iota.keymap.base
  return candidates
end

-- Binding metadata keys: everything else on a node is a continuation token.
-- Public because every enumerator over a keymap (`continuations` below,
-- `list-bindings`, the manual's generator) has to skip the same keys
-- `walk` skips (docs/help.org).
function iota.keymap.is_metadata(key)
  return key == "run" or key == "when" or key == "desc" or key == "capture"
end
local is_metadata = iota.keymap.is_metadata

-- Whether a resolved binding takes the next key as its literal argument.
-- `capture` is normally the flag `true`; a predicate decides per keystroke
-- instead: vim's `q` takes a register name when idle and stops the recording at
-- once when armed (docs/keybinding_packages.org). Evaluated where `when` is:
-- only for the binding that won.
function iota.keymap.__captures(node, ctx)
  local c = node.capture
  if type(c) == "function" then return c(ctx) == true end
  return c == true
end

-- Walk the candidate maps for the full token sequence and report facts for the
-- Rust router to act on:
--   run      = the complete binding at this node, resolved through `when`
--              fallthrough (highest-priority map whose predicate passes), or nil
--   more     = whether some candidate has a longer binding (a continuation)
--   capture  = whether the resolved binding takes the next key as a literal
--              argument (as `m`, `` ` `` and `'` do), delivered as `ctx.arg`
--   fallback = the active state's fallback function, or nil
-- A node may have both `run` and child tokens (an ambiguous prefix like `d`
-- vs `dd`): then `run` and `more` are both set and the router arms the timeout.
function iota.keymap.walk(ctx, tokens)
  local state = iota.state.__defs[ctx.state]
  local candidates = candidate_maps(ctx)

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
        if not is_metadata(k) then more = true break end
      end
      if run == nil and node.run ~= nil then
        local r, guard = node.run, node.when
        if type(r) == "string" then r = iota.command.__defs[r] end
        -- A `when` predicate selects; a false one falls through to the next
        -- candidate map rather than consuming the key.
        if type(r) == "function" and (guard == nil or guard(ctx)) then
          run = r
          capture = iota.keymap.__captures(node, ctx)
        end
      end
    end
  end
  return { run = run, more = more, capture = capture, fallback = state and state.fallback or nil }
end

-- Label each candidate map for a trace, in `candidate_maps` order: the state
-- map, each contributing mode (paired index-for-index with `iota.mode.active`
-- under the same "has keybindings" filter `candidate_keymaps` applies), then
-- base.
local function candidate_origins(ctx)
  local state = iota.state.__defs[ctx.state]
  local out = {}
  if state and state.keymaps then out[#out + 1] = "state:" .. tostring(ctx.state) end
  if state and state.exclusive then return out end
  if iota.mode and ctx.buffer then
    for _, name in ipairs(iota.mode.active(ctx.buffer)) do
      local spec = iota.mode.__defs[name]
      if spec and spec.keybindings then
        out[#out + 1] = "mode:" .. name .. " (" .. tostring(spec.category) .. ")"
      end
    end
  end
  out[#out + 1] = "base"
  return out
end

-- The explain variant of `walk` (docs/keybinding_packages.org): the same
-- candidates in the same order, but every candidate is reported instead of
-- stopping at the first winner. Per candidate: `origin`, `reached` (the
-- token path led to a node), `has_run`, `run` (the command name, or
-- "<function>"), `more` (this map continues past the sequence), `when` (true /
-- false when evaluated, "skipped" for a predicate the real walk would not
-- have reached, "error: …" for one that raised), `winner`, `capture`, and the
-- binding's `desc`. Predicates run only where `walk` would run them, under
-- `pcall`. The result also carries the sequence-level facts (`winner` index,
-- `run`, `more`, `capture`, whether the state has a `fallback`) and the
-- view's live pending state.
function iota.keymap.explain(ctx, tokens)
  local state = iota.state.__defs[ctx.state]
  local maps = candidate_maps(ctx)
  local origins = candidate_origins(ctx)
  local rows, winner, run_name, more, capture = {}, nil, nil, false, false
  for i, map in ipairs(maps) do
    local row = {
      origin = origins[i] or "?", reached = false, has_run = false,
      more = false, winner = false, capture = false,
    }
    local node = map
    for _, tok in ipairs(tokens) do
      if type(node) ~= "table" then node = nil break end
      node = node[tok]
      if node == nil then break end
    end
    if type(node) == "function" then
      row.reached, row.has_run, row.run = true, true, "<function>"
      if winner == nil then
        winner, run_name, row.winner = i, row.run, true
      end
    elseif type(node) == "table" then
      row.reached = true
      for k in pairs(node) do
        if not is_metadata(k) then row.more, more = true, true break end
      end
      row.desc = node.desc
      if node.run ~= nil then
        row.has_run = true
        local r = node.run
        if type(r) == "string" then
          row.run = r
          r = iota.command.__defs[r]
          if r == nil then row.run = row.run .. " (unknown command)" end
        else
          row.run = "<function>"
        end
        if winner ~= nil or type(r) ~= "function" then
          if node.when ~= nil then row.when = "skipped" end
        else
          local pass = true
          if node.when ~= nil then
            local ok, verdict = pcall(node.when, ctx)
            if ok then
              pass = verdict and true or false
              row.when = pass
            else
              pass = false
              row.when = "error: " .. tostring(verdict)
            end
          end
          if pass then
            winner, run_name, row.winner = i, row.run, true
            row.capture = iota.keymap.__captures(node, ctx)
            capture = row.capture
          end
        end
      end
    end
    rows[#rows + 1] = row
  end
  return {
    tokens = tokens,
    state = ctx.state,
    candidates = rows,
    winner = winner,
    run = run_name,
    more = more,
    capture = capture,
    fallback = state ~= nil and state.fallback ~= nil,
    pending = iota.keymap.pending(ctx.view),
  }
end

-- The node `tokens` leads to in `map`, or nil when the path leaves the trie.
local function reach(map, tokens)
  local node = map
  for _, tok in ipairs(tokens) do
    if type(node) ~= "table" then return nil end
    node = node[tok]
    if node == nil then return nil end
  end
  return node
end

-- Whether a node has a child token, i.e. some longer binding continues.
local function continues(node)
  if type(node) ~= "table" then return false end
  for k in pairs(node) do
    if not is_metadata(k) then return true end
  end
  return false
end

-- A binding's description: its own `desc`, else its command's.
local function binding_desc(node, run_name)
  if type(node) == "table" and node.desc then return node.desc end
  if type(run_name) == "string" and iota.command and iota.command.describe then
    local meta = iota.command.describe(run_name)
    return meta and meta.desc or nil
  end
  return nil
end

-- The tokens reachable in one step past `tokens`, for `ctx`'s view
-- (docs/help.org): the "what can I press now" list
-- that which-key, `list-bindings` and the manual's generator all read. Merged
-- across the candidate maps in `walk`'s order (state, then active modes by
-- category, then base; an exclusive state only its own), first-wins per
-- token exactly as `walk` resolves: a binding whose `when` declines or
-- raises falls through to the next map's binding for the same token, and
-- a prefix continues if any map continues. Sorted by token. Each entry:
--   token  = the key
--   run    = the command name, "<function>" for a closure, nil for a pure
--            prefix; a name no command has reads "name (unknown command)"
--   desc   = the binding's `desc`, else its command's, else nil
--   more   = a longer binding continues past this token
--   when   = true (no predicate, or it passed), false (every candidate
--            declined), or "error: …" (the one that raised; it is reported
--            and never propagated)
--   origin = the map the entry came from, labeled as `explain` labels them
function iota.keymap.continuations(ctx, tokens)
  assert(type(tokens) == "table", "iota.keymap.continuations: tokens must be a list")
  local maps = candidate_maps(ctx)
  local origins = candidate_origins(ctx)
  local entries, order = {}, {}
  for i, map in ipairs(maps) do
    local node = reach(map, tokens)
    if type(node) == "table" then
      for tok, child in pairs(node) do
        if not is_metadata(tok) then
          local entry = entries[tok]
          if entry == nil then
            entry = { token = tok, more = false, when = true }
            entries[tok] = entry
            order[#order + 1] = tok
          end
          if continues(child) then entry.more = true end
          if not entry.settled then
            -- The candidate this map offers for the token: a bare function
            -- leaf, a node with `run`, or a pure prefix (no candidate).
            local run_name, resolved, verdict
            if type(child) == "function" then
              run_name, resolved, verdict = "<function>", true, true
            elseif type(child) == "table" and child.run ~= nil then
              local r = child.run
              if type(r) == "string" then
                run_name = r
                r = iota.command.__defs[r]
                if r == nil then run_name = run_name .. " (unknown command)" end
              else
                run_name = "<function>"
              end
              resolved = type(r) == "function"
              if not resolved then
                verdict = false
              elseif child.when == nil then
                verdict = true
              else
                local ok, pass = pcall(child.when, ctx)
                if ok then
                  verdict = pass and true or false
                else
                  verdict = "error: " .. tostring(pass)
                end
              end
            end
            if run_name ~= nil then
              -- The first candidate is reported even when it declines, so a
              -- token every map declines still names what declined it; a later
              -- candidate that passes replaces it and settles the token.
              if verdict == true or entry.run == nil then
                entry.run = run_name
                entry.when = verdict
                entry.origin = origins[i]
                -- A prefix's own desc from a higher map stands when the
                -- binding that completes the token has none.
                entry.desc = binding_desc(child, run_name) or entry.desc
              end
              if verdict == true then entry.settled = true end
            elseif entry.origin == nil then
              entry.origin = origins[i]
              entry.desc = type(child) == "table" and child.desc or nil
            end
          end
        end
      end
    end
  end
  table.sort(order)
  local out = {}
  for n, tok in ipairs(order) do
    local entry = entries[tok]
    entry.settled = nil
    out[n] = entry
  end
  -- A predicate that raised is recorded on its row. It is also reported once
  -- per call, with the keys it was asked about, and logged in full.
  for _, entry in ipairs(out) do
    if type(entry.when) == "string" and entry.when:sub(1, 6) == "error:" then
      local keys = {}
      for i, t in ipairs(tokens) do keys[i] = t end
      keys[#keys + 1] = entry.token
      local text = "when raised at " .. table.concat(keys, " ") .. ": " .. entry.when:sub(8)
      iota.message(text)
      if iota.log then iota.log("error", text) end
      break
    end
  end
  return out
end

local function sorted_keys(t)
  local keys = {}
  for k in pairs(t) do keys[#keys + 1] = k end
  table.sort(keys)
  return keys
end

-- Every key that runs the command `name`, across every map a view could
-- consult (docs/help.org): each defined state's
-- keymap, each mode's keybindings (active or not), and base. Rows are
-- `{ tokens, origin }` with `origin` one of `state:<name>`, `mode:<name>`,
-- `base`; states and modes by name, tokens in depth-first token order
-- within a map. Computed on demand: the maps are small, and a cache would
-- need invalidating on every rebind. A binding that runs a closure has no
-- command name, so it is not listed here, and `describe-command` says so.
-- `ctx` is accepted for symmetry with `continuations`; nothing is evaluated.
function iota.keymap.bindings_for(ctx, name)
  assert(type(name) == "string", "iota.keymap.bindings_for: name must be a string")
  local rows = {}
  local function collect(map, origin)
    local function visit(node, path)
      if type(node) ~= "table" then return end
      if node.run == name then rows[#rows + 1] = { tokens = path, origin = origin } end
      local keys = {}
      for k in pairs(node) do
        if not is_metadata(k) then keys[#keys + 1] = k end
      end
      table.sort(keys)
      for _, k in ipairs(keys) do
        local child = {}
        for i, t in ipairs(path) do child[i] = t end
        child[#child + 1] = k
        visit(node[k], child)
      end
    end
    visit(map, {})
  end
  for _, state in ipairs(sorted_keys(iota.state.__defs)) do
    local def = iota.state.__defs[state]
    if type(def.keymaps) == "table" then collect(def.keymaps, "state:" .. state) end
  end
  if iota.mode then
    for _, mode in ipairs(sorted_keys(iota.mode.__defs)) do
      local spec = iota.mode.__defs[mode]
      if type(spec.keybindings) == "table" then collect(spec.keybindings, "mode:" .. mode) end
    end
  end
  collect(iota.keymap.base, "base")
  return rows
end

-- The router's live pending input for `view`: nil when idle, else
-- `{ tokens, count?, register?, awaiting? }`, where `awaiting` is "register"
-- between `"` and its name, "arg" while a capture binding waits for its key.
-- A command reads the sequence that invoked it here, since `ctx.key` holds
-- only the last token. Read-only: the router makes every transition.
function iota.keymap.pending(view)
  assert(view ~= nil, "iota.keymap.pending: need a view")
  if iota.keymap.__pending == nil then return nil end
  return iota.keymap.__pending(view)
end

-- Keyboard macros (docs/keybinding_packages.org): the neutral record and
-- replay primitives packages build `q`/`@` and `F3`/`F4` on.
--
-- `record(ctx, true)` arms the client of `ctx`: every key it types from the
-- *next* keystroke on is appended to a recording (the arming key is not),
-- whichever window or buffer the key goes to. `record(ctx, false)` disarms and
-- returns the captured tokens as a list, without the sequence that invoked the
-- disarm (all of it: `C-x )`, not just the `)`), or nil when the client was not
-- recording. Committed text (paste, IME) has no token and is not recorded.
function iota.keymap.record(ctx, armed)
  assert(type(ctx) == "table" and ctx.client and ctx.view, "iota.keymap.record: need a ctx")
  assert(type(armed) == "boolean", "iota.keymap.record: armed must be a boolean")
  return iota.keymap.__record(ctx.client, ctx.view, armed)
end

-- Queue `tokens` (a list of canonical key tokens) to replay into `view` as
-- ordinary input once the current segment ends: each token resolves through
-- the keymap under the acting client, a command that yields demotes as usual, a
-- key that moves the focus takes the ones after it along,
-- and the keys replayed are not themselves recorded. Bounded: a batch that
-- would carry the queue past the macro limit is refused with nil, err, and a
-- drain feeds at most that many keys before dropping the rest. That is how a
-- recursive macro ends. Returns true when queued.
function iota.keymap.inject(view, tokens)
  assert(view ~= nil, "iota.keymap.inject: need a view")
  assert(type(tokens) == "table", "iota.keymap.inject: tokens must be a list")
  return iota.keymap.__inject(view, tokens)
end

-- Committed text bypasses key resolution and self-inserts as one batch.
-- It is a self-insert, so it coalesces into the pending undo group like the
-- insert-state fallback does (DESIGN §7).
--
-- A state may intercept committed text with a `commit` handler: the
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
