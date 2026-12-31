-- External change and crash recovery policy (docs/workspaces_sessions.org).
--
-- Rust watches the directories of open files and fires `file-changed` when a
-- buffer's file no longer matches what the buffer read or wrote. The first half
-- of this module is the default handler for it: a buffer without unsaved
-- changes reloads in place with its carets kept, one with unsaved changes keeps
-- its text and reports the change (the save prompt is the conflict UI), and a
-- removed file is only reported. Every report is addressed to the buffer, so
-- each client showing it sees it. A user who wants another policy removes the
-- `recovery.autoread` handler and adds their own.
--
-- The second half is the policy over the crash-recovery journal. Rust writes a
-- snapshot of each modified buffer under the state directory, and a process
-- that died leaves its snapshots behind. This half decides which buffers are
-- journaled, offers to bring foreign journals back (at `edit` and at session
-- restore), and defines the commands that list and delete them. Recovery is
-- offered, never forced: declining keeps the journal.

iota.hook.declare("file-changed", {
  desc = "A buffer's file no longer matches what the buffer read or wrote; kind is modified or removed",
  payload = { "buffer", "path", "kind" },
})
iota.hook.declare("journal-tick", {
  desc = "The crash-recovery journal's timer fired",
  payload = {},
})

iota.settings.define{
  name = "file.autoread",
  type = "boolean",
  default = true,
  doc = "Reload a buffer without unsaved changes when its file changes on disk",
}

-- A reload parks on its read, so two changes close together start two reads
-- that may finish in either order. Each change bumps the buffer's generation
-- and only the reload of the latest one applies; the others discard their
-- reads. Nothing is held between reloads, so a reload that a C-g sweep dropped
-- mid-read leaves nothing behind to block the next.
local generation = {}

local function changed_on_disk_kept(name)
  return name .. " changed on disk; unsaved changes kept (reload discards them)"
end

-- One reload, reported to every client showing `buf`.
local function reload_and_report(buf, guard)
  local name = iota.buffer.name(buf)
  local status, err = iota.buffer.reload(nil, buf, { guard = guard })
  if status then
    iota.status("reloaded " .. name .. " (changed on disk)", { buffer = buf })
  elseif err.code == "modified" then
    iota.message(changed_on_disk_kept(name), { buffer = buf })
  elseif err.code ~= "closed" and err.code ~= "superseded" then
    iota.message("reload " .. name .. ": " .. err.message, { buffer = buf })
  end
end

-- The hook runs outside any coroutine, and the reload parks, so it is spawned.
local function schedule_reload(buf)
  local id = buf:id()
  local mine = (generation[id] or 0) + 1
  generation[id] = mine
  iota.command.spawn(function()
    reload_and_report(buf, function() return generation[id] == mine end)
  end)
end

iota.hook.add("file-changed", function(ev)
  local buf = ev and ev.buffer
  if not buf or not iota.buffer.is_open(buf) then return end
  local name = iota.buffer.name(buf)
  if ev.kind == "removed" then
    iota.message(name .. " removed on disk (saving recreates it)", { buffer = buf })
  elseif buf:is_modified() then
    iota.message(changed_on_disk_kept(name), { buffer = buf })
  elseif not iota.settings.get("file.autoread", { buffer = buf }) then
    iota.message(name .. " changed on disk (reload to load it)", { buffer = buf })
  else
    schedule_reload(buf)
  end
end, { id = "recovery.autoread" })

-- ── Crash recovery ──────────────────────────────────────────────────────────

-- The engine (`iota.recovery.__*`, crates/iota-lua/journal.rs) installs its
-- bindings into this table, before or after this module loads.
iota.recovery = iota.recovery or {}

iota.settings.define{
  name = "recovery.journal",
  type = "boolean",
  default = true,
  doc = "Journal this buffer's unsaved changes so a crash does not lose them",
}

-- The journal's drain asks this of every modified buffer at each tick. The
-- setting turns journaling off, not the tick.
function iota.recovery.__journal_policy(buf)
  return iota.settings.get("recovery.journal", { buffer = buf }) ~= false
    and not iota.buffer.is_transient(buf)
end

-- Turning a buffer's journaling on or off takes effect without waiting for an
-- edit.
iota.hook.add("setting-changed", function(ev)
  if ev and ev.name == "recovery.journal" and iota.recovery.__arm then iota.recovery.__arm() end
end, { id = "recovery.setting-changed" })

