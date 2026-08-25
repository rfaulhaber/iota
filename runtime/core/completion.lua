-- Completion framework policy (docs/completion.org): the source registry
-- (CP-2), session verbs over the engine privates (`iota.completion.__*`,
-- installed by the engine before this loads), the completion-category keymap
-- layer (CP-6), and the buffer-word source.
--
-- The engine owns the per-keystroke half (the post-segment sweep, filtering,
-- panel paint); this module owns the policy moments: what sources run, where
-- the prefix starts, what accept does. Trigger mechanism is paradigm-neutral
-- and base defaults to manual (CP-5) — nothing here fires without a key.

iota.completion = iota.completion or {}
iota.completion.__sources = {}

-- Register a completion source (CP-2, the docs/lsp.org §12 seam):
--   `spec` = { name, trigger_chars?, languages?, sites?, priority?, complete }
-- `complete(ctx)` receives `{ site, text, view, buffer }` where `text` is the
-- prefix being completed; it returns a list of candidates (strings or
-- `{ label = ... }` tables) or `nil, err` for an environmental failure
-- (DESIGN §9). It may yield — a parking source's batch lands when it resumes
-- (CS-3; CS-1 consumes synchronous batches only). Higher `priority` runs
-- earlier (default 0, ties by registration order).
function iota.completion.register(spec)
  assert(type(spec) == "table", "completion.register: spec must be a table")
  assert(type(spec.name) == "string", "completion.register: `name` is required")
  assert(type(spec.complete) == "function", "completion.register: `complete` is required")
  spec.priority = spec.priority or 0
  local sources = iota.completion.__sources
  sources[#sources + 1] = spec
end

-- Whether `view` has a live session — the keymap layer's `when` predicate.
function iota.completion.active(view)
  return iota.completion.__active(view)
end

-- The selected row (1-based), or nil while browsing has not started — the
-- accept binding's `when` predicate (CP-6: `<cr>` means newline until a row
-- is explicitly selected).
function iota.completion.selected(view)
  return iota.completion.__selected(view)
end

function iota.completion.dismiss(view)
  return iota.completion.__close(view)
end

function iota.completion.select(view, delta)
  return iota.completion.__select(view, delta)
end

-- The word-prefix boundary: byte offset where the completion prefix starts,
-- scanning back over `[%w_]` from the primary head. ASCII word characters
-- only in CS-1 (Lua patterns are byte-based).
local function prefix_start(buffer, head)
  local line = buffer:byte_to_line(head)
  local line_start = buffer:line_to_byte(line)
  local before = buffer:slice(line_start, head)
  local word = before:match("[%w_]*$") or ""
  return head - #word
end

local function primary_head(view)
  for _, cursor in ipairs(view:cursors()) do
    if cursor.primary then return cursor.head end
  end
  return nil
end

-- Ensure the completion-category keymap layer is active for `buffer` — a
-- one-time, never-exited activation (the `when` predicates keep it inert
-- without a session, so lifecycle bookkeeping buys nothing). Inserted by
-- category priority so it outranks language/service modes but not UI ones.
local function ensure_mode(view, buffer)
  local bufid = buffer:id()
  local active = iota.mode.__active[bufid] or {}
  for _, name in ipairs(active) do
    if name == "completion" then return end
  end
  local priority = iota.mode.categories.completion or 3
  local position = #active + 1
  for i, name in ipairs(active) do
    local spec = iota.mode.__defs[name]
    local category = (spec and spec.category) or "language"
    if (iota.mode.categories[category] or 1) < priority then
      position = i
      break
    end
  end
  table.insert(active, position, "completion")
  iota.mode.__active[bufid] = active
  iota.mode.enter(view, buffer, "completion")
end

