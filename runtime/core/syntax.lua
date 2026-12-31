-- iota standard library (core): syntax-tree introspection tools
-- (docs/treesitter.org §5).
--
-- Neutral commands over the buffer syntax surface, with no bindings and no
-- policy.
-- Language *detection* (extension → language) belongs to the mode/hook layer;
-- until that exists, attachment is explicit via `set-language`.

-- The name is prompted for when missing, and an empty answer detaches the
-- language. No grammar list reaches Lua yet, so nothing completes it.
iota.command.define("set-language", function(ctx, name)
  if name == "" then name = nil end
  ctx.buffer:set_language(name)
  iota.status(name and ("language: " .. name) or "language: none")
end, {
  desc = "Attach a language to the buffer",
  params = { { "name", prompt = "Language: " } },
})

-- ── Capture → group mapping (TS-2) ─────────────────────────────────────
--
-- Query capture names are grammar vocabulary; highlight groups are the
-- editor's theme vocabulary. Grammars disagree on capture naming (upstream
-- tree-sitter style `function.method` vs nvim style `method.call`), so the
-- normalization is data in the policy layer, not code in the engine. Users
-- and packages override by assigning into `iota.syntax.capture_groups`.
iota.syntax.capture_groups = {
  attribute = "attribute",
  boolean = "constant",
  comment = "comment",
  conditional = "keyword",
  constant = "constant",
  constructor = "type",
  escape = "string",
  field = "property",
  ["function"] = "function",
  keyword = "keyword",
  label = "label",
  method = "function",
  number = "number",
  operator = "operator",
  parameter = "variable",
  preproc = "keyword",
  property = "property",
  punctuation = "punctuation",
  ["repeat"] = "keyword",
  string = "string",
  -- json object keys (`{"k": …}`) have their own capture so they can be styled
  -- as keys, not string values; without this override the dotted fallback
  -- would resolve `string.special.key` to `string`.
  ["string.special.key"] = "property",
  -- markdown block vocabulary (nvim naming). The dotted fallback already
  -- covers `punctuation.special`/`punctuation.delimiter` (list/heading markers)
  -- → the themed `punctuation` group and `string.escape` → `string`; the
  -- `text.*` captures below resolve to no themed group without an entry.
  -- `@none` (code-fence interiors) is left unmapped so it renders unstyled
  -- until injections style it (TS-7).
  ["text.literal"] = "raw",
  ["text.reference"] = "link",
  ["text.title"] = "heading",
  ["text.uri"] = "link",
  -- markdown_inline vocabulary (TS-7): the injected inline layer captures
  -- emphasis/strong over paragraph interiors. `text.literal` (code spans),
  -- `text.uri`/`text.reference` (links) reuse the block entries above, and the
  -- inline `punctuation.delimiter`/`string.escape` resolve through the dotted
  -- fallback.
  ["text.emphasis"] = "emphasis",
  ["text.strong"] = "strong",
  type = "type",
  variable = "variable",
}

-- Resolve a capture name to a highlight group: exact name first, then
-- progressively strip trailing `.segment`s (`function.macro` → `function`,
-- `keyword.return` → `keyword`). `nil` when nothing matches; the caller
-- decides whether unmapped captures render unstyled or fall back.
function iota.syntax.group_for(capture)
  local name = capture
  while name do
    local group = iota.syntax.capture_groups[name]
    if group then return group end
    name = name:match("^(.*)%.[^.]+$")
  end
  return nil
end

