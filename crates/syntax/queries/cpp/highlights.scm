; Kestrel C++ highlight query (hand-written for kestrel-core, issue #33).
;
; Written against the node kinds of the MIT tree-sitter-cpp grammar
; (tree-sitter/tree-sitter-cpp); no query files were copied from any
; editor (see LICENSING.md). Broad captures come first; specific ones
; later so they win ties on the same range (see highlight.rs).

; Comments and literals
(comment) @comment

[
  (string_literal)
  (concatenated_string)
  (system_lib_string)
  (raw_string_literal)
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

(placeholder_type_specifier) @type.builtin

(type_identifier) @type

; Names (broad first)
(identifier) @variable

(namespace_identifier) @module

(function_definition
  declarator: (function_declarator
    declarator: (identifier) @function))

(function_definition
  declarator: (function_declarator
    declarator: (field_identifier) @function))

(function_definition
  declarator: (function_declarator
    declarator: (qualified_identifier
      name: (identifier) @function)))

; Member access is a property unless called (the function.call
; patterns below come later and win that tie).
(field_expression
  field: (field_identifier) @property)

(field_initializer
  (field_identifier) @property)

(call_expression
  function: (identifier) @function.call)

(call_expression
  function: (field_expression
    field: (field_identifier) @function.call))

(call_expression
  function: (template_function
    name: (identifier) @function.call))

(call_expression
  function: (qualified_identifier
    name: (identifier) @function.call))

(parameter_declaration
  declarator: (identifier) @variable.parameter)

(parameter_declaration
  declarator: (reference_declarator
    (identifier) @variable.parameter))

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

(this) @variable.parameter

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

(access_specifier) @keyword

(storage_class_specifier) @keyword

(type_qualifier) @keyword

; Keywords
[
  "class"
  "struct"
  "union"
  "enum"
  "namespace"
  "template"
  "typename"
  "virtual"
  "friend"
  "explicit"
  "mutable"
  "constexpr"
  "consteval"
  "constinit"
  "using"
  "typedef"
  "static"
  "extern"
  "inline"
  "noreturn"
  "_Noreturn"
  "thread_local"
  "operator"
  "new"
  "delete"
  "override"
  "final"
  "concept"
  "requires"
  "co_await"
  "co_yield"
  "sizeof"
  "alignof"
  "decltype"
  "static_assert"
  "noexcept"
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
  "try"
  "catch"
  "throw"
  "co_return"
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
  "<=>"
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
  "->*"
  ".*"
  "::"
  "."
  "?"
  ":"
] @operator
