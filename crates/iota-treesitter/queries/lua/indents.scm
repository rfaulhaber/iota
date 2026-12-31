; Indents query for Lua (docs/treesitter.org §8). Hand-written: the grammar
; crate ships no indents query. Vocabulary is the IN-2 v1 set:
; @indent.begin / @indent.branch / @indent.ignore.

[
  (function_declaration)
  (function_definition)
  (if_statement)
  (for_statement)
  (while_statement)
  (repeat_statement)
  (do_statement)
  (table_constructor)
  (arguments)
] @indent.begin

; An unclosed construct parses as one flat ERROR (no block exists to count).
; When that ERROR spans the anchor, it contributes the level that keeps
; statements typed inside it indented (IN-7). It has no effect in balanced
; files.
(ERROR) @indent.begin

; Keyword-delimited blocks: the closer (and mid-block branches like `else`)
; sits one level shallower than the body.
[
  "end"
  "else"
  "elseif"
  "until"
  "}"
  ")"
] @indent.branch

; Auto-indent inside a string would change the string's contents.
(string) @indent.ignore
