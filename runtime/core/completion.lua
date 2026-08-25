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

-- The CP-5 settings. All buffer-scopable through the ordinary hierarchy;
-- the geometry pair is snapshotted per session at open, `path_hidden` is
-- consumed by the CS-4 path source.
iota.settings.define{ name = "completion.auto", type = "boolean", default = false,
  doc = "Open the completion panel automatically while typing." }
iota.settings.define{ name = "completion.auto_min_chars", type = "integer", default = 2,
  doc = "Word-prefix length that arms the automatic trigger." }
iota.settings.define{ name = "completion.max_height", type = "integer", default = 10,
  doc = "Completion panel page height, in rows." }
iota.settings.define{ name = "completion.max_width", type = "integer", default = 60,
  doc = "Completion panel width cap, in cells." }
iota.settings.define{ name = "completion.path_hidden", type = "boolean", default = false,
  doc = "Offer dotfiles in path completion." }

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
        -- Stamp provenance for the engine's rank chain (CP-4): the source's
        -- registration priority ties scores, its name travels for messages.
        for _, c in ipairs(candidates) do
          if type(c) == "string" then c = { label = c } end
          c.source = c.source or spec.name
          c.priority = c.priority or spec.priority
          merged[#merged + 1] = c
        end
      end
    end
  end
  return merged
end

-- Manual entry (CP-5's always-available path; the `completion-trigger`
-- command's body). Opens a session at the word boundary before the primary
-- head (`__prefix_start`, the engine's Unicode-correct scan); a re-trigger
-- on an open session replaces it (CP-3). `opts.quiet` suppresses the "No
-- completion" report — the auto path must not narrate every keystroke.
function iota.completion.trigger(view, opts)
  opts = opts or {}
  local buffer = view:buffer()
  local head = primary_head(view)
  if head == nil then return false end
  local anchor = iota.completion.__prefix_start(view)
  if anchor == nil then return false end
  local ctx = {
    site = "buffer",
    text = buffer:slice(anchor, head),
    view = view,
    buffer = buffer,
  }
  local candidates = gather(ctx)
  if #candidates == 0 then
    if not opts.quiet then iota.message("No completion") end
    return false
  end
  ensure_mode(view, buffer)
  local opened = iota.completion.__open(view, anchor, candidates, {
    max_height = iota.settings.get("completion.max_height", { buffer = buffer }),
    max_width = iota.settings.get("completion.max_width", { buffer = buffer }),
  })
  if not opened and not opts.quiet then
    iota.message("No completion")
  end
  return opened
end

-- ── The automatic trigger (CP-5) ─────────────────────────────────────

-- The bounded policy consult: the engine sweep calls this at most once per
-- edited segment, only while the auto cache says `completion.auto` is on
-- somewhere and the acting view has no session. Here the setting resolves
-- for real at the acting buffer, source trigger characters fire on an empty
-- prefix, and the word-prefix threshold gates the rest.
function iota.completion.__auto_consult(view)
  local buffer = view:buffer()
  if not iota.settings.get("completion.auto", { buffer = buffer }) then return end
  local head = primary_head(view)
  if head == nil or head == 0 then return end
  local anchor = iota.completion.__prefix_start(view)
  if anchor == nil then return end
  local prefix = buffer:slice(anchor, head)
  if #prefix > 0 then
    local min = iota.settings.get("completion.auto_min_chars", { buffer = buffer })
    if (utf8.len(prefix) or #prefix) >= min then
      iota.completion.trigger(view, { quiet = true })
    end
    return
  end
  -- Empty prefix: does a registered source's trigger character end here?
  -- (Only the auto path consults trigger_chars — CP-5.)
  for _, spec in ipairs(iota.completion.__sources) do
    for _, tc in ipairs(spec.trigger_chars or {}) do
      if #tc > 0 and head >= #tc then
        local ok, tail = pcall(buffer.slice, buffer, head - #tc, head)
        if ok and tail == tc then
          iota.completion.trigger(view, { quiet = true })
          return
        end
      end
    end
  end
end

-- Whether `completion.auto` is enabled at any settings scope — the coarse
-- flag pushed down to the engine so the no-auto sweep never enters Lua.
-- Mode-carried values (`settings` tables in mode definitions) are scanned
-- too, but only re-scanned when some `settings.set` touches the name; a
-- mode defined afterward is picked up on the next such set.
local function auto_enabled_anywhere()
  if iota.settings.__global["completion.auto"] then return true end
  if iota.settings.__workspace["completion.auto"] then return true end
  for _, values in pairs(iota.settings.__buffer) do
    if values["completion.auto"] then return true end
  end
  for _, spec in pairs(iota.mode.__defs) do
    if spec.settings and spec.settings["completion.auto"] then return true end
  end
  return false
end

iota.hook.add("setting-changed", function(ev)
  if ev.name == "completion.auto" then
    iota.completion.__set_auto(auto_enabled_anywhere())
  end
end, { id = "completion.auto-cache" })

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
