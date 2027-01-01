-- iota standard library (core): sessions (docs/workspaces_sessions.org).
--
-- A workspace's session is one Lua-literal file in the state directory, keyed
-- by its root. It holds the window layout with each window's cursors, the
-- pathed buffers, save-place positions for files closed earlier, and the input
-- history rings. Saving serializes synchronously, then parks on the write;
-- restoring gathers asynchronously (the read, one load per file) and applies
-- synchronously, so a C-g mid-gather leaves nothing half-built (DESIGN §4.2).
-- While a buffer is open `window.lua` holds its cursors as marks; this module
-- keeps the by-path offsets that outlive it.

iota.session = iota.session or {}

iota.hook.declare("client-detach", {
  desc = "A client disconnected from the server",
  payload = { "client" },
})

iota.settings.define{
  name = "session.restore",
  type = "string",
  default = "auto",
  doc = "Restore a workspace's saved session when it opens: auto, prompt (ask first) or never",
  scope = "workspace",
}

iota.settings.define{
  name = "session.autosave",
  type = "boolean",
  default = true,
  doc = "Save a workspace's session automatically; session-save works either way",
  scope = "workspace",
}

local VERSION = 1
local POSITION_CAP = 500

-- Workspace id -> whether anything its session records has changed since the
-- last save. The journal tick saves only these, and a session-end save does not
-- consult it once the file has been written, since a caret move never sets it.
local dirty = {}
-- Session file -> whether the last write to it failed. The timer stops saving
-- that file meanwhile rather than report the same failure every few seconds; the
-- save at a session's end is still tried.
local write_failed = {}
-- session file -> the body last written to it: the serialized session without
-- its `saved` stamp, which changes on every save and so cannot show whether
-- the state changed.
local last_body = {}
-- session file -> true for one this process could not read. Its first write
-- there renames the file aside instead of replacing it, since it may be a
-- newer iota's, or worth repairing by hand.
local refused = {}
-- session file -> what an automatic save may do with it: OURS for one this
-- process restored, wrote, found missing or was told not to restore, KEPT for
-- one it left unrestored because files were open. nil means nobody has looked.
local OURS, KEPT = "ours", "kept"
local standing = {}
-- workspace id -> true once a restore of it has run to its end.
local entered = {}
-- `{ path, cursors, at }` records for files no longer open, most recent first.
local positions = {}

local function resolve(path)
  if iota.io and iota.io.resolve then return iota.io.resolve(path) end
  return path
end

local function state_dir()
  return iota.paths and iota.paths.state
end

-- Something the session of `ws` records changed. The journal's tick is what
-- saves it. Edits are not the only changes that need that timer, so this arms
-- it. History and some positions belong to no workspace; they count for the one
-- the user is in, since marking every workspace would rewrite every file.
local function mark_dirty(ws)
  ws = ws or iota.window.__acting_workspace() or iota.workspace.current()
  dirty[ws:id()] = true
  local recovery = iota.recovery
  if recovery and recovery.__arm then recovery.__arm() end
end

function iota.session.__touch(ws)
  mark_dirty(ws)
end

-- Whether `ws`'s session (default: the default workspace's) may have changed
-- since it was last serialized.
function iota.session.is_dirty(ws)
  return dirty[(ws or iota.workspace.current()):id()] == true
end

local function autosaves(ws)
  return iota.settings.get("session.autosave", { workspace = ws }) ~= false
end

-- ── Positions ───────────────────────────────────────────────────────────────

iota.session.positions = {}

-- Cursor rows reduced to what a session file may hold, as a fresh copy; nil
-- when none is usable.
local function clean_rows(rows)
  if type(rows) ~= "table" then return nil end
  local out = {}
  for _, row in ipairs(rows) do
    if type(row) == "table" and math.type(row.anchor) == "integer"
        and math.type(row.head) == "integer" then
      out[#out + 1] = {
        anchor = row.anchor,
        head = row.head,
        kind = type(row.kind) == "string" and row.kind or nil,
        primary = row.primary == true or nil,
      }
    end
  end
  return #out > 0 and out or nil
end

-- Remember `rows` as the cursors of the file at `path`, newest first.
function iota.session.positions.record_cursors(path, rows)
  rows = clean_rows(rows)
  if not rows then return end
  path = resolve(path)
  for i, entry in ipairs(positions) do
    if entry.path == path then
      table.remove(positions, i)
      break
    end
  end
  table.insert(positions, 1, { path = path, cursors = rows, at = os.time() })
  while #positions > POSITION_CAP do positions[#positions] = nil end
  mark_dirty(iota.workspace.for_path(path))
