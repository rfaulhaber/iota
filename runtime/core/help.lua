-- iota standard library (core): the help system (docs/documentation_and_polish.org §3).
--
-- Help is read at run time from the registries (commands, settings, the
-- keymaps, modes, hooks) and from nowhere else (DP-1). The manual's tables
-- are generated from the same data, so nothing here embeds prose. `help` is
-- the single entry point (DP-3): it shows the index with no argument and
-- apropos with one. `describe-command` is the unit of help (DP-4), and
-- `list-bindings`, `list-modes` and `list-hooks` are browsers like the ones in
-- introspect.lua. Every page is plain text in the shared results window
-- (DP-10), and `<cr>` on a row describes the item under it.

iota.help = iota.help or {}

-- The URL of the manual.
iota.help.manual_url = "https://github.com/rfaulhaber/iota/tree/main/docs/manual"

-- The commands that open a command line: the neutral one by name, emacs's
-- and vim's. The index looks their keys up to say how the command line is
-- reached in the active package. Nothing else about them is special.
local COMMAND_LINE = { "command-line", "execute-extended-command", "ex" }

-- ── Shared ───────────────────────────────────────────────────────────

local function joined(tokens)
  return table.concat(tokens, " ")
end

local function sorted_keys(t)
  local keys = {}
  for k in pairs(t) do keys[#keys + 1] = k end
  table.sort(keys)
  return keys
end

-- Case-insensitive substring match; a nil haystack never matches.
local function matches(text, query)
  return text ~= nil and text:lower():find(query, 1, true) ~= nil
end

-- The package the user is using: the last one loaded, or none when only
-- the base keymap is loaded (`iota.__packages` is the loaders' record).
local function active_package()
  local packages = iota.__packages
  return packages and packages[#packages] or nil
end

-- Run a row's command where the user was, not in the results window: the
-- origin window when it is still on screen, else here (introspect.lua's
-- rule). The workspace is passed along so a refill that has to open a fresh
-- results buffer places it where the first one was.
local function origin_ctx(ctx, session)
  if session.origin_view and iota.window.focus_view(ctx, session.origin_view:id()) then
    return {
      client = ctx.client,
      view = session.origin_view,
      buffer = session.origin_buffer,
      state = session.origin_view:state(),
      workspace = ctx.workspace,
    }
  end
  return ctx
end

-- Fill the results window, called `name`, with `lines`, and route `<cr>`
-- through `rows`: line text → `{ kind, name }`, resolved in the origin window.
local function show(ctx, name, lines, rows)
  local select = rows and function(sctx, session, line)
    -- The row handler gets the buffer line, newline and all.
    local row = rows[(line:gsub("\n$", ""))]
    if not row then
      iota.message("nothing to describe on this line")
      return
    end
    iota.help.__select(origin_ctx(sctx, session), row)
  end
  return iota.project.results_fill(ctx, lines, { name = name, on_select = select })
end

-- A binding's description: its own, else its command's (the K-3 rule).
local function desc_of(entry)
  if entry.desc then return entry.desc end
  if type(entry.run) == "string" and entry.run ~= "<function>" then
    local meta = iota.command.describe(entry.run)
    return meta and meta.desc or nil
  end
  return nil
end

-- The context to enumerate under: `ctx` with the view's *live* state. A
-- command submitted from the command line runs with the keystroke's ctx,
-- whose `state` is still `command-line` although the view has already
-- returned to its resting state; the page is about the resting state.
local function resting(ctx)
  return setmetatable({ state = ctx.view:state() }, { __index = ctx })
end

-- Every binding reachable from the root for `ctx`'s view, as rows of
-- `{ tokens, run, desc, origin, when }`: `continuations` (DP-5) walked
-- depth first, so a prefix that also runs something is both a row and a
-- subtree. The rows are exactly what which-key would show at each prefix.
function iota.help.bindings(ctx)
  ctx = resting(ctx)
  local rows = {}
  local function walk(prefix)
    for _, e in ipairs(iota.keymap.continuations(ctx, prefix)) do
      local tokens = {}
      for i, t in ipairs(prefix) do tokens[i] = t end
      tokens[#tokens + 1] = e.token
      if e.run ~= nil then
        rows[#rows + 1] = { tokens = tokens, run = e.run, desc = desc_of(e), origin = e.origin, when = e.when }
      end
      if e.more then walk(tokens) end
    end
  end
  walk({})
  return rows
end

-- One binding row: `C-x C-s  save — Save the buffer`, with a flag when the
-- binding would not run now.
local function binding_line(row)
  local parts = { joined(row.tokens), "  ", row.run }
  if row.desc then parts[#parts + 1] = " — " .. row.desc end
  if row.when == false then
    parts[#parts + 1] = "  (declined now)"
  elseif type(row.when) == "string" then
    parts[#parts + 1] = "  (" .. row.when .. ")"
  end
  return table.concat(parts)
end

-- The keys that run `name`, one per line, each with its origin, or a single
-- line saying that none do.
local function key_lines(ctx, name, indent)
  local lines = {}
  for _, b in ipairs(iota.keymap.bindings_for(ctx, name)) do
    lines[#lines + 1] = indent .. joined(b.tokens) .. "  (" .. b.origin .. ")"
  end
  if #lines == 0 then lines[1] = indent .. "(no key runs it)" end
  return lines
end

-- The keys that run any of `names`, joined on one line, for the index. A
-- sequence bound in two maps (a package's state and base both bind `<f1>`)
-- is one key to the user.
local function keys_summary(ctx, names)
  local keys, seen = {}, {}
  for _, name in ipairs(names) do
    for _, b in ipairs(iota.keymap.bindings_for(ctx, name)) do
      local seq = joined(b.tokens)
      if not seen[seq] then
        seen[seq] = true
        keys[#keys + 1] = seq
      end
    end
  end
  if #keys == 0 then return "none bound" end
  return table.concat(keys, ", ")
end

-- ── describe-command ─────────────────────────────────────────────────

-- The page for one command: description, source, signature, every key
-- that runs it with its origin (DP-6), `alias of` for an alias.
local function describe_command_lines(ctx, name)
  local meta = iota.command.describe(name)
  if meta == nil then return nil end
  local lines, rows = {}, {}
  if meta.alias then
    lines[#lines + 1] = name .. " — alias of " .. meta.alias
    local target = iota.command.describe(meta.alias) or {}
    if target.desc then lines[#lines + 1] = "  " .. target.desc end
    rows[lines[1]] = { kind = "command", name = meta.alias }
    name = meta.alias
    meta = target
  else
    local head = iota.command.signature(name)
    if meta.desc then head = head .. " — " .. meta.desc end
    lines[#lines + 1] = head
  end
  lines[#lines + 1] = "  source: " .. tostring(meta.source or "unknown")
  lines[#lines + 1] = "  keys:"
  for _, line in ipairs(key_lines(ctx, name, "    ")) do
    lines[#lines + 1] = line
    local tokens = line:match("^%s+(.-)  %(")
    if tokens then rows[line] = { kind = "keys", tokens = tokens } end
  end
  -- Closures bound by a package have no command name, so the reverse index
  -- cannot find them (DP-6). Say so when a package is loaded.
  if active_package() then
    lines[#lines + 1] = "  (a key bound to a closure rather than a command name is not listed)"
  end
  return lines, rows
end

iota.command.define("describe-command", function(ctx, name)
  local lines, rows = describe_command_lines(ctx, name)
  if lines == nil then
    iota.message("unknown command: " .. tostring(name))
    return
  end
  show(ctx, "Command: " .. name, lines, rows)
  iota.status(name)
end, {
  desc = "Describe a command: what it does, where it comes from, the keys that run it",
  params = { { "name", type = "command", prompt = "Describe command: " } },
})

-- ── describe-mode / list-modes ───────────────────────────────────────

-- How a mode decides it applies, in a line.
local function activation(spec)
  local act = spec.activate
  if act == nil then return "never (entered by hand)" end
  if type(act) == "function" then return "a predicate over the file" end
  local parts = {}
  if act.extensions then parts[#parts + 1] = "extensions " .. table.concat(act.extensions, ", ") end
  if act.shebang then parts[#parts + 1] = "shebang " .. act.shebang end
  return #parts > 0 and table.concat(parts, "; ") or "never"
end

-- The literal of a setting value for a mode line.
local function literal(value)
  if type(value) == "table" then
    return (iota.serialize(value):gsub("^return ", ""):gsub("\n$", ""))
  end
  return tostring(value)
end

-- The rows a mode's keybindings table holds, depth first.
local function mode_binding_lines(spec, indent)
  local lines = {}
  local function visit(node, path)
    if type(node) ~= "table" then return end
    if node.run ~= nil then
      local run = type(node.run) == "string" and node.run or "<function>"
      local line = indent .. joined(path) .. "  " .. run
      local desc = node.desc
      if desc == nil and type(node.run) == "string" then
        local meta = iota.command.describe(node.run)
        desc = meta and meta.desc or nil
      end
      if desc then line = line .. " — " .. desc end
      lines[#lines + 1] = line
    end
    local keys = {}
    for k in pairs(node) do
      if not iota.keymap.is_metadata(k) then keys[#keys + 1] = k end
    end
    table.sort(keys)
    for _, k in ipairs(keys) do
      local child = {}
      for i, t in ipairs(path) do child[i] = t end
      child[#child + 1] = k
      visit(node[k], child)
    end
  end
  visit(spec.keybindings, {})
  return lines
end

-- The page for one mode: category, description, activation, the settings
-- it sets, its bindings.
local function mode_lines(name, lines, rows)
  local spec = iota.mode.__defs[name]
  local head = name .. " (" .. tostring(spec.category) .. ")"
  if spec.desc then head = head .. " — " .. spec.desc end
  lines[#lines + 1] = head
  rows[head] = { kind = "mode", name = name }
  lines[#lines + 1] = "  activates on: " .. activation(spec)
  local settings = spec.settings
  if type(settings) == "table" and next(settings) ~= nil then
    local parts = {}
    for _, key in ipairs(sorted_keys(settings)) do
      parts[#parts + 1] = key .. " = " .. literal(settings[key])
    end
    lines[#lines + 1] = "  settings: " .. table.concat(parts, ", ")
  end
  if type(spec.keybindings) == "table" then
    lines[#lines + 1] = "  keys:"
    for _, line in ipairs(mode_binding_lines(spec, "    ")) do
      lines[#lines + 1] = line
      local tokens = line:match("^%s+(.-)  ")
      if tokens then rows[line] = { kind = "keys", tokens = tokens } end
    end
  end
end

iota.command.define("describe-mode", function(ctx, name)
  local lines, rows = {}, {}
  if name ~= nil then
    if iota.mode.__defs[name] == nil then
      iota.message("unknown mode: " .. tostring(name))
      return
    end
    mode_lines(name, lines, rows)
  else
    local active = iota.mode.active(ctx.buffer)
    if #active == 0 then
      iota.message("no mode is active on this buffer")
      return
    end
    for _, n in ipairs(active) do mode_lines(n, lines, rows) end
  end
  show(ctx, name and "Mode: " .. name or "Active modes", lines, rows)
  iota.status(name or (#lines .. " lines"))
end, {
  desc = "Describe the modes active on this buffer, or one mode by name",
  params = { { "name", optional = true } },
})

iota.command.define("list-modes", function(ctx)
  local active = {}
  for _, n in ipairs(iota.mode.active(ctx.buffer)) do active[n] = true end
  local lines, rows = {}, {}
  for _, name in ipairs(sorted_keys(iota.mode.__defs)) do
    local spec = iota.mode.__defs[name]
    local line = (active[name] and "* " or "  ") .. name .. " (" .. tostring(spec.category) .. ")"
    if spec.desc then line = line .. " — " .. spec.desc end
    lines[#lines + 1] = line
    rows[line] = { kind = "mode", name = name }
  end
  if #lines == 0 then
    iota.message("no modes are defined")
    return
  end
  show(ctx, "Modes", lines, rows)
  iota.status(#lines .. (#lines == 1 and " mode" or " modes") .. " (* active here)")
end, { desc = "List the modes; <cr> describes one" })

-- ── list-hooks ───────────────────────────────────────────────────────

local function hook_line(event)
  local line = event.name
  if event.desc then line = line .. " — " .. event.desc end
  if #event.payload > 0 then
    line = line .. "  (payload: " .. table.concat(event.payload, ", ") .. ")"
  end
  local handlers = #iota.hook.handlers(event.name)
  return line .. "  [" .. handlers .. (handlers == 1 and " handler]" or " handlers]")
end

iota.command.define("list-hooks", function(ctx)
  local lines, rows = {}, {}
  for _, event in ipairs(iota.hook.events()) do
    local line = hook_line(event)
    lines[#lines + 1] = line
    rows[line] = { kind = "hook", name = event.name }
  end
  -- Events that have handlers but no declaration are listed too, marked as
  -- undeclared.
  for _, name in ipairs(iota.hook.undeclared()) do
    local line = hook_line({ name = name, payload = {} }) .. "  (undeclared)"
    lines[#lines + 1] = line
    rows[line] = { kind = "hook", name = name }
  end
  show(ctx, "Hooks", lines, rows)
  iota.status(#lines .. (#lines == 1 and " hook" or " hooks"))
end, { desc = "List the hook events, their payloads and handler counts" })

-- ── list-bindings ────────────────────────────────────────────────────

iota.command.define("list-bindings", function(ctx)
  local by_origin, order = {}, {}
  for _, row in ipairs(iota.help.bindings(ctx)) do
    local group = by_origin[row.origin]
    if group == nil then
      group = {}
      by_origin[row.origin] = group
      order[#order + 1] = row.origin
    end
    group[#group + 1] = row
  end
  local lines, rows, count = {}, {}, 0
  for _, origin in ipairs(order) do
    lines[#lines + 1] = origin
    for _, row in ipairs(by_origin[origin]) do
      local line = "  " .. binding_line(row)
      lines[#lines + 1] = line
      rows[line] = { kind = "keys", tokens = joined(row.tokens) }
      count = count + 1
    end
  end
  if count == 0 then
    iota.message("no key is bound in this view")
    return
  end
  show(ctx, "Bindings", lines, rows)
  iota.status(count .. (count == 1 and " binding" or " bindings") .. " in state " .. tostring(ctx.view:state()))
end, { desc = "List every key reachable in this view, by origin; <cr> explains one" })

-- ── help ─────────────────────────────────────────────────────────────

local function count(t)
  local n = 0
  for _ in pairs(t) do n = n + 1 end
  return n
end

-- The index (DP-3): what this is, which package is loaded, how to reach
-- the command line and help from it, the registries' sizes, the manual.
local function index(ctx)
  local lines, rows = {}, {}
  local function add(line, row)
    lines[#lines + 1] = line
    if row then rows[line] = row end
  end
  add("iota " .. tostring(iota.version))
  add("package: " .. (active_package() or "none (the base keymap)"))
  add("command line: " .. keys_summary(ctx, COMMAND_LINE))
  add("help: " .. keys_summary(ctx, { "help" }))
  local commands = 0
  for _, name in ipairs(iota.command.definitions()) do
    local meta = iota.command.describe(name)
    if not (meta and meta.alias) then commands = commands + 1 end
  end
  add(string.format("%d commands · %d settings · %d bindings here · %d modes · %d hooks",
    commands, #iota.settings.definitions(), #iota.help.bindings(ctx),
    count(iota.mode.__defs), #iota.hook.events()))
  add("")
  add("help <word>            search commands, settings, keys, modes and hooks", { kind = "command", name = "help" })
  add("describe-command <name>  what a command does and the keys that run it", { kind = "command", name = "describe-command" })
  add("describe-key             what a key sequence does, pressed live", { kind = "command", name = "describe-key" })
  add("list-bindings            every key reachable in this view", { kind = "command", name = "list-bindings" })
  add("list-commands            the command registry", { kind = "command", name = "list-commands" })
  add("list-settings            the settings registry", { kind = "command", name = "list-settings" })
  add("list-modes               the modes; describe-mode for the active ones", { kind = "command", name = "list-modes" })
  add("list-hooks               the hook events", { kind = "command", name = "list-hooks" })
  add("")
  add("manual: " .. iota.help.manual_url)
  return lines, rows
end

-- Apropos (DP-3): a case-insensitive substring match over the names and
-- descriptions of commands, settings, the view's bindings, modes and hooks,
-- grouped by kind.
local function apropos(ctx, query)
  local q = query:lower()
  local lines, rows, found = {}, {}, 0
  local function group(title, items)
    if #items == 0 then return end
    lines[#lines + 1] = title
    for _, item in ipairs(items) do
      local line = "  " .. item.line
      lines[#lines + 1] = line
      rows[line] = item.row
      found = found + 1
    end
  end

  local commands = {}
  for _, name in ipairs(iota.command.definitions()) do
    local meta = iota.command.describe(name) or {}
    local desc = meta.desc
    if meta.alias then desc = "alias of " .. meta.alias end
    if matches(name, q) or matches(desc, q) then
      commands[#commands + 1] = {
        line = name .. (desc and (" — " .. desc) or ""),
        row = { kind = "command", name = name },
      }
    end
  end
  group("commands", commands)

  local settings = {}
  for _, name in ipairs(iota.settings.definitions()) do
    local def = iota.settings.describe(name)
    if matches(name, q) or matches(def.doc, q) then
      settings[#settings + 1] = {
        line = name .. (def.doc and (" — " .. def.doc) or ""),
        row = { kind = "setting", name = name },
      }
    end
  end
  group("settings", settings)

  local bindings = {}
  for _, row in ipairs(iota.help.bindings(ctx)) do
    local seq = joined(row.tokens)
    if matches(seq, q) or matches(row.run, q) or matches(row.desc, q) then
      bindings[#bindings + 1] = {
        line = binding_line(row) .. "  [" .. row.origin .. "]",
        row = { kind = "keys", tokens = seq },
      }
    end
  end
  group("keys", bindings)

  local modes = {}
  for _, name in ipairs(sorted_keys(iota.mode.__defs)) do
    local spec = iota.mode.__defs[name]
    if matches(name, q) or matches(spec.desc, q) then
      modes[#modes + 1] = {
        line = name .. " (" .. tostring(spec.category) .. ")" .. (spec.desc and (" — " .. spec.desc) or ""),
        row = { kind = "mode", name = name },
      }
    end
  end
  group("modes", modes)

  local hooks = {}
  for _, event in ipairs(iota.hook.events()) do
    if matches(event.name, q) or matches(event.desc, q) then
      hooks[#hooks + 1] = { line = hook_line(event), row = { kind = "hook", name = event.name } }
    end
  end
  group("hooks", hooks)

  return lines, rows, found
end

-- `<cr>` on a row: describe the item, in the origin window.
function iota.help.__select(ctx, row)
  if row.kind == "command" then
    iota.command.run(ctx, "describe-command", { row.name })
  elseif row.kind == "setting" then
    iota.command.run(ctx, "describe-setting", { row.name })
  elseif row.kind == "keys" then
    local tokens = {}
    for t in row.tokens:gmatch("%S+") do tokens[#tokens + 1] = t end
    iota.command.run(ctx, "describe-key", tokens)
  elseif row.kind == "mode" then
    iota.command.run(ctx, "describe-mode", { row.name })
  elseif row.kind == "hook" then
    local declared = iota.hook.__declared[row.name]
    local payload = declared and #declared.payload > 0 and table.concat(declared.payload, ", ") or "none"
    iota.message(row.name .. ": handlers " .. table.concat(iota.hook.handlers(row.name), ", ") .. "; payload " .. payload)
  end
end

iota.command.define("help", function(ctx, query)
  -- Every word typed is the query: `help describe command` finds both.
  local words = {}
  for i, word in ipairs(ctx.args or {}) do words[i] = word end
  if query ~= nil and #words == 0 then words[1] = query end
  if #words == 0 then
    local lines, rows = index(ctx)
    show(ctx, "Help", lines, rows)
    iota.status("help: <cr> on a row opens it, q closes")
    return
  end
  local q = table.concat(words, " ")
  local lines, rows, found = apropos(ctx, q)
  if found == 0 then
    iota.message("help: nothing matches " .. q)
    return
  end
  show(ctx, "Help: " .. q, lines, rows)
  iota.status(found .. (found == 1 and " match for " or " matches for ") .. q)
end, {
  desc = "Open the help index, or search help for a word",
  params = { { "query", optional = true } },
})
iota.command.alias("apropos", "help")
