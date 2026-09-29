-- External change and recovery policy (docs/workspaces_sessions.org WS-17, §5).
--
-- Rust watches the directories of open files and fires `file-changed` when a
-- buffer's file no longer matches what the buffer read or wrote. This module
-- is the default answer to it: a buffer without unsaved changes reloads in
-- place with its carets kept, one with unsaved changes keeps its text and
-- says so (the save prompt is the conflict UI), a removed file is a message.
-- Every report is addressed to the buffer (WS-18), so each client showing it
-- sees it. A user who wants another policy removes the `recovery.autoread`
-- handler and adds their own.

iota.settings.define{
  name = "file.autoread",
  type = "boolean",
  default = true,
  doc = "Reload a buffer without unsaved changes when its file changes on disk",
}

-- A reload parks on its read, so two changes close together start two reads
-- that may finish in either order. Each change bumps the buffer's generation
-- and only the reload of the latest one applies; the others discard their
-- reads. Nothing is held between reloads, so one a C-g sweep dropped mid-read
-- leaves nothing behind to block the next.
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
