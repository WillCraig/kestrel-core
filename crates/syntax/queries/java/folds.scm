; Kestrel Java fold query (hand-written for kestrel-core, issues #36/#103).
; Node kinds are those of the MIT tree-sitter-java grammar; no query
; files were copied from any other editor (see LICENSING.md).
; Only nodes that can span lines produce a fold (see fold.rs).

[
  (block)
  (class_body)
  (interface_body)
  (enum_body)
  (switch_block)
  (array_initializer)
] @fold
