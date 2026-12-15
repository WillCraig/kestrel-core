; Kestrel Java fold query (hand-written for kestrel-core, issues #36/#103/#195).
; Node kinds are those of the MIT tree-sitter-java grammar; no query
; files were copied from any other editor (see LICENSING.md).
; Only nodes that can span lines produce a fold (see fold.rs).
;
; Records reuse (class_body) for their body in this grammar, so
; record bodies fold without a dedicated entry. (argument_list) and
; (formal_parameters) mirror the Python/TypeScript fold queries.

[
  (block)
  (class_body)
  (interface_body)
  (enum_body)
  (switch_block)
  (array_initializer)
  (annotation_type_body)
  (constructor_body)
  (argument_list)
  (formal_parameters)
] @fold