-- Consult every registered source matching the session's site and language,
-- in priority order, error-isolated (E-1: a failing source is skipped, never
-- a dead trigger). Returns the merged candidate list.
local function gather(ctx)
  local language = ctx.buffer:language()
  local ordered = {}
  for i, spec in ipairs(iota.completion.__sources) do
    ordered[#ordered + 1] = { spec = spec, order = i }
  end
  table.sort(ordered, function(a, b)
    if a.spec.priority ~= b.spec.priority then
      return a.spec.priority > b.spec.priority
    end
    return a.order < b.order
  end)

  local merged = {}
  for _, entry in ipairs(ordered) do
    local spec = entry.spec
    local site_ok = spec.sites == nil
    if not site_ok then
      for _, site in ipairs(spec.sites) do
        if site == ctx.site then site_ok = true end
      end
    end
    local lang_ok = spec.languages == nil
    if not lang_ok and language then
      for _, l in ipairs(spec.languages) do
        if l == language then lang_ok = true end
      end
    end
    if site_ok and lang_ok then
      local ok, candidates, err = pcall(spec.complete, ctx)
      if not ok then
        iota.message("completion: source '" .. spec.name .. "' failed: " .. tostring(candidates))
      elseif candidates == nil then
        if err then
          iota.message("completion: " .. spec.name .. ": " .. tostring(err.message or err))
        end
      else
        for _, c in ipairs(candidates) do
          merged[#merged + 1] = c
        end
      end
    end
  end
  return merged
end

-- Manual entry (CP-5's always-available path; the `completion-trigger`
-- command's body). Opens a session at the word boundary before the primary
-- head; a re-trigger on an open session replaces it (CP-3).
function iota.completion.trigger(view)
  local buffer = view:buffer()
  local head = primary_head(view)
  if head == nil then return false end
  local anchor = prefix_start(buffer, head)
  local ctx = {
    site = "buffer",
    text = buffer:slice(anchor, head),
    view = view,
    buffer = buffer,
  }
  local candidates = gather(ctx)
  if #candidates == 0 then
    iota.message("No completion")
    return false
  end
  ensure_mode(view, buffer)
  local opened = iota.completion.__open(view, anchor, candidates)
  if not opened then
    iota.message("No completion")
  end
  return opened
end

-- Accept the selected row (CP-7, MC §9): the same literal text at every
-- cursor as one reverse-positional batch under one undo node. A cursor whose
-- preceding text matches the prefix replaces it (the multi-cursor typing
-- case); any other cursor gets a plain insert.
function iota.completion.accept(view)
  local info = iota.completion.__accept_info(view)
  if info == nil then return false end
  local buffer = view:buffer()
  local prefix_len = #info.prefix
  local edits, carets = {}, {}
  for i, cursor in ipairs(view:cursors()) do
    local head = cursor.head
    if prefix_len > 0 and head >= prefix_len
      and buffer:slice(head - prefix_len, head) == info.prefix then
      edits[#edits + 1] = { op = "delete", start = head - prefix_len, ["end"] = head }
    end
    carets[i] = head
  end
  view:begin_undo_group()
  view:apply_operator(edits, carets)
  view:insert(info.text)
  view:end_undo_group()
  iota.completion.__close(view)
  return true
end

-- ── Commands and the keymap layer ────────────────────────────────────

iota.command.define("completion-trigger", function(ctx)
  iota.completion.trigger(ctx.view)
end)

-- Trigger-or-cycle (§8): one key both opens the menu and walks it, without
-- claiming any paradigm's name for it.
iota.command.define("completion-next", function(ctx)
  if iota.completion.active(ctx.view) then
    iota.completion.select(ctx.view, 1)
  else
    iota.completion.trigger(ctx.view)
  end
end)

iota.command.define("completion-prev", function(ctx)
  if iota.completion.active(ctx.view) then
    iota.completion.select(ctx.view, -1)
  else
    iota.completion.trigger(ctx.view)
  end
end)

iota.command.define("completion-accept", function(ctx)
  iota.completion.accept(ctx.view)
end)

iota.command.define("completion-dismiss", function(ctx)
  iota.completion.dismiss(ctx.view)
end)

local function when_active(ctx)
  return iota.completion.active(ctx.view)
end

-- The completion-category layer (CP-6): activated lazily by the first
-- trigger, gated per keystroke by `when` predicates. The user's state never
-- changes — printables fall through to the state fallback and self-insert;
-- the engine sweep re-filters. `<cr>` accepts only with an explicit
-- selection, else it falls through to newline and the session dies by CP-3.
-- A session's first `C-g` dismisses; without one the key falls through to
-- the base `cancel`.
iota.mode.define("completion", {
  category = "completion",
  keybindings = {
    ["C-n"] = { run = "completion-next", when = when_active },
    ["C-p"] = { run = "completion-prev", when = when_active },
    ["C-g"] = { run = "completion-dismiss", when = when_active },
    ["<cr>"] = {
      run = "completion-accept",
      when = function(ctx)
        return iota.completion.active(ctx.view)
          and iota.completion.selected(ctx.view) ~= nil
      end,
    },
  },
})

-- ── The buffer-word source ───────────────────────────────────────────

-- Words ≥ 3 chars from the session's buffer, deduped, in buffer order, the
-- word being typed excluded (completing a token to itself is noise). CS-1
-- ships the synchronous leg only; S-2 tiering for large buffers is a later
-- slice (docs/completion.org §6).
iota.completion.register({
  name = "buffer-word",
  complete = function(ctx)
    if ctx.site ~= "buffer" then return nil end
    local seen, out = {}, {}
    for word in ctx.buffer:text():gmatch("[%w_]+") do
      if #word >= 3 and word ~= ctx.text and not seen[word] then
        seen[word] = true
        out[#out + 1] = word
      end
    end
    return out
  end,
})
