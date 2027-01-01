-- iota standard library (core): workspace policy
-- (docs/workspaces_sessions.org).
--
-- The engine keeps the membership index and hands out handles, and the policy
-- (everything a user would call a decision) is here. A workspace is a project
-- root. A file joins the workspace whose root is the longest prefix of its
-- path, else the acting one as a loose file. A root is the nearest
-- ancestor containing a VCS marker, detected at startup and on
-- `workspace-open`, never on a file open. Nothing from a project
-- directory is executed.

iota.workspace = iota.workspace or {}

iota.settings.define{
  name = "workspace.markers",
  default = { ".git", ".hg", ".jj", ".svn" },
  doc = "Directory entries that mark a project root, walked up from a path",
  scope = "global",
}

local function resolve(path)
  if iota.io and iota.io.resolve then return iota.io.resolve(path) end
  return path
end

-- Whether `path` lies under `root` (or is it), by path components, since a
-- string prefix alone would put `/home/x/proj2` under `/home/x/proj`.
local function under(path, root)
  if path == root then return true end
  local sep = package.config:sub(1, 1)
  local prefix = root
  if prefix:sub(-1) ~= sep then prefix = prefix .. sep end
  return path:sub(1, #prefix) == prefix
end

-- The nearest ancestor of `path` (itself included) holding one of the
-- `workspace.markers`, or nil.
function iota.workspace.detect(path)
  assert(type(path) == "string", "iota.workspace.detect: path must be a string")
  local markers = iota.settings.get("workspace.markers") or {}
  return iota.workspace.__detect(resolve(path), markers)
end

-- The workspace rooted at `root`'s detected project root (else at `root`
-- itself), created if none is. Returns the handle and whether it is new.
function iota.workspace.open(root)
  assert(type(root) == "string", "iota.workspace.open: root must be a string")
  local resolved = resolve(root)
  local target = iota.workspace.detect(resolved) or resolved
  for _, ws in ipairs(iota.workspace.list()) do
    if ws:root() == target then return ws, false end
  end
  return iota.workspace.create(target), true
end

-- The workspace whose root is the longest prefix of `path`, or nil.
function iota.workspace.for_path(path)
  local best, best_len = nil, -1
  local resolved = resolve(path)
  for _, ws in ipairs(iota.workspace.list()) do
    local root = ws:root()
    if root and #root > best_len and under(resolved, root) then
      best, best_len = ws, #root
    end
  end
  return best
end

-- Place `buffer`: in the workspace owning `path` when one does, else
-- in `fallback` (the acting workspace), else the default. Returns the
-- workspace it is now in.
function iota.workspace.place(buffer, path, fallback)
  local ws = (path and iota.workspace.for_path(path)) or fallback or iota.workspace.current()
  local home = iota.workspace.of(buffer)
  if not home or home ~= ws then ws:adopt(buffer) end
  return ws
end

-- Re-root the default workspace at the project root above the directory
-- the server started in. The binary runs this once the config has
-- loaded, so a `workspace.markers` set there takes effect.
function iota.workspace.__startup()
  local ws = iota.workspace.current()
  local root = ws:root()
  if not root then return nil end
  local detected = iota.workspace.detect(root)
  if detected and detected ~= root then ws:set_root(detected) end
  return ws:root()
end

-- ── Commands ────────────────────────────────────────────────────────────────

-- The buffer to show in `ws` when it has no windows to bring back: its most
-- recently created member, else a fresh scratch placed there.
local function landing_buffer(ws)
  local members = ws:buffers()
  for i = #members, 1, -1 do
    if not iota.buffer.is_transient(members[i]) then return members[i] end
  end
  return iota.create_buffer("", { workspace = ws })
end

