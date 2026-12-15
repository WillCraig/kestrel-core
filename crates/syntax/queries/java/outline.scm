; Kestrel Java outline query (hand-written for kestrel-core, issue #194).
; Node kinds are those of the MIT tree-sitter-java grammar; no query
; files were copied from any other editor (see LICENSING.md).
;
; Each pattern captures the declaration's name identifier as
; `@name.<kind>` and the whole declaration as `@range`; outline.rs
; pairs them into one symbol. Records reuse `class_body` (not a
; name-bearing kind here); compact constructors are `@name.constructor`.

(class_declaration
  name: (identifier) @name.class) @range

(interface_declaration
  name: (identifier) @name.interface) @range

(enum_declaration
  name: (identifier) @name.enum) @range

(record_declaration
  name: (identifier) @name.record) @range

(annotation_type_declaration
  name: (identifier) @name.annotation) @range

(method_declaration
  name: (identifier) @name.method) @range

(annotation_type_element_declaration
  name: (identifier) @name.method) @range

(constructor_declaration
  name: (identifier) @name.constructor) @range

(compact_constructor_declaration
  name: (identifier) @name.constructor) @range
