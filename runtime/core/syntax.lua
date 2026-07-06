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
