-- iota baseline: the minimal, neutral default keybindings.
--
-- Enough to edit, navigate, and save, without picking an editing paradigm. It
-- is modeless: a single `insert` state whose fallback self-inserts, basic
-- motion keys, and save. A `normal` state and an `<esc>` mode switch belong to
-- a package (runtime/vim, runtime/emacs, …) loaded on top
-- (docs/keymap-state-mode.org).

-- Self-inserts coalesce into one undo node per typing burst:
-- broken by cursor motion, any non-insert command, or the default 2s idle.
iota.state.define("insert", {
  cursor = "bar",
  fallback = function(ctx)
    if ctx.text and #ctx.text > 0 then
      ctx.view:insert(ctx.text, { coalesce = true })
    end
  end,
})

-- Save via the async atomic effect path (docs/async-loop.org): the command
-- demotes while the write runs and resumes to report. For a pathless buffer the
-- `path` parameter is read first, with completion, the way bare `edit` reads its
-- source (docs/commands.org). A buffer that has a path is never asked. The
-- write refuses a file that changed on disk since the buffer read it, or one
-- that exists where the buffer expected none, as in a save-as. It also
-- refuses a file this process may not write. The command then asks before
-- overwriting. A yes applies to the file that was found (`err.seen`), so if
-- the file is written again while the question is waiting, the command asks
-- again. `ctx.args.force` (vim's `:w!`) overwrites whatever is there without
-- asking. Other refusals and write failures show their message as a status.
iota.command.define("save", function(ctx, path)
  local opts = ctx.args and ctx.args.force and { force = true } or nil
  local status, err = iota.io.save(ctx.view, path, opts)
  while err and (err.code == "changed_on_disk" or err.code == "read_only") do
    local answer = iota.prompt(err.message .. "; overwrite? (y/n) ")
    if answer == nil or not answer:match("^%s*[yY]") then
      iota.message("save: cancelled")
      return
    end
    status, err = iota.io.save(ctx.view, path, { seen = err.seen })
  end
  if err then
    iota.status(err.message)
  else
    -- A real write completed. LSP's didSave and any user
    -- save hooks attach here (docs/lsp.org).
    iota.hook.run("buffer-save", {
      view = ctx.view,
      buffer = ctx.buffer,
      path = ctx.buffer:file_path(),
    })
    -- After the hook, because a mode that the new name brings may set a status.
    iota.status(status)
  end
end, {
  desc = "Save the buffer, asking for a path if it has none",
  params = {
    { "path", type = "path", prompt = "Save as: ",
      optional = function(ctx) return ctx.buffer:file_path() ~= nil end },
  },
})

-- Session lifecycle. `quit` leaves this client (the server shuts its
-- session down); `shutdown` stops the whole server. Both enqueue a session
-- effect the server turns into flow control after the command runs. Both ask
-- first when unsaved text would be lost; the `!` forms do not.
iota.command.define("quit", function(ctx) iota.quit(ctx) end, { desc = "Close this client, ending its session" })
iota.command.define("quit!", function(ctx) iota.quit(ctx, { force = true }) end,
  { desc = "Close this client, discarding unsaved text recovery cannot keep" })

iota.settings.define{
  name = "gui.confirm_close",
  type = "boolean",
  default = true,
  doc = "Ask before closing the GUI window loses unsaved text that recovery cannot keep, as quit does",
  scope = "global",
}

-- What the GUI client runs when the window system asks its window to close.
iota.command.define("client-close", function(ctx)
  iota.quit(ctx, { force = not iota.settings.get("gui.confirm_close") })
end, { desc = "Close this client from its window's close button, asking as gui.confirm_close says" })

iota.command.define("shutdown", function(ctx) iota.shutdown(ctx) end, { desc = "Stop the whole server" })
iota.command.define("shutdown!", function(ctx) iota.shutdown(ctx, { force = true }) end,
  { desc = "Stop the whole server, discarding unsaved text recovery cannot keep" })

-- Open a file in the focused window: a file already open is switched to, an
-- untouched unnamed scratch buffer is loaded in place, otherwise the file gets
-- a buffer of its own and the buffer shown before stays open (reachable through
-- `list-buffers`, `buffer-alternate`). On a fresh load the caret starts at the
-- top, or where the file was last left when a position was kept; a switch lands
-- where the buffer was last left. A failure (missing file, bad path) reports
-- via the message area and leaves the window alone.
iota.command.define("edit", function(ctx, path)
  -- The load runs through the async read effect (docs/async-loop.org). A bare
  -- `:e` has already read `path` in the command line (docs/commands.org),
  -- with completion, before the body runs.
  local view, status, kind = iota.buffer.open(ctx, path)
  if not view then
    iota.message(status.message)
    return
  end
  local buffer = view:buffer()
  buffer:sync()
  if kind == "loaded" then
    view:collapse_cursors()
    view:apply_operator({}, { 0 })
    -- A file opened before starts where it was left. This is here and not in
    -- `iota.buffer.open` because jumps open files through that and then place
    -- their own caret.
    if iota.session then
      local rows = iota.session.positions.lookup(path)
      if rows then iota.window.__apply_cursors(view, rows) end
    end
    -- Modes activate from this hook: a real file was loaded, so its
    -- type can now be detected and its language attached.
    iota.hook.run("buffer-open", { view = view, buffer = buffer, path = path })
  end
  iota.status(status)
  -- Last, because it may park on a prompt for as long as the person takes to
  -- answer: a journal that a crash left for this file is offered back.
  if kind == "loaded" and iota.recovery and iota.recovery.offer_file then
    iota.recovery.offer_file(ctx, buffer)
  end
end, {
  desc = "Open a file, switching to it if already open",
  params = { { "path", type = "path", prompt = "File: " } },
})

-- Load a file into the current buffer *in place*, replacing its content as
-- one undo node (what `:e!` means): the file the buffer already names, or
-- `reload <path>` to adopt another. Every window's carets are kept. If the
-- buffer has unsaved changes, the command asks before discarding them, the way
-- `save` asks before overwriting; `reload!` skips the question. Undo brings
-- the old contents back.
local function reload(ctx, ask, path)
  local buf = ctx.buffer
  if path == nil and buf:file_path() == nil then
    iota.message("reload: the buffer has no file")
    return
  end
  if ask and buf:is_modified() and not iota.buffer.is_transient(buf) then
    local answer = iota.prompt("discard unsaved changes to " .. iota.buffer.name(buf) .. "? (y/n) ")
    if answer == nil or not answer:match("^%s*[yY]") then
      iota.message("reload: cancelled")
      return
    end
  end
  local status, err = iota.buffer.reload(ctx, buf, { force = true, path = path })
  if err then
    iota.message(err.message)
    return
  end
  iota.status(status)
end
-- The path is declared for the signature; the discard question above is a
-- confirmation (docs/commands.org), not a parameter.
local reload_params = { { "path", type = "path", optional = true } }
iota.command.define("reload", function(ctx, path) reload(ctx, true, path) end,
  { desc = "Reload the file into this buffer in place, asking before discarding changes", params = reload_params })
iota.command.define("reload!", function(ctx, path) reload(ctx, false, path) end,
  { desc = "Reload the file into this buffer in place, discarding changes", params = reload_params })

-- Auto-indents when a language is attached; a plain newline otherwise
-- (docs/treesitter.org). Both behaviors are paradigm-neutral.
iota.keymap.base["<cr>"]    = { run = function(ctx) iota.syntax.newline_and_indent(ctx) end,
  desc = "Insert a newline, indenting it when a language is attached" }
iota.keymap.base["<tab>"]   = { run = function(ctx) ctx.view:insert("\t", { coalesce = true }) end,
  desc = "Insert a tab" }
iota.keymap.base["<bs>"]    = { run = function(ctx) ctx.view:delete_backward() end,
  desc = "Delete the character before the caret" }
iota.keymap.base["<del>"]   = { run = function(ctx) ctx.view:delete_forward() end,
  desc = "Delete the character after the caret" }
iota.keymap.base["<left>"]  = { run = function(ctx) ctx.view:move("left") end, desc = "Move left" }
iota.keymap.base["<right>"] = { run = function(ctx) ctx.view:move("right") end, desc = "Move right" }
iota.keymap.base["<up>"]    = { run = function(ctx) ctx.view:move("up") end, desc = "Move up a line" }
iota.keymap.base["<down>"]  = { run = function(ctx) ctx.view:move("down") end, desc = "Move down a line" }
iota.keymap.base["<home>"]  = { run = function(ctx) ctx.view:move("line_start") end,
  desc = "Move to the start of the line" }
iota.keymap.base["<end>"]   = { run = function(ctx) ctx.view:move("line_end") end,
  desc = "Move to the end of the line" }
-- Page motions: a full page is the view's row count, applied by
-- repeating the same single-line `view:move` primitive the arrow keys use (like
-- a counted `<down>`), so no new engine API is needed. Base has no
-- operator/motion framework to compose with, so it would gain nothing from the
-- closure motions that the vim package's C-f/C-b/C-d/C-u use. Where lines wrap,
-- a page is not a number of them (`iota.op.page_motion`).
local function page(ctx, down)
  local turned = iota.op.page_motion(ctx, down)
  if turned then return iota.op.move(ctx, turned) end
  for _ = 1, ctx.view:viewport().height do
    if not ctx.view:move(down and "down" or "up") then break end
  end
end
iota.keymap.base["<pagedown>"] = { run = function(ctx) page(ctx, true) end, desc = "Move down a page" }
iota.keymap.base["<pageup>"] = { run = function(ctx) page(ctx, false) end, desc = "Move up a page" }
iota.keymap.base["C-s"]     = { run = "save" }
-- Help is reachable with no package loaded (docs/help.org): the key every
-- platform's menus use for it.
iota.keymap.base["<f1>"]    = { run = "help" }
-- Completion (docs/completion.org): trigger-or-cycle on one key. With a
-- session open the completion-category layer handles these first; here they
-- open the menu. Base stays manual, with no auto-popup.
iota.keymap.base["C-n"]     = { run = "completion-next" }
iota.keymap.base["C-p"]     = { run = "completion-prev" }
-- Global cancel (docs/async-loop.org): drop pending background commands. Which
-- key means "cancel" is package policy; the neutral base picks C-g.
iota.keymap.base["C-g"]     = { run = "cancel" }
-- CUA-style undo/redo: paradigm-neutral defaults a package may rebind.
iota.keymap.base["C-z"]     = { run = function(ctx) ctx.view:undo() end, desc = "Undo" }
iota.keymap.base["C-y"]     = { run = function(ctx) ctx.view:redo() end, desc = "Redo" }
