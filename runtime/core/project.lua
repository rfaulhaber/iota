-- iota standard library (core): project-wide search (docs/search.org).
--
-- The consuming command *is* the stream: `workspace:search_async`
-- spawns the background walker, and `project-search` loops `next_batch` —
-- parking on the `search_wait` effect whenever the accumulator runs dry —
-- appending one display-ready `path:line:col: text` line per entry into the
-- results buffer, shown in its own split window. Entries are snapshots,
-- deliberately not live positions: the jump re-resolves at jump time and
-- tolerates drift (grep-buffer semantics). Neutral mechanism — packages
-- restyle via the `search-results` mode keymap.

iota.project = iota.project or {}

local sessions = {}  -- client id → results session

-- The decorations of a results buffer, all of them in one namespace.
local NAMESPACE = "results"

-- The start of a row that `<cr>` jumps to: path, line and column.
local LOCATION = "^(.-):(%d+):(%d+): "

-- Style the locations in `text`, which was inserted at byte `base` of `buf`.
-- A row is a line of the buffer, so an entry whose text holds a newline has
-- rows of its own.
local function style_locations(buf, base, text)
  local items = {}
  for start, row in text:gmatch("()([^\n]*)\n") do
    local path, line, col = row:match(LOCATION)
    if path then
      local from = base + start - 1
      local colon = from + #path
      items[#items + 1] = { from = from, to = colon, group = "function" }
      items[#items + 1] = { from = colon + 1, to = colon + 1 + #line + 1 + #col, group = "number" }
    end
  end
  buf:add_decorations(NAMESPACE, items)
end

-- Drop a session: its walk stops, and whatever still holds it finds its
-- generation moved on.
local function retire(client, session)
  session.generation = session.generation + 1
  if session.handle then session.handle:cancel() end
  sessions[client] = nil
end

-- Whether a session's buffer may be written to. A buffer that has a file, or
-- that left the results mode some other way, holds the user's text from then
-- on, and a session that has not been told of it yet must not touch it.
local function owns_buffer(session)
  return iota.buffer.is_transient(session.buffer)
end

-- A destroyed view retires the session it belonged to (the walker's parked
-- consumer wakes from the cancel and exits, as it does after `quit`). If the
-- view was only the session's origin, the session stays live without an
-- origin: `jump` already falls back to the results window when it cannot
-- focus the origin, and a nil origin takes the same path.
iota.hook.add("view-closed", function(ev)
  if not (ev and ev.view) then return end
  local id = ev.view:id()
  for client, session in pairs(sessions) do
    if session.view:id() == id then
      retire(client, session)
    elseif session.origin_view and session.origin_view:id() == id then
      session.origin_view = nil
      session.origin_buffer = nil
    end
  end
end, { id = "project.view-closed" })

-- Whether a results session survives for `client`. For tests only.
function iota.project.__has_session(client)
  return sessions[client] ~= nil
end

-- Whether the next fill goes into `session`'s window. It may be off the screen
-- with its view still open, when that is the view the client began with.
local function is_refillable(ctx, session)
  if not owns_buffer(session) then return false end
  for _, view in ipairs(iota.window.views(ctx)) do
    if view:id() == session.view:id() then return true end
  end
  return false
end

-- The buffer that the client's next results will replace the text of, or nil
-- when they will open a window of their own.
function iota.project.__results_buffer(ctx)
  local session = sessions[ctx.client]
  return session and is_refillable(ctx, session) and session.buffer or nil
end

-- Pull the next batch off the walker, parking until the job's next push.
-- Returns `entries|nil, done, clipped`; loops so a resume that races another
-- take can never return empty-handed before completion.
local function next_batch(handle)
  while true do
    local entries, done, clipped = handle:take()
    if entries ~= nil or done then return entries, done, clipped end
    coroutine.yield({ __effect = "search_wait", token = handle:token() })
  end
end

-- The session owning `buffer`, if any. Mode keybindings dispatch with the
-- results view as ctx, so lookups go by the buffer they run in.
local function session_for_buffer(bufid)
  for _, session in pairs(sessions) do
    if session.buffer:id() == bufid then return session end
  end
  return nil
end

-- Whether `session` still owns the results at the `generation` its caller
-- began, so that a command which parked meanwhile may go on writing them.
function iota.project.__current(session, generation)
  return session.generation == generation and owns_buffer(session)
end

-- Ensure this client has a results buffer on screen: reuse the previous
-- session's window when the tree still shows it and its buffer is still a
-- results buffer (cancelling its walk and clearing its lines), otherwise split
-- a fresh view onto a new scratch buffer. The `search-results` mode activates by
-- hand: scratch buffers never fire `buffer-open`, so the detection diff never
-- sees them.
-- `opts.name` (optional) is what the window is called while this fill is in it.
-- `opts.on_select` (optional) replaces the `<cr>` action for this fill: the
-- command and settings browsers select a row rather than jump to a
-- location. It is reset on every fill, so a reused window never keeps a
-- stale handler.
local function begin_session(ctx, opts)
  local on_select = opts and opts.on_select or nil
  local name = opts and opts.name or "Results"
  -- A reused buffer stays in the workspace it was made for, so the root that
  -- this fill's relative paths start from is kept here.
  local root = (ctx.workspace or iota.workspace.current()):root()
  local previous = sessions[ctx.client]
  if previous then
    if is_refillable(ctx, previous) then
      iota.window.focus_view(ctx, previous.view:id())
      previous.generation = previous.generation + 1
      if previous.handle then previous.handle:cancel() end
      local buf = previous.buffer
      buf:sync()
      -- Before the text: each range costs the delete that empties it.
      buf:clear_decorations(NAMESPACE)
      if buf:len_bytes() > 0 then buf:delete(0, buf:len_bytes()) end
      buf:set_name(name)
      previous.origin_view = ctx.view
      previous.origin_buffer = ctx.buffer
      previous.handle = nil
      previous.on_select = on_select
      previous.root = root
      return previous
    end
    retire(ctx.client, previous)
  end
  local buf = iota.create_buffer("", { workspace = ctx.workspace })
  buf:set_name(name)
  -- Only here: a user who turns them on in the window keeps them.
  iota.settings.set("display.line_numbers", false, { buffer = buf })
  local view = iota.window.split(ctx, "h", buf)
  -- The split inherits the invoking window's state, but a state keymap
  -- outranks the mode keymap, so vim's insert state, which binds <cr>, would
  -- shadow the jump. Put the results window in `normal` when the paradigm has
  -- one (the search state's leave() rule).
  if iota.state.__defs.normal then view:set_state("normal") end
  iota.mode.__set_active(buf:id(), { "search-results" })
  iota.mode.enter(view, buf, "search-results")
  local session = {
    client = ctx.client,
    buffer = buf,
    view = view,
    origin_view = ctx.view,
    origin_buffer = ctx.buffer,
    generation = 1,
    handle = nil,
    on_select = on_select,
    root = root,
  }
  sessions[ctx.client] = session
  return session
end

-- The results window, shared: the diagnostics list (docs/lsp.org)
-- reuses the same per-client session, split window, and `search-results`
-- mode — one results window per client, whichever command filled it last.
-- `opts.on_select(ctx, session, line)` makes `<cr>` a row selection instead
-- of the location jump (docs/keybinding_packages.org), and `opts.name`
-- names the window.
function iota.project.results_session(ctx, opts)
  return begin_session(ctx, opts)
end

-- Fill this client's results window with `lines` (docs/help.org): the session
-- above with `opts`, the text replaced, the caret at the top, and the
-- locations styled when `<cr>` jumps to them. Every browser and help page
-- fills through here. Returns the session.
function iota.project.results_fill(ctx, lines, opts)
  local session = begin_session(ctx, opts)
  local buf = session.buffer
  buf:sync()
  local text = table.concat(lines, "\n") .. "\n"
  buf:insert(0, text)
  if not session.on_select then style_locations(buf, 0, text) end
  session.view:set_selections({ { anchor = 0, head = 0 } })
  return session
end

-- The text of the line under the primary caret, which is what a row handler
-- acts on.
local function current_line(ctx)
  local cursors = ctx.view:cursors()
  local primary = cursors[1]
  for _, cur in ipairs(cursors) do
    if cur.primary then primary = cur end
  end
  local line_idx = ctx.buffer:byte_to_line(math.min(primary.anchor, primary.head))
  return ctx.buffer:line(line_idx)
end

-- Jump to the entry under the cursor: parse its `path:line:col:` prefix,
-- load the file into the origin window (falling back to the results window
-- when this client's tree no longer shows it, including another client
-- pressing <cr> in a shared results buffer, whose tree never had it), and
-- place the cursor. `position_to_offset` clamps, so an entry pointing past an
-- edit that shrank the file still lands nearby. Drift is tolerated and is
-- never an error.
local function jump(ctx)
  local session = session_for_buffer(ctx.buffer:id())
  local text = current_line(ctx)
  local path, line, col = text:match(LOCATION)
  if not path then
    iota.message("no search result on this line")
    return
  end
  local target = path
  if not path:match("^/") then
    local root = session and session.root or (ctx.workspace and ctx.workspace:root())
    if root then target = root .. "/" .. path end
  end
  -- Jump in the origin window when it is still on screen (else in this one):
  -- as `edit` does, that window switches to the target buffer, opening it if
  -- needed, and the buffer it showed stays open.
  if session and session.origin_view then
    iota.window.focus_view(ctx, session.origin_view:id())
  end
  local dest_view, status, kind = iota.buffer.open(ctx, target)
  if not dest_view then
    iota.message("jump: " .. status.message)
    return
  end
  local dest_buffer = dest_view:buffer()
  dest_buffer:sync()
  local offset = dest_buffer:position_to_offset(tonumber(line) - 1, tonumber(col) - 1)
  dest_view:set_selections({ { anchor = offset, head = offset } })
  if kind == "loaded" then
    iota.hook.run("buffer-open", { view = dest_view, buffer = dest_buffer, path = target })
  end
  iota.status(status)
end

-- Stop the walk and close the results window. The parked consumer wakes from
-- the cancel, sees its session canceled, and exits without touching the
-- buffer.
local function quit(ctx)
  local session = session_for_buffer(ctx.buffer:id())
  if session then retire(session.client, session) end
  iota.window.close(ctx)
  iota.status("")
end

-- `<cr>`: the session's row handler when the fill installed one, else the
-- location jump.
local function select(ctx)
  local session = session_for_buffer(ctx.buffer:id())
  if session and session.on_select then
    session.on_select(ctx, session, current_line(ctx))
  else
    jump(ctx)
  end
end

iota.mode.define("search-results", {
  category = "ui",
  keybindings = {
    ["<cr>"]    = { run = select, desc = "Open the entry under the caret" },
    ["q"]       = { run = quit, desc = "Close the results window" },
  },
  hooks = {
    -- The buffer has become something else, a file most likely.
    exit = function(ev)
      local buf = ev.buffer
      local session = session_for_buffer(buf:id())
      if session then retire(session.client, session) end
      buf:clear_decorations(NAMESPACE)
      buf:set_name(nil)
      iota.settings.set("display.line_numbers", nil, { buffer = buf })
    end,
  },
})

-- Once results are saved to a file, the buffer is that file: it takes the
-- modes its name calls for and leaves `search-results`, along with that
-- mode's keys and session.
iota.hook.add("buffer-save", function(ev)
  if not (ev and ev.buffer and ev.path) then return end
  for _, name in ipairs(iota.mode.active(ev.buffer)) do
    if name == "search-results" then return iota.mode.__redetect(ev) end
  end
end, { id = "project.buffer-save" })

-- `project-search <pattern>`: stream matches across the workspace into the
-- results window. A prompted line is one pattern (docs/commands.org).
-- When the invocation line was typed with several tokens, they are re-joined
-- with single spaces (the command line tokenizes on whitespace, as it does for
-- `:replace`), so `:project-search foo bar` still searches the phrase. The
-- pattern is literal; extensions that need full specs call
-- `workspace:search_async` directly. Smart-case follows the incremental
-- search's config switch.
iota.command.define("project-search", function(ctx, pattern)
  if ctx.args and #ctx.args > 1 then
    pattern = table.concat(ctx.args, " ")
  end
  local case = false
  if iota.search.config.smart_case then
    case = not pattern:find("%u")
  end
  -- The acting workspace's root: the project the buffer is in.
  local handle, err = (ctx.workspace or iota.workspace.current()):search_async({
    pattern = pattern,
    case_insensitive = case,
  })
  if not handle then
    iota.message("project-search: " .. err.message)
    return
  end
  local session = begin_session(ctx, { name = "Search results" })
  session.handle = handle
  local generation = session.generation
  iota.status("searching: " .. pattern)

  local matches, lines, files, last_path = 0, 0, 0, nil
  while true do
    local entries, done, clipped = next_batch(handle)
    -- A newer search or a `q` superseded this session while we were parked,
    -- or the buffer became the user's: stop consuming.
    if not iota.project.__current(session, generation) then
      handle:cancel()
      return
    end
    if entries then
      local chunk = {}
      for _, e in ipairs(entries) do
        chunk[#chunk + 1] = e.path .. ":" .. e.line .. ":" .. e.col .. ": " .. e.text
        lines = lines + 1
        matches = matches + #e.ranges
        if e.path ~= last_path then
          files = files + 1
          last_path = e.path
        end
      end
      local buf = session.buffer
      -- sync() before the positional append: a user edit in the results
      -- buffer between batches must not strand the stream on E_STALE.
      buf:sync()
      local base = buf:len_bytes()
      local text = table.concat(chunk, "\n") .. "\n"
      buf:insert(base, text)
      style_locations(buf, base, text)
      if base == 0 then
        -- The first append lands *at* the cursor, whose right gravity would
        -- otherwise carry it (and the follow-caret viewport) to the end of
        -- every batch; pin it on the first result instead.
        session.view:set_selections({ { anchor = 0, head = 0 } })
      end
      iota.status("searching: " .. pattern .. "  " .. matches .. " matches")
    end
    if done then
      if matches == 0 then
        iota.status("no matches: " .. pattern)
      else
        iota.status(matches .. (matches == 1 and " match in " or " matches in ")
          .. files .. (files == 1 and " file" or " files")
          .. (clipped and "  (clipped)" or ""))
      end
      return
    end
  end
end, {
  desc = "Search the workspace for a pattern",
  params = {
    { "pattern", prompt = "Project search: ", validate = function(raw)
      if raw == "" then return nil, "pattern is required" end
      return raw
    end },
  },
})