local function resolve(path)
  if iota.io and iota.io.resolve then return iota.io.resolve(path) end
  return path
end

-- As the `iota.fs` shims do, every wrapper that parks refuses a context that
-- cannot park, before it stages anything.
local function must_park(name)
  if not coroutine.isyieldable() then
    error(name .. ": must run inside a command (it parks)", 3)
  end
end

local function unavailable()
  return nil, { code = "unavailable", message = "recovery unavailable" }
end

-- The foreign journals (those another process wrote, not ones this process
-- wrote or adopted), newest first [yields]: `{ file, kind = "file"|"scratch",
-- path | root, at, size, encoding, lossy, disk }`. `opts.path` limits the list
-- to one file's. Returns `nil, { code, message }` without a state directory
-- (`unavailable`) or when the listing failed or was swept (C-g).
function iota.recovery.journals(opts)
  must_park("iota.recovery.journals")
  if iota.recovery.__stage_list == nil then return unavailable() end
  local token, err = iota.recovery.__stage_list(opts and opts.path)
  if not token then return nil, err end
  local ok, why = coroutine.yield({ __effect = "io", token = token })
  if not ok then return nil, { code = "io_list", message = why } end
  local rows = iota.recovery.__take_list(token)
  if rows == nil then return nil, { code = "io_list", message = "listing was cancelled" } end
  return rows
end

-- Read a journal whole [yields]. Returns a handle for `matches` and `apply`,
-- or `nil, { code, message }`. A file's identity is read with it, as it is
-- now, so `apply` records what a later save should check the disk against.
function iota.recovery.read(row)
  must_park("iota.recovery.read")
  if iota.recovery.__stage_read == nil then return unavailable() end
  local token = iota.recovery.__stage_read(row.file, row.kind == "file" and row.path or nil)
  local ok, why = coroutine.yield({ __effect = "io", token = token })
  if not ok then return nil, { code = "io_read", message = why } end
  return token
end

-- Whether a read journal's text is the buffer's.
function iota.recovery.matches(buf, handle)
  return iota.recovery.__matches(buf, handle)
end

-- Replace the buffer's text with a read journal's as one undo node, modified,
-- and take the journal over as the buffer's own. Consumes the handle either
-- way. Every window's carets stay where they were, as a reload keeps them, or go
-- where the session had them when the file on disk was too short for that; the
-- replacement itself would carry them to the end of the new text. Returns
-- `true`, or `nil, { code, message }`.
function iota.recovery.apply(buf, handle)
  local views, carets = buf:views(), {}
  for i, view in ipairs(views) do carets[i] = iota.window.__wanted_cursors(view) end
  local ok, err = iota.recovery.__apply(buf, handle)
  if not ok then return nil, err end
  -- The replacement is an edit the acting command has not acknowledged.
  buf:sync()
  for i, view in ipairs(views) do iota.window.__apply_cursors(view, carets[i]) end
  return true
end

-- Drop a read journal that will not be applied.
function iota.recovery.release(handle)
  iota.io.__discard(handle)
end

-- Read a journal and apply it to `buf` [yields]. Refuses (`closed`,
-- `modified`) when the buffer was closed or edited while the read ran.
function iota.recovery.recover(buf, row)
  must_park("iota.recovery.recover")
  local version, name = buf:version(), iota.buffer.name(buf)
  local handle, err = iota.recovery.read(row)
  if not handle then return nil, err end
  if not iota.buffer.is_open(buf) then
    iota.recovery.release(handle)
    return nil, { code = "closed", message = name .. " was closed" }
  end
  if buf:version() ~= version then
    iota.recovery.release(handle)
    return nil, { code = "modified", message = name .. " changed while its journal was read" }
  end
  return iota.recovery.apply(buf, handle)
end

-- Delete a journal file [yields].
function iota.recovery.discard(row)
  must_park("iota.recovery.discard")
  return iota.fs.remove(row.file)
end

-- Journal files whose recovery the user declined, for this process: after `n`
-- the process does not ask again, and the journal is kept.
local declined = {}

-- Whether the client that was asked has left, so that there is no one to
-- answer or to tell.
local function departed(ctx)
  return ctx ~= nil and ctx.client ~= nil and iota.window.is_departed(ctx.client)
end

local function release_all(offers)
  for _, offer in ipairs(offers) do
    if offer.handle then iota.recovery.release(offer.handle) end
  end
end

