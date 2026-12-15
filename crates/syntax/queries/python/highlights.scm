; Kestrel Python highlight query (hand-written for kestrel-core, issue #34).
;
; Written against the node kinds of the MIT tree-sitter-python grammar
; (tree-sitter/tree-sitter-python); no query files were copied from any
; editor (see LICENSING.md). Broad captures come first; specific ones
; later so they win ties on the same range (see highlight.rs).

; Comments and literals
(comment) @comment

(string) @string

(escape_sequence) @string.escape

[
  (integer)
  (float)
] @number

[
  (true)
  (false)
  (none)
] @constant.builtin

; Names (broad first)
(identifier) @variable

(function_definition
  name: (identifier) @function)

(class_definition
  name: (identifier) @type)

(call
  function: (identifier) @function.call)

(attribute
  attribute: (identifier) @property)

(call
  function: (attribute
    attribute: (identifier) @function.call))

(parameters
  (identifier) @variable.parameter)

(typed_parameter
  (identifier) @variable.parameter)

(default_parameter
  name: (identifier) @variable.parameter)

(typed_default_parameter
  name: (identifier) @variable.parameter)

(lambda_parameters
  (identifier) @variable.parameter)

(keyword_argument
  name: (identifier) @property)

(import_statement
  name: (dotted_name
    (identifier) @module))

(import_from_statement
  module_name: (dotted_name
    (identifier) @module))

(decorator
  (identifier) @macro)

(decorator
  (attribute
    attribute: (identifier) @macro))

(decorator
  (call
    function: (identifier) @macro))

; Type annotations: `(type (identifier))` wrappers, optionally with a
; generic_type head. Placed after the boolean/none literals so a
; `-> None` annotation takes @type over @constant.builtin on the tie.
(type
  (identifier) @type)

(generic_type
  (identifier) @type)

; `int | None` annotations parse as a binary_operator under the type
; wrapper (unlike generic unions, which parse as union_type).
(type
  (binary_operator
    left: (identifier) @type))

(type
  (binary_operator
    right: (identifier) @type))

; `-> None` and `x: int | None` annotations: the none node would
; otherwise take @constant.builtin from the literals section.
(type
  (none) @type)

(type
  (binary_operator
    right: (none) @type))

; Keywords
[
  "def"
  "class"
  "import"
  "from"
  "as"
  "global"
  "nonlocal"
  "lambda"
  "with"
  "assert"
  "del"
  "pass"
  "async"
  "await"
  "yield"
  "type"
] @keyword

[
  "if"
  "elif"
  "else"
  "for"
  "while"
  "try"
  "except"
  "finally"
  "match"
  "case"
  "return"
  "break"
  "continue"
  "raise"
] @keyword.control

; Operators
[
  "and"
  "or"
  "not"
  "in"
  "is"
  "not in"
  "is not"
] @operator

[
  "+"
  "-"
  "*"
  "**"
  "/"
  "//"
  "%"
  "<<"
  ">>"
  "&"
  "|"
  "^"
  "~"
  "="
  "=="
  "!="
  "<"
  ">"
  "<="
  ">="
  "+="
  "-="
  "*="
  "/="
  "//="
  "%="
  "&="
  "|="
  "^="
  "<<="
  ">>="
  "**="
  "@"
  "@="
  ":="
  "->"
  "."
] @operator
