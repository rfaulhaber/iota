-- Completion framework policy (docs/completion.org): the source registry,
-- session verbs over the engine privates (`iota.completion.__*`, installed by
-- the engine before this loads), the completion-category keymap layer, and the
-- buffer-word source.
--
-- The engine handles the per-keystroke work (the post-segment sweep,
-- filtering, panel paint). This module holds the policy: what sources run,
-- where the prefix starts, what accept does. The trigger mechanism is
-- paradigm-neutral and base defaults to manual: nothing here fires
-- without a key.

iota.completion = iota.completion or {}
iota.completion.__sources = {}

iota.hook.declare("completion-accepted", {
  desc = "A completion was accepted; replaced is the text deleted behind each caret",
  payload = { "view", "replaced", "text" },
})

-- The completion settings. All buffer-scopable through the ordinary hierarchy.
-- The two size settings are snapshotted per session at open, and
-- `path_hidden` is read by the path source.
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

-- Register a completion source, which is also how the LSP source plugs in:
--   `spec` = { name, trigger_chars?, languages?, sites?, priority?, complete }
-- `complete(ctx)` receives `{ site, text, prefix, view, buffer, track }`
-- where `prefix` is the span being completed and `text` the text before
-- point; it returns a list of candidates (strings or `{ label = ... }`
-- tables) or `nil, err` for an environmental failure (DESIGN §9). It may
-- yield: a parking source runs on as its own spawned command and its batch
-- installs when it resumes, re-filtered against the prefix current *then*, so
-- the panel never waits for the slowest source. The returned table may carry
-- `incomplete = true` (re-query on the next prefix change) and `batch` (an
-- engine stash handle traveling with the batch). `trigger_chars` may be a
-- function of the buffer, so that server-advertised characters resolve per
-- attachment. Higher `priority` runs earlier (default 0, ties by registration
-- order).
function iota.completion.register(spec)
  assert(type(spec) == "table", "completion.register: spec must be a table")
  assert(type(spec.name) == "string", "completion.register: `name` is required")
  assert(type(spec.complete) == "function", "completion.register: `complete` is required")
  spec.priority = spec.priority or 0
  local sources = iota.completion.__sources
  sources[#sources + 1] = spec
end

-- Whether `view` has a live session. This is the keymap layer's `when`
-- predicate.
function iota.completion.active(view)
  return iota.completion.__active(view)
end

-- The selected row (1-based), or nil while browsing has not started. This is
-- the accept binding's `when` predicate (`<cr>` means newline until a row is
-- explicitly selected).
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

-- Ensure the completion-category keymap layer is active for `buffer`. It is
-- activated once and never exited: the `when` predicates keep it inert
-- without a session, so tracking its lifecycle would gain nothing. Inserted by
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
  iota.mode.__set_active(bufid, active)
  iota.mode.enter(view, buffer, "completion")
end

-- Per-view gather bookkeeping for the *current* session attempt: the
-- generation the engine minted, the ctx, how many parked sources are still
-- out, per-source isIncomplete flags, engine batch stashes, in-flight
-- request tokens (to cancel a superseded one), and a requery sequence so
-- a slow re-query cannot install over a newer one. Replaced wholesale on
-- every trigger; all uses re-check the live session, so a stale meta is
-- inert.
--
-- The engine controls a session's lifetime and calls `__session_ended`
-- whenever one ends. Without that call this table would leak an entry per
-- view, because most sessions end in the sweep or in the C-g clear, and this
-- module can see neither.
local metas = {}

-- The engine's end-of-session notification: this view's session is over,
-- whatever ended it. Called from inside `__open` when a re-trigger
-- supersedes a session, so the successor's meta (written when `__open`
-- returns) is never the entry this clears.
--
-- Only the entry is removed. `meta.batches` holds engine stash tokens that
-- the accept path is still using at this point: it reads `data_batch` out of
-- `__accept_info` *before* calling `__close` and consumes it in the resolve
-- tail afterward. Discarding them here would remove the stash while an
-- accept is still using it, and the engine's FIFO evictor bounds their number
-- anyway.
function iota.completion.__session_ended(view)
  metas[view:id()] = nil
end

-- The number of live session metas, for test-only leak checks.
function iota.completion.__meta_count()
  local n = 0
  for _ in pairs(metas) do n = n + 1 end
  return n
end