local function stamp(at)
  return os.date("%Y-%m-%d %H:%M", at)
end

local function declined_message()
  iota.message("unsaved changes not recovered; recover-list shows them, recover-discard deletes them")
end

-- The edit-time offer [yields]: `buf` has just loaded its file, and a foreign
-- journal for it may hold work lost in a crash. A journal equal to the file is
-- deleted unasked; a different one is offered with its time. The listing, the
-- read and the prompt all come first, and the apply checks once more that the
-- buffer is still open and untouched, since a prompt can wait indefinitely.
-- Only the newest journal of a file is offered; older ones stay in
-- `recover-list`.
function iota.recovery.offer_file(ctx, buf)
  must_park("iota.recovery.offer_file")
  local path = buf:file_path()
  if path == nil or iota.recovery.__stage_list == nil then return end
  local version = buf:version()
  local function untouched()
    return iota.buffer.is_open(buf) and not buf:is_modified() and buf:version() == version
  end

  local rows = iota.recovery.journals({ path = path })
  if not rows then return end
  local row = rows[1]
  if row == nil or declined[row.file] then return end
  local handle = iota.recovery.read(row)
  if not handle then return end
  if not untouched() then return iota.recovery.release(handle) end
  if iota.recovery.matches(buf, handle) then
    iota.recovery.release(handle)
    iota.recovery.discard(row)
    return
  end

  local name = iota.buffer.name(buf)
  local answer = iota.prompt(string.format("Recover unsaved changes to %s from %s? (y/n) ", name, stamp(row.at)))
  if departed(ctx) then return iota.recovery.release(handle) end
  if not (answer and answer:match("^%s*[yY]")) then
    iota.recovery.release(handle)
    declined[row.file] = true
    return declined_message()
  end
  if not untouched() then
    iota.recovery.release(handle)
    if iota.buffer.is_open(buf) then
      iota.message("recovery: " .. name .. " changed while asked; its journal is kept (recover-list)")
    end
    return
  end
  local ok, err = iota.recovery.apply(buf, handle)
  if not ok then
    iota.message("recovery: " .. err.message)
    return
  end
  iota.status("recovered unsaved changes to " .. name)
end

