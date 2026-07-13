-- iota standard library (core): search (docs/search.md).
--
-- The paradigm-neutral incremental-search machinery (§6): a per-view session
-- driving the `search` line-entry state (modeled on the command line, §9.7),
-- viewport match overlays, and the repeat / toggle / select commands.
-- Trigger keys, prompt style, and jump policy are package policy
-- (runtime/vim, runtime/cua); no bindings live here.

iota.search = iota.search or {}

-- Package-tunable policy (docs/search.md §6): `keep_highlight` leaves the
-- match overlay up after an accepted search (vim's hlsearch model;
-- `search-clear` takes it down); `smart_case` resolves an unset case toggle
-- from the pattern (all-lowercase → insensitive).
iota.search.config = {
  keep_highlight = false,
  smart_case = false,
}

-- The last accepted search — `search-next`/`search-prev` repeat it across
-- sessions, and packages seed it (vim's `*`/`#` word search).
iota.search.last = nil

-- ── Query builder (docs/search.md §4) ───────────────────────────────────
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
-- boundaries for anchors and \b (docs/search.md §3).
function Query:in_range(from, to)
  self.spec.in_range = { from = from, to = to }
  return self
end

-- ── The incremental-search session (docs/search.md §6) ──────────────────

local sessions = {}  -- view id → live entry-state session

local function ring()
  return iota.history.ring("search")
end

-- The engine spec for a session (or for `iota.search.last`, which carries
-- the same pattern/opts shape). Smart-case only applies while the case
-- toggle is unset — flipping it takes explicit control.
local function spec_for(source)
  local case = source.opts.case_insensitive
  if case == nil and iota.search.config.smart_case then
    case = not source.pattern:find("%u")
  end
  return {
    pattern = source.pattern,
    regex = source.opts.regex,
    case_insensitive = case or false,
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
    local total = #session.matches .. (session.clipped and "+" or "")
    suffix = "  " .. (session.current or 0) .. "/" .. total
  end
  iota.status(session.prefix .. session.pattern .. suffix .. flags_suffix(session.opts))
end

-- Drop one trailing UTF-8 scalar (the same trailing-scalar-drop the command
-- line uses), so <bs> never splits a multibyte character.
local function drop_last_char(s)
  local i = #s
  while i > 1 do
    local b = s:byte(i)
    if b >= 0x80 and b < 0xC0 then i = i - 1 else break end
  end
  return s:sub(1, i - 1)
end

local function primary_of(cursors)
  for i, cur in ipairs(cursors) do
    if cur.primary then return i, cur end
  end
  return 1, cursors[1]
end

-- Paint all matches, the current one last: its same-range span is later in
-- set order, so it wins the overlay merge (docs/search.md §5). Zero-width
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

-- Move only the primary cursor to cover `range` — selected (anchor = start,
-- head = end) unless the package asked for a bare caret at the start. Other
-- cursors stay: search drives the primary, the set survives (§6).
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

-- The current match: nearest in the session's direction from where the
-- search *began* — typing extends the pattern but never re-anchors, so a
-- growing pattern refines the same landing spot (vim incsearch's rule).
local function pick_current(session)
  local matches, from = session.matches, session.anchor
  if #matches == 0 then return nil end
  if session.direction == "backward" then
    for i = #matches, 1, -1 do
      if matches[i].from < from then return i end
    end
    return #matches
  end
  for i, m in ipairs(matches) do
    if m.from >= from then return i end
  end
  return 1
end

local function restore_origin(ctx, session)
  ctx.view:set_selections(session.origin, session.origin_primary)
end

-- Re-run the search; refresh overlay, cursor, and echo. An invalid pattern
-- keeps the session alive — the error echoes, the overlay clears, typing
-- continues (§12). With no match (or none yet), a live session returns the
-- cursor to its origin rather than stranding it on a stale jump.
local function refresh(ctx, session)
  session.error, session.matches, session.current, session.clipped = nil, nil, nil, nil
  if #session.pattern == 0 then
    ctx.view:clear_overlay("search")
    if session.live then restore_origin(ctx, session) end
    echo(session)
    return
  end
  local matches, err = ctx.buffer:find_all(spec_for(session))
  if not matches then
    session.error = err.message
    ctx.view:clear_overlay("search")
    echo(session)
    return
  end
  session.matches, session.clipped = matches, matches.clipped
  session.current = pick_current(session)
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

-- Leave the search state: clear the session and return to the resting state
-- (`normal` when it exists, command-line's rule).
local function leave(ctx)
  local id = ctx.view:id()
  local session = sessions[id]
  sessions[id] = nil
  local resting = iota.state.__defs.normal and "normal" or (session and session.resting)
  ctx.view:set_state(resting or "normal")
  return session
end

local function accept(ctx)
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
  session.pattern = drop_last_char(session.pattern)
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
-- enclosing state's repeat bindings (`3n`), the `f`/`;` precedent (§9.6).
iota.state.define("search", {
  cursor = "bar",
  fallback = extend,
  commit = extend,
  keymaps = {
    ["<cr>"]    = { run = accept },
    ["<enter>"] = { run = accept },
    ["<esc>"]   = { run = cancel },
    ["<bs>"]    = { run = backspace },
    ["<up>"]    = { run = history_prev },
    ["<down>"]  = { run = history_next },
  },
})

-- Begin incremental search on the view (docs/search.md §6). opts:
--   direction = "forward" (default) | "backward"
--   live      = jump to the current match as the pattern grows (default true)
--   select    = land with the match selected (default true; vim passes
--               false for a bare caret at the match start)
--   prefix    = prompt prefix (defaults to "/" forward, "?" backward)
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
    prefix = opts.prefix or (direction == "backward" and "?" or "/"),
    resting = ctx.view:state(),
    origin = cursors,
    origin_primary = primary_index,
    anchor = math.min(primary.anchor, primary.head),
  }
  ring():reset()
  ctx.view:set_state("search")
  echo(sessions[ctx.view:id()])
end

iota.command.define("search-forward", function(ctx)
  iota.search.start(ctx, { direction = "forward" })
end)

iota.command.define("search-backward", function(ctx)
  iota.search.start(ctx, { direction = "backward" })
end)

-- ── Repeat, toggles, select-all (docs/search.md §6) ─────────────────────

-- The n-th match stepping from `pos` (exclusive) in one direction, with
-- wrap-around; returns the index and whether the step wrapped.
local function nth_from(matches, pos, forward, n)
  local count = #matches
  if count == 0 then return nil, false end
  local base, wrapped
  if forward then
    for i, m in ipairs(matches) do
      if m.from > pos then base = i break end
    end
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
-- Matches re-run every time — µs-cheap and correct under any edits (S-3).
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
  local index, wrapped = nth_from(matches, pos, forward, ctx.count or 1)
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

iota.command.define("search-next", function(ctx) repeat_search(ctx, false) end)
iota.command.define("search-prev", function(ctx) repeat_search(ctx, true) end)

local function toggle(ctx, key)
  local session = sessions[ctx.view:id()]
  if not session then return end
  session.opts[key] = not session.opts[key]
  refresh(ctx, session)
end

iota.command.define("search-toggle-regex", function(ctx) toggle(ctx, "regex") end)
iota.command.define("search-toggle-case", function(ctx) toggle(ctx, "case_insensitive") end)
iota.command.define("search-toggle-word", function(ctx) toggle(ctx, "whole_word") end)

-- Turn the matches of the active (or last) search into the cursor set — the
-- kakoune/helix bridge (§6): one selection per match, zero-width matches
-- skipped. Closes an open search session first.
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
end)

-- Take down a kept match overlay (vim's :noh analog).
iota.command.define("search-clear", function(ctx)
  ctx.view:clear_overlay("search")
  iota.status("")
end)
