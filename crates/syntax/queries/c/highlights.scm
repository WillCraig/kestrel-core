; Kestrel C highlight query (hand-written for kestrel-core, issue #33).
;
; Written against the node kinds of the MIT tree-sitter-c grammar
; (tree-sitter/tree-sitter-c); no query files were copied from any
; editor (see LICENSING.md). Broad captures come first; specific ones
; later so they win ties on the same range (see highlight.rs).

; Comments and literals
(comment) @comment

[
  (string_literal)
  (concatenated_string)
  (system_lib_string)
] @string

(escape_sequence) @string.escape

(char_literal) @character

(number_literal) @number

[
  (true)
  (false)
  (null)
] @constant.builtin

; Types
(primitive_type) @type.builtin

(sized_type_specifier) @type.builtin

(type_identifier) @type

; Names (broad first)
(identifier) @variable

(function_definition
  declarator: (function_declarator
    declarator: (identifier) @function))

(field_expression
  field: (field_identifier) @property)

(call_expression
  function: (identifier) @function.call)

(call_expression
  function: (field_expression
    field: (field_identifier) @function.call))

(parameter_declaration
  declarator: (identifier) @variable.parameter)

(parameter_declaration
  declarator: (pointer_declarator
    declarator: (identifier) @variable.parameter))

(parameter_declaration
  declarator: (array_declarator
    declarator: (identifier) @variable.parameter))

(field_declaration
  declarator: (field_identifier) @property)

(enumerator
  name: (identifier) @constant)

[
  (preproc_def
    name: (identifier) @macro)
  (preproc_function_def
    name: (identifier) @macro)
]

; Preprocessor directives
[
  "#include"
  "#define"
  "#if"
  "#ifdef"
  "#ifndef"
  "#elif"
  "#else"
  "#endif"
] @keyword

; Keywords
(storage_class_specifier) @keyword

(type_qualifier) @keyword

[
  "struct"
  "union"
  "enum"
  "typedef"
  "static"
  "extern"
  "auto"
  "register"
  "inline"
  "noreturn"
  "_Noreturn"
  "thread_local"
  "sizeof"
  "alignof"
  "_Alignof"
  "_Atomic"
  "asm"
  "__asm"
  "__asm__"
] @keyword

[
  "if"
  "else"
  "switch"
  "case"
  "default"
  "for"
  "while"
  "do"
  "return"
  "break"
  "continue"
  "goto"
] @keyword.control

; Operators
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
  "~"
  "<<"
  ">>"
  "++"
  "--"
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
  "->"
  "."
  "?"
  ":"
] @operator
