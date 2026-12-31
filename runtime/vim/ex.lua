-- iota vim package: the ex command line (docs/keybinding_packages.org).
--
-- Package policy over the neutral command-line state: `iota.vim.ex.parse` is
-- the `opts.parse` vim hands `iota.commandline.enter`, turning an ex line
-- into a command name and args (ranges, `:s/…/…/flags`, `:&`, `:N`, `q!`). The
-- commands below are the ones the ex grammar can reach that the neutral core
-- does not define. The vim package loads this file after its states; nothing
-- here touches the keymap.

iota.vim = iota.vim or {}
iota.vim.ex = iota.vim.ex or {}

-- ── Ranges ───────────────────────────────────────────────────────────────────
-- `%`, `N`, `.`, `$`, `'a`, each with optional `+N`/`-N` offsets, joined by
-- `,` (or `;`, treated the same). Lines are 1-based on the way in and
-- 0-based on the way out.

-- Consume one address at the head of `text`: returns the address record and
-- the remainder, or nil when `text` starts with no address.
local function take_address(text)
  local addr, rest
  local c = text:sub(1, 1)
  if c == "." then
    addr, rest = { kind = "dot" }, text:sub(2)
  elseif c == "$" then
    addr, rest = { kind = "last" }, text:sub(2)
  elseif c == "'" then
    local name = text:sub(2, 2)
    if name == "" then return nil, text end
    addr, rest = { kind = "mark", name = name }, text:sub(3)
  else
    local digits = text:match("^%d+")
    if digits then
      addr, rest = { kind = "line", line = tonumber(digits) }, text:sub(#digits + 1)
    elseif c == "+" or c == "-" then
      -- A bare offset is relative to the current line.
      addr, rest = { kind = "dot" }, text
    else
      return nil, text
    end
  end
  addr.offset = 0
  while true do
    local sign, digits = rest:match("^([%+%-])(%d*)")
    if not sign then break end
    local n = digits == "" and 1 or tonumber(digits)
    addr.offset = addr.offset + (sign == "+" and n or -n)
    rest = rest:sub(1 + #sign + #digits)
  end
  return addr, rest
end

-- The range text at the head of an ex line: `%`, one address, or two joined
-- by `,`/`;`. Returns the range record (or nil) and the remainder.
function iota.vim.ex.take_range(text)
  if text:sub(1, 1) == "%" then
    return { whole = true }, text:sub(2)
  end
  local first, rest = take_address(text)
  if not first then return nil, text end
  local sep = rest:sub(1, 1)
  if sep == "," or sep == ";" then
    local second, rest2 = take_address(rest:sub(2))
    if second then return { from = first, to = second }, rest2 end
    -- `N,` alone: vim reads the missing side as the current line.
    return { from = first, to = { kind = "dot", offset = 0 } }, rest:sub(2)
  end
  return { from = first, to = first }, rest
end

-- Resolve an address to a 0-based line in `ctx`'s buffer, or nil, err.
local function resolve_address(ctx, addr)
  local buf = ctx.buffer
  local last = iota.vim.last_line(buf)
  local line
  if addr.kind == "line" then
    line = addr.line - 1
  elseif addr.kind == "last" then
    line = last
  elseif addr.kind == "dot" then
    local cursors = ctx.view:cursors()
    local primary = cursors[1]
    for _, cur in ipairs(cursors) do if cur.primary then primary = cur end end
    line = buf:byte_to_line(primary.head)
    -- The caret may be typing on the empty line after a final newline.
    last = math.max(last, line)
  elseif addr.kind == "mark" then
    local at = iota.vim.mark_position and iota.vim.mark_position(ctx, addr.name)
    if not at then return nil, "E20: Mark not set" end
    line = buf:byte_to_line(at)
  end
  line = line + addr.offset
  if line < 0 or line > last then return nil, "E16: Invalid range" end
  return line
end

-- Resolve a range record to 0-based inclusive `from, to` lines.
function iota.vim.ex.resolve_range(ctx, range)
  if range == nil then
    local line = resolve_address(ctx, { kind = "dot", offset = 0 })
    return line, line
  end
  if range.whole then return 0, iota.vim.last_line(ctx.buffer) end
  local from, err = resolve_address(ctx, range.from)
  if not from then return nil, nil, err end
  local to, err2 = resolve_address(ctx, range.to)
  if not to then return nil, nil, err2 end
  if from > to then from, to = to, from end
  return from, to
end

-- ── The parse ────────────────────────────────────────────────────────────────
-- Returns `name, args` for `iota.command.run`. A range with no command is
-- `goto-line`; `s`/`substitute` and `&` take the range record and the unsplit
-- body; every other command gets the neutral split (a range before one
-- of those is an error, since none accepts it).

function iota.vim.ex.parse(line)
  local whole = line:match("^%s*(.*)$")
  local text = whole:match("^(.-)%s*$")
  if text == "" then return nil end
  local range, rest = iota.vim.ex.take_range(text)
  rest = rest:match("^%s*(.*)$")
  if rest == "" then
    if range then return "goto-line", { range = range } end
    return nil
  end
  -- What follows `:&` is flags alone (`:&&` keeps the last ones), never a
  -- pattern, so it does not go through the name's grammar.
  if rest:sub(1, 1) == "&" then
    return "s", { range = range, flags = rest:sub(2) }
  end
  -- The command name: letters with inner hyphens — every core command is
  -- reachable by name (`set-option`, `lsp-rename`) — optionally `!`-suffixed;
  -- or a lone symbol. A digit ends the name, so `:b2` stays `:b 2`.
  local name, body = rest:match("^(%a[%a%-]*!?)(.*)$")
  if not name then
    name, body = rest:match("^(%S+)(.*)$")
  end
  -- `:s-a-b-` is a substitute with `-` as its delimiter, not a command
  -- named `s-a-b-`.
  local head = name and name:match("^(%a+)")
  if head == "s" or head == "substitute" then
    -- The body keeps the line's trailing blanks, which are part of an
    -- unclosed pattern or replacement (`:s/,/, `).
    name, body = head, rest:sub(#head + 1) .. whole:sub(#text + 1)
  end
  if name == "s" or name == "substitute" then
    return "s", { range = range, body = body }
  end
  if range then
    return "ex-range-error", { name = name }
  end
  -- A file name may be typed vim's way, with its spaces escaped.
  return name, iota.command.split_args(name, body, { unescape = true })
end

-- The command that opens the ex line (docs/help.org): the `:` key binds it by
-- name, so help can say which key opens the line. From a visual state the
-- selection ends and becomes the range, as vim's `:` does: the line opens as
-- `:'<,'>`, which the mark addresses above resolve.
iota.command.define("ex", function(ctx)
  local opts = { parse = iota.vim.ex.parse }
  if iota.vim.leave_visual(ctx) then opts.line = "'<,'>" end
  iota.commandline.enter(ctx, ":", opts)
end, { desc = "Enter the ex command line" })

-- ── Substitute ───────────────────────────────────────────────────────────────

-- Split `/pat/rep/flags` on its (unescaped) delimiter: any non-alphanumeric,
-- non-blank character except `\`. Blanks before the delimiter are skipped, and
-- a missing trailing delimiter is fine. A body with no pattern in it is flags
-- alone, returned with a nil pattern.
local function split_substitute(body)
  body = body:match("^%s*(.*)$")
  local delim = body:sub(1, 1)
  if delim == "" or delim:match("[gciIn]") then return nil, nil, body end
  if delim == "\\" or delim:match("[%w%s]") then
    return nil, nil, nil, "E146: Regular expressions can't be delimited by letters"
  end
  local parts, current, i = {}, {}, 2
  while i <= #body and #parts < 2 do
    local c = body:sub(i, i)
    if c == "\\" and i < #body then
      current[#current + 1] = body:sub(i, i + 1)
      i = i + 2
    elseif c == delim then
      parts[#parts + 1] = table.concat(current)
      current = {}
      i = i + 1
    else
      current[#current + 1] = c
      i = i + 1
    end
  end
  if #parts < 2 then
    parts[#parts + 1] = table.concat(current)
    current = {}
  end
  local flags = table.concat(current) .. body:sub(i)
  return parts[1] or "", parts[2] or "", flags
end

-- Convert vim's replacement escapes to the engine's `$`-expansion: `&` and
-- `\0` are the whole match, `\1`–`\9` groups, `\&` a literal `&`, `\\` a
-- backslash, `\t` a tab, `\r` a line break in the buffer's own line ending;
-- a literal `$` is doubled. `\n` is a line break too, because vim's meaning,
-- a NUL byte, is never what someone typing it into a substitution wants.
local function convert_replacement(rep, eol)
  local out, i = {}, 1
  while i <= #rep do
    local c = rep:sub(i, i)
    if c == "\\" and i < #rep then
      local n = rep:sub(i + 1, i + 1)
      if n:match("%d") then out[#out + 1] = "${" .. n .. "}"
      elseif n == "&" then out[#out + 1] = "&"
      elseif n == "r" or n == "n" then out[#out + 1] = eol
      elseif n == "t" then out[#out + 1] = "\t"
      elseif n == "\\" then out[#out + 1] = "\\"
      else out[#out + 1] = n end
      i = i + 2
    elseif c == "&" then
      out[#out + 1] = "${0}"
      i = i + 1
    elseif c == "$" then
      out[#out + 1] = "$$"
      i = i + 1
    else
      out[#out + 1] = c
      i = i + 1
    end
  end
  return table.concat(out)
end

-- `text` as a regular expression that matches exactly it.
local function regex_literal(text)
  return (text:gsub("[\\%.%+%*%?%(%)|%[%]{}%^%$#&%-~]", "\\%0"))
end

-- Read `:s` flags. A leading `&` starts from `kept`, the last substitution's
-- flags, instead of from none; after it `g` and `c` turn off what was kept (as
-- in vim). `case` is nil until `i` or `I` sets it. Returns nil and the
-- character that is not a flag.
local function parse_flags(text, kept)
  text = text:match("^%s*(.*)$")
  local flags = {}
  if text:sub(1, 1) == "&" then
    for k, v in pairs(kept or {}) do flags[k] = v end
    text = text:sub(2)
  end
  for flag in text:gmatch("%S") do
    if flag == "g" then flags.global = not flags.global
    elseif flag == "c" then flags.confirm = not flags.confirm
    elseif flag == "i" then flags.case = "ignore"
    elseif flag == "I" then flags.case = "match"
    elseif flag == "n" then flags.count_only = true
    else return nil, flag end
  end
  return flags
end

-- The last substitution, for `:&`, a bare `:s` and `&`: its pattern, the opts
-- it was matched with before any case flag, the replacement as typed, and its
-- flags. One for the editor, as in vim.
local last_substitute = nil

local function substitute(ctx)
  local args = ctx.args or {}
  local pattern, replacement, flag_text, perr
  if args.flags then
    flag_text = args.flags
  else
    pattern, replacement, flag_text, perr = split_substitute(args.body or "")
  end
  if perr then iota.message(perr); return end
  local from, to, rerr = iota.vim.ex.resolve_range(ctx, args.range)
  if not from then iota.message(rerr); return end
  local flags, unknown = parse_flags(flag_text, last_substitute and last_substitute.flags)
  if not flags then
    iota.message("E488: Trailing characters: " .. unknown)
    return
  end

  local opts = { regex = true, case_insensitive = false, whole_word = false }
  if pattern == nil then
    if not last_substitute then
      iota.message("E33: No previous substitute regular expression")
      return
    end
    pattern, replacement = last_substitute.pattern, last_substitute.replacement
    opts = last_substitute.opts
  elseif pattern == "" then
    -- `:s//x/`: the last search pattern with its flags.
    local last = iota.search.last
    if not last or not last.pattern or #last.pattern == 0 then
      iota.message("E35: No previous regular expression")
      return
    end
    pattern = last.pattern
    if last.opts then
      opts.regex = last.opts.regex or false
      opts.case_insensitive = iota.search.__ignores_case(last)
      opts.whole_word = last.opts.whole_word or false
    end
  end
  last_substitute = { pattern = pattern, replacement = replacement, opts = opts, flags = flags }
  local ignore_case = opts.case_insensitive
  if flags.case then ignore_case = flags.case == "ignore" end

  local buf = ctx.buffer
  -- Always a regex search: a literal one inserts its replacement as it stands,
  -- without expanding what `&` and `\1` were converted to.
  local spec = {
    pattern = opts.regex and pattern or regex_literal(pattern),
    regex = true,
    case_insensitive = ignore_case,
    whole_word = opts.whole_word,
    first_per_line = not flags.global,
    by_line = true,
    in_range = {
      from = buf:line_to_byte(from),
      to = to + 1 < buf:len_lines() and buf:line_to_byte(to + 1) or buf:len_bytes(),
    },
  }
  -- The substitute pattern becomes the last search, so `n` continues it.
  iota.search.last = { pattern = pattern, opts = {
    regex = opts.regex, case_insensitive = ignore_case, whole_word = opts.whole_word,
  }, select = false }

  if flags.count_only then
    local matches, err = buf:find_all(spec)
    if not matches then iota.message("E486: " .. err.message); return end
    local lines, seen = 0, {}
    for _, m in ipairs(matches) do
      local l = buf:byte_to_line(m.from)
      if not seen[l] then seen[l] = true; lines = lines + 1 end
    end
    if #matches == 0 then iota.message("E486: Pattern not found: " .. pattern); return end
    iota.status(string.format("%d match%s on %d line%s", #matches, #matches == 1 and "" or "es",
      lines, lines == 1 and "" or "s"))
    return
  end

  replacement = convert_replacement(replacement, iota.vim.line_ending(buf, from))
  if flags.confirm then
    iota.search.replace_interactive(ctx, spec.pattern, replacement, spec)
    return
  end

  local count, err = iota.search.replace_all(buf, spec, replacement)
  if not count then iota.message("E486: " .. err.message); return end
  if count == 0 then
    iota.message("E486: Pattern not found: " .. pattern)
    return
  end
  iota.status(string.format("%d substitution%s", count, count == 1 and "" or "s"))
end

iota.command.define("s", substitute, { desc = "Substitute: [range]s/pattern/replacement/[flags], or repeat the last one" })

-- ── The rest of the ex vocabulary ────────────────────────────────────────────

iota.command.define("goto-line", function(ctx)
  local range = ctx.args and ctx.args.range
  local n = ctx.args and tonumber(ctx.args[1])
  local line, err
  if range then
    -- A bare `:3,5` lands on the range's last line (vim).
    local _, to, rerr = iota.vim.ex.resolve_range(ctx, range)
    line, err = to, rerr
  elseif n then
    line = math.max(0, math.min(n - 1, ctx.buffer:len_lines() - 1))
  else
    iota.message("usage: goto-line <n>")
    return
  end
  if not line then iota.message(err); return end
  local at = iota.text and iota.text.first_non_blank and iota.text.first_non_blank(ctx.buffer, line)
    or ctx.buffer:line_to_byte(line)
  if iota.jumps then iota.jumps.push(ctx) end
  ctx.view:set_selections({ { anchor = at, head = at } })
end, { desc = "Move to a line, given as a count or a range" })

iota.command.define("ex-range-error", function(ctx)
  iota.message("E481: No range allowed: " .. tostring(ctx.args and ctx.args.name))
end, { desc = "Report a range before a command that takes none" })

-- `:wq` and `:x` save then leave; `:x` only writes when the buffer changed.
-- The save parks on its write and resumes before the quit, so the file is
-- on disk before the session ends.
local function save_then_quit(ctx, path, only_if_modified)
  if not only_if_modified or ctx.buffer:is_modified() then
    local status, err = iota.io.save(ctx.view, path)
    if err then
      if err.code == "no_path" then
        iota.message("E32: No file name")
      else
        iota.status(err.message)
      end
      return
    end
    iota.hook.run("buffer-save", { view = ctx.view, buffer = ctx.buffer, path = ctx.buffer:file_path() })
    iota.status(status)
  end
  iota.quit(ctx)
end
local file_param = { { "path", type = "path", optional = true } }
iota.command.define("wq", function(ctx, path) save_then_quit(ctx, path, false) end,
  { desc = "Save and leave", params = file_param })
iota.command.define("x", function(ctx, path) save_then_quit(ctx, path, true) end,
  { desc = "Save if changed, then leave", params = file_param })
iota.command.define("q!", function(ctx) iota.quit(ctx, { force = true }) end, { desc = "Leave without saving" })
-- `:w!` answers the changed-on-disk question up front (docs/async-loop.org).
iota.command.define("w!", function(ctx, path)
  iota.command.run(ctx, "save", { path, force = true })
end, { desc = "Save the buffer, overwriting a file that changed on disk", params = file_param })
iota.command.define("noh", function(ctx) iota.command.run(ctx, "search-clear", {}) end, { desc = "Clear the search highlight" })
-- Buffers: the neutral switcher under vim's spellings.
iota.command.define("e!", function(ctx, path) iota.command.run(ctx, "reload!", { path }) end,
  { desc = "Reload the file, discarding changes", params = file_param })
local buffer_param = { "name", type = "buffer", optional = true }
local kill_params = { buffer_param, { "force", type = "choice", choices = { "!" }, optional = true } }
iota.command.define("b", function(ctx) iota.command.run(ctx, "buffer", ctx.args) end,
  { desc = "Show a buffer by number or name", params = { buffer_param } })
iota.command.define("bn", function(ctx) iota.command.run(ctx, "buffer-next", {}) end, { desc = "Show the next buffer" })
iota.command.define("bp", function(ctx) iota.command.run(ctx, "buffer-prev", {}) end, { desc = "Show the previous buffer" })
iota.command.define("bN", function(ctx) iota.command.run(ctx, "buffer-prev", {}) end, { desc = "Show the previous buffer" })
iota.command.define("bd", function(ctx) iota.command.run(ctx, "kill-buffer", ctx.args) end,
  { desc = "Close a buffer by number or name", params = kill_params })
-- The bang alone means the focused buffer. A name is looked up here, since
-- after it `kill-buffer` could take the bang for the name's end.
local function kill_discarding(ctx)
  local name = ctx.args and ctx.args[1]
  if not name then return iota.command.run(ctx, "kill-buffer", { "!" }) end
  local buf, err = iota.buffer.resolve(name)
  if not buf then iota.message(err); return end
  iota.command.run(ctx, "kill-buffer", { buf, "!" })
end
iota.command.define("bd!", kill_discarding,
  { desc = "Close a buffer by number or name, discarding changes", params = { buffer_param } })
iota.command.define("bdelete", function(ctx) iota.command.run(ctx, "kill-buffer", ctx.args) end,
  { desc = "Close a buffer by number or name", params = kill_params })
iota.command.define("bdelete!", kill_discarding,
  { desc = "Close a buffer by number or name, discarding changes", params = { buffer_param } })
iota.command.define("ls", function(ctx) iota.command.run(ctx, "list-buffers", {}) end, { desc = "List the open buffers" })
iota.command.define("buffers", function(ctx) iota.command.run(ctx, "list-buffers", {}) end, { desc = "List the open buffers" })
iota.command.define("nohlsearch", function(ctx) iota.command.run(ctx, "search-clear", {}) end, { desc = "Clear the search highlight" })
-- `:h` for `:help`; `:help` itself is the core command, argument and all.
iota.command.alias("h", "help")
