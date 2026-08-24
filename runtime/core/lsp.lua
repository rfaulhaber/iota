-- iota standard library (core): LSP policy (docs/lsp.org L-7, LS-2/LS-3).
--
-- The engine layer (`iota.lsp.__*`, installed by the server) owns the wire:
-- spawning servers, document sync, lifecycle, diagnostic storage. This
-- module owns policy: the registration surface packages and user config
-- call, activation off the `buffer-open` tail (after mode activation has
-- attached the language), the `buffer-save` → didSave bridge, the severity
-- → theme-group mapping, diagnostics navigation and the list, and the
-- observability commands. Headless embeddings without the engine layer get
-- inert soft-fails, never errors.

iota.lsp = iota.lsp or {}

-- Severity → theme group, read by the engine once per publish (docs/lsp.org
-- §6). Override entries to restyle; removing one leaves that severity
-- unpainted (still counted and navigable).
iota.lsp.diagnostic_groups = {
  error   = "diagnostic.error",
  warning = "diagnostic.warning",
  info    = "diagnostic.info",
  hint    = "diagnostic.hint",
}

-- Register a language server. `spec`:
--   name         = registry key; re-registering replaces      (required)
--   cmd          = executable                                  (required)
--   languages    = language names it serves, e.g. {"rust"}     (required)
--   args         = argv after cmd                              (optional)
--   root_markers = files marking a project root, walked up
--                  from the file's directory, e.g. {"Cargo.toml"};
--                  no hit falls back to the workspace root     (optional)
--   settings     = initializationOptions passthrough           (optional)
--
-- Registration alone starts nothing: a server spawns when the first buffer
-- speaking one of its languages is ensured, keyed (name, resolved root).
function iota.lsp.register(spec)
  assert(type(spec) == "table", "lsp.register: spec must be a table")
  if iota.lsp.__register == nil then return end
  iota.lsp.__register(spec)
end

-- Attach `buffer` to its language's server, starting or reusing the
-- (server, root) instance. Idempotent; called from the buffer-open tail
-- below, and by anything (a mode hook, user config) that changed a
-- buffer's language out of band. Returns the server name, nil when
-- nothing applies, or nil, err on a spawn failure.
function iota.lsp.ensure(buffer)
  if iota.lsp.__ensure == nil then return nil end
  return iota.lsp.__ensure(buffer)
end

-- Running instances: { name, root, state, buffers } rows for status UIs.
function iota.lsp.instances()
  if iota.lsp.__instances == nil then return {} end
  return iota.lsp.__instances()
end

-- Activation (L-7): after mode activation has run — attaching the
-- language via the mode's enter hook — resolve this buffer's server.
-- Ensure also handles the *detach* half: a buffer whose language or
-- path no longer matches its attachment closes it (didClose), so `:e`
-- replacement and language switches need no separate listener.
iota.hook.add("buffer-open", function(payload)
  if payload.buffer then
    local _, err = iota.lsp.ensure(payload.buffer)
    if err then iota.message("lsp: " .. err.message) end
  end
end, { id = "lsp-ensure", after = { "mode-activation" } })

-- The buffer-save event (E-2's seam, fired by the save command): flush
-- pending changes, then didSave (L-4's flush points).
iota.hook.add("buffer-save", function(payload)
  if payload.buffer and iota.lsp.__did_save then
    iota.lsp.__did_save(payload.buffer)
  end
end, { id = "lsp-did-save" })

-- The primary cursor — diagnostics navigation acts on it alone, the
-- multiple-cursor policy adopted verbatim (L-8, MC §9).
local function primary_cursor(view)
  local cursors = view:cursors()
  local primary = cursors[1]
  for _, cur in ipairs(cursors) do
    if cur.primary then primary = cur end
  end
  return primary
end

-- First message line only: the message area is one line, and multi-line
-- diagnostics (rustc's are) must not spill.
local function headline(severity, message)
  return severity .. ": " .. (message:match("[^\n]*") or message)
end

-- Move the primary cursor to the next/previous diagnostic start, wrapping,
-- and echo its message. The echo *is* the alpha hover-under-cursor story
-- (§6): deliberately pull-based — no cursor-moved hook exists, and
-- unsolicited churn in a one-line message area is noise.
local function jump_diagnostic(ctx, dir)
  local diags = ctx.buffer:diagnostics()
  if #diags == 0 then
    iota.message("no diagnostics")
    return
  end
  local at = primary_cursor(ctx.view).head
  local target
  if dir > 0 then
    for _, d in ipairs(diags) do
      if d.from > at then target = d; break end
    end
    target = target or diags[1]
  else
    for i = #diags, 1, -1 do
      if diags[i].from < at then target = diags[i]; break end
    end
    target = target or diags[#diags]
  end
  ctx.view:set_selections({ { anchor = target.from, head = target.from } })
  iota.message(headline(target.severity, target.message))
end

iota.command.define("lsp-next-diagnostic", function(ctx) jump_diagnostic(ctx, 1) end)
iota.command.define("lsp-prev-diagnostic", function(ctx) jump_diagnostic(ctx, -1) end)

-- The diagnostics list (§6): every buffer's diagnostics as
-- `path:line:col: severity: message` rows in the shared results window —
-- the SR-6 mode with a different fill, so `<cr>` jumps and `q` closes with
-- no new machinery. Paths display workspace-relative when they can; the
-- jump re-resolves them against the root.
iota.command.define("lsp-diagnostics", function(ctx)
  local rows = iota.lsp.__diagnostics and iota.lsp.__diagnostics() or {}
  if #rows == 0 then
    iota.message("no diagnostics")
    return
  end
  local root = iota.workspace and iota.workspace.current():root()
  local lines = {}
  for _, row in ipairs(rows) do
    local path = row.path
    if root and path:sub(1, #root + 1) == root .. "/" then
      path = path:sub(#root + 2)
    end
    lines[#lines + 1] = string.format("%s:%d:%d: %s", path, row.line, row.col,
      headline(row.severity, row.message))
  end
  local session = iota.project.results_session(ctx)
  local buf = session.buffer
  buf:sync()
  buf:insert(0, table.concat(lines, "\n") .. "\n")
  session.view:set_selections({ { anchor = 0, head = 0 } })
  iota.status(#rows .. (#rows == 1 and " diagnostic" or " diagnostics"))
end)

-- Observability first (docs/lsp.org §4): every debugging session starts
-- at `:lsp-status`.
iota.command.define("lsp-status", function()
  local list = iota.lsp.instances()
  if #list == 0 then
    iota.message("lsp: no servers running")
    return
  end
  local parts = {}
  for _, it in ipairs(list) do
    parts[#parts + 1] = string.format(
      "%s (%s) %s, %d doc%s",
      it.name, it.root, it.state, it.buffers, it.buffers == 1 and "" or "s")
  end
  iota.message("lsp: " .. table.concat(parts, "; "))
end)

-- Manual recovery (L-10: no auto-restart): drop the current buffer's
-- instance — killing it if it still lives — and re-ensure every buffer
-- that was attached to it.
iota.command.define("lsp-restart", function(ctx)
  if iota.lsp.__restart == nil then
    iota.message("lsp: unavailable")
    return
  end
  local name, err = iota.lsp.__restart(ctx.buffer)
  if err then
    iota.message("lsp: " .. err.message)
  else
    iota.message("lsp: restarted " .. name)
  end
end)
