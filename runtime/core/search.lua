-- iota standard library (core): search (docs/search.org).
--
-- The paradigm-neutral incremental-search machinery: a per-view session
-- driving the `search` line-entry state (modeled on the command line),
-- viewport match overlays, and the repeat / toggle / select commands.
-- Trigger keys, prompt style, and jump policy are package policy
-- (runtime/vim, runtime/cua); no bindings are defined here.

iota.search = iota.search or {}

-- Package-tunable policy (docs/search.org): `keep_highlight` leaves the
-- match overlay up after an accepted search (vim's hlsearch model;
-- `search-clear` takes it down). `smart_case` resolves an unset case toggle
-- from the pattern (all-lowercase means insensitive). `rest(buf, pos)` says
-- where a bare caret put at `pos` settles, for a package whose carets do not
-- stay everywhere they are put (vim's never sits past a line's last
-- character).
iota.search.config = {
  keep_highlight = false,
  smart_case = false,
}

-- The last accepted search. `search-next`/`search-prev` repeat it across
-- sessions, and packages seed it (vim's `*`/`#` word search).
iota.search.last = nil

-- ── Query builder (docs/search.org) ──────────────────────────────────────
--
-- Sugar over the plain spec table that `buffer:find_all` / `buffer:find` /
-- `buffer:replace_all` accept. The built data lives under `.spec` so method
-- names can never collide with spec fields; the Rust boundary accepts either
-- a builder or a bare spec table.
local Query = {}
Query.__index = Query

-- Create an empty query. Chain the methods below, then pass the builder (or
-- any table with the same fields) to a buffer search method:
--   buffer:find_all(iota.query():regex("fn\\s+(\\w+)"):case_insensitive())
function iota.query()
  return setmetatable({ spec = { pattern = "" } }, Query)
end

-- Match `pattern` as literal text.
function Query:literal(pattern)
  self.spec.pattern = pattern
  self.spec.regex = false
  return self
end

-- Match `pattern` as a regular expression (Rust `regex` crate syntax).
function Query:regex(pattern)
  self.spec.pattern = pattern
  self.spec.regex = true
  return self
end

function Query:case_insensitive()
  self.spec.case_insensitive = true
  return self
end

-- Match only at word boundaries.
function Query:whole_word()
  self.spec.whole_word = true
  return self
end

-- Restrict execution to the byte range [from, to). Range edges act as text
-- boundaries for anchors and \b (docs/search.org).
function Query:in_range(from, to)
  self.spec.in_range = { from = from, to = to }
  return self
end

-- ── The incremental-search session (docs/search.org) ─────────────────────

local sessions = {}  -- view id → live entry-state session

local function ring()
  return iota.history.ring("search")
end

-- Whether `source` (a session, or `iota.search.last`) ignores case. Smart-case
-- only applies while the case toggle is unset; flipping the toggle sets the
-- case explicitly.
function iota.search.__ignores_case(source)
  local case = source.opts.case_insensitive
  if case == nil and iota.search.config.smart_case then
    case = not source.pattern:find("%u")
  end
  return case or false
end

-- The engine spec for a session (or for `iota.search.last`, which has the
-- same pattern/opts fields).
local function spec_for(source)
  return {
    pattern = source.pattern,
    regex = source.opts.regex,
    case_insensitive = iota.search.__ignores_case(source),
    whole_word = source.opts.whole_word,
  }
end

local function flags_suffix(opts)
  local flags = (opts.regex and "r" or "")
    .. (opts.case_insensitive and "i" or "")
    .. (opts.whole_word and "w" or "")
  return #flags > 0 and ("  [" .. flags .. "]") or ""
end

local function echo(session)
  local suffix = ""
  if session.error then
    suffix = "  !" .. session.error
  elseif session.matches then
    -- A pending background scan means the count so far covers only a window
    -- of the buffer: `n+?` until the whole-buffer result arrives
    -- (docs/search.org).
    local total = #session.matches
      .. (session.pending and "+?" or (session.clipped and "+" or ""))
    suffix = "  " .. (session.current or 0) .. "/" .. total
  end
  iota.status(session.prefix .. session.pattern .. suffix .. flags_suffix(session.opts))
end


local function primary_of(cursors)
  for i, cur in ipairs(cursors) do
    if cur.primary then return i, cur end
  end
  return 1, cursors[1]
end

-- Paint all matches, the current one last: its same-range span is later in
-- set order, so it wins the overlay merge (docs/search.org). Zero-width
-- matches paint nothing.
local function paint(view, matches, current)
  local spans = {}
  for _, m in ipairs(matches) do
    if m.to > m.from then
      spans[#spans + 1] = { from = m.from, to = m.to, group = "search.match" }
    end
  end
  local cur = current and matches[current]
  if cur and cur.to > cur.from then
    spans[#spans + 1] = { from = cur.from, to = cur.to, group = "search.current" }
  end
  if #spans > 0 then
    view:set_overlay("search", spans)
  else
    view:clear_overlay("search")
  end
end

-- Move only the primary cursor to cover `range`, selected (anchor = start,
-- head = end) unless the package asked for a bare caret at the start. Other
-- cursors stay where they are: search moves only the primary, and the cursor
-- set is kept.
local function jump(ctx, range, select)
  local sels, primary = {}, 1
  for i, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then
      primary = i
      local head = select and range.to or range.from
      sels[i] = { anchor = range.from, head = head, kind = cur.kind }
    else
      sels[i] = { anchor = cur.anchor, head = cur.head, kind = cur.kind }
    end
  end
  ctx.view:set_selections(sels, primary)
end

-- The index of the first match a forward search from `pos` moves to. With a
-- bare caret, a match whose resting place is `pos` is the one the caret is
-- already on, though it begins further along: `$` matches past the character
-- the caret settles on, and would otherwise be found again on every repeat.
local function first_after(buf, matches, pos, select)
  local rest = not select and iota.search.config.rest
  for i, m in ipairs(matches) do
    if m.from > pos and not (rest and rest(buf, m.from) <= pos) then return i end
  end
  return nil
end

-- The current match is the nearest one in the session's direction from where
-- the search *began*. Typing extends the pattern but never moves that anchor,
-- so a growing pattern refines the same landing spot (vim incsearch's rule). A
-- forward session started with `skip_current` steps past a match that
-- begins exactly at the anchor (vim's `/`, which never lands on the match
-- under the cursor); emacs's isearch and cua's Find keep the inclusive
-- default.
local function pick_current(buf, session)
  local matches, from = session.matches, session.anchor
  if #matches == 0 then return nil end
  if session.direction == "backward" then
    for i = #matches, 1, -1 do
      if matches[i].from < from then return i end
    end
    return #matches
  end
  if session.skip_current then return first_after(buf, matches, from, session.select) or 1 end
  for i, m in ipairs(matches) do
    if m.from >= from then return i end
  end
  return 1
end

local function restore_origin(ctx, session)
  ctx.view:set_selections(session.origin, session.origin_primary)
end

-- The range the synchronous search runs over (docs/search.org). At or under
-- `__sync_max`, or whenever the background machinery is absent, it is nil,
-- meaning the whole buffer. Above that, it is a window of that size centered
-- on the anchor. The follow-caret clamp keeps the viewport near the anchor,
-- and the window is orders of magnitude taller than a screen, so on-screen
-- matches paint instantly while `search_scan` finds the rest. Edges step
-- outward to grapheme cluster boundaries; window drift by a character is
-- harmless.
local function sync_range(ctx, session)
  local limit = iota.search.__sync_max
  local len = ctx.buffer:len_bytes()
  if not limit or len <= limit then return nil end
  local anchor = math.min(session.anchor, len)
  local half = math.floor(limit / 2)
  local from = math.max(anchor - half, 0)
  local to = math.min(anchor + half, len)
  if from > 0 then from = ctx.buffer:prev_boundary(from) or 0 end
  if to < len then to = ctx.buffer:next_boundary(to) or len end
  return { from = from, to = to }
end

-- Re-run the search; refresh overlay, cursor, and echo. An invalid pattern
-- keeps the session alive: the error echoes, the overlay clears and typing
-- continues. With no match (or none yet), a live session returns the
-- cursor to its origin rather than stranding it on a stale jump. Over the
-- sync threshold, only the anchor window is searched here. The whole-buffer
-- scan runs in the background and is installed through `__install`, and each
-- keystroke supersedes the last scan. A keystroke that stops needing
-- the scan (shrunk buffer, empty pattern, typo) cancels the in-flight one
-- instead.
local function refresh(ctx, session)
  local had_scan = session.pending
  session.error, session.matches, session.current, session.clipped = nil, nil, nil, nil
  session.pending = nil
  if #session.pattern == 0 then
    if had_scan then ctx.view:search_scan_cancel() end
    ctx.view:clear_overlay("search")
    if session.live then restore_origin(ctx, session) end
    echo(session)
    return
  end
  local spec = spec_for(session)
  spec.in_range = sync_range(ctx, session)
  local matches, err = ctx.buffer:find_all(spec)
  if not matches then
    if had_scan then ctx.view:search_scan_cancel() end
    session.error = err.message
    ctx.view:clear_overlay("search")
    echo(session)
    return
  end
  if spec.in_range then
    spec.in_range = nil
    session.pending = true
    ctx.view:search_scan(spec, session.client)
  elseif had_scan then
    ctx.view:search_scan_cancel()
  end
  session.matches, session.clipped = matches, matches.clipped
  session.current = pick_current(ctx.buffer, session)
  paint(ctx.view, matches, session.current)
  if session.live then
    if session.current then
      jump(ctx, matches[session.current], session.select)
    else
      restore_origin(ctx, session)
    end
  end
  echo(session)
end

-- Install a completed whole-buffer scan (docs/search.org). Rust calls this
-- only after its generation and version checks pass, so the ranges are valid
-- for the buffer as it stands; a session that ended in a same-tick race (the
-- scan is canceled at leave) makes this a no-op. This does the second half of
-- `refresh`: full overlay, cross-window live jump, final count.
function iota.search.__install(view, matches)
  local session = sessions[view:id()]
  if not session or not session.pending then return end
  session.pending = nil
  session.matches, session.clipped = matches, matches.clipped
  session.current = pick_current(view:buffer(), session)
  paint(view, matches, session.current)
  if session.live then
    local ctx = { view = view }
    if session.current then
      jump(ctx, matches[session.current], session.select)
    else
      restore_origin(ctx, session)
    end
  end
  echo(session)
end

-- Leave the search state: clear the session and return to the resting state
-- (`normal` when it exists, command-line's rule).
local function leave(ctx)
  local id = ctx.view:id()
  local session = sessions[id]
  sessions[id] = nil
  if session and session.pending then ctx.view:search_scan_cancel() end
  local resting = iota.state.__defs.normal and "normal" or (session and session.resting)
  ctx.view:set_state(resting or iota.state.__default)
  return session
end

local function accept(ctx)
  -- Accepting a search is a jump (vim records `/` on the jump list): the
  -- position the search began from goes on the window's ring.
  if iota.jumps then
    local session = sessions[ctx.view:id()]
    local origin = session and #session.pattern > 0 and session.origin[session.origin_primary]
    if origin then iota.jumps.push(ctx, origin.head) end
  end
  local session = leave(ctx)
  iota.status("")
  if not session then return end
  if #session.pattern > 0 then
    ring():push(session.pattern)
    iota.search.last = {
      pattern = session.pattern,
      opts = session.opts,
      direction = session.direction,
      select = session.select,
    }
    if not session.live and session.current then
      jump(ctx, session.matches[session.current], session.select)
    end
  end
  if not iota.search.config.keep_highlight or #session.pattern == 0 then
    ctx.view:clear_overlay("search")
  end
end

local function cancel(ctx)
  local session = leave(ctx)
  iota.status("")
  ctx.view:clear_overlay("search")
  if session then restore_origin(ctx, session) end
end

-- Append typed / committed (pasted) text to the pattern. Shared by the
-- state's `fallback` and `commit`, like the command line.
local function extend(ctx)
  local session = sessions[ctx.view:id()]
  if not session then return end
  if ctx.text and #ctx.text > 0 then
    session.pattern = session.pattern .. ctx.text
  end
  refresh(ctx, session)
end

-- <bs> shrinks the pattern; on an already-empty pattern it cancels.
local function backspace(ctx)
  local session = sessions[ctx.view:id()]
  if not session then return end
  if #session.pattern == 0 then
    cancel(ctx)
    return
  end
  session.pattern = iota.text.drop_last(session.pattern)
  refresh(ctx, session)
end

-- <up>/<down> walk the search history; stepping past the newest entry
-- restores whatever the user had typed before walking.
local function history_prev(ctx)
  local session = sessions[ctx.view:id()]
  if not session then return end
  local entry = ring():prev()
  if not entry then return end
  if session.draft == nil then session.draft = session.pattern end
  session.pattern = entry
  refresh(ctx, session)
end

local function history_next(ctx)
  local session = sessions[ctx.view:id()]
  if not session then return end
  local entry = ring():next()
  if entry == nil then
    if session.draft ~= nil then
      session.pattern, session.draft = session.draft, nil
      refresh(ctx, session)
    end
    return
  end
  session.pattern = entry
  refresh(ctx, session)
end

-- No count/register rules: every key is pattern text. Counts belong to the
-- enclosing state's repeat bindings (`3n`), following the `f`/`;` precedent.
-- The state is `exclusive` for the same reason as the command line: keys the
-- prompt does not bind must not edit the document under it.
iota.state.define("search", {
  cursor = "bar",
  exclusive = true,
  resting = function(view)
    local session = sessions[view:id()]
    return session and session.resting
  end,
  fallback = extend,
  commit = extend,
  keymaps = {
    ["<cr>"]    = { run = accept, desc = "Accept the search, leaving the caret at the match" },
    ["<esc>"]   = { run = cancel, desc = "Cancel the search, returning to where it began" },
    -- C-g in a text-entry state is the local cancel, like <esc>
    -- (docs/async-loop.org).
    ["C-g"]     = { run = cancel, desc = "Cancel the search, returning to where it began" },
    ["<bs>"]    = { run = backspace, desc = "Delete the last pattern character" },
    ["<up>"]    = { run = history_prev, desc = "Recall the previous search pattern" },
    ["<down>"]  = { run = history_next, desc = "Recall the next search pattern" },
  },
})

-- Begin incremental search on the view (docs/search.org). opts:
--   direction = "forward" (default) | "backward"
--   live      = jump to the current match as the pattern grows (default true)
--   select    = land with the match selected (default true; vim passes
--               false for a bare caret at the match start)
--   prefix    = prompt prefix (defaults to "/" forward, "?" backward)
--   skip_current = a forward search never lands on a match starting at
--               the caret (vim's `/`; default false)
--   regex / case_insensitive / whole_word = initial toggle values
function iota.search.start(ctx, opts)
  opts = opts or {}
  local direction = opts.direction or "forward"
  local cursors = ctx.view:cursors()
  local primary_index, primary = primary_of(cursors)
  sessions[ctx.view:id()] = {
    pattern = "",
    opts = {
      regex = opts.regex or false,
      case_insensitive = opts.case_insensitive,
      whole_word = opts.whole_word or false,
    },
    direction = direction,
    live = opts.live ~= false,
    select = opts.select ~= false,
    skip_current = opts.skip_current == true,
    prefix = opts.prefix or (direction == "backward" and "?" or "/"),
    resting = iota.state.resting(ctx.view),
    origin = cursors,
    origin_primary = primary_index,
    anchor = math.min(primary.anchor, primary.head),
    -- The acting connection, so a background scan's install can route its
    -- count echo back to whoever is typing (docs/search.org).
    client = ctx.client,
  }
  ring():reset()
  ctx.view:set_state("search")
  echo(sessions[ctx.view:id()])
end

iota.command.define("search-forward", function(ctx)
  iota.search.start(ctx, { direction = "forward" })
end, { desc = "Start an incremental search forward" })

iota.command.define("search-backward", function(ctx)
  iota.search.start(ctx, { direction = "backward" })
end, { desc = "Start an incremental search backward" })

-- ── Repeat, toggles, select-all (docs/search.org) ────────────────────────

-- The n-th match stepping from `pos` (exclusive) in one direction, with
-- wrap-around; returns the index and whether the step wrapped.
local function nth_from(buf, matches, pos, forward, n, select)
  local count = #matches
  if count == 0 then return nil, false end
  local base, wrapped
  if forward then
    base = first_after(buf, matches, pos, select)
    wrapped = base == nil or base + n - 1 > count
    base = base or 1
    return ((base - 1 + (n - 1)) % count) + 1, wrapped
  end
  for i = count, 1, -1 do
    if matches[i].from < pos then base = i break end
  end
  wrapped = base == nil or base - n + 1 < 1
  base = base or count
  return ((base - 1 - (n - 1)) % count) + 1, wrapped
end

-- Repeat the active or last accepted search from the primary cursor,
-- honoring a count. `reverse` flips the stored direction (vim's N).
-- The search re-runs every time, which costs microseconds and stays correct
-- under any edits.
local function repeat_search(ctx, reverse)
  local session = sessions[ctx.view:id()]
  local last = session or iota.search.last
  if not last or #last.pattern == 0 then
    iota.message("no previous search")
    return
  end
  local forward = last.direction ~= "backward"
  if reverse then forward = not forward end
  local matches, err = ctx.buffer:find_all(spec_for(last))
  if not matches then
    iota.message("search: " .. err.message)
    return
  end
  if #matches == 0 then
    iota.message("no match: " .. last.pattern)
    return
  end
  local _, primary = primary_of(ctx.view:cursors())
  local pos = math.min(primary.anchor, primary.head)
  local index, wrapped = nth_from(ctx.buffer, matches, pos, forward, ctx.count or 1, last.select ~= false)
  jump(ctx, matches[index], last.select ~= false)
  if session then
    session.matches, session.clipped = matches, matches.clipped
    session.current = index
    paint(ctx.view, matches, index)
    echo(session)
    return
  end
  if iota.search.config.keep_highlight then
    paint(ctx.view, matches, index)
  end
  local total = #matches .. (matches.clipped and "+" or "")
  iota.status(index .. "/" .. total .. (wrapped and "  (wrapped)" or ""))
end

iota.command.define("search-next", function(ctx) repeat_search(ctx, false) end, { desc = "Jump to the next search match" })
iota.command.define("search-prev", function(ctx) repeat_search(ctx, true) end, { desc = "Jump to the previous search match" })

-- A toggle flips what the search is *doing*, not the raw option: an unset
-- case toggle under smart case resolves to one or the other, and the first
-- press must visibly change the match set rather than restate it.
local function toggle(ctx, key)
  local session = sessions[ctx.view:id()]
  if not session then return end
  local current = session.opts[key]
  if current == nil then current = spec_for(session)[key] end
  session.opts[key] = not current
  refresh(ctx, session)
end

iota.command.define("search-toggle-regex", function(ctx) toggle(ctx, "regex") end, { desc = "Toggle regex matching in the active search" })
iota.command.define("search-toggle-case", function(ctx) toggle(ctx, "case_insensitive") end, { desc = "Toggle case sensitivity in the active search" })
iota.command.define("search-toggle-word", function(ctx) toggle(ctx, "whole_word") end, { desc = "Toggle whole-word matching in the active search" })

-- Turn the matches of the active (or last) search into the cursor set. This
-- is the bridge to kakoune/helix-style editing: one selection per match,
-- with zero-width matches skipped. Closes an open search session first.
iota.command.define("search-select-all", function(ctx)
  local session = sessions[ctx.view:id()]
  local last = session or iota.search.last
  if not last or #last.pattern == 0 then
    iota.message("no search to select")
    return
  end
  local matches, err = ctx.buffer:find_all(spec_for(last))
  if not matches then
    iota.message("search: " .. err.message)
    return
  end
  local sels = {}
  for _, m in ipairs(matches) do
    if m.to > m.from then
      sels[#sels + 1] = { anchor = m.from, head = m.to }
    end
  end
  if session then
    leave(ctx)
    iota.status("")
    ctx.view:clear_overlay("search")
  end
  if #sels == 0 then
    iota.message("no match: " .. last.pattern)
    return
  end
  ctx.view:set_selections(sels)
  iota.status(#sels .. " selections")
end, { desc = "Select every match of the current search" })

-- Take down a kept match overlay (vim's :noh analog).
iota.command.define("search-clear", function(ctx)
  ctx.view:clear_overlay("search")
  iota.status("")
end, { desc = "Clear the search match highlight" })

-- ── Replace (docs/search.org) ────────────────────────────────────────────

-- Replace every match of `spec` in `buffer` as one batch: one version bump,
-- one undo node. At or under the sync threshold (or when the
-- background machinery is absent, or the spec is range-scoped) this is the
-- synchronous `buffer:replace_all`. Over it, this follows the gather-async /
-- apply-sync pattern: the op batch is built on a worker from a snapshot while
-- the command is demoted, then applied in a version-guarded resumed segment,
-- and a version race re-gathers from a fresh snapshot. The retry is bounded.
-- Each round requires a real intervening edit, so exhausting the retries means
-- sustained concurrent editing, and returning an error is better than
-- livelocking against someone who is typing.
function iota.search.replace_all(buffer, spec, replacement)
  local plain = spec.spec or spec  -- builder or bare table, like the boundary
  local max = iota.search.__sync_max
  if not max or buffer:len_bytes() <= max or plain.in_range then
    return buffer:replace_all(spec, replacement)
  end
  for _ = 1, 3 do
    local token, err = buffer:stage_replace(spec, replacement)
    if not token then return nil, err end
    coroutine.yield({ __effect = "replace_gather", token = token })
    local count, cerr = buffer:commit_replace(token)
    if count then return count end
    if cerr.code ~= "stale" then return nil, cerr end
  end
  return nil, { code = "stale", message = "buffer kept changing during replace" }
end

-- `replace <pattern> <replacement>`: replace every match in the buffer as
-- one batch / one undo node (the engine refuses sets clipped at the
-- cap rather than silently replacing a prefix). Command-line tokenization
-- splits on whitespace, so a pattern with spaces goes through the prompts
-- (bare `replace`: a prompted value is the whole line, docs/commands.org)
-- or vim's `:s///` (runtime/vim/ex.lua).
iota.command.define("replace", function(ctx, pattern, replacement)
  local count, err = iota.search.replace_all(ctx.buffer, { pattern = pattern }, replacement)
  if not count then
    iota.message("replace: " .. err.message)
    return
  end
  iota.status(count .. " replacement" .. (count == 1 and "" or "s"))
end, {
  desc = "Replace all matches of a pattern",
  params = {
    { "pattern", prompt = "Replace all: ", validate = function(raw)
      if raw == "" then return nil, "pattern is required" end
      return raw
    end },
    { "replacement", prompt = "With: " },
  },
})

-- ── Interactive replace (docs/search.org) ────────────────────────────────
--
-- A per-view query-replace session over the `replace-pending` state:
-- y replaces the candidate and advances, n skips, ! replaces all remaining,
-- q/<esc>/<cr> stop. Runs from the cursor to the end of the buffer, no
-- wrap (emacs's rule). Each accepted replacement is its own command
-- dispatch, hence its own undo node.

local rsessions = {}  -- view id → interactive-replace session

-- Destroying a view drops both kinds of session. Rust has already canceled
-- any background scan the incremental session had pending (search_jobs handles
-- view lifetime itself), so this is bookkeeping only. It calls no view
-- methods, since the view is gone.
iota.hook.add("view-closed", function(ev)
  if ev and ev.view then
    local id = ev.view:id()
    sessions[id] = nil
    rsessions[id] = nil
  end
end, { id = "search.view-closed" })

-- Whether a session survives for `id`. For tests only: the view-destruction
-- tests use it to assert that nothing leaked.
function iota.search.__has_session(id)
  return sessions[id] ~= nil
end

function iota.search.__has_rsession(id)
  return rsessions[id] ~= nil
end

local rp_leave  -- forward: rp_advance ends the session on exhaustion/error

-- The spec of the session's pattern over `[from, to)`.
local function rp_spec(session, from, to)
  return {
    pattern = session.spec.pattern,
    regex = session.spec.regex,
    case_insensitive = session.spec.case_insensitive,
    whole_word = session.spec.whole_word,
    first_per_line = session.spec.first_per_line,
    by_line = session.spec.by_line,
    in_range = { from = from, to = to },
  }
end

-- Where the session's range ends in the current text. It is computed from the
-- range's distance from the end of the buffer, which replacements inside the
-- range do not change.
local function rp_end(session, buf)
  return math.max(buf:len_bytes() - session.tail, session.at)
end

-- Gather the matches still to ask about, from `session.at` on. They are
-- found once and then stepped through, not searched for again after each
-- answer, so that inserted replacement text neither matches nor becomes the
-- place `^` or `\b` anchors to. Answering `y y y` therefore leaves the same
-- text that replacing everything would.
local function rp_gather(session, buf)
  local to = rp_end(session, buf)
  local matches, err = buf:find_all(rp_spec(session, session.at, to))
  if not matches then return nil, err end
  session.matches, session.index, session.shift = matches, 1, 0
  session.version = buf:version()
  return true
end

-- Put the next candidate to the user: refresh the overlay (remaining
-- matches, candidate painted current) and the prompt. Ends the session when
-- nothing remains. The matches are offsets into the text as gathered, so
-- they are gathered again when the set was clipped at the cap, or when
-- something other than this session's own replacements edited the buffer.
local function rp_advance(ctx, session)
  local buf = ctx.buffer
  local matches = session.matches
  local spent = matches and session.index > #matches
  if not session.done
    and (not matches or buf:version() ~= session.version or (spent and matches.clipped)) then
    local ok, err = rp_gather(session, buf)
    if not ok then
      rp_leave(ctx, "replace: " .. err.message)
      return
    end
    matches = session.matches
  end
  if session.index > #matches or buf:version() ~= session.version then
    rp_leave(ctx, session.replaced .. " replacement" .. (session.replaced == 1 and "" or "s"))
    return
  end
  local left = {}
  for i = session.index, #matches do
    left[#left + 1] = { from = matches[i].from + session.shift, to = matches[i].to + session.shift }
  end
  session.candidate = left[1]
  paint(ctx.view, left, 1)
  jump(ctx, session.candidate, true)
  iota.status("replace? y/n/!/q  (" .. #left .. (matches.clipped and "+" or "") .. " left)")
end

-- Step past the current candidate, whose text now ends at `to`. `at` is
-- where a fresh gather would resume: past a zero-width match by one scalar,
-- not one cluster, since the next match may begin at the very next scalar
-- (docs/text-units.org), and on the next line when each line gets one.
local function rp_step(ctx, session, to, empty)
  local buf = ctx.buffer
  local at = to
  if empty then at = buf:next_boundary(to, "char") or buf:len_bytes() + 1 end
  if session.spec.first_per_line then
    local next_line = buf:byte_to_line(session.candidate.from) + 1
    at = next_line < buf:len_lines() and math.max(to, buf:line_to_byte(next_line)) or buf:len_bytes() + 1
  end
  session.index = session.index + 1
  -- At the end there is nothing left to gather, only matches to step through:
  -- a match there would have been part of this set.
  session.done = at >= rp_end(session, buf)
  session.at = math.min(at, buf:len_bytes())
  rp_advance(ctx, session)
end

-- Leave the replace-pending state, clearing the session and overlay and
-- echoing `message`.
rp_leave = function(ctx, message)
  local id = ctx.view:id()
  local session = rsessions[id]
  rsessions[id] = nil
  local resting = iota.state.__defs.normal and "normal" or (session and session.resting)
  ctx.view:set_state(resting or iota.state.__default)
  ctx.view:clear_overlay("search")
  iota.status(message or "")
end

-- Replace the current candidate with one scoped replace_all over exactly the
-- candidate's range, which gives one apply and one undo node, with capture
-- expansion included. `first_per_line` limits it to the one match that begins
-- there.
local function rp_accept(ctx, session)
  local buf = ctx.buffer
  local cand = session.candidate
  local before = buf:len_bytes()
  local spec = rp_spec(session, cand.from, cand.to)
  spec.first_per_line = true
  local count, err = buf:replace_all(spec, session.replacement)
  if not count then
    rp_leave(ctx, "replace: " .. err.message)
    return
  end
  session.replaced = session.replaced + count
  local grown = buf:len_bytes() - before
  session.shift = session.shift + grown
  session.version = buf:version()
  rp_step(ctx, session, cand.to + grown, cand.to + grown == cand.from)
end

local function rp_skip(ctx, session)
  local cand = session.candidate
  rp_step(ctx, session, cand.to, cand.to == cand.from)
end

-- Replace everything from the current candidate to the end of the range as
-- one batch, so the tail is one undo node, matching replace all.
local function rp_all(ctx, session)
  local buf = ctx.buffer
  local spec = rp_spec(session, session.candidate.from, rp_end(session, buf))
  local count, err = buf:replace_all(spec, session.replacement)
  if not count then
    rp_leave(ctx, "replace: " .. err.message)
    return
  end
  session.replaced = session.replaced + count
  rp_leave(ctx, session.replaced .. " replacement" .. (session.replaced == 1 and "" or "s"))
end

local function rp_key(handler, desc)
  return { run = function(ctx)
    local session = rsessions[ctx.view:id()]
    if not session then
      ctx.view:set_state(iota.state.__default)
      return
    end
    handler(ctx, session)
  end, desc = desc }
end

local function rp_stop(ctx, s)
  rp_leave(ctx, s.replaced .. " replacement" .. (s.replaced == 1 and "" or "s"))
end

-- The state is `exclusive` and discards a paste, because an edit from outside
-- would move the text the walk is about to replace.
iota.state.define("replace-pending", {
  cursor = "block",
  exclusive = true,
  resting = function(view)
    local session = rsessions[view:id()]
    return session and session.resting
  end,
  commit = function(_ctx) end,
  -- Unknown keys re-echo the prompt rather than editing the buffer.
  fallback = function(ctx)
    if rsessions[ctx.view:id()] then
      iota.status("replace? y/n/!/q")
    end
  end,
  keymaps = {
    ["y"]     = rp_key(rp_accept, "Replace this match"),
    ["n"]     = rp_key(rp_skip, "Skip this match"),
    ["!"]     = rp_key(rp_all, "Replace this and every remaining match"),
    ["q"]     = rp_key(rp_stop, "Stop replacing"),
    ["<esc>"] = rp_key(rp_stop, "Stop replacing"),
    ["<cr>"]  = rp_key(rp_stop, "Stop replacing"),
    ["C-g"]   = rp_key(rp_stop, "Stop replacing"),
  },
})

-- Begin interactive replace from the primary cursor (docs/search.org)
-- to the end of the buffer. opts take the spec flags, `in_range` among them
-- to run over `{ from, to }` instead; the pattern defaults from the last
-- search when omitted (nil pattern + a last search → its pattern and flags).
function iota.search.replace_interactive(ctx, pattern, replacement, opts)
  opts = opts or {}
  if (not pattern or #pattern == 0) and iota.search.last then
    pattern = iota.search.last.pattern
    opts = iota.search.last.opts
  end
  if not pattern or #pattern == 0 or replacement == nil then
    iota.message("usage: replace-interactive <pattern> <replacement>")
    return
  end
  local _, primary = primary_of(ctx.view:cursors())
  local range = opts.in_range
  rsessions[ctx.view:id()] = {
    spec = {
      pattern = pattern,
      regex = opts.regex or false,
      case_insensitive = opts.case_insensitive or false,
      whole_word = opts.whole_word or false,
      first_per_line = opts.first_per_line or false,
      by_line = opts.by_line or false,
    },
    replacement = replacement,
    resting = iota.state.resting(ctx.view),
    at = range and range.from or math.min(primary.anchor, primary.head),
    tail = range and ctx.buffer:len_bytes() - range.to or 0,
    replaced = 0,
  }
  ctx.view:set_state("replace-pending")
  rp_advance(ctx, rsessions[ctx.view:id()])
end

iota.command.define("replace-interactive", function(ctx, pattern, replacement)
  iota.search.replace_interactive(ctx, pattern, replacement)
end, {
  desc = "Replace matches one at a time",
  params = {
    { "pattern", prompt = "Replace: ", validate = function(raw)
      if raw == "" then return nil, "pattern is required" end
      return raw
    end },
    { "replacement", prompt = "With: " },
  },
})
