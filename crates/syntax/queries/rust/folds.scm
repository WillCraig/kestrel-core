; Kestrel Rust fold query (hand-written for kestrel-core, issue #36).
; Node kinds are those of the MIT tree-sitter-rust grammar; no query
; files were copied from any other editor (see LICENSING.md).
; Only nodes that can span lines produce a fold (see fold.rs).

[
  (block)
  (declaration_list)
  (field_declaration_list)
  (match_block)
  (array_expression)
  (tuple_expression)
] @fold
