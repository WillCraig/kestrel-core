; Kestrel C++ fold query (hand-written for kestrel-core, issue #36).
; Node kinds are those of the MIT tree-sitter-cpp grammar; no query
; files were copied from any other editor (see LICENSING.md).

[
  (compound_statement)
  (field_declaration_list)
  (declaration_list)
  (enumerator_list)
  (initializer_list)
] @fold