-- ── Theme (TS-3, docs/treesitter.org §6.3) ───────────────────────────────
--
-- Highlight group → style spec. Like `capture_groups`, this is policy data:
-- users and packages override entries by assigning into the table. Specs are
-- `{ fg = "#rrggbb", bg = "#rrggbb", bold = true, italic = true,
-- underline = true, underline_color = "#rrggbb", strikethrough = true,
-- dim = true, reverse = true }`; `underline` also takes a kind string ("line",
-- "curl", "dotted", "dashed", "double"), with `true` meaning "line". `reverse`
-- swaps fg and bg, and `dim` then draws the text halfway to its background.
-- Changes take effect on the next `set-language`.
iota.syntax.theme = {
  attribute   = { fg = "#d19a66" },
  comment     = { fg = "#5c6370", italic = true },
  constant    = { fg = "#d19a66" },
  emphasis    = { italic = true },
  ["function"]= { fg = "#61afef" },
  heading     = { fg = "#e06c75", bold = true },
  keyword     = { fg = "#c678dd" },
  label       = { fg = "#e06c75" },
  link        = { fg = "#56b6c2", underline = true },
  number      = { fg = "#d19a66" },
  operator    = { fg = "#56b6c2" },
  property    = { fg = "#e06c75" },
  punctuation = { fg = "#848b98" },
  raw         = { fg = "#98c379" },
  string      = { fg = "#98c379" },
  strong      = { bold = true },
  type        = { fg = "#e5c07b" },
  variable    = { fg = "#e06c75" },
  -- Overlay groups (docs/search.org §5): resolved by name through
  -- `style_for_group`, never through captures. The current match inverts
  -- (dark text on the accent) so it stands out from the other matches.
  ["search.match"]   = { bg = "#3e4452" },
  ["search.current"] = { fg = "#282c34", bg = "#e5c07b" },
  -- The selection group (docs/keybinding_packages.org K-10): the server
  -- paints every non-collapsed cursor's span with it, last in the paint
  -- order, so a region looks the same in every client and over any search
  -- match it covers. It is a background, like the overlays, so syntax color
  -- is kept inside it.
  ["selection"]      = { bg = "#4b5263" },
  -- Diagnostic groups (docs/lsp.org §6): severity styles resolved once per
  -- publish through `iota.lsp.diagnostic_groups`. They are underlines, not
  -- backgrounds, because squiggles must coexist with syntax color, and search
  -- overlays paint over them.
  ["diagnostic.error"]   = { underline = "curl", underline_color = "#e06c75" },
  ["diagnostic.warning"] = { underline = "curl", underline_color = "#e5c07b" },
  ["diagnostic.info"]    = { underline = "curl", underline_color = "#56b6c2" },
  ["diagnostic.hint"]    = { underline = "dotted", underline_color = "#5c6370" },
  -- Change groups (docs/display.org DV-17): the fill of a changed line and
  -- the sign beside it. The background stays dark enough to read syntax color
  -- on, and only the sign takes the foreground.
  ["diff.added"]   = { fg = "#98c379", bg = "#2c3b2e" },
  ["diff.removed"] = { fg = "#e06c75", bg = "#43292e" },
  ["diff.changed"] = { fg = "#e5c07b", bg = "#3b3727" },
  -- Completion panel groups (docs/completion.org §4): resolved by name once
  -- per session open. Backgrounds, so panel rows read as a floating surface
  -- over the buffer; the selected row inverts to the accent, `matched` bolds
  -- the fuzzy-matched characters, `kind`/`detail` paint the columns.
  ["completion.label"]    = { fg = "#abb2bf", bg = "#3e4452" },
  ["completion.selected"] = { fg = "#282c34", bg = "#61afef" },
  ["completion.matched"]  = { fg = "#61afef", bg = "#3e4452", bold = true },
  ["completion.kind"]     = { fg = "#c678dd", bg = "#3e4452" },
  ["completion.detail"]   = { fg = "#979fad", bg = "#3e4452" },
  -- Generic panel groups (docs/documentation_and_polish.org DP-12): hover,
  -- signature help, the code-action pick and which-key paint through
  -- these. The engine falls back to the completion group each one shadows
  -- (text→label, selected, detail, key→kind) when a theme leaves them out.
  ["panel.text"]          = { fg = "#abb2bf", bg = "#3e4452" },
  ["panel.selected"]      = { fg = "#282c34", bg = "#61afef" },
  ["panel.detail"]        = { fg = "#979fad", bg = "#3e4452" },
  ["panel.key"]           = { fg = "#c678dd", bg = "#3e4452" },
}

-- Resolve one theme group *name* to its spec. This is the overlay path
-- (docs/search.org §5): `view:set_overlay` spans name groups directly, so no
-- capture vocabulary or `group_for` stripping applies. `nil` (unknown group)
-- degrades the span to unpainted, mirroring unmapped captures.
function iota.syntax.style_for_group(group)
  return iota.syntax.theme[group]
end

-- Resolve query capture names to theme specs in bulk. The engine calls this
-- once per language attach (one boundary crossing, HL-3) and interns the
-- result. Captures with no group or no themed group are omitted: they render
-- in the client's default style.
function iota.syntax.styles_for(captures)
  local out = {}
  for _, name in ipairs(captures) do
    local group = iota.syntax.group_for(name)
    local spec = group and iota.syntax.theme[group]
    if spec then out[name] = spec end
  end
  return out
end

