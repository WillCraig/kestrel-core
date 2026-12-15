; Kestrel TSX fold query (hand-written for kestrel-core, issue #36).
; Node kinds are those of the MIT tree-sitter-typescript TSX grammar;
; no query files were copied from any other editor (see LICENSING.md).

[
  (statement_block)
  (class_body)
  (interface_body)
  (enum_body)
  (switch_body)
  (array)
  (object)
  (formal_parameters)
  (arguments)
  (jsx_element)
] @fold
