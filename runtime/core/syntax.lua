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
