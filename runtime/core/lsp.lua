-- iota standard library (core): LSP policy (docs/lsp.org).
--
-- The engine layer (`iota.lsp.__*`, installed by the server) handles the
-- wire: spawning servers, document sync, lifecycle, diagnostic storage. This
-- module holds the policy: the registration surface packages and user config
-- call, activation off the `buffer-open` tail (after mode activation has
-- attached the language), the bridge from `buffer-save` to didSave, the
-- mapping from severity to theme group, diagnostics navigation and the list,
-- and the observability commands. In headless embeddings without the engine
-- layer these entry points fail softly and never raise.

iota.lsp = iota.lsp or {}

iota.hook.declare("diagnostics-updated", {
  desc = "A language server's published diagnostics were installed on a buffer",
  payload = { "buffer" },
})

-- Severity → theme group, read by the engine once per publish (docs/lsp.org).
-- Override entries to restyle; a removed entry falls back to
-- `diagnostic.<severity>`, and a group the theme does not define leaves that
-- severity unpainted (still counted and navigable).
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
-- in one of its languages is ensured, keyed (name, resolved root).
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

-- Activation: after mode activation has run (attaching the
-- language via the mode's enter hook), resolve this buffer's server.
-- Ensure also handles the *detach* half: a buffer whose language or
-- path no longer matches its attachment closes it (didClose), so `:e`
-- replacement and language switches need no separate listener.
iota.hook.add("buffer-open", function(payload)
  if payload.buffer then
    local _, err = iota.lsp.ensure(payload.buffer)
    if err then iota.message("lsp: " .. err.message) end
  end
end, { id = "lsp-ensure", after = { "mode-activation" } })

-- The buffer-save event (fired by the save command): flush pending changes,
-- then didSave (one of document sync's flush points). A save that moved the
-- buffer to another path re-ensures first, and that can fail to start a
-- server.
iota.hook.add("buffer-save", function(payload)
  if payload.buffer and iota.lsp.__did_save then
    local _, err = iota.lsp.__did_save(payload.buffer)
    if err then iota.message("lsp: " .. err.message) end
  end
end, { id = "lsp-did-save" })

-- The primary cursor. Diagnostics navigation acts on it alone, following the
-- multiple-cursor policy (docs/multiple-cursor-semantics.org).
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
-- and echo its message. This echo is how you read the diagnostic under the
-- cursor (docs/lsp.org). It is pull-based on purpose: no cursor-moved hook
-- exists, and unsolicited updates in a one-line message area are noise.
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

iota.command.define("lsp-next-diagnostic", function(ctx) jump_diagnostic(ctx, 1) end, { desc = "Jump to the next diagnostic" })
iota.command.define("lsp-prev-diagnostic", function(ctx) jump_diagnostic(ctx, -1) end, { desc = "Jump to the previous diagnostic" })

-- The diagnostics list: every buffer's diagnostics as
-- `path:line:col: severity: message` rows in the shared results window. It is
-- the project search results mode with different contents, so `<cr>` jumps and
-- `q` closes with no new code. Paths display workspace-relative when they can;
-- the jump re-resolves them against the root.
iota.command.define("lsp-diagnostics", function(ctx)
  local rows = iota.lsp.__diagnostics and iota.lsp.__diagnostics() or {}
  if #rows == 0 then
    iota.message("no diagnostics")
    return
  end
  local root = ctx.workspace and ctx.workspace:root()
  local lines = {}
  for _, row in ipairs(rows) do
    local path = row.path
    if root and path:sub(1, #root + 1) == root .. "/" then
      path = path:sub(#root + 2)
    end
    lines[#lines + 1] = string.format("%s:%d:%d: %s", path, row.line, row.col,
      headline(row.severity, row.message))
  end
  iota.project.results_fill(ctx, lines, { name = "Diagnostics" })
  iota.status(#rows .. (#rows == 1 and " diagnostic" or " diagnostics"))
end, { desc = "List all diagnostics in the shared results window" })

-- ── Requests (docs/lsp.org) ─────────────────────────────────────────

-- One request round trip: stage params and send (`__request` runs the
-- document sync flush first), park on the lsp effect, consume the staged
-- response on the resumed segment. Which cursor the request is made for is
-- policy (the primary), so it is decided here, not in the engine.
local function request_at(view, kind, extra)
  if iota.lsp.__request == nil then
    return nil, { code = "unavailable", message = "lsp unavailable" }
  end
  local token, err = iota.lsp.__request(view:buffer(), kind, primary_cursor(view).head, extra)
  if not token then return nil, err end
  coroutine.yield({ __effect = "lsp", token = token })
  return iota.lsp.__take(token)
end

-- Read-only feature shims. All of them park, and all return the feature
-- table, nil (the server had nothing there), or nil, err (environmental).
function iota.lsp.hover(view) return request_at(view, "hover") end
function iota.lsp.definition(view) return request_at(view, "definition") end
function iota.lsp.references(view) return request_at(view, "references") end
function iota.lsp.signature(view) return request_at(view, "signature") end

-- Workspace symbols. The view picks the server. workspace/symbol is
-- instance-scoped, and as with every other request it goes to the server
-- attached to the buffer you're in. An empty query is legal ("everything",
-- server-ranked).
function iota.lsp.symbols(view, query) return request_at(view, "symbols", query) end

-- Mutating shims. These return an *edit summary*. The workspace edit itself
-- stays staged in the engine, and `iota.lsp.apply_edit` runs the
-- gather/apply/save stages against it.
function iota.lsp.rename(view, name) return request_at(view, "rename", name) end
function iota.lsp.code_actions(view) return request_at(view, "code_action") end

-- Formatting is buffer-scoped: no cursor involved, and the indentation is
-- policy. It is the resolved indent unit, the same one `tab` uses, and for a
-- unit of one tab the width is what the buffer's tabs are written for.
function iota.lsp.format(buffer)
  if iota.lsp.__request == nil then
    return nil, { code = "unavailable", message = "lsp unavailable" }
  end
  local unit = iota.syntax.indent_unit(buffer)
  local tabs = unit:find("\t", 1, true) ~= nil
  local token, err = iota.lsp.__request(buffer, "formatting", 0, {
    tab_size = tabs and iota.settings.get("tab_width", { buffer = buffer }) or math.max(#unit, 1),
    insert_spaces = not tabs,
  })
  if not token then return nil, err end
  coroutine.yield({ __effect = "lsp", token = token })
  return iota.lsp.__take(token)
end

-- How many kept buffers get a window of their own. A workspace-wide rename
-- whose saves all fail must still report every file, but must not fill the
-- screen with splits; the rest stay open and named in the caller's message.
local SURFACE_CAP = 4

-- Put the first few kept buffers on screen; the rest stay reachable
-- through the buffer switcher (`list-buffers`). Needs a client's window
-- tree, so callers without a real ctx (the completion tail) get the kept
-- buffers and the report but no window.
-- Error-isolated: the edits are already in the buffers by this point, and a
-- window that cannot open must not turn a reported failure into a raised one.
local function surface_kept(ctx, kept)
  if not (ctx and ctx.client) then return end
  for i = 1, math.min(#kept, SURFACE_CAP) do
    local ok, why = pcall(iota.window.split, ctx, "h", kept[i])
    if not ok then iota.message("lsp: could not show an unsaved buffer: " .. tostring(why)) end
  end
end

-- The three-stage apply of a workspace edit, from the Lua side. `summary` is
-- what a mutating request staged: `{ edit = token, files = { { path, open,
-- edits } … } }`; `ctx` is the acting command's context, used only to put
-- kept buffers on screen. Gather: each unopened target loads into a
-- detached buffer through the same io effect `:e` uses (every load parks;
-- the engine owns the buffers via `__adopt`, so C-g mid-gather leaks
-- nothing). Apply: one synchronous all-or-nothing call. Then the detached
-- buffers save (parking again).
--
-- A detached buffer is closed only once its write is confirmed. Anything
-- else (a refusal before the yield, a failed write, a commit against a
-- closed buffer) keeps the buffer, opens a window on it, and records
-- `{ path, code, message }` in `failed`: the buffer holds edits the user
-- never typed and cannot retype, so discarding it loses work the editor
-- was told to do. Returns `{ applied, buffers, loaded, saved, failed }`
-- (`failed` always a table) or nil, err.
function iota.lsp.apply_edit(summary, ctx)
  local loaded, loaded_paths = {}, {}
  for _, file in ipairs(summary.files) do
    if not file.open then
      local buffer = iota.create_buffer("", { workspace = ctx and ctx.workspace })
      iota.workspace.place(buffer, file.path, ctx and ctx.workspace)
      local adopted, aerr = iota.lsp.__adopt(summary.edit, file.path, buffer)
      if not adopted then
        buffer:close()
        return nil, aerr
      end
      loaded[#loaded + 1] = buffer
      loaded_paths[#loaded_paths + 1] = file.path
      local token = buffer:stage_read(file.path)
      local ok, why = coroutine.yield({ __effect = "io", token = token })
      if not ok then
        iota.lsp.__discard_edit(summary.edit)
        return nil, { code = "io_read", message = why }
      end
      local status, lerr = buffer:apply_load(token)
      if not status then
        iota.lsp.__discard_edit(summary.edit)
        return nil, lerr
      end
    end
  end
  local applied, err = iota.lsp.__apply_edit(summary.edit)
  if not applied then return nil, err end
  local saved, failed, kept = 0, {}, {}
  -- The path comes from the apply summary, not `buffer:file_path()`: a
  -- `no_buffer` commit_save means the handle is already closed, and asking
  -- a closed buffer for its path raises rather than returning nil.
  local function keep(path, buffer, code, message)
    -- The lossy refusal is the one a user can override themselves, so the
    -- message says how.
    if code == "lossy_load" then
      message = message .. "; buffer:acknowledge_lossy_load() overrides"
    end
    failed[#failed + 1] = { path = path, code = code, message = message }
    kept[#kept + 1] = buffer
  end
  for i, buffer in ipairs(loaded) do
    local path = loaded_paths[i]
    local token, serr = buffer:stage_save()
    if not token then
      keep(path, buffer, serr.code, serr.message)
    else
      local ok, why, code = coroutine.yield({ __effect = "io", token = token })
      if not ok then
        keep(path, buffer, code or "io_write", why or "write failed")
      else
        local status, cerr = buffer:commit_save(token)
        if status then
          saved = saved + 1
          buffer:close()
        else
          keep(path, buffer, cerr.code, cerr.message)
        end
      end
    end
  end
  surface_kept(ctx, kept)
  return {
    applied = applied.applied,
    buffers = #summary.files,
    loaded = #loaded,
    saved = saved,
    failed = failed,
  }
end

-- Go to one location. In the same file this is a plain caret move
-- (follow-caret clamps the viewport); another file is first opened through the
-- io-effect edit path. Position resolution clamps rather than raising, because
-- jumps are version-tolerant, the same drift rule as a jump from the results
-- window.
local function jump_to_location(ctx, loc, utf16)
  local view, buffer = ctx.view, ctx.buffer
  local cross = buffer:file_path() ~= loc.path
  local loaded = false
  if cross then
    -- Another file: as `edit` does, the window switches to that buffer,
    -- opening it if needed; the buffer left behind stays.
    local dest, status, kind = iota.buffer.open(ctx, loc.path)
    if not dest then
      iota.message("lsp: " .. status.message)
      return
    end
    view, buffer = dest, dest:buffer()
    buffer:sync()
    loaded = kind == "loaded"
  end
  local offset = iota.lsp.__position_offset(buffer, loc.line - 1, loc.character, utf16)
  view:set_selections({ { anchor = offset, head = offset } })
  if loaded then
    iota.hook.run("buffer-open", { view = view, buffer = buffer, path = loc.path })
  end
end

-- A path as a results row shows it: relative to the acting workspace's
-- root when under it, else as given.
local function display_path(ctx, path)
  local root = ctx.workspace and ctx.workspace:root()
  if root and path:sub(1, #root + 1) == root .. "/" then
    return path:sub(#root + 2)
  end
  return path
end

-- Location rows into the shared results window — `path:line:col: text`,
-- the grammar project search results use, so the same jump parser and
-- `search-results` mode work unchanged. `what` counts them in the status,
-- `name` is what the window is called.
local function fill_locations(ctx, locations, what, name)
  local lines = {}
  for _, loc in ipairs(locations) do
    lines[#lines + 1] = string.format("%s:%d:%d: %s",
      display_path(ctx, loc.path), loc.line, loc.col, loc.text)
  end
  iota.project.results_fill(ctx, lines, { name = name })
  iota.status(#locations .. " " .. what)
end

-- ── Panels (docs/help.org) ───────────────────────────────────────────

-- Where a request was made from (the primary caret's offset and the buffer's
-- version), captured before the request parks. The panel anchors there, and
-- the panel sweep removes it unpainted if the buffer changed or the caret left
-- the line while the request was pending.
local function panel_origin(ctx)
  return primary_cursor(ctx.view).head, ctx.buffer:version()
end

local function split_lines(text)
  local lines = {}
  for line in (text .. "\n"):gmatch("(.-)\n") do lines[#lines + 1] = line end
  return lines
end

-- The last hover's full contents, kept for the overflow split: the panel
-- shows the first lines, and `lsp-hover-doc` shows the whole text in the
-- results window.
local last_hover = nil

-- A window closed while its request was out has nowhere to show the answer,
-- so the commands below that act on the window then end without a word.
iota.command.define("lsp-hover", function(ctx)
  local head, version = panel_origin(ctx)
  local hover, err = iota.lsp.hover(ctx.view)
  if not ctx.view:is_open() then return end
  if err then iota.message("lsp: " .. err.message); return end
  if not hover then iota.message("no hover info"); return end
  last_hover = hover.contents
  -- Markdown stays text (the panel paints rows, not documents). Lines past the
  -- panel's height are replaced by a footer that says how to read them.
  local lines = split_lines(hover.contents)
  local max = iota.settings.get("panel.max_height", { buffer = ctx.buffer })
  local rows = lines
  if #lines > max then
    rows = {}
    for i = 1, max - 1 do rows[i] = lines[i] end
    rows[max] = { { string.format("(%d more — lsp-hover-doc)", #lines - (max - 1)), "panel.detail" } }
  end
  iota.panel.show(ctx.view, {
    producer = "hover", anchor = { offset = head }, rows = rows, version = version,
  })
end, { desc = "Show hover info for the symbol under the cursor" })

-- The rest of the last hover, in the shared results window (one results
-- surface per client, whichever command filled it last).
iota.command.define("lsp-hover-doc", function(ctx)
  if not last_hover then
    iota.message("no hover to show")
    return
  end
  iota.project.results_fill(ctx, { last_hover }, { name = "Hover" })
end, { desc = "Show the full text of the last hover" })

iota.command.define("lsp-definition", function(ctx)
  local result, err = iota.lsp.definition(ctx.view)
  if not ctx.view:is_open() then return end
  if err then iota.message("lsp: " .. err.message); return end
  if not result then iota.message("no definition found"); return end
  if #result.locations == 1 then
    jump_to_location(ctx, result.locations[1], result.utf16)
  else
    -- Multiple targets fall through to the list.
    fill_locations(ctx, result.locations, "definitions", "Definitions")
  end
end, { desc = "Jump to the definition under the cursor" })

iota.command.define("lsp-references", function(ctx)
  local result, err = iota.lsp.references(ctx.view)
  if err then iota.message("lsp: " .. err.message); return end
  if not result then iota.message("no references"); return end
  fill_locations(ctx, result.locations,
    #result.locations == 1 and "reference" or "references", "References")
end, { desc = "List references to the symbol under the cursor" })

-- Workspace symbols: the query is read in the command line, and the rows go
-- into the shared results window in the server's relevance order. The row text
-- is the symbol (`name [kind] — container`), not the source line. The results
-- jump grammar reads only the `path:line:col:` prefix, so the rest of the row
-- can hold anything.
iota.command.define("lsp-symbols", function(ctx, query)
  local result, err = iota.lsp.symbols(ctx.view, query)
  if err then iota.message("lsp: " .. err.message); return end
  if not result then iota.message("no symbols found"); return end
  fill_locations(ctx, result.locations,
    #result.locations == 1 and "symbol" or "symbols", "Symbols")
end, {
  desc = "Search workspace symbols",
  params = { { "query", prompt = "Symbol: " } },
})

iota.command.define("lsp-signature", function(ctx)
  local head, version = panel_origin(ctx)
  local sig, err = iota.lsp.signature(ctx.view)
  if not ctx.view:is_open() then return end
  if err then iota.message("lsp: " .. err.message); return end
  if not sig then iota.message("no signature help"); return end
  -- One row for the label, with the active parameter styled differently over
  -- its byte range (a newline in a label is one byte, so replacing it with a
  -- space keeps the ranges correct), and one more row for the documentation's
  -- first line when there is any.
  local label = (sig.label:gsub("\n", " "))
  local param = sig.active_parameter and sig.parameters[sig.active_parameter]
  local row = label
  if param then
    row = {}
    local before = label:sub(1, param.start)
    local after = label:sub(param.stop + 1)
    if #before > 0 then row[#row + 1] = { before, "panel.text" } end
    row[#row + 1] = { label:sub(param.start + 1, param.stop), "panel.selected" }
    if #after > 0 then row[#row + 1] = { after, "panel.text" } end
  end
  local rows = { row }
  if sig.documentation then
    rows[2] = { { sig.documentation:match("[^\n]*"), "panel.detail" } }
  end
  iota.panel.show(ctx.view, {
    producer = "signature", anchor = { offset = head }, rows = rows, version = version,
  })
end, { desc = "Show signature help at the cursor" })

-- ── Mutating commands (docs/lsp.org) ────────────────────────────────

local function plural(n, word)
  return n .. " " .. word .. (n == 1 and "" or "s")
end

iota.command.define("lsp-format", function(ctx)
  local summary, err = iota.lsp.format(ctx.buffer)
  if err then iota.message("lsp: " .. err.message); return end
  if not summary then iota.message("already formatted"); return end
  local result, aerr = iota.lsp.apply_edit(summary)
  if not result then iota.message("lsp: " .. aerr.message); return end
  iota.message("formatted (" .. plural(result.applied, "edit") .. ")")
end, { desc = "Format the buffer via the language server" })

-- Name every file the apply could not write, with the code that stopped it.
-- Each one is still open and edited. Only the first SURFACE_CAP also got a
-- window (surface_kept); this echo names the rest, and `list-buffers` reaches
-- them.
local function unsaved_echo(failed)
  local parts = {}
  for _, entry in ipairs(failed) do
    parts[#parts + 1] = (entry.path or "<unknown>") .. " (" .. entry.code .. ")"
  end
  return "not saved, kept open: " .. table.concat(parts, ", ")
end

-- The echo reports how far the rename reached, as in "renamed in 3 buffers
-- (1 loaded, saved)". The user learns that unopened files were changed on
-- disk, and which of them are still only in a buffer.
local function rename_echo(result)
  local msg = "renamed in " .. plural(result.buffers, "buffer")
  if result.loaded > 0 then
    local saves = result.saved == result.loaded and "saved"
      or result.saved .. " of " .. result.loaded .. " saved"
    msg = msg .. " (" .. plural(result.loaded, "loaded") .. ", " .. saves .. ")"
  end
  if #result.failed > 0 then
    msg = msg .. "; " .. unsaved_echo(result.failed)
  end
  return msg
end

-- ── Workspace-edit preview (docs/workspaces_sessions.org) ────────────

iota.settings.define{
  name = "lsp.confirm_edits",
  type = "string",
  default = "multi",
  doc = "Ask before a rename or code action applies: multi (when it reaches another file or one not open), always or never",
}

-- `multi` applies without asking only an edit confined to one open buffer,
-- which a single undo reverts. An edit that reaches a second file, or writes a
-- file no buffer holds, asks first.
local function wants_confirm(ctx, summary)
  local mode = iota.settings.get("lsp.confirm_edits", { buffer = ctx.buffer })
  if mode == "never" then return false end
  if mode == "always" or #summary.files > 1 then return true end
  return summary.files[1] ~= nil and not summary.files[1].open
end

-- Write the preview's rows into its results buffer. This is cosmetic, so it
-- never raises into the command. A results window that another command
-- refilled, that `q` closed or that the user saved to a file while the edit
-- was parked has moved on and is left alone, and a results buffer that was
-- killed is skipped.
local function show_rows(preview)
  if not iota.project.__current(preview.session, preview.generation) then return end
  local lines = {}
  for i, row in ipairs(preview.rows) do lines[i] = row.text end
  pcall(function()
    local buf = preview.session.buffer
    buf:sync()
    if buf:len_bytes() > 0 then buf:delete(0, buf:len_bytes()) end
    buf:insert(0, table.concat(lines, "\n") .. "\n")
    preview.session.view:set_selections({ { anchor = 0, head = 0 } })
  end)
end

-- Rewrite each row with what the apply did to its file: `edited` for an
-- open buffer (changed, unsaved, as any edit leaves it), `saved` for a file
-- loaded and written back, `kept: <reason>` for one whose save failed.
-- `result` nil means nothing was applied.
local function settle_preview(preview, result)
  if not preview then return end
  preview.settled = true
  local kept = {}
  for _, entry in ipairs(result and result.failed or {}) do
    kept[entry.path] = entry.message
  end
  for _, row in ipairs(preview.rows) do
    local outcome
    if not result then
      outcome = "not applied"
    elseif row.open then
      outcome = "edited"
    elseif kept[row.path] then
      outcome = "kept: " .. kept[row.path]
    else
      outcome = "saved"
    end
    row.text = row.display .. "  " .. outcome
  end
  show_rows(preview)
end

-- `<cr>` on a preview row opens the row's file, in the window the command ran
-- from while it is still on screen. Before the edit settles it only says so:
-- until the saves land, the gather's buffers are the ones bound to those
-- paths, and each closes once its file is written, so a window switched to
-- one would be left on a dead view.
local function open_row(ctx, session, preview, line)
  if not preview.settled then
    iota.message("the edit has not finished; its files open once it has")
    return
  end
  local text = line:gsub("\r?\n$", "")
  local row
  for _, candidate in ipairs(preview.rows) do
    if candidate.text == text then row = candidate break end
  end
  if not row then iota.message("no file on this line"); return end
  if session.origin_view then iota.window.focus_view(ctx, session.origin_view:id()) end
  local view, status, kind = iota.buffer.open(ctx, row.path)
  if not view then
    iota.message("open: " .. status.message)
    return
  end
  if kind == "loaded" then
    local buf = view:buffer()
    buf:sync()
    iota.hook.run("buffer-open", { view = view, buffer = buf, path = row.path })
  end
  iota.status(status)
end

-- Whether some buffer holds the file at `path`: by its spelling, or, for a
-- file that exists, by the file itself, so a spelling through a symlinked
-- directory counts.
local function held(path)
  if iota.buffer.find(path) then return true end
  local canonical = iota.io and iota.io.canonical
  local want = canonical and canonical(path)
  if not want then return false end
  for _, buf in ipairs(iota.buffers()) do
    local other = buf:file_path()
    if other and canonical(other) == want then return true end
  end
  return false
end

-- The confirmation step between a staged edit and its apply. It lists
-- the touched files as rows in the client's results window
-- (`<path>  <n> edits  open|load`), then asks one y/n question. Returns true
-- and the preview to settle after the apply (nil when no rows were shown), or
-- false, nil, err once the staged edit is discarded: `err` nil when declined,
-- set when a file the edit meant to load was opened in a buffer while the
-- question waited (the gather would load a second one).
local function confirm_edit(ctx, summary)
  if not wants_confirm(ctx, summary) then return true, nil end
  local preview, focused
  if ctx.client and not iota.window.is_departed(ctx.client) then
    focused = iota.window.focused(ctx)
    local rows = {}
    for i, file in ipairs(summary.files) do
      local display = display_path(ctx, file.path)
      rows[i] = {
        path = file.path,
        open = file.open,
        display = display,
        text = string.format("%s  %s  %s", display, plural(file.edits, "edit"),
          file.open and "open" or "load"),
      }
    end
    local shown = { rows = rows, settled = false }
    local ok, session = pcall(iota.project.results_session, ctx, {
      name = "Edit preview",
      on_select = function(sctx, s, line) open_row(sctx, s, shown, line) end,
    })
    if ok then
      shown.session, shown.generation = session, session.generation
      preview = shown
      show_rows(preview)
    else
      iota.message("lsp: could not show the files this edit touches: " .. tostring(session))
    end
  end

  local edits, unheld = 0, {}
  for _, file in ipairs(summary.files) do
    edits = edits + file.edits
    if not file.open and not held(file.path) then
      unheld[#unheld + 1] = file.path
    end
  end
  local answer = iota.prompt(string.format("Apply %s in %s? (y/n) ",
    plural(edits, "edit"), plural(#summary.files, "file")))
  -- Back to the window that had focus before the preview split, so a kept
  -- buffer's window splits from there rather than from the preview.
  if focused and not iota.window.is_departed(ctx.client) then
    iota.window.focus_view(ctx, focused:id())
  end

  local refused
  if answer and answer:match("^%s*[yY]") then
    for _, path in ipairs(unheld) do
      if held(path) then
        refused = { code = "stale", message = path .. " was opened while the edit waited — rerun" }
        break
      end
    end
    if not refused then return true, preview end
  end
  iota.lsp.__discard_edit(summary.edit)
  settle_preview(preview, nil)
  return false, nil, refused
end

iota.command.define("lsp-rename", function(ctx, name)
  local summary, err = iota.lsp.rename(ctx.view, name)
  if err then iota.message("lsp: " .. err.message); return end
  if not summary then iota.message("nothing to rename"); return end
  local go, preview, refused = confirm_edit(ctx, summary)
  if not go then
    iota.message(refused and "lsp: " .. refused.message or "rename cancelled")
    return
  end
  local result, aerr = iota.lsp.apply_edit(summary, ctx)
  settle_preview(preview, result)
  if not result then iota.message("lsp: " .. aerr.message); return end
  iota.message(rename_echo(result))
end, {
  desc = "Rename the symbol under the cursor across the workspace",
  params = {
    { "name", prompt = "Rename to: ", validate = function(raw)
      if raw == "" then return nil, "a name is required" end
      return raw
    end },
  },
})

-- ── The code-action pick ─────────────────────────────────────────────
--
-- `lsp-code-action` lists the server's actions on the panel and enters the
-- `pick` state. `lsp-code-action-apply` runs the chosen one: it stages an edit
-- (applied with `apply_edit`), executes a command, or parks on a resolve round
-- trip, and every step is just another yield. This is a state rather than a
-- mode because every package's state map outranks modes and binds exactly
-- these keys (`<cr>`, `C-n`, digits as vim counts). A state is the one layer
-- they all give way to, which is the command line's own pattern.

-- Per-view pick: the engine's stash token, the titles, the selected row,
-- the caret the list anchors at and the state to return to. Keyed by view
-- id; destroying a view drops its entry and the engine stash.
local picks = {}

iota.hook.add("view-closed", function(ev)
  local id = ev and ev.view and ev.view:id()
  local pick = id and picks[id]
  if pick then
    picks[id] = nil
    iota.lsp.__action_discard(pick.token)
  end
end, { id = "lsp.view-closed" })

local function show_pick(view, pick)
  local rows = {}
  for i, title in ipairs(pick.titles) do
    rows[i] = { { title, i == pick.selected + 1 and "panel.selected" or "panel.text" } }
  end
  -- Sticky: the pick closes on accept or cancel, never by the panel sweep.
  iota.panel.show(view, {
    producer = "pick", sticky = true, anchor = { offset = pick.head },
    rows = rows, selected = pick.selected,
    on_click = function(ctx, row)
      pick.selected = row
      iota.command.run(ctx, "lsp-code-action-apply")
    end,
  })
end

-- Leave the pick: drop its panel and return the view to its resting state.
local function leave_pick(ctx, pick)
  picks[ctx.view:id()] = nil
  iota.panel.close(ctx.view, "pick")
  ctx.view:set_state(pick.resting)
end

-- With no pick to leave, still leave the state: a window that goes on with
-- another buffer keeps it. From any other state the commands change none.
local function leave_without_pick(ctx)
  if ctx.state == "pick" then ctx.view:set_state(iota.state.__default) end
end

iota.command.define("lsp-code-action", function(ctx)
  local head = primary_cursor(ctx.view).head
  local outcome, err = iota.lsp.code_actions(ctx.view)
  if not ctx.view:is_open() then
    if outcome then iota.lsp.__action_discard(outcome.pick) end
    return
  end
  if err then iota.message("lsp: " .. err.message); return end
  if not outcome then iota.message("no code actions"); return end
  local id = ctx.view:id()
  -- Asking again from inside the pick replaces it.
  local previous = picks[id]
  if previous then iota.lsp.__action_discard(previous.token) end
  local pick = {
    token = outcome.pick, titles = outcome.titles, selected = 0, head = head,
    resting = iota.state.resting(ctx.view),
  }
  picks[id] = pick
  show_pick(ctx.view, pick)
  ctx.view:set_state("pick")
end, { desc = "Choose and apply a code action at the cursor" })

-- Run action `index` of `pick`. An action with both an edit and a command
-- comes back as the edit, whose `next` is a pick holding only the command. It
-- runs once the edit is in, and not when the edit was refused or a file of it
-- could not be saved, since the command may rely on that file.
local function run_action(ctx, pick, index)
  local title = pick.titles[index]
  local edited = false
  local step, perr = iota.lsp.__action_pick(pick.token, index)
  while step do
    if step.edit then
      local go, preview, refused = confirm_edit(ctx, step)
      local result, aerr
      if go then
        result, aerr = iota.lsp.apply_edit(step, ctx)
        settle_preview(preview, result)
      end
      local complete = result and #result.failed == 0
      if step.next and not complete then iota.lsp.__action_discard(step.next) end
      if not go then
        iota.message(refused and "lsp: " .. refused.message or "code action cancelled")
        return
      end
      if not result then iota.message("lsp: " .. aerr.message); return end
      local edits = plural(result.applied, "edit")
      if not complete then
        iota.message(string.format("partly applied: %s (%s)%s; %s", title, edits,
          step.next and ", its command not run" or "", unsaved_echo(result.failed)))
        return
      end
      iota.message(string.format("applied: %s (%s)", title, edits))
      if not step.next then return end
      edited = true
      step, perr = iota.lsp.__action_pick(step.next, 1)
    elseif step.executed then
      if not edited then iota.message("executed: " .. title) end
      return
    elseif step.resolve or step.command then
      local token = step.resolve or step.command
      coroutine.yield({ __effect = "lsp", token = token })
      step, perr = iota.lsp.__take(token)
    else
      break
    end
  end
  if perr then
    iota.message("lsp: " .. perr.message)
  else
    iota.message("nothing to apply")
  end
end

-- Apply the selected action, or the one numbered by the argument
-- (`lsp-code-action-apply 2`). Leaves the pick first so the action runs in
-- the resting state and has the status line to itself.
iota.command.define("lsp-code-action-apply", function(ctx)
  local pick = picks[ctx.view:id()]
  if not pick then
    leave_without_pick(ctx)
    iota.message("no code action to apply")
    return
  end
  local index = tonumber(ctx.args and ctx.args[1]) or (pick.selected + 1)
  if not pick.titles[index] then iota.message("no such code action"); return end
  leave_pick(ctx, pick)
  run_action(ctx, pick, index)
end, { desc = "Apply the selected code action, or the one numbered by the argument" })

local function move_pick(ctx, delta)
  local pick = picks[ctx.view:id()]
  if not pick then return end
  pick.selected = (pick.selected + delta) % #pick.titles
  show_pick(ctx.view, pick)
end

iota.command.define("lsp-code-action-next", function(ctx) move_pick(ctx, 1) end,
  { desc = "Select the next code action" })
iota.command.define("lsp-code-action-prev", function(ctx) move_pick(ctx, -1) end,
  { desc = "Select the previous code action" })

iota.command.define("lsp-code-action-cancel", function(ctx)
  local pick = picks[ctx.view:id()]
  if not pick then return leave_without_pick(ctx) end
  leave_pick(ctx, pick)
  iota.lsp.__action_discard(pick.token)
  iota.message("code action cancelled")
end, { desc = "Dismiss the code-action pick" })

local function by_number(n)
  return {
    run = function(ctx) iota.command.run(ctx, "lsp-code-action-apply", { tostring(n) }) end,
    desc = "Apply code action " .. n,
  }
end

-- Exclusive so an unbound key is ignored rather than reaching a package's
-- map, and `commit` discards a paste so nothing edits under the list.
iota.state.define("pick", {
  exclusive = true,
  resting = function(view)
    local session = picks[view:id()]
    return session and session.resting
  end,
  fallback = function(_ctx) end,
  commit = function(_ctx) end,
  keymaps = {
    ["C-n"]    = { run = "lsp-code-action-next" },
    ["<down>"] = { run = "lsp-code-action-next" },
    ["C-p"]    = { run = "lsp-code-action-prev" },
    ["<up>"]   = { run = "lsp-code-action-prev" },
    ["<cr>"]   = { run = "lsp-code-action-apply" },
    ["<esc>"]  = { run = "lsp-code-action-cancel" },
    ["C-g"]    = { run = "lsp-code-action-cancel" },
    ["1"] = by_number(1), ["2"] = by_number(2), ["3"] = by_number(3),
    ["4"] = by_number(4), ["5"] = by_number(5), ["6"] = by_number(6),
    ["7"] = by_number(7), ["8"] = by_number(8), ["9"] = by_number(9),
  },
})

-- ── The completion source (docs/completion.org) ──────────────────────

-- `textDocument/completion` as a completion source, a thin layer over the
-- request machinery above. It parks on the same yield as every feature
-- shim. `filterText`/`sortText` and the `textEdit` range are kept on the
-- candidate rows that the engine take normalized. The resolve-at-accept tail
-- is in `iota.completion.accept`.
local function lsp_complete(ctx)
  if iota.lsp.__completion_caps == nil or iota.lsp.__request == nil then return nil end
  if not iota.lsp.__completion_caps(ctx.buffer) then return nil end
  local head = primary_cursor(ctx.view).head
  local token, err = iota.lsp.__request(ctx.buffer, "completion", head, head - #ctx.prefix)
  if not token then return nil, err end
  -- Attribute the in-flight token so a re-query can supersede it: an
  -- isIncomplete list is re-asked as the prefix changes, and the predecessor
  -- gets a best-effort `$/cancelRequest`.
  if ctx.track then ctx.track(token) end
  coroutine.yield({ __effect = "lsp", token = token })
  -- `__take` turns the response from JSON into candidate rows: one Lua table,
  -- one range validation and one eager-extras conversion per item, all of it
  -- on the interactive thread. If the session ended while the request was
  -- pending, the batch would be dropped later anyway, so check first and skip
  -- the conversion entirely. Dropping the pending entry sends
  -- `$/cancelRequest` when the answer has not arrived yet and discards it when
  -- it has.
  if ctx.alive and not ctx.alive() then
    if iota.lsp.__cancel then iota.lsp.__cancel(token) end
    return nil, { code = "cancelled", message = "completion session ended" }
  end
  local result, rerr = iota.lsp.__take(token)
  if result == nil then return nil, rerr end
  local items = result.items
  items.incomplete = result.incomplete
  items.batch = result.batch
  items.clipped = result.clipped
  return items
end

-- Registered statically (completion.lua loads first): the per-call
-- capability probe gates it, so a buffer without a completion-capable
-- server skips the source silently. Trigger characters resolve per
-- attachment: rust-analyzer's `.`/`::` set off the automatic trigger only
-- where rust-analyzer is attached.
if iota.completion and iota.completion.register then
  iota.completion.register{
    name = "lsp",
    priority = 5,
    sites = { "buffer" },
    trigger_chars = function(buffer)
      local caps = iota.lsp.__completion_caps and iota.lsp.__completion_caps(buffer)
      return caps and caps.trigger_chars or {}
    end,
    complete = lsp_complete,
  }
end

-- Observability (docs/lsp.org): start any debugging session at
-- `:lsp-status`.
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
end, { desc = "List running language servers" })

-- Manual recovery (a crashed server is not restarted): stop the current
-- buffer's server and re-ensure every buffer that was attached to it. When the
-- server cannot start, those buffers wait for it, and running this again from
-- any of them tries again.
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
end, { desc = "Restart the buffer's language server" })
