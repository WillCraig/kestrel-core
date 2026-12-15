; Kestrel TSX highlight query (hand-written for kestrel-core, issue #34).
;
; This is the TypeScript query (queries/typescript/highlights.scm)
; plus the JSX section at the end, against the TSX grammar from the
; MIT tree-sitter-typescript crate; no query files were copied from
; any editor (see LICENSING.md). Keep the TypeScript patterns in
; sync with queries/typescript/highlights.scm. Broad captures come
; first; specific ones later so they win ties (see highlight.rs).

; Comments and literals
[
  (comment)
  (html_comment)
] @comment

[
  (string)
  (template_string)
] @string

(escape_sequence) @string.escape

(regex_pattern) @string

(number) @number

[
  (true)
  (false)
  (null)
  (undefined)
] @constant.builtin

; Types
(predefined_type) @type.builtin

; Names (broad first). NOTE: `@type` is deliberately introduced
; after `@variable` below: on the same node (an enum_declaration
; name is a plain identifier here), the capture whose name appears
; later in the query wins the tie (see highlight.rs).
(identifier) @variable

(type_identifier) @type

(property_identifier) @property

(function_declaration
  name: (identifier) @function)

(generator_function_declaration
  name: (identifier) @function)

(function_expression
  name: (identifier) @function)

(method_definition
  name: (property_identifier) @function)

(call_expression
  function: (identifier) @function.call)

(call_expression
  function: (member_expression
    property: (property_identifier) @function.call))

(required_parameter
  pattern: (identifier) @variable.parameter)

(optional_parameter
  pattern: (identifier) @variable.parameter)

(enum_declaration
  name: (identifier) @type)

(enum_body
  name: (property_identifier) @constant)

(enum_assignment
  name: (property_identifier) @constant)

(decorator
  (identifier) @macro)

(decorator
  (call_expression
    function: (member_expression
      property: (property_identifier) @macro)))

(decorator
  (call_expression
    function: (identifier) @macro))

(this) @variable.parameter

(super) @keyword

; Keywords
[
  "function"
  "class"
  "interface"
  "type"
  "enum"
  "namespace"
  "module"
  "import"
  "export"
  "from"
  "as"
  "const"
  "let"
  "var"
  "new"
  "typeof"
  "instanceof"
  "async"
  "await"
  "yield"
  "static"
  "public"
  "private"
  "protected"
  "readonly"
  "abstract"
  "declare"
  "implements"
  "extends"
  "get"
  "set"
  "accessor"
  "satisfies"
  "keyof"
  "infer"
  "is"
  "asserts"
  "of"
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
  "try"
  "catch"
  "finally"
  "throw"
  "with"
  "debugger"
] @keyword.control

; Operators
[
  "+"
  "-"
  "*"
  "/"
  "%"
  "**"
  "="
  "=="
  "==="
  "!="
  "!=="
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
  "++"
  "--"
  "+="
  "-="
  "*="
  "/="
  "%="
  "**="
  "&="
  "|="
  "^="
  "<<="
  ">>="
  ">>>="
  "&&="
  "||="
  "??="
  "=>"
  "?"
  "?."
  "??"
  "."
] @operator

; JSX (TSX grammar only). Tag names take @type: the grammar gives no
; syntactic way to tell a component (`<App/>`) from a host tag
; (`<div>`), and styling both alike keeps the vocabulary small.
; Attribute names are property_identifiers and already take @property
; from the broad pattern above; attribute strings take @string.
[
  (jsx_opening_element
    name: (identifier) @type)
  (jsx_closing_element
    name: (identifier) @type)
  (jsx_self_closing_element
    name: (identifier) @type)
]