-- ── Structural objects (TS-4, docs/treesitter.org §7) ────────────────────
--
-- Like `capture_groups`, node kinds are grammar vocabulary, so the mapping
-- from abstract objects ("function") to concrete kinds is policy data, per
-- language, user-extensible. `body` names the grammar field whose contents
-- an *inner* region selects. Packages (vim, emacs, …) build motions and
-- text objects over the helpers below; the core ships no bindings.
iota.syntax.objects = {
  rust = {
    ["function"] = { kinds = { function_item = true }, body = "body" },
  },
  lua = {
    ["function"] = {
      kinds = { function_declaration = true, function_definition = true },
      body = "body",
    },
  },
}

local function object_spec(buf, object)
  local lang = buf:language()
  local objects = lang and iota.syntax.objects[lang]
  return objects and objects[object] or nil
end

-- Search runs through the bulk query path, not a per-node handle walk (N-5):
-- the kind set becomes `[(kind_a) (kind_b)] @object` (sorted, so the string
-- is stable and the engine's per-(language, source) compile cache hits).
local function object_query(spec)
  local patterns = {}
  for kind in pairs(spec.kinds) do patterns[#patterns + 1] = "(" .. kind .. ")" end
  table.sort(patterns)
  return "[" .. table.concat(patterns, " ") .. "] @object"
end

-- The innermost enclosing object node at `at` (a handle), or nil when the
-- caret is outside any such object or no language/spec applies.
function iota.syntax.object_at(buf, at, object)
  local spec = object_spec(buf, object)
  if not spec then return nil end
  local node = buf:syntax_node(at)
  while node and not spec.kinds[node:kind()] do node = node:parent() end
  return node
end

-- Start offset of the nearest object beginning strictly after / before
-- `from`, or nil. Captures come back in start-byte order, so the first (or
-- last) qualifying hit is the answer.
function iota.syntax.next_object(buf, from, object)
  local spec = object_spec(buf, object)
  if not spec then return nil end
  local caps = buf:syntax_captures(object_query(spec), { from = from, to = buf:len_bytes() })
  for _, c in ipairs(caps) do
    if c.from > from then return c.from end
  end
  return nil
end

function iota.syntax.prev_object(buf, from, object)
  local spec = object_spec(buf, object)
  if not spec then return nil end
  local caps = buf:syntax_captures(object_query(spec), { from = 0, to = from })
  for i = #caps, 1, -1 do
    if caps[i].from < from then return caps[i].from end
  end
  return nil
end

-- The region the enclosing object covers, as an operator-ready
-- `{ from, to }`. `inner` selects the `body` field's named-children span
-- (the block's contents without its delimiters), falling back to the body,
-- then the whole node, when the grammar provides less.
function iota.syntax.object_region(buf, at, object, inner)
  local node = iota.syntax.object_at(buf, at, object)
  if not node then return nil end
  if inner then
    local spec = object_spec(buf, object)
    local body = spec.body and node:field(spec.body)
    if body then
      local count = body:child_count()
      if count > 0 then
        local from = body:child(1):range()
        local _, to = body:child(count):range()
        return { from = from, to = to }
      end
      node = body
    end
  end
  local from, to = node:range()
  return { from = from, to = to }
end

-- ── Indentation (TS-5, docs/treesitter.org §8) ───────────────────────────
--
-- Indent computation is policy over the bulk-query path (IN-1): one
-- point-ranged query per line returns the anchor's ancestor chain, and the
-- level is counted from `@indent.begin` containment (IN-3). What one level
-- *looks like* is per-language data users override, like `capture_groups`.
-- This table is the mode-less fallback beneath the `indent_width` setting
-- (E-3, S-5).
iota.syntax.indent_units = {
  rust = "    ",
  lua = "  ",
}

-- The `indent_width` setting (E-3). No default: an unset width falls through to
-- the language default in `indent_units`, which the neutral `:set-language`
-- path uses, and `set-option` or a mode's `settings.indent_width` can override
-- it.
--
-- The server decides indentation policy, and the client decides how a tab
-- *displays* (docs/documentation_and_polish.org DP-15). `tab_width` here is the
-- width the buffer's author assumes: it is what `describe-indent` reports and
-- what a mode or `init.lua` records for a file type. The clients' `--tab-width`
-- flag is the width the terminal or window paints. Both default to 8, the
-- width terminals, `cat`, `git diff` and gofmt assume, so a fresh install is
-- consistent. Settings are not on the wire, so the two can disagree.
-- `indent.use_tabs` makes one level one tab (gofmt's and a Makefile's model),
-- and `indent_width` still means spaces per level for buffers that indent with
-- spaces.
if iota.settings then
  iota.settings.define({
    name = "indent_width",
    type = "integer",
    doc = "spaces per indent level; overrides the language default",
    scope = "buffer",
  })
  iota.settings.define({
    name = "tab_width",
    type = "integer",
    default = 8,
    doc = "columns a tab in this buffer is written for; the clients paint tabs at their own --tab-width",
    scope = "buffer",
  })
  iota.settings.define({
    name = "indent.use_tabs",
    type = "boolean",
    default = false,
    doc = "indent with one tab per level instead of indent_width spaces",
    scope = "buffer",
  })
end

-- One indent level's whitespace for `buf`: a tab when `indent.use_tabs`,
-- else the resolved `indent_width` (as spaces) when set at any scope, else
-- the language default, else four spaces.
function iota.syntax.indent_unit(buf)
  if not iota.settings then
    return iota.syntax.indent_units[buf:language()] or "    "
  end
  if iota.settings.get("indent.use_tabs", { buffer = buf }) then return "\t" end
  local width = iota.settings.get("indent_width", { buffer = buf })
  if width then return (" "):rep(width) end
  return iota.syntax.indent_units[buf:language()] or "    "
end

-- `indent_unit` in human-readable form: "tab (8 columns)" or "4 spaces".
function iota.syntax.describe_unit(buf)
  local unit = iota.syntax.indent_unit(buf)
  if unit == "\t" then
    local width = iota.settings and iota.settings.get("tab_width", { buffer = buf }) or 8
    return string.format("tab (%d columns)", width)
  end
  return string.format("%d space%s", #unit, #unit == 1 and "" or "s")
end

-- A line's indent anchor: the byte offset of its first non-blank character
-- (end of content when blank). Returns the anchor, the line start, and
-- whether the line is blank.
local function indent_anchor(buf, line)
  local start = buf:line_to_byte(line)
  local col = buf:line(line):find("[^ \t\r\n]")
  if col then return start + col - 1, start, false end
  return start + buf:line_content_len(line), start, true
end

-- The IN-3 count at one probe position, for the line being indented.
-- Every capture intersecting [anchor, anchor+1] either contains the anchor
-- or starts exactly at it, so containment never needs a range check: a
-- begin/ignore node starting on an earlier line necessarily spans the
-- anchor, and a branch only counts when its token starts at the anchor.
-- Returns the level and how many captures were seen; nil for ignore.
local function count_level(buf, source, anchor, line)
  local caps = buf:syntax_captures(source, { from = anchor, to = anchor + 1 })
  local begin_lines, branch = {}, false
  for _, c in ipairs(caps) do
    local from_line = buf:byte_to_line(c.from)
    if from_line < line then
      if c.capture == "indent.begin" then
        -- Distinct start lines, not distinct nodes: `foo(|| {` opens the
        -- arguments and the closure block on one line but indents once.
        begin_lines[from_line] = true
      elseif c.capture == "indent.ignore" then
        return nil
      end
    elseif c.capture == "indent.branch" and c.from == anchor then
      branch = true
    end
  end
  local level = 0
  for _ in pairs(begin_lines) do level = level + 1 end
  if branch then level = level - 1 end
  return math.max(level, 0), #caps
end

-- Indent level for `line` (IN-3), or nil when the engine has no opinion:
-- no language, no bundled indents query, or the anchor sits inside an
-- `@indent.ignore` node that began on an earlier line.
--
-- A blank line that no capture reaches (typically the new line `<cr>` just
-- opened under an unclosed construct, which tree-sitter's error recovery
-- ends *before* the anchor) is counted again at the last content byte of the
-- nearest non-blank line above (IN-7). There an opener's begin-node starts on
-- that earlier line (+1), a bare closer branch-dedents, and a string yields
-- ignore.
function iota.syntax.indent_at(buf, line)
  local lang = buf:language()
  local source = lang and iota.syntax.indents_query(lang)
  if not source then return nil end
  local anchor, _, blank = indent_anchor(buf, line)
  local level, caps = count_level(buf, source, anchor, line)
  if level == nil or caps > 0 or not blank then return level end
  for probe_line = line - 1, 0, -1 do
    local text = buf:line(probe_line)
    local tail = text:find("[ \t\r\n]*$")
    if tail > 1 then
      local probe = buf:line_to_byte(probe_line) + tail - 2
      return (count_level(buf, source, probe, line))
    end
  end
  return level
end

-- Rewrite `line`'s leading whitespace to the computed level (IN-5): the
-- whole run (spaces, tabs, or a mix of both) is replaced with
-- `indent_unit(buf):rep(level)`, so the result is deterministic regardless
-- of what was there: a space-indented line in a `use_tabs` buffer comes out
-- in tabs, and a tab-indented one in a spaces buffer comes out in spaces.
-- Returns whether the buffer changed. Carets move by mark bias (IN-6): a
-- caret at line start is pushed past the inserted indent, one inside the old
-- run moves to the first non-blank.
function iota.syntax.reindent_line(buf, line)
  local level = iota.syntax.indent_at(buf, line)
  if not level then return false end
  local want = iota.syntax.indent_unit(buf):rep(level)
  local anchor, start = indent_anchor(buf, line)
  if buf:slice(start, anchor) == want then return false end
  if anchor > start then buf:delete(start, anchor) end
  if #want > 0 then buf:insert(start, want) end
  return true
end

-- Reindent every cursor's line, once per line however many cursors share
-- it. Line numbers are stable under reindentation (no newlines are added or
-- removed), so the order does not matter.
local function reindent_cursor_lines(ctx)
  local seen, lines = {}, {}
  for _, cur in ipairs(ctx.view:cursors()) do
    local line = ctx.buffer:byte_to_line(cur.head)
    if not seen[line] then
      seen[line] = true
      lines[#lines + 1] = line
    end
  end
  for _, line in ipairs(lines) do
    iota.syntax.reindent_line(ctx.buffer, line)
  end
end

iota.command.define("indent-line", function(ctx)
  reindent_cursor_lines(ctx)
end, { desc = "Reindent every cursor's line" })

-- Insert a newline, then reindent the lines the carets moved to (IN-6).
-- Reindenting *after* the newline is inserted means the branch rule sees the
-- token actually at line start: `<cr>` between `{` and `}` dedents the `}`
-- line instead of moving it inward. With no language, query, or opinion every
-- reindent is a no-op and this is a plain newline, so it is fit for the
-- neutral base `<cr>` binding.
function iota.syntax.newline_and_indent(ctx)
  ctx.view:insert("\n", { coalesce = true })
  reindent_cursor_lines(ctx)
end

iota.command.define("newline-and-indent", function(ctx)
  iota.syntax.newline_and_indent(ctx)
end, { desc = "Insert a newline and reindent" })

-- Report the caret line's computed indent on the status line. This is the
-- indent layer's counterpart of `describe-node` / `describe-captures`.
iota.command.define("describe-indent", function(ctx)
  local head
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then head = cur.head end
  end
  local line = ctx.buffer:byte_to_line(head)
  local level = iota.syntax.indent_at(ctx.buffer, line)
  if not level then
    iota.status("describe-indent: no opinion (no language, query, or inside a string)")
    return
  end
  iota.status(string.format("indent: level %d, unit %s",
    level, iota.syntax.describe_unit(ctx.buffer)))
end, { desc = "Show the computed indent level and unit at the cursor" })

-- Report the named-node chain at the primary caret (innermost first) on the
-- status line, like `treesit-inspect` or `:InspectTree`.
iota.command.define("describe-node", function(ctx)
  local head
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then head = cur.head end
  end
  local chain = ctx.buffer:syntax_node_at(head, nil, { ancestors = true })
  if not chain or #chain == 0 then
    iota.status("describe-node: no syntax tree (use set-language)")
    return
  end
  local parts = {}
  for i, node in ipairs(chain) do parts[i] = node.kind end
  iota.status(table.concat(parts, " > "))
end, { desc = "Show the syntax node chain at the cursor" })

-- Report the highlight captures covering the primary caret with their
-- resolved groups. This is the query layer's counterpart of `describe-node`.
iota.command.define("describe-captures", function(ctx)
  local lang = ctx.buffer:language()
  if not lang then
    iota.status("describe-captures: no syntax tree (use set-language)")
    return
  end
  local source = iota.syntax.highlights_query(lang)
  if not source then
    iota.status("describe-captures: no highlights query for " .. lang)
    return
  end
  local head
  for _, cur in ipairs(ctx.view:cursors()) do
    if cur.primary then head = cur.head end
  end
  local caps = ctx.buffer:syntax_captures(source, { from = head, to = head + 1 })
  local parts = {}
  for i, cap in ipairs(caps) do
    parts[i] = "@" .. cap.capture .. " → " .. (iota.syntax.group_for(cap.capture) or "?")
  end
  iota.status(#parts > 0 and table.concat(parts, ", ")
    or "describe-captures: none at caret")
end, { desc = "Show highlight captures at the cursor" })
