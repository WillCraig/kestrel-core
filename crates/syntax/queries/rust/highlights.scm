; Kestrel Rust highlight query (hand-written for kestrel-core, issue #10).
;
; Capture names are TextMate-style and map onto `kestrel_syntax::Scope`.
; This file is original work written against the node kinds of the MIT
; tree-sitter-rust grammar (tree-sitter-community/tree-sitter-rust);
; no query files were copied from any other editor.
;
; Ordering matters: for captures covering the exact same range, the
; capture defined later in the query wins (see `highlight.rs`). Broad
; captures therefore come first and specific ones after them.

; ---------------------------------------------------------------------------
; Comments and literals
; ---------------------------------------------------------------------------

; tree-sitter-rust 0.24 splits comments into line/block_comment nodes.
[
  (line_comment)
  (block_comment)
] @comment

(string_literal) @string

(raw_string_literal) @string

(escape_sequence) @string.escape

(char_literal) @character

(integer_literal) @number

(float_literal) @number

(boolean_literal) @constant.builtin

; ---------------------------------------------------------------------------
; Types and lifetimes
; ---------------------------------------------------------------------------

(primitive_type) @type.builtin

(type_identifier) @type

(lifetime) @lifetime

; ---------------------------------------------------------------------------
; Names. The broad identifier capture comes first so the specific
; contexts below win ties on the same range.
; ---------------------------------------------------------------------------

(identifier) @variable

(function_item
  name: (identifier) @function)

(call_expression
  function: (identifier) @function.call)

(call_expression
  function: (scoped_identifier
    name: (identifier) @function.call))

(const_item
  name: (identifier) @constant)

(static_item
  name: (identifier) @constant)

(enum_variant
  name: (identifier) @constant)

(mod_item
  name: (identifier) @module)

(macro_invocation
  macro: (identifier) @macro)

(macro_definition
  name: (identifier) @macro)

(parameter
  pattern: (identifier) @variable.parameter)

(self_parameter) @variable.parameter

(attribute
  (identifier) @attribute)

(field_identifier) @property

; ---------------------------------------------------------------------------
; Keywords
; ---------------------------------------------------------------------------

[
  "fn"
  "let"
  "pub"
  "struct"
  "enum"
  "trait"
  "impl"
  "mod"
  "use"
  "type"
  "const"
  "static"
  "union"
  "where"
  "unsafe"
  "async"
  "move"
  "ref"
  "dyn"
  "extern"
  "as"
] @keyword

; In tree-sitter-rust 0.24 `mut` is wrapped in a mutable_specifier node,
; and crate/super are named nodes rather than anonymous tokens.
(mutable_specifier) @keyword

(crate) @keyword

(super) @keyword

[
  "if"
  "else"
  "match"
  "for"
  "while"
  "loop"
  "return"
  "break"
  "continue"
  "in"
] @keyword.control

; ---------------------------------------------------------------------------
; Operators
; ---------------------------------------------------------------------------

[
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
  "<<"
  ">>"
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
  ".."
  "..="
  "->"
  "=>"
  "?"
] @operator
