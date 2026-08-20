-- iota standard library (core): LSP policy (docs/lsp.org L-7, LS-2).
--
-- The engine layer (`iota.lsp.__*`, installed by the server) owns the wire:
-- spawning servers, document sync, lifecycle. This module owns policy: the
-- registration surface packages and user config call, activation off the
-- `buffer-open` tail (after mode activation has attached the language), the
-- `buffer-save` → didSave bridge, and the observability commands. Headless
-- embeddings without the engine layer get inert soft-fails, never errors.

iota.lsp = iota.lsp or {}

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