local function describe(ws)
  return string.format("%s: %s (%d buffer%s)", ws:name(), ws:root() or "no root",
    #ws:buffers(), #ws:buffers() == 1 and "" or "s")
end

-- Resolve `what` (a name or a 1-based index in `workspace-list` order) to
-- a workspace; `nil, message` otherwise.
function iota.workspace.resolve(what)
  local all = iota.workspace.list()
  local n = tonumber(what)
  if n and all[n] then return all[n] end
  local hits = {}
  for _, ws in ipairs(all) do
    if ws:name() == what then hits[#hits + 1] = ws end
  end
  if #hits == 1 then return hits[1] end
  if #hits == 0 then return nil, "no workspace named " .. tostring(what) end
  return nil, "more than one workspace named " .. tostring(what)
end

-- Switch this client's windows to those of `ws` [yields the first time]: the
-- ones it had there, else the workspace's latest, else one window on a buffer of
-- the workspace. The first time, its saved session is restored instead, and a
-- crash's unsaved changes are offered back, as at startup. A C-g before that is
-- done leaves the windows as they were, and the next switch tries again.
function iota.workspace.switch(ctx, ws)
  local acting = setmetatable({ workspace = ws }, { __index = ctx })
  local first = iota.session ~= nil and iota.session.__is_new(ws)
  local outcome
  if first then
    outcome = iota.session.__load(acting)
    if not outcome then return end
  end
  if not (outcome and outcome.restored) then
    iota.window.__show_workspace(acting, ws, landing_buffer)
  end
  local missing = outcome and outcome.missing or 0
  iota.status((first and "opened " or "switched to ") .. describe(ws)
    .. (missing > 0 and string.format(", %d missing", missing) or ""))
  if first and iota.recovery and iota.recovery.offer_workspace then
    iota.recovery.offer_workspace(acting, ws, outcome.listed)
  end
end

iota.command.define("workspace-open", function(ctx, dir)
  iota.workspace.switch(ctx, (iota.workspace.open(dir)))
end, {
  desc = "Open (or switch to) the workspace at a directory's project root",
  params = { { "dir", type = "path", prompt = "Workspace: " } },
})

iota.command.define("workspace-list", function(ctx)
  local lines = {}
  for i, ws in ipairs(iota.workspace.list()) do
    lines[#lines + 1] = string.format("%3d %s %s (%d buffers)", i,
      ws == ctx.workspace and "*" or " ", ws:name(), #ws:buffers())
    lines[#lines] = lines[#lines] .. "  " .. (ws:root() or "")
  end
  iota.project.results_fill(ctx, lines, { name = "Workspaces", on_select = function(sctx, s, line)
    local index = tonumber(line:match("^%s*(%d+)"))
    local ws = index and iota.workspace.list()[index]
    if not ws then iota.message("no workspace on this line"); return end
    if s.origin_view then iota.window.focus_view(sctx, s.origin_view:id()) end
    iota.workspace.switch(sctx, ws)
  end })
  iota.status(#lines .. (#lines == 1 and " workspace" or " workspaces"))
end, { desc = "List the workspaces; <cr> switches to one" })

-- Whether `ws` holds unsaved work, reporting how many buffers if so.
local function refuse_modified(ws)
  local modified = 0
  for _, buf in ipairs(ws:buffers()) do
    if buf:is_modified() and not iota.buffer.is_transient(buf) then
      modified = modified + 1
    end
  end
  if modified == 0 then return false end
  iota.message(string.format("workspace-close: %d modified buffer%s in %s; save them or use workspace-close!",
    modified, modified == 1 and "" or "s", ws:name()))
  return true
end

-- Close a workspace: clients on its windows go back to the workspace they came
-- from, every member buffer is killed (a window elsewhere that shows one falls
-- back the way `kill-buffer` does), then the workspace is closed. Refused with a
-- count while any member is modified, unless forced.
local function close_workspace(ctx, what, force)
  local ws, err
  if what then
    ws, err = iota.workspace.resolve(what)
    if not ws then iota.message("workspace-close: " .. err); return end
  else
    ws = ctx.workspace
  end
  if ws:is_default() then
    iota.message("workspace-close: the default workspace cannot be closed")
    return
  end
  if not force and refuse_modified(ws) then return end
  local name = ws:name()
  -- The session is written while its buffers still exist, so the
  -- workspace reopens where it was left; a failed write is only reported.
  if iota.session then
    local saved, serr = iota.session.__save_closing({ client = ctx.client, workspace = ws })
    if not saved and serr.code ~= "unavailable" then
      iota.message("session: not saved: " .. serr.message)
    end
    -- The save parks, and the buffers stay editable meanwhile.
    if not force and refuse_modified(ws) then return end
  end
  iota.window.__leave_workspace(ws, landing_buffer)
  for _, buf in ipairs(ws:buffers()) do
    -- A results buffer reads as modified but is never the user's work.
    local ok, why = iota.buffer.kill(ctx, buf, force or iota.buffer.is_transient(buf))
    if not ok then iota.message("workspace-close: " .. why); return end
  end
  -- A kill with nothing else open gives its window a fresh scratch, placed
  -- beside the buffer it replaces, that is, in the workspace that is closing.
  -- Such leftovers move to the default workspace rather than block the close.
  for _, buf in ipairs(ws:buffers()) do
    iota.workspace.current():adopt(buf)
  end
  local ok, cerr = ws:close()
  if not ok then iota.message("workspace-close: " .. cerr.message); return end
  iota.status("closed workspace " .. name)
end

-- The name is optional (without one the acting workspace closes). It is
-- declared for the signature, with the open workspaces' names as its
-- completion.
local function workspace_names()
  local names = {}
  for _, ws in ipairs(iota.workspace.list()) do names[#names + 1] = ws:name() end
  return names
end
local close_params = { { "name", optional = true, complete = workspace_names } }

iota.command.define("workspace-close", function(ctx, name)
  close_workspace(ctx, name, false)
end, { desc = "Close a workspace and its buffers", params = close_params })

iota.command.define("workspace-close!", function(ctx, name)
  close_workspace(ctx, name, true)
end, { desc = "Close a workspace, discarding unsaved changes", params = close_params })

iota.command.define("describe-workspace", function(ctx)
  iota.status(describe(ctx.workspace))
end, { desc = "Show the current workspace's name, root and buffer count" })
