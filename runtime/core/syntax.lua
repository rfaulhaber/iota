-- iota standard library (core): syntax-tree introspection tools
-- (docs/treesitter.md §5).
--
-- Neutral commands over the buffer syntax surface — no bindings, no policy.
-- Language *detection* (extension → language) belongs to the mode/hook layer;
-- until that exists, attachment is explicit via `set-language`.

iota.command.define("set-language", function(ctx)
  local name = ctx.args and ctx.args[1]
  ctx.buffer:set_language(name)
  iota.status(name and ("language: " .. name) or "language: none")
end)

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
  type = "type",
  variable = "variable",
}

-- Resolve a capture name to a highlight group: exact name first, then
-- progressively strip trailing `.segment`s (`function.macro` → `function`,
-- `keyword.return` → `keyword`). `nil` when nothing matches — the caller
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

-- ── Theme (TS-3, docs/treesitter.md §6.3) ───────────────────────────────
--
-- Highlight group → style spec. Like `capture_groups`, this is policy data:
-- users and packages override entries by assigning into the table. Specs are
-- `{ fg = "#rrggbb", bg = "#rrggbb", bold = true, italic = true,
-- underline = true }`; changes take effect on the next `set-language`.
iota.syntax.theme = {
  attribute   = { fg = "#d19a66" },
  comment     = { fg = "#5c6370", italic = true },
  constant    = { fg = "#d19a66" },
  ["function"]= { fg = "#61afef" },
  keyword     = { fg = "#c678dd" },
  label       = { fg = "#e06c75" },
  number      = { fg = "#d19a66" },
  operator    = { fg = "#56b6c2" },
  property    = { fg = "#e06c75" },
  punctuation = { fg = "#848b98" },
  string      = { fg = "#98c379" },
  type        = { fg = "#e5c07b" },
  variable    = { fg = "#e06c75" },
}

-- Resolve query capture names to theme specs in bulk — the engine calls this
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

-- ── Structural objects (TS-4, docs/treesitter.md §7) ────────────────────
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
-- (the block's contents without its delimiters), degrading to the body,
-- then the whole node, when the grammar offers less.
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

-- Report the named-node chain at the primary caret (innermost first) on the
-- status line — the `treesit-inspect` / `:InspectTree` debugging lineage.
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
end)

-- Report the highlight captures covering the primary caret with their
-- resolved groups — the query layer's sibling of `describe-node`.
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
end)