-- Stamp each candidate with its source for the engine's rank chain:
-- the source's registration priority breaks score ties. Its name says whose
-- candidates a later batch of the source replaces, so it is never the
-- candidate's to choose.
local function stamped(spec, candidates)
  local out = {}
  for _, c in ipairs(candidates) do
    if type(c) == "string" then c = { label = c } end
    c.source = spec.name
    c.priority = c.priority or spec.priority
    out[#out + 1] = c
  end
  return out
end

-- Consult sources matching the ctx's site and language in priority order,
-- error-isolated (a failing source is skipped and the trigger still
-- works). Each source runs in its own inner coroutine. One that returns
-- without yielding contributes to the merged synchronous batch. One that
-- yields is handed back half-run for `spawn_gather` to drive as its own
-- command, so the panel opens with what is ready and never waits.
-- `specs` narrows the consult (the requery path); default is every source.
local function consult(ctx, meta, specs)
  local ordered = {}
  for i, spec in ipairs(specs or iota.completion.__sources) do
    ordered[#ordered + 1] = { spec = spec, order = i }
  end
  table.sort(ordered, function(a, b)
    if a.spec.priority ~= b.spec.priority then
      return a.spec.priority > b.spec.priority
    end
    return a.order < b.order
  end)

  local language = ctx.buffer and ctx.buffer:language()
  local merged, parked = {}, {}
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
      -- Each source sees the shared ctx through its own wrapper table so
      -- `track` can attribute an in-flight request token to the right source.
      -- `alive` lets a parked source ask whether the session it is gathering
      -- for still exists. A source should check it before doing the work of
      -- normalizing an answer (the batch of a dead session is dropped later
      -- anyway, at install).
      local sctx = setmetatable({
        track = function(token) meta.inflight[spec.name] = token end,
        alive = function()
          return ctx.view ~= nil and metas[ctx.view:id()] == meta and meta.gen ~= nil
        end,
      }, { __index = ctx })
      local co = coroutine.create(spec.complete)
      local ok, a, b = coroutine.resume(co, sctx)
      if not ok then
        iota.message("completion: source '" .. spec.name .. "' failed: " .. tostring(a))
      elseif coroutine.status(co) == "suspended" then
        parked[#parked + 1] = { spec = spec, co = co, effect = a }
      elseif a == nil then
        if b then
          iota.message("completion: " .. spec.name .. ": " .. tostring(b.message or b))
        end
      else
        meta.incomplete[spec.name] = a.incomplete or nil
        meta.clipped[spec.name] = a.clipped or nil
        if a.batch then meta.batches[spec.name] = a.batch end
        local list = stamped(spec, a)
        table.move(list, 1, #list, #merged + 1, merged)
      end
    end
  end
  return merged, parked
end

-- The names of sources whose synchronous batch was cut short (a scan that
-- bounded itself). The merged opening batch holds every source's rows, so it
-- cannot record this per source. The names are passed alongside it and the
-- engine marks each one after the install. nil when nothing was clipped, so
-- the common open passes no list at all.
local function clipped_sources(meta)
  local out = nil
  for name in pairs(meta.clipped) do
    out = out or {}
    out[#out + 1] = name
  end
  return out
end

-- Drop an engine batch stash nothing references any more.
local function discard_stash(token)
  if token and iota.lsp and iota.lsp.__completion_discard then
    iota.lsp.__completion_discard(token)
  end
end

-- Install a parked source's batch when it arrives, replacing the
-- source's previous contribution in the live session's store. The engine
-- re-ranks against the *current* prefix and drops the whole install if
-- `meta.gen` no longer names a live session. `seq` guards requery
-- ordering: a batch from a superseded re-query is discarded instead of
-- overwriting its successor.
local function install_batch(view, meta, spec, result, seq)
  if metas[view:id()] ~= meta or meta.gen == nil
    or (seq and seq < (meta.seq[spec.name] or 0)) then
    discard_stash(result.batch)
    return
  end
  local old = meta.batches[spec.name]
  if old and old ~= result.batch then discard_stash(old) end
  meta.batches[spec.name] = result.batch
  meta.incomplete[spec.name] = result.incomplete or nil
  meta.clipped[spec.name] = result.clipped or nil
  local total = iota.completion.__install(view, meta.gen, stamped(spec, result), {
    source = spec.name,
    replace = true,
    incomplete = next(meta.incomplete) ~= nil,
    clipped = result.clipped,
  })
  if total == nil then
    -- The engine rejected the install: the session ended or was replaced.
    discard_stash(result.batch)
    meta.batches[spec.name] = nil
  end
end

-- One parked gather finished (batch installed, empty, or failed). When the
-- last one finishes and the session never found anything, close the invisible
-- `allow_empty` session, which would otherwise keep the keymap's `when`
-- predicates true.
local function finish_pending(view, meta)
  meta.pending = meta.pending - 1
  if meta.pending > 0 or metas[view:id()] ~= meta or meta.gen == nil then return end
  if iota.completion.__total(view) == 0 then
    iota.completion.__close(view)
    if not meta.quiet then iota.message("No completion") end
  end
end

-- Hand a half-run source coroutine to its own spawned command. The
-- command re-yields the effect the source just yielded, so it parks where the
-- source would have, and trampolines resume values back in until the source
-- returns. The effect was already staged (an lsp request is on the wire
-- before its yield), so parallel sources overlap on the wire and only their
-- installs serialize. A `cancelled` failure is not reported: it means a newer
-- request superseded this one.
local function spawn_gather(view, meta, p)
  local spec, co = p.spec, p.co
  local seq = (meta.seq[spec.name] or 0) + 1
  meta.seq[spec.name] = seq
  local effect = p.effect
  iota.command.spawn(function()
    local result, err = nil, nil
    while true do
      local vals = table.pack(coroutine.yield(effect))
      local ok, a, b = coroutine.resume(co, table.unpack(vals, 1, vals.n))
      if not ok then
        iota.message("completion: source '" .. spec.name .. "' failed: " .. tostring(a))
        break
      end
      if coroutine.status(co) == "suspended" then
        effect = a
      else
        result, err = a, b
        break
      end
    end
    -- A gather that was re-queried meanwhile leaves the inflight entry alone.
    -- By then the entry holds the successor's token, and without it the next
    -- re-query could not cancel that request.
    if meta.seq[spec.name] == seq then meta.inflight[spec.name] = nil end
    if result ~= nil then
      install_batch(view, meta, spec, result, seq)
    elseif err and err.code ~= "cancelled" then
      iota.message("completion: " .. spec.name .. ": " .. tostring(err.message or err))
    end
    finish_pending(view, meta)
  end)
end

-- The site-independent open: consult the sources, open the engine session
-- (`open_opts` holds the site-specific options), record the meta, and spawn
-- the parked gathers. `open_opts.anchor` is the buffer-site anchor offset
-- (ignored for the commandline site).
local function start_session(view, ctx, open_opts, opts)
  local meta = {
    quiet = opts.quiet,
    incomplete = {}, clipped = {}, batches = {}, inflight = {}, seq = {},
    pending = 0, ctx = ctx,
  }
  local merged, parked = consult(ctx, meta)
  if #merged == 0 and #parked == 0 then
    if not opts.quiet then iota.message("No completion") end
    return false
  end
  meta.pending = #parked
  ensure_mode(view, ctx.buffer)
  open_opts.max_height = iota.settings.get("completion.max_height", { buffer = ctx.buffer })
  open_opts.max_width = iota.settings.get("completion.max_width", { buffer = ctx.buffer })
  open_opts.allow_empty = #parked > 0
  open_opts.incomplete = next(meta.incomplete) ~= nil
  open_opts.clipped_sources = clipped_sources(meta)
  local gen = iota.completion.__open(view, open_opts.anchor or 0, merged, open_opts)
  if gen then
    meta.gen = gen
    metas[view:id()] = meta
  end
  -- The gathers are spawned even when the open failed. `consult` already
  -- staged their effects (an lsp request is on the wire, a listing is
  -- queued), so dropping the half-run coroutines here would strand those
  -- tokens until a C-g sweep. A meta with no `gen` is detached: every
  -- install it reaches fails the liveness check and its stash is discarded
  -- there.
  for _, p in ipairs(parked) do
    spawn_gather(view, meta, p)
  end
  if not gen then
    if not opts.quiet then iota.message("No completion") end
    return false
  end
  return true
end

-- The buffer-site ctx against the current caret: `text` is the
-- line before point, `prefix` the word span the engine anchors and
-- filters on. nil when the view has no usable caret.
local function buffer_ctx(view)
  local buffer = view:buffer()
  local head = primary_head(view)
  if head == nil then return nil end
  local anchor = iota.completion.__prefix_start(view)
  if anchor == nil then return nil end
  local line_start = buffer:line_to_byte(buffer:byte_to_line(head))
  return {
    site = "buffer",
    text = buffer:slice(line_start, head),
    prefix = buffer:slice(anchor, head),
    view = view,
    buffer = buffer,
  }, anchor
end

-- Manual entry (the path that is always available; the `completion-trigger`
-- command's body). Opens a session at the word boundary before the primary
-- head (`__prefix_start`, the engine's Unicode-correct scan); a re-trigger
-- on an open session replaces it. Synchronous sources are in the panel this
-- segment; parking sources refine it as their batches land. In the
-- `command-line` state the trigger routes to the command line's own site, so
-- trigger-or-cycle keys work there unchanged. `opts.quiet` suppresses the "No
-- completion" report, because the auto path must not print it on every
-- keystroke.
function iota.completion.trigger(view, opts)
  opts = opts or {}
  if view:state() == "command-line" and iota.commandline and iota.commandline.complete then
    return iota.commandline.complete(view, opts)
  end
  local ctx, anchor = buffer_ctx(view)
  if ctx == nil then
    if not opts.quiet then iota.message("No completion") end
    return false
  end
  return start_session(view, ctx, { anchor = anchor }, opts)
end

-- Commandline entry (called by `iota.commandline.complete`). The
-- commandline module builds `ctx` for this site: `text` is the line, `prefix`
-- its trailing token, and `replace` the function accept calls to edit the
-- line.
function iota.completion.__trigger_site(view, ctx, opts)
  return start_session(view, ctx, { site = ctx.site, prefix = ctx.prefix }, opts or {})
end

-- The engine sweep's re-query consult: a prefix change while some
-- source's batch said `isIncomplete` re-asks *those* sources against the
-- moved prefix. The predecessor's in-flight request is superseded (evicted
-- with a best-effort `$/cancelRequest`), and `seq` keeps a slow old
-- batch from installing over the new one.
function iota.completion.__requery(view)
  local meta = metas[view:id()]
  if meta == nil or meta.gen == nil or not iota.completion.active(view) then return end
  -- Only buffer sessions re-query: the engine sweep (whose Refilter calls
  -- here) never moves a commandline prefix, and no commandline source
  -- reports isIncomplete.
  if meta.ctx and meta.ctx.site ~= "buffer" then return end
  local ctx = buffer_ctx(view)
  if ctx == nil then return end
  meta.ctx = ctx
  for _, spec in ipairs(iota.completion.__sources) do
    if meta.incomplete[spec.name] then
      local inflight = meta.inflight[spec.name]
      if inflight and iota.lsp and iota.lsp.__cancel then
        iota.lsp.__cancel(inflight)
        meta.inflight[spec.name] = nil
      end
      local merged, parked = consult(ctx, meta, { spec })
      if #parked > 0 then
        meta.pending = meta.pending + #parked
        for _, p in ipairs(parked) do
          spawn_gather(view, meta, p)
        end
      else
        -- A synchronous re-query (or a source that now serves nothing):
        -- replace its batch directly.
        iota.completion.__install(view, meta.gen, merged, {
          source = spec.name,
          replace = true,
          incomplete = next(meta.incomplete) ~= nil,
          clipped = meta.clipped[spec.name],
        })
      end
    end
  end
end

-- ── The automatic trigger ────────────────────────────────────────────

-- The bounded policy consult: the engine sweep calls this at most once per
-- edited segment, only while the auto cache says `completion.auto` is on
-- somewhere and the acting view has no session. Here the setting is resolved
-- at the acting buffer, source trigger characters fire on an empty prefix,
-- and the word-prefix threshold gates the rest.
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
  -- (Only the auto path consults trigger_chars.) A function form
  -- resolves per buffer, for server-advertised characters.
  for _, spec in ipairs(iota.completion.__sources) do
    local chars = spec.trigger_chars
    if type(chars) == "function" then chars = chars(buffer) end
    for _, tc in ipairs(chars or {}) do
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

-- Whether `completion.auto` is enabled at any settings scope. This is the
-- coarse flag pushed down to the engine so the no-auto sweep never enters Lua.
-- Mode-carried values (`settings` tables in mode definitions) are scanned
-- too; the cache is re-scanned both on a `settings.set` touching the name
-- and on `mode-defined`, so a mode with `completion.auto = true` turns the
-- flag on as soon as it is registered, with no `settings.set` required.
local function auto_enabled_anywhere()
  if iota.settings.__global["completion.auto"] then return true end
  for _, values in pairs(iota.settings.__workspace) do
    if values["completion.auto"] then return true end
  end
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

iota.hook.add("mode-defined", function()
  iota.completion.__set_auto(auto_enabled_anywhere())
end, { id = "completion.auto-cache-mode" })

-- Both subscriptions above only refresh the cache from here forward; a mode
-- defined by a module loaded earlier than this one would otherwise go
-- unnoticed until one of those events fired, so compute the flag once now.
iota.completion.__set_auto(auto_enabled_anywhere())

-- Accept the selected row (docs/multiple-cursor-semantics.org): the same
-- literal text at every cursor as one reverse-positional batch under one undo
-- node. The span the candidate replaces is the prefix, extended left when its
-- edit reaches before the anchor (a server textEdit, a dot-file basename) and
-- right when it reaches past the caret (a replace-mode textEdit that covers the
-- rest of the word). Each side is projected onto every cursor by *text*,
-- independently: a cursor takes the left replacement only where the bytes
-- behind it are the primary's, the right one only where the bytes ahead of it
-- are, and a cursor matching neither just gets the insert. May park on the
-- resolve tail, so callers must be dispatched commands (every current one is).
function iota.completion.accept(view)
  local info = iota.completion.__accept_info(view)
  if info == nil then return false end
  -- At the command-line site the ctx's `replace` edits the line, and no
  -- buffer offsets are involved.
  if info.site == "commandline" then
    local meta = metas[view:id()]
    iota.completion.__close(view)
    if meta and meta.ctx and meta.ctx.replace then
      meta.ctx.replace(info)
    end
    return true
  end
  local buffer = view:buffer()
  local replaced = (info.before or "") .. info.prefix
  local after = info.after or ""
  local rlen, alen = #replaced, #after
  view:begin_undo_group()
  -- The eager extra edits, inside the hold and *ahead* of the main edit. The
  -- server's extra edits are expressed against the text it was asked about,
  -- so they are applied while those coordinates are still valid, and the
  -- cursor marks that the main edit uses remap across them. A guard failure
  -- refuses them as a whole and reports it once the accept has landed. The
  -- completion itself still goes through.
  local extras_err
  if info.data_batch and iota.lsp and iota.lsp.__completion_extras then
    local _, err = iota.lsp.__completion_extras(
      view, info.data_batch, info.data_item, info.anchor, info.head)
    extras_err = err
  end
  local edits, carets = {}, {}
  for i, cursor in ipairs(view:cursors()) do
    local head = cursor.head
    -- `matches_*` are the probes rather than slice comparisons because a
    -- secondary cursor can sit anywhere: the span may run off either end of
    -- the buffer or land inside a multi-byte character, and each of those is
    -- a plain "no match" here, not an error that would abandon the accept.
    local from = (rlen > 0 and buffer:matches_before(head, replaced)) and head - rlen or head
    local to = (alen > 0 and buffer:matches_after(head, after)) and head + alen or head
    if to > from then
      -- One delete per cursor rather than two adjacent ones, because
      -- `Buffer::apply` resolves a batch with two ranges meeting at the caret
      -- conservatively.
      edits[#edits + 1] = { op = "delete", start = from, ["end"] = to }
    end
    carets[i] = head
  end
  view:apply_operator(edits, carets)
  view:insert(info.text)
  view:end_undo_group()
  if info.caret_offset and info.caret_offset < #info.text then
    -- A stripped snippet's `$0`: pull every caret back inside the
    -- inserted text. This is a plain motion after the undo group has closed,
    -- so undo still restores the whole accept as one node.
    local back = #info.text - info.caret_offset
    local sels, primary = {}, 1
    for i, cursor in ipairs(view:cursors()) do
      sels[i] = { anchor = cursor.head - back, head = cursor.head - back }
      if cursor.primary then primary = i end
    end
    view:set_selections(sels, primary)
  end
  iota.completion.__close(view)
  -- What the accept did, for recorders (docs/keybinding_packages.org):
  -- the text deleted behind each caret and the text inserted, so an open
  -- `.`-repeat session can rewrite itself. This fires after the undo group
  -- has closed and before the resolve tail below, whose auto-import lands as
  -- a later, separate node no record should contain. The call is guarded as
  -- settings' own hook firing is: a minimal fixture without the hook bus just
  -- has no subscribers.
  if iota.hook and iota.hook.run then
    iota.hook.run("completion-accepted", { view = view, replaced = replaced, text = info.text })
  end
  if extras_err then
    -- A set of edits that the response handler already refused is not a
    -- transport failure: the server answered, and its extra edits were
    -- unusable. It is reported as the completion layer's own error.
    local from = extras_err.code == "rejected" and "completion" or "lsp"
    iota.message(from .. ": " .. extras_err.message)
  end
  -- The resolve tail: a resolve-worthy item parks on `completionItem/resolve`
  -- and applies what comes back under the workspace edit's version check,
  -- pinned at the flush that sending the request forced. Those edits are
  -- therefore in post-insert coordinates and land as their own undo node. If
  -- the buffer moved during the round trip they are all dropped with a message.
  -- The main insert is committed either way.
  if info.data_batch and iota.lsp and iota.lsp.__completion_finish then
    local step, err = iota.lsp.__completion_finish(buffer, info.data_batch, info.data_item)
    if step and step.resolve then
      coroutine.yield({ __effect = "lsp", token = step.resolve })
      step, err = iota.lsp.__take(step.resolve)
    end
    if err then
      iota.message("lsp: " .. err.message)
    elseif step and step.edit then
      local result, aerr = iota.lsp.apply_edit(step)
      if not result then
        iota.message("lsp: " .. aerr.message)
      elseif #result.failed > 0 then
        -- A resolve's edits are all in this buffer, which is open, so
        -- `apply_edit` saves nothing and this list is empty. This site has no
        -- client id to open a window on a kept buffer, so the echo is all a
        -- failure here would get.
        local parts = {}
        for _, entry in ipairs(result.failed) do
          parts[#parts + 1] = (entry.path or "<unknown>") .. " (" .. entry.code .. ")"
        end
        iota.message("lsp: not saved, kept open: " .. table.concat(parts, ", "))
      end
    end
  end
  return true
end

-- Select candidate `row` (0-based) and accept it: a click on its panel row.
-- Returns false when there is no such candidate. May park, as accept does.
function iota.completion.click(view, row)
  if not iota.completion.__select_row(view, row) then return false end
  return iota.completion.accept(view)
end

-- ── Commands and the keymap layer ────────────────────────────────────

iota.command.define("completion-trigger", function(ctx)
  iota.completion.trigger(ctx.view)
end, { desc = "Open the completion menu" })

-- Trigger-or-cycle: one key both opens the menu and walks it, without
-- claiming any paradigm's name for it.
iota.command.define("completion-next", function(ctx)
  if iota.completion.active(ctx.view) then
    iota.completion.select(ctx.view, 1)
  else
    iota.completion.trigger(ctx.view)
  end
end, { desc = "Open the completion menu, or select the next item" })

iota.command.define("completion-prev", function(ctx)
  if iota.completion.active(ctx.view) then
    iota.completion.select(ctx.view, -1)
  else
    iota.completion.trigger(ctx.view)
  end
end, { desc = "Open the completion menu, or select the previous item" })

iota.command.define("completion-accept", function(ctx)
  iota.completion.accept(ctx.view)
end, { desc = "Accept the selected completion candidate" })

iota.command.define("completion-dismiss", function(ctx)
  iota.completion.dismiss(ctx.view)
end, { desc = "Close the completion menu" })

local function when_active(ctx)
  return iota.completion.active(ctx.view)
end

-- The completion-category layer: activated lazily by the first
-- trigger, gated per keystroke by `when` predicates. The user's state never
-- changes: printables fall through to the state fallback and self-insert,
-- and the engine sweep re-filters. `<cr>` accepts only with an explicit
-- selection. Otherwise it falls through to newline and the sweep ends the
-- session.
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
-- word being typed excluded (completing a token to itself is noise). The
-- scan itself is Rust (docs/completion.org): one pass bounded by the
-- engine's word limit, so neither the work nor the crossing scales with
-- what the buffer happens to contain.
--
-- Tiered by size, as search is. A buffer within `__word_sync_max` is scanned in
-- this segment, and its words are in the panel the trigger opens. A larger one
-- parks on a background scan over an O(1) snapshot and installs when that
-- finishes. This is the ordinary parked-source path: the panel opens with
-- whatever else was ready and never waits.
iota.completion.register({
  name = "buffer-word",
  complete = function(ctx)
    if ctx.site ~= "buffer" then return nil end
    local opts = { min_len = 3, exclude = ctx.prefix }
    local max = iota.completion.__word_sync_max
    if not max or ctx.buffer:len_bytes() <= max then
      local words, clipped = iota.completion.__scan_words(ctx.buffer, opts)
      words.clipped = clipped or nil
      return words
    end
    local token = iota.completion.__stage_words(ctx.buffer, opts)
    coroutine.yield({ __effect = "word_scan", token = token })
    local words, clipped = iota.completion.__take_words(token)
    if words == nil then
      -- Swept or canceled: a superseded request, which is not reported.
      return nil, { code = "cancelled", message = "word scan cancelled" }
    end
    words.clipped = clipped or nil
    return words
  end,
})

-- ── The path source ──────────────────────────────────────────────────

-- Completes the path token before point via the `list_dir` io effect
-- (docs/completion.org). It serves both sites, triggered by `/` under auto
-- or by any explicit trigger when the token is path-shaped. Directory labels
-- get a trailing separator so that accepting one leads into the next segment.
-- Relative paths resolve like `:e` does (the server's working directory), and
-- `~/` expands. Dot-files are hidden unless `completion.path_hidden` is set
-- or the basename being typed already starts with a dot.
--
-- In a buffer nothing marks where a path starts, so there are a few readings
-- of the text before point, tried in turn until one names a directory that
-- exists (`path_readings`). When none does the text was no path (`and/or`), and
-- nothing is reported.
--
-- The separator class, the token/dirname patterns, and the trigger set are
-- derived once at load from `package.config` (whose first character is the
-- host's directory separator), because a Windows path token has backslash
-- separators and a drive-letter colon, which a Unix token never has. On Unix
-- a backslash is an ordinary file-name character, so the Unix patterns must
-- not treat it as a separator.
local path_is_windows = package.config:sub(1, 1) == "\\"
local path_sep_class = path_is_windows and "[/\\]" or "/"
local path_ascii_class = path_is_windows and "%w%._%-~/\\:" or "%w%._%-~/"
local path_ascii_pattern = "[" .. path_ascii_class .. "]+$"
local path_run_pattern = "[ \128-\255" .. path_ascii_class .. "]+$"
local path_dirname_pattern = "^(.*" .. path_sep_class .. ")"
local path_trigger_chars = path_is_windows and { "/", "\\" } or { "/" }

local function path_shaped(word)
  return word:find(path_sep_class) ~= nil or word:sub(1, 1) == "~"
end

-- How many words of the line `path_readings` starts a path at. Each costs a
-- listing.
local PATH_STARTS = 4

-- What the path ending `text` may be, the longest first: from an earlier word
-- that looks like the start of a path (`/home/me/My Docs/`), then the last word
-- alone, then the ASCII end of that word, for a path straight after other
-- text (`“/usr/`). A file name with a space in it is not looked for, since the
-- words after any path in prose would count as one.
local function path_readings(text)
  local run = text:match(path_run_pattern)
  if run == nil then return {} end
  local starts = {}
  for at, word in run:gmatch("()([^ ]+)") do
    if path_shaped(word) then starts[#starts + 1] = at end
  end
  local last = run:match("[^ ]*$")
  if not path_shaped(last) then return {} end
  local readings = {}
  for i = math.max(1, #starts - PATH_STARTS + 1), #starts do
    readings[#readings + 1] = run:sub(starts[i])
  end
  local ascii = last:match(path_ascii_pattern)
  if ascii and ascii ~= last and path_shaped(ascii) then readings[#readings + 1] = ascii end
  return readings
end

-- `path` split after its last separator, and the directory to list for it.
local function split_path(path)
  local dirname = path:match(path_dirname_pattern)
  if dirname == nil then return nil end
  local dir = dirname
  if dir:match("^~" .. path_sep_class) then
    local home = os.getenv("HOME")
    if home == nil and path_is_windows then home = os.getenv("USERPROFILE") end
    if home then dir = home .. dir:sub(2) end
  end
  return dirname, path:sub(#dirname + 1), dir
end

-- The entries of the first of `readings` that names a directory, shared with
-- the argument source below (a `path` parameter completes through this same
-- parking function). nil, err is the error of the last one.
local function path_complete(ctx, readings)
    local dirname, basename, dir, entries, err
    for _, reading in ipairs(readings) do
      dirname, basename, dir = split_path(reading)
      if dirname then
        entries, err = iota.io.list_dir(dir)
        if entries then break end
      end
    end
    if entries == nil then return nil, err, dir end
    local scope = ctx.buffer and { buffer = ctx.buffer } or nil
    local show_hidden = iota.settings.get("completion.path_hidden", scope)
      or basename:sub(1, 1) == "."
    -- The engine prefix is the word-char tail of the basename. Any earlier
    -- basename bytes (a leading dot) go in `replace_before` so accept
    -- replaces the whole basename.
    local extend = math.max(0, #basename - #(ctx.prefix or ""))
    -- Mirror back whichever separator the user actually typed, so a
    -- mixed-separator Windows token keeps its own style on accept.
    local label_sep = dirname:match(path_sep_class .. "$") or "/"
    local out = {}
    for _, entry in ipairs(entries) do
      if show_hidden or entry.name:sub(1, 1) ~= "." then
        out[#out + 1] = {
          label = entry.dir and (entry.name .. label_sep) or entry.name,
          kind = entry.dir and "dir" or "file",
          filter_text = entry.name,
          sort_text = entry.name,
          replace_before = extend > 0 and extend or nil,
        }
      end
    end
    return out
end

iota.completion.register({
  name = "path",
  priority = 3,
  trigger_chars = path_trigger_chars,
  complete = function(ctx)
    -- Inside a parameter prompt the argument source supplies the candidates
    -- (docs/commands.org).
    if ctx.param then return nil end
    local out, err, dir = path_complete(ctx, ctx.path and { ctx.path } or path_readings(ctx.text or ""))
    if err and iota.io.canonical(dir) == nil then return nil end
    return out, err
  end,
})

-- ── The command source ───────────────────────────────────────────────

-- `iota.command` registry names, commandline site only, first token only
-- (docs/completion.org). Each candidate has the command's description as its
-- detail column, so the panel serves as the command palette (docs/help.org).
-- Synchronous and tiny; sorted so equal matches keep a stable order.
iota.completion.register({
  name = "command",
  priority = 5,
  sites = { "commandline" },
  complete = function(ctx)
    if ctx.param then return nil end
    local before = ctx.text:sub(1, #ctx.text - #ctx.prefix)
    if not before:match("^%s*$") then return nil end
    local out = {}
    for _, name in ipairs(iota.command.definitions()) do
      out[#out + 1] = { label = name, detail = iota.command.describe(name).desc }
    end
    return out
  end,
})

-- ── The buffer source ────────────────────────────────────────────────────

-- Open-buffer names for the command line's buffer commands:
-- serves what follows a command whose first parameter is a buffer.
iota.completion.register({
  name = "buffer",
  priority = 6,
  sites = { "commandline" },
  complete = function(ctx)
    if ctx.param then return nil end
    local first = (ctx.text or ""):match("^%s*(%S+)%s+")
    if not (first and iota.command.__takes_buffer(first)) then return nil end
    local out = {}
    for _, e in ipairs(iota.buffer.list()) do
      out[#out + 1] = e.name
    end
    return out
  end,
})

-- ── The argument source ──────────────────────────────────────────────────

-- A parameter prompt's candidates (docs/commands.org): the
-- parameter's own `complete` when it has one, else its type's: open
-- buffer names, registry names, setting names, the declared choices, or
-- the path listing above. A path with no separator yet lists the working
-- directory, so `<tab>` on an empty `File: ` prompt still does something.
-- `string` and `number` have nothing to offer.
iota.completion.register({
  name = "argument",
  priority = 7,
  sites = { "commandline" },
  complete = function(ctx)
    local param = ctx.param
    if param == nil then return nil end
    if param.complete then
      local ok, out = pcall(param.complete, param.ctx, ctx.prefix, param.sofar)
      if not ok then return nil, { code = "complete", message = tostring(out) } end
      return out
    end
    local t = param.type
    if t == "buffer" then
      local out = {}
      for _, e in ipairs(iota.buffer.list()) do out[#out + 1] = e.name end
      return out
    elseif t == "command" then
      return iota.command.definitions()
    elseif t == "setting" then
      return iota.settings.definitions()
    elseif t == "choice" then
      return param.choices
    elseif t == "path" then
      local text = ctx.text or ""
      if not path_shaped(text) then
        text = "." .. (path_is_windows and "\\" or "/") .. text
      end
      local out, err = path_complete(ctx, { text })
      return out, err
    end
    return nil
  end,
})
