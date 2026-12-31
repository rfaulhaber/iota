; Indents query for Rust (docs/treesitter.org §8). Hand-written: the grammar
; crate ships no indents query. Vocabulary is the IN-2 v1 set:
; @indent.begin / @indent.branch / @indent.ignore.

[
  (block)
  (match_block)
  (declaration_list)
  (field_declaration_list)
  (ordered_field_declaration_list)
  (enum_variant_list)
  (field_initializer_list)
  (arguments)
  (parameters)
  (tuple_expression)
  (array_expression)
  (use_list)
] @indent.begin

; An unclosed construct parses as one flat ERROR (no block exists to count).
; When that ERROR spans the anchor, it contributes the level that keeps
; statements typed inside it indented (IN-7). It has no effect in balanced
; files.
(ERROR) @indent.begin

[
  "}"
  ")"
  "]"
] @indent.branch

; Auto-indent inside a string would change the string's contents.
[
  (string_literal)
  (raw_string_literal)
] @indent.ignore
