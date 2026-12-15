; Kestrel Swift fold query (hand-written for kestrel-core, issue #36).
; Node kinds are those of the MIT tree-sitter-swift grammar; no query
; files were copied from any other editor (see LICENSING.md).

[
  (function_body)
  (class_body)
  (enum_class_body)
  (protocol_body)
  (if_statement)
  (for_statement)
  (while_statement)
  (switch_statement)
  (lambda_literal)
  (array_literal)
] @fold