-- The foreign journals `ws` should be asked about: the newest for each file
-- the session listed or that lies in the workspace, and the scratch journals
-- of its root.
local function workspace_rows(ws, listed, rows)
  local root = ws:root() and resolve(ws:root())
  local seen, wanted = {}, {}
  for _, row in ipairs(rows) do
    local mine = false
    if row.kind == "file" then
      -- Newest first, so the first row for a file is the one offered.
      if not seen[row.path] then
        seen[row.path] = true
        local owner = iota.workspace.for_path(row.path)
        mine = listed[row.path] or (owner ~= nil and owner:id() == ws:id())
      end
    else
      mine = row.root == root
    end
    if mine and not declined[row.file] then wanted[#wanted + 1] = row end
  end
  return wanted
end

-- Bring one offered journal back [yields for a file not open]. Returns the
-- buffer it was applied to, or `nil, reason`; a journal that could not be
-- applied is kept.
local function apply_offer(ctx, ws, offer)
  local row = offer.row
  if row.kind == "scratch" then
    local buf = iota.create_buffer("", { workspace = ws })
    local ok, err = iota.recovery.apply(buf, offer.handle)
    if not ok then
      buf:close()
      return nil, err.message
    end
    return buf
  end

  local buf = offer.buffer
  if buf == nil then
    -- Opened meanwhile by someone else: not the buffer that was checked.
    if iota.buffer.find(row.path) then
      iota.recovery.release(offer.handle)
      return nil, row.path .. " was opened while asked"
    end
    local status
    buf, status = iota.buffer.load(ctx, row.path)
    if not buf then
      iota.recovery.release(offer.handle)
      return nil, status.message
    end
    iota.hook.run("buffer-open", { buffer = buf, path = row.path })
  elseif not iota.buffer.is_open(buf) then
    iota.recovery.release(offer.handle)
    return nil, row.path .. " was closed while asked"
  elseif buf:is_modified() or buf:version() ~= offer.version then
    iota.recovery.release(offer.handle)
    return nil, row.path .. " changed while asked"
  end
  local ok, err = iota.recovery.apply(buf, offer.handle)
  if not ok then return nil, err.message end
  return buf
end

-- The restore-time offer [yields]: the foreign journals for the files a
-- session listed (`listed`, a set of resolved paths) or that lie in `ws`, and
-- for its root's scratch buffers, in one question. Journals equal to their open
-- buffer are deleted unasked; a modified open buffer is left alone. As at
-- `edit`, every read and the prompt come before any apply, and each apply
-- checks its own buffer again.
function iota.recovery.offer_workspace(ctx, ws, listed)
  must_park("iota.recovery.offer_workspace")
  if iota.recovery.__stage_list == nil then return end
  local rows = iota.recovery.journals()
  if not rows then return end

  local offers = {}
  for _, row in ipairs(workspace_rows(ws, listed or {}, rows)) do
    offers[#offers + 1] = { row = row, handle = iota.recovery.read(row) }
  end

  local asked, equal = {}, {}
  for _, offer in ipairs(offers) do
    local row = offer.row
    if offer.handle then
      local buf = row.kind == "file" and iota.buffer.find(row.path) or nil
      if buf and buf:is_modified() then
        iota.recovery.release(offer.handle)
      elseif buf and iota.recovery.matches(buf, offer.handle) then
        iota.recovery.release(offer.handle)
        equal[#equal + 1] = row
      else
        offer.buffer = buf
        offer.version = buf and buf:version()
        asked[#asked + 1] = offer
      end
    end
  end
  for _, row in ipairs(equal) do iota.recovery.discard(row) end
  if #asked == 0 or departed(ctx) then return release_all(asked) end

  local answer = iota.prompt(string.format("Recover unsaved changes in %d %s? (y/n) ", #asked,
    #asked == 1 and "buffer" or "buffers"))
  if departed(ctx) then return release_all(asked) end
  if not (answer and answer:match("^%s*[yY]")) then
    release_all(asked)
    for _, offer in ipairs(asked) do declined[offer.row.file] = true end
    return declined_message()
  end

  local recovered, kept = 0, {}
  for _, offer in ipairs(asked) do
    local buf, why = apply_offer(ctx, ws, offer)
    if buf then
      recovered = recovered + 1
    else
      kept[#kept + 1] = why
    end
  end
  if recovered > 0 then
    iota.status(string.format("recovered unsaved changes in %d %s", recovered,
      recovered == 1 and "buffer" or "buffers"))
  end
  for _, why in ipairs(kept) do
    iota.message("recovery: " .. why .. "; its journal is kept (recover-list)")
  end
end

-- Whether the policy lets `buf` be journaled. A policy that fails counts as
-- yes, as it does for the engine's tick.
local function allowed(buf)
  local policy = iota.recovery.__journal_policy
  if policy == nil then return true end
  local ok, verdict = pcall(policy, buf)
  return not ok or verdict
end

-- Write out the journals and wait for them [yields], for a bounded time. Returns
-- false where nothing can wait.
local function flush()
  if not (coroutine.isyieldable() and iota.recovery.__flush) then return false end
  local again, limit, left
  while true do
    again, limit, left = iota.recovery.__flush(limit)
    if not again then return true end
    coroutine.yield({ __effect = "journal_wait", ms = left })
  end
end

-- How many buffers with unsaved text the server's exit would keep in the
-- journal, and how many it would lose [yields, inside a command]. The
-- journals are written first, so kept means that a journal on disk holds the
-- buffer's text as it is; a write that fails, or has not landed in time, counts
-- as lost. Outside a command, where nothing can wait, the count is a
-- prediction. The engine's `__journalable` says what it can write (a state
-- directory, unsaved text, under the cap, a path a header can hold, no failure
-- the last time), the policy says what it may write, and `__writable` says
-- whether the directory takes a file at this moment. An emptied scratch and a
-- results buffer hold none of the user's work and are in neither count.
function iota.recovery.__at_exit()
  local written = flush()
  local journalable = iota.recovery.__journalable
  local kept, lost, writable = 0, 0, nil
  for _, buf in ipairs(iota.buffers()) do
    if buf:is_modified() and (buf:file_path() or buf:len_bytes() > 0)
        and not iota.buffer.is_transient(buf) then
      local keeps
      if written then
        keeps = iota.recovery.__kept(buf)
      else
        keeps = journalable and journalable(buf) and allowed(buf)
        if keeps and writable == nil then writable = iota.recovery.__writable() end
        keeps = keeps and writable
      end
      if keeps then
        kept = kept + 1
      else
        lost = lost + 1
      end
    end
  end
  return kept, lost
end

-- Quitting with unsaved changes is allowed when the journal keeps them:
-- the next start offers them back. The message tells the user the work was not
-- lost. `iota.quit` has already asked about anything that would be.
iota.hook.add("before-quit", function()
  local kept = iota.recovery.__at_exit()
  if kept > 0 then
    iota.message(string.format("%d unsaved %s kept for recovery", kept, kept == 1 and "buffer" or "buffers"))
  end
end, { id = "recovery.hot-exit" })

-- ── Commands ────────────────────────────────────────────────────────────────

local DISK = { same = "unchanged", changed = "changed", missing = "removed" }

local function row_line(index, row)
  local what = row.kind == "file" and row.path or ("[scratch]" .. (row.root and ("  " .. row.root) or ""))
  return string.format("%3d  %s  %7d B  %-9s  %s", index, stamp(row.at), row.size,
    row.disk and DISK[row.disk] or "", what)
end

-- The open workspace rooted at `root`, else `fallback`.
local function workspace_rooted_at(root, fallback)
  if root then
    for _, ws in ipairs(iota.workspace.list()) do
      if ws:root() and resolve(ws:root()) == root then return ws end
    end
  end
  return fallback
end

-- `<cr>` on a `recover-list` row [yields]: the journal's text goes into a
-- buffer shown in the window the list came from. A file opens (or switches) as
-- `edit` would; a scratch journal gets a scratch buffer of the workspace it
-- was written in when that is open, else of the acting one. A buffer with
-- unsaved changes is refused rather than overwritten.
local function recover_row(ctx, session, row)
  if session.origin_view then iota.window.focus_view(ctx, session.origin_view:id()) end
  if row.kind == "scratch" then
    local buf = iota.create_buffer("", { workspace = workspace_rooted_at(row.root, ctx.workspace) })
    local ok, err = iota.recovery.recover(buf, row)
    if not ok then
      buf:close()
      iota.message("recover-list: " .. err.message)
      return
    end
    iota.buffer.show(ctx, buf)
    iota.status("recovered unsaved changes in a scratch buffer")
    return
  end

  local open = iota.buffer.find(row.path)
  if open and open:is_modified() then
    iota.message("recover-list: " .. row.path .. " has unsaved changes; save or reload it first")
    return
  end
  local view, status, kind = iota.buffer.open(ctx, row.path)
  if not view then
    iota.message("recover-list: " .. status.message)
    return
  end
  local buf = view:buffer()
  buf:sync()
  if kind == "loaded" then
    iota.hook.run("buffer-open", { view = view, buffer = buf, path = row.path })
  end
  local ok, err = iota.recovery.recover(buf, row)
  if not ok then
    iota.message("recover-list: " .. err.message)
    return
  end
  iota.status("recovered unsaved changes to " .. row.path)
end

iota.command.define("recover-list", function(ctx)
  local rows, err = iota.recovery.journals()
  if not rows then
    iota.message("recover-list: " .. err.message)
    return
  end
  if #rows == 0 then
    iota.status("no journals to recover")
    return
  end
  local lines = {}
  for i, row in ipairs(rows) do lines[i] = row_line(i, row) end
  iota.project.results_fill(ctx, lines, { name = "Recovery journals", on_select = function(sctx, s, line)
    local row = rows[tonumber(line:match("^%s*(%d+)")) or 0]
    if not row then iota.message("no journal on this line"); return end
    recover_row(sctx, s, row)
  end })
  iota.status(#lines .. (#lines == 1 and " journal" or " journals"))
end, { desc = "List the journals of unsaved changes left by earlier sessions; <cr> recovers one" })

iota.command.define("recover-discard", function(ctx, path)
  path = path or ctx.buffer:file_path()
  if path == nil then
    iota.message("recover-discard: this buffer has no file; name one")
    return
  end
  local rows, err = iota.recovery.journals({ path = path })
  if not rows then
    iota.message("recover-discard: " .. err.message)
    return
  end
  local removed = 0
  for _, row in ipairs(rows) do
    local ok, why = iota.recovery.discard(row)
    if ok then
      removed = removed + 1
    else
      iota.message("recover-discard: " .. row.file .. ": " .. why.message)
    end
  end
  iota.status(string.format("discarded %d %s for %s", removed, removed == 1 and "journal" or "journals", path))
end, {
  desc = "Delete the journals of unsaved changes to a file",
  params = { { "path", type = "path", optional = true } },
})