end

-- Remember where `view`'s cursors are, under its buffer's path.
function iota.session.positions.record(view)
  local path = view:buffer():file_path()
  if path then iota.session.positions.record_cursors(path, iota.window.__cursor_rows(view)) end
end

-- The cursor rows last recorded for `path` and when, or nil. The record is
-- kept, since a later window on the file may need it too.
function iota.session.positions.lookup(path)
  path = resolve(path)
  for _, entry in ipairs(positions) do
    if entry.path == path then return clean_rows(entry.cursors), entry.at end
  end
  return nil
end

-- ── The file ────────────────────────────────────────────────────────────────

-- The session file for `ws`: `<state>/sessions/<name>-<key>.lua`, where `name`
-- is the root's last component (for humans listing the directory) and `key`
-- hashes the root. nil without a state directory or a root.
--
-- Both come from the root's canonical form, so spellings of one root that
-- differ by a symlink share a file; a root that does not exist falls back to
-- its lexical form. The file's own `root` field keeps the lexical one.
function iota.session.file(ws)
  local state = state_dir()
  local root = ws and ws:root()
  if not state or not root then return nil end
  root = resolve(root)
  local canonical = (iota.io and iota.io.canonical and iota.io.canonical(root)) or root
  local sep = package.config:sub(1, 1)
  local name = canonical:match("([^/\\]+)[/\\]*$") or "root"
  name = name:gsub("[^%w%._%-]", "_")
  local dir = state:gsub("[/\\]+$", "")
  return dir .. sep .. "sessions" .. sep .. name .. "-" .. iota.paths.key(canonical) .. ".lua"
end

local function unavailable(message)
  return nil, { code = "unavailable", message = message }
end

-- Visit every leaf of `layout` in tree order.
local function each_leaf(node, visit)
  if node.dir == nil then
    visit(node)
  else
    for _, child in ipairs(node.children) do each_leaf(child, visit) end
  end
end

local function acting_workspace(ctx)
  return ctx and ctx.workspace or iota.workspace.current()
end

