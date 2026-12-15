; Kestrel Java highlight query (hand-written for kestrel-core, issues #103/#395).
;
; Written against the node kinds of the MIT tree-sitter-java grammar
; (tree-sitter/tree-sitter-java); no query files were copied from any
; editor (see LICENSING.md). Broad captures come first; specific ones
; later so they win ties on the same range (see highlight.rs).
;
; `(identifier) @variable` must come before every other pattern that
; targets an identifier node: tie-breaking uses capture indices, which
; are assigned by each capture name's first occurrence in this file.

(identifier) @variable

; Comments and literals
[
  (line_comment)
  (block_comment)
] @comment

(string_literal) @string

(escape_sequence) @string.escape

(character_literal) @character

[
  (decimal_integer_literal)
  (hex_integer_literal)
  (octal_integer_literal)
  (binary_integer_literal)
  (decimal_floating_point_literal)
  (hex_floating_point_literal)
] @number

[
  (true)
  (false)
  (null_literal)
] @constant.builtin

; Types
[
  (integral_type)
  (floating_point_type)
  (boolean_type)
  (void_type)
] @type.builtin

(type_identifier) @type

; Names
(class_declaration
  name: (identifier) @type)

(interface_declaration
  name: (identifier) @type)

(enum_declaration
  name: (identifier) @type)

(constructor_declaration
  name: (identifier) @type)

(record_declaration
  name: (identifier) @type)

(compact_constructor_declaration
  name: (identifier) @type)

(annotation_type_declaration
  name: (identifier) @type)

(annotation_type_element_declaration
  name: (identifier) @function)

(method_declaration
  name: (identifier) @function)

(method_invocation
  name: (identifier) @function.call)

; Method references (`String::valueOf`, `this::run`): the trailing
; name is a call target whatever shape the receiver expression has.
(method_reference
  (_)
  "::"
  (identifier) @function.call)

(field_access
  field: (identifier) @property)

(field_declaration
  declarator: (variable_declarator
    name: (identifier) @property))

(enum_constant
  name: (identifier) @constant)

(formal_parameter
  name: (identifier) @variable.parameter)

(catch_formal_parameter
  name: (identifier) @variable.parameter)

(lambda_expression
  parameters: (identifier) @variable.parameter)

; Inferred multi-parameter lambdas (`(a, b) -> ...`): the grammar
; wraps the bare identifiers in (inferred_parameters), unlike the
; single-identifier and (formal_parameters) forms above.
(lambda_expression
  parameters: (inferred_parameters
    (identifier) @variable.parameter))

(this) @variable.parameter

; Annotations
(annotation
  name: (identifier) @attribute)

(marker_annotation
  name: (identifier) @attribute)

(annotation
  name: (scoped_identifier
    name: (identifier) @attribute))

(marker_annotation
  name: (scoped_identifier
    name: (identifier) @attribute))

; Annotation argument keys (`@Ann(value = "x")`).
(element_value_pair
  key: (identifier) @property)

; Packages and imports: colour every segment of the dotted name.
(package_declaration
  (scoped_identifier
    (identifier) @module))

(package_declaration
  (scoped_identifier
    (scoped_identifier
      (identifier) @module)))

(import_declaration
  (scoped_identifier
    (identifier) @module))

(import_declaration
  (scoped_identifier
    (scoped_identifier
      (identifier) @module)))

(import_declaration
  (scoped_identifier
    (scoped_identifier
      (scoped_identifier
        (identifier) @module))))

; Keywords
[
  "class"
  "interface"
  "enum"
  "public"
  "private"
  "protected"
  "static"
  "final"
  "abstract"
  "native"
  "synchronized"
  "transient"
  "volatile"
  "strictfp"
  "extends"
  "implements"
  "throws"
  "package"
  "import"
  "new"
  "sealed"
  "permits"
  "record"
  "module"
  "requires"
  "exports"
  "opens"
  "provides"
  "uses"
  "transitive"
  "to"
  "with"
] @keyword

(super) @keyword

[
  "if"
  "else"
  "for"
  "while"
  "do"
  "try"
  "catch"
  "finally"
  "return"
  "break"
  "continue"
  "throw"
  "switch"
  "case"
  "default"
  "yield"
  "assert"
  "when"
] @keyword.control

; Operators
[
  "instanceof"
  "+"
  "-"
  "*"
  "/"
  "%"
  "="
  "=="
  "!="
  "<"
  ">"
  "<="
  ">="
  "&&"
  "||"
  "!"
  "&"
  "|"
  "^"
  "~"
  "<<"
  ">>"
  ">>>"
  "+="
  "-="
  "*="
  "/="
  "%="
  "&="
  "|="
  "^="
  "<<="
  ">>="
  ">>>="
  "->"
  "::"
  "?"
] @operator