-- The table a save writes.
local function build(ctx, ws)
  local layout = iota.window.__session_layout(ws, ctx and ctx.client)

  -- The cursors of buffers a window shows come from the window (the focused
  -- one when several show the file); the layout's paths are written resolved.
  local shown = {}
  if layout then
    each_leaf(layout, function(leaf)
      if not leaf.path then return end
      leaf.path = resolve(leaf.path)
      leaf.cursors = leaf.cursors or iota.session.positions.lookup(leaf.path)
      if leaf.cursors and (shown[leaf.path] == nil or leaf.focused) then
        shown[leaf.path] = leaf.cursors
      end
    end)
  end

  local buffers, listed = {}, {}
  for _, buf in ipairs(ws:buffers()) do
    local path = buf:file_path()
    if path then
      path = resolve(path)
      listed[path] = true
      buffers[#buffers + 1] = {
        path = path,
        cursors = shown[path] or iota.window.__held_cursors(buf)
          or iota.session.positions.lookup(path),
      }
    end
  end

  -- An open buffer's cursors are in `buffers`; `positions` is for the rest.
  local closed = {}
  for _, entry in ipairs(positions) do
    if not listed[entry.path] then closed[#closed + 1] = entry end
  end

  return {
    version = VERSION,
    root = resolve(ws:root()),
    layout = layout,
    buffers = buffers,
    positions = closed,
    history = {
      command = iota.history.entries("command"),
      search = iota.history.entries("search"),
    },
  }
end

-- Serialize `ctx`'s workspace's session, synchronously. Returns `file, text,
-- body`, with `body` the same text before the `saved` stamp, or `nil, { code,
-- message }`. From here on, what the session records counts as clean, and a
-- change made while the write parks marks it dirty again.
local function prepare(ctx)
  local ws = acting_workspace(ctx)
  local file = iota.session.file(ws)
  if not file then
    return unavailable(state_dir() and "workspace has no root" or "no state directory")
  end
  local ok, text, body = pcall(function()
    local data = build(ctx, ws)
    local body = iota.serialize(data)
    data.saved = os.time()
    return iota.serialize(data), body
  end)
  if not ok then return nil, { code = "serialize", message = tostring(text) } end
  dirty[ws:id()] = nil
  return file, text, body
end

-- Write a prepared session of `ws` [yields].
local function write(ws, file, text, body)
  local called, ok, err = pcall(iota.fs.write, file, text, { backup = refused[file] })
  if not called then ok, err = nil, { code = "unavailable", message = tostring(ok) } end
  if not ok then
    mark_dirty(ws)
    return nil, err
  end
  last_body[file] = body
  refused[file] = nil
  standing[file] = OURS
  write_failed[file] = nil
  return true
end

-- Whether an automatic save of `ws` may write `file` [yields]. A session that
-- this process has not restored is not its to replace: what is open now is not
-- where the user left the project. A file nobody has looked at is looked for,
-- and one that cannot be read is renamed aside, as after a restore.
local function may_replace(ws, file)
  if standing[file] == nil then
    if iota.settings.get("session.restore", { workspace = ws }) == "never" then return true end
    local text, err = iota.fs.read(file)
    if text then return standing[file] == OURS end
    if standing[file] == nil then
      standing[file] = OURS
      refused[file] = err.code ~= "not_found" or nil
    end
  end
  return standing[file] == OURS
end

-- Write `ctx`'s workspace's session [yields]: the layout of `ctx`'s client if it
-- is on the workspace's windows, else the workspace's latest. It writes whatever
-- `session.autosave` says. Returns `true`, or `nil, { code, message }`
-- (`unavailable` without a state directory or root; `write_in_flight` when a
-- write to the file is still landing).
function iota.session.save(ctx)
  local file, text, body = prepare(ctx)
  if not file then return nil, text end
  return write(acting_workspace(ctx), file, text, body)
end

-- The save made when `ctx`'s workspace closes [yields]. Returns what `save`
-- does, and `true` for a session that is not saved automatically.
function iota.session.__save_closing(ctx)
  local ws = ctx.workspace
  local file = iota.session.file(ws)
  if file and not (autosaves(ws) and may_replace(ws, file)) then return true end
  return iota.session.save(ctx)
end

-- Report an automatic save that failed. No client asked for it, and the one
-- that is quitting will not see it, so it goes to the log and to everyone.
local function report_unsaved(why)
  local text = "session: not saved: " .. why
  if iota.log then iota.log("warn", text) end
  iota.__announce(text)
end

-- `ws`'s session made ready for an automatic save, as `{ ws, file, text, body }`,
-- or nil after reporting a failure.
local function stage(ws, client)
  local file, text, body = prepare({ client = client, workspace = ws })
  if not file then
    if text.code ~= "unavailable" then report_unsaved(text.message) end
    return nil
  end
  return { ws = ws, file = file, text = text, body = body }
end

-- The saves made when `client`'s session ends (from a hook), one per workspace.
-- Nothing saves after them, so each is prepared even when only a caret moved,
-- which `dirty` does not see. A write is skipped when the state is what the file
-- last received. Before this process has written the file, an untouched session
-- is skipped instead, so that one that was never restored or edited does not
-- replace the saved one.
local function stage_final(client)
  local staged = {}
  for _, ws in ipairs(iota.workspace.list()) do
    if autosaves(ws) then
      local touched = iota.session.is_dirty(ws)
      local save = stage(ws, client)
      local last = save and last_body[save.file]
      if save and last ~= save.body and (last ~= nil or touched) then staged[#staged + 1] = save end
    end
  end
  return staged
end

-- Write a staged session [yields], reporting a failure. A caller that will
-- try again anyway (`retried`) gets no message about a write still landing.
local function publish(save, retried)
  local id = save.ws:id()
  if not may_replace(save.ws, save.file) then
    -- Still unsaved. The timer is not armed: it would only find the same.
    dirty[id] = true
    return
  end
  local ok, err = write(save.ws, save.file, save.text, save.body)
  if ok then return end
  if err.code == "write_in_flight" then
    if retried then return end
  else
    write_failed[save.file] = true
  end
  report_unsaved(err.message)
end

-- The save of `ws` the journal's tick makes [yields]. `write` marks the session
-- dirty again when the file is still being written, and that arms the next tick.
local function tick_save(ws)
  local save = stage(ws)
  if save then publish(save, true) end
end

-- ── Restore ─────────────────────────────────────────────────────────────────

-- The session table in `text`, or `nil, reason` for one this iota should not
-- touch: unreadable, malformed, or from a newer version.
local function decode(text)
  local data, err = iota.deserialize(text)
  if data == nil then return nil, "unreadable session (" .. tostring(err) .. ")" end
  if type(data) ~= "table" or math.type(data.version) ~= "integer" or data.version < 1 then
    return nil, "malformed session"
  end
  if data.version > VERSION then
    return nil, "session was written by a newer iota (version " .. data.version .. ")"
  end
  return data
end

-- Buffers a restore has loaded and not yet applied, by id. A C-g mid-gather
-- drops the restore with them still open. Nothing shows them and they hold no
-- work, so they must not count as files the user opened. A later restore picks
-- them up again.
local restoring = {}

local function has_pathed_buffer(ws)
  for _, buf in ipairs(ws:buffers()) do
    if buf:file_path() and not restoring[buf:id()] then
      return true
    end
  end
  return false
end

-- Loading a file that does not exist stages an empty buffer bound to it (a
-- first save would create the file). The status is the only signal: a file
-- that exists always gives `opened <path>`, whatever the path contains.
local function is_new_file(status)
  return status:sub(1, 7) ~= "opened "
end

-- A copy of a layout read from a file that keeps only what `iota.window.restore`
-- can build: well-formed nodes and, once `loaded` is given, leaves whose file
-- loaded or that name none. A split left with no child is dropped too; one
-- left with a single child is collapsed by `restore`. nil when nothing stays.
local function trim_layout(node, loaded)
  if type(node) ~= "table" then return nil end
  if node.dir == nil then
    if node.path ~= nil and (type(node.path) ~= "string" or (loaded and not loaded[node.path])) then
      return nil
    end
    return { path = node.path, focused = node.focused == true or nil, cursors = clean_rows(node.cursors) }
  end
  if (node.dir ~= "h" and node.dir ~= "v") or type(node.children) ~= "table" then return nil end
  local children, weights = {}, {}
  for i, child in ipairs(node.children) do
    local kept = trim_layout(child, loaded)
    if kept then
      children[#children + 1] = kept
      local weight = type(node.weights) == "table" and node.weights[i]
      weights[#weights + 1] = (type(weight) == "number" and weight > 0) and weight or 1
    end
  end
  if #children == 0 then return nil end
  return { dir = node.dir, children = children, weights = weights }
end

-- Merge a file's `positions` behind the ones this process already holds,
-- which are newer.
local function merge_positions(list)
  if type(list) ~= "table" then return end
  local known = {}
  for _, entry in ipairs(positions) do known[entry.path] = true end
  for _, entry in ipairs(list) do
    if #positions >= POSITION_CAP then break end
    local rows = type(entry) == "table" and type(entry.path) == "string" and clean_rows(entry.cursors)
    if rows and not known[entry.path] then
      known[entry.path] = true
      positions[#positions + 1] = {
        path = entry.path,
        cursors = rows,
        at = math.type(entry.at) == "integer" and entry.at or 0,
      }
    end
  end
end

-- Put a file's ring behind whatever this process has already pushed.
local function refill_ring(name, saved)
  local merged = {}
  if type(saved) == "table" then
    for _, text in ipairs(saved) do merged[#merged + 1] = text end
  end
  for _, text in ipairs(iota.history.entries(name)) do merged[#merged + 1] = text end
  iota.history.replace(name, merged)
end

-- Load and apply the saved session of `ctx.workspace` [yields]. It restores
-- nothing when there is no state directory or saved session, when the setting is
-- "never" (or "prompt" and declined), or when the workspace already has a file
-- open, which is how a second client of a running server arrives. A session this
-- iota cannot read is reported and left in place, and the next save renames it
-- rather than write over it. Everything that yields (the read, the prompt, one
-- load per file) comes before anything is applied, so a C-g leaves the layout
-- and the file untouched. What the gather saw is checked again just before the
-- apply, since other commands ran while it was parked.
--
-- Returns `{ restored, opened, missing, listed }`, or nil when the client left
-- meanwhile. `opened` and `missing` count files, and `listed` is the set of
-- paths the session names: journals for them are offered even when a file lies
-- outside the workspace root.
local function load_session(ctx)
  local ws = ctx.workspace
  local outcome = { restored = false, opened = 0, missing = 0, listed = {} }
  local function finish()
    entered[ws:id()] = true
    return outcome
  end

  local session_file = iota.session.file(ws)
  local mode = iota.settings.get("session.restore", { workspace = ws })
  if not session_file or mode == "never" then return finish() end

  -- Files were open first, so the saved session stays as it is, and automatic
  -- saves leave it alone unless it is this process's own by now.
  local function keep(why)
    standing[session_file] = standing[session_file] or KEPT
    iota.message("session: not restored: " .. why
      .. (standing[session_file] == KEPT and "; the saved one is kept until session-save" or ""))
    return finish()
  end
  if has_pathed_buffer(ws) and standing[session_file] then return finish() end

  local function refuse(why)
    refused[session_file] = true
    standing[session_file] = OURS
    iota.message("session: " .. why .. "; left " .. session_file
      .. " in place (the next save keeps it beside the new one, as .bak)")
    return finish()
  end
  local text, err = iota.fs.read(session_file)
  if not text and err.code == "not_found" then
    standing[session_file] = OURS
    return finish()
  end
  if has_pathed_buffer(ws) then return keep("files are already open") end
  if not text then return refuse("cannot read it: " .. err.message) end
  local data, why = decode(text)
  if not data then return refuse(why) end
  if type(data.buffers) == "table" then
    for _, entry in ipairs(data.buffers) do
      if type(entry) == "table" and type(entry.path) == "string" then
        outcome.listed[resolve(entry.path)] = true
      end
    end
  end

  if mode == "prompt" then
    local answer = iota.prompt("Restore session? (y/n) ")
    if answer == nil then return keep("no answer") end
    if not answer:match("^%s*[yY]") then
      standing[session_file] = OURS
      return finish()
    end
    -- The answer can take any amount of time, and a client may have opened
    -- files meanwhile.
    if has_pathed_buffer(ws) then return keep("files were opened meanwhile") end
  end

  -- Gather: every file the session names, buffers first, then any the layout
  -- shows that the list does not include.
  local layout = trim_layout(data.layout)
  local wanted, seen = {}, {}
  local function want(path)
    if type(path) == "string" and not seen[path] then
      seen[path] = true
      wanted[#wanted + 1] = path
    end
  end
  if type(data.buffers) == "table" then
    for _, entry in ipairs(data.buffers) do
      if type(entry) == "table" then want(entry.path) end
    end
  end
  if layout then each_leaf(layout, function(leaf) want(leaf.path) end) end

  -- A buffer that is already open is reused: an earlier restore, canceled
  -- part-way, left it, or another client's restore is loading it.
  local loaded, opened, created, missing = {}, {}, {}, 0
  for _, path in ipairs(wanted) do
    local buf = iota.buffer.find(path)
    if not buf then
      local status
      buf, status = iota.buffer.load(ctx, path)
      if buf and is_new_file(status) then
        buf:close()
        buf = nil
      elseif buf then
        created[#created + 1] = buf
        restoring[buf:id()] = true
      end
    end
    if buf then
      loaded[path] = buf
      opened[#opened + 1] = path
    else
      missing = missing + 1
    end
  end

  -- Close what this restore loaded. A buffer another restore found and applied
  -- has left `restoring` and is no longer this one's to close.
  local function discard()
    for _, buf in ipairs(created) do
      if restoring[buf:id()] then
        restoring[buf:id()] = nil
        buf:close()
      end
    end
  end
  -- A client that left during the gather has no windows to restore into, and
  -- nothing shows the buffers it loaded.
  if iota.window.is_departed(ctx.client) then
    discard()
    return nil
  end

  -- Positions and history outlive the buffers they came from. A session with
  -- nothing left to open must still take them over, or the next save drops
  -- them for good.
  local function adopt_memory()
    merge_positions(data.positions)
    if type(data.history) == "table" then
      refill_ring("command", data.history.command)
      refill_ring("search", data.history.search)
    end
  end
  outcome.missing = missing
  if #opened == 0 then
    adopt_memory()
    standing[session_file] = OURS
    return finish()
  end
  if has_pathed_buffer(ws) then
    discard()
    return keep("files were opened meanwhile")
  end

  -- Apply, without yielding from here.
  standing[session_file] = OURS
  layout = trim_layout(layout, loaded) or { path = opened[1], focused = true }
  adopt_memory()
  -- Every buffer's cursors go into the store first: a window whose leaf has
  -- none (the fallback leaf, or a buffer no window shows) starts from them.
  if type(data.buffers) == "table" then
    for _, entry in ipairs(data.buffers) do
      if type(entry) == "table" and loaded[entry.path] then
        iota.session.positions.record_cursors(entry.path, entry.cursors)
      end
    end
  end
  -- A file that was open already may be in another workspace, from before this
  -- one existed. The session of the one it is in now would not list it.
  for _, buf in pairs(loaded) do
    iota.workspace.place(buf, buf:file_path(), iota.workspace.of(buf))
  end
  iota.window.__restore_session(ctx, layout)
  for _, buf in pairs(loaded) do restoring[buf:id()] = nil end

  -- What `edit` does for a file it loads, once per buffer, for a window that
  -- shows it if there is one.
  local view_of = {}
  for _, view in ipairs(iota.window.views(ctx)) do
    local path = view:buffer():file_path()
    if path and not view_of[path] then view_of[path] = view end
  end
  for _, path in ipairs(opened) do
    iota.hook.run("buffer-open", { view = view_of[path], buffer = loaded[path], path = path })
  end

  outcome.restored, outcome.opened = true, #opened
  return finish()
end

-- Restore the acting workspace's saved session, then open `file` if one is given
-- [yields]: the body of `session-restore`. Whatever was restored, a crash's
-- unsaved changes are offered back before `file` opens, so that the two cannot
-- race. A client that leaves meanwhile ends it.
function iota.session.restore(ctx, file)
  local ws = acting_workspace(ctx)
  local acting = setmetatable({ workspace = ws }, { __index = ctx })
  local outcome = load_session(acting)
  if not outcome then return end
  if outcome.restored or outcome.missing > 0 then
    iota.status(string.format("restored %d buffers (%d missing)", outcome.opened, outcome.missing))
  end
  if iota.recovery and iota.recovery.offer_workspace then
    iota.recovery.offer_workspace(ctx, ws, outcome.listed)
  end
  -- The offer parks on a prompt; the client may have left meanwhile.
  if file and not iota.window.is_departed(ctx.client) then
    iota.command.run(ctx, "edit", { file })
  end
end

-- Whether no restore of `ws` has run to its end yet.
function iota.session.__is_new(ws)
  return not entered[ws:id()]
end

-- `load_session`, for the workspace switch.
iota.session.__load = load_session

-- ── Hooks and commands ──────────────────────────────────────────────────────

iota.hook.add("buffer-open", function(ev)
  mark_dirty(ev and ev.buffer and iota.workspace.of(ev.buffer))
end, { id = "session.buffer-open" })

-- The snapshot is what the server read from a view just before closing it. It
-- covers closes where Lua never sees a window go (a client detaching).
iota.hook.add("view-closed", function(ev)
  local snapshot = ev and ev.snapshot
  if snapshot and snapshot.path then
    iota.session.positions.record_cursors(snapshot.path, snapshot.cursors)
  end
end, { id = "session.view-closed" })

-- The departing client's views are still alive here, so its layout is read
-- before its tree goes. The writes are spawned rather than awaited: a handler
-- that parks holds every later `client-detach` handler behind it, past the
-- teardown.
iota.hook.add("client-detach", function(ev)
  local client = ev and ev.client
  if client == nil then return end
  local staged = stage_final(client)
  -- A daemon goes on saving with nobody attached, and keeps the windows of the
  -- client that left last.
  if iota.window.layout_client(client) == client then iota.window.__remember_layout(client) end
  iota.window.__forget_client(client)
  for _, save in ipairs(staged) do
    iota.command.spawn(function() publish(save) end)
  end
end, { id = "session.client-detach" })

iota.hook.add("before-quit", function(ev)
  for _, save in ipairs(stage_final(ev and ev.client)) do publish(save) end
end, { id = "session.before-quit" })

-- The tick fires outside any coroutine and the writes park, so they are spawned.
iota.hook.add("journal-tick", function()
  for _, ws in ipairs(iota.workspace.list()) do
    if iota.session.is_dirty(ws) and autosaves(ws) then
      local file = iota.session.file(ws)
      if file and not write_failed[file] then
        iota.command.spawn(function() tick_save(ws) end)
      end
    end
  end
end, { id = "session.journal-tick" })

iota.command.define("session-save", function(ctx)
  local ok, err = iota.session.save(ctx)
  if not ok then
    iota.message("session-save: " .. err.message)
    return
  end
  iota.status("saved " .. iota.session.file(acting_workspace(ctx)))
end, { desc = "Write this workspace's session file now" })

iota.command.define("session-restore", function(ctx, file)
  iota.session.restore(ctx, file)
end, {
  desc = "Restore this workspace's saved session, then open a file",
  params = { { "file", type = "path", optional = true } },
})
