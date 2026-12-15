; Kestrel Swift highlight query (hand-written for kestrel-core, issue #33).
;
; Written against the node kinds of the MIT tree-sitter-swift grammar
; (alex-pinkus/tree-sitter-swift); no query files were copied from any
; editor (see LICENSING.md). Broad captures come first; specific ones
; later so they win ties on the same range (see highlight.rs).

; Comments and literals
[
  (comment)
  (multiline_comment)
] @comment

[
  (line_string_literal)
  (multi_line_string_literal)
  (raw_string_literal)
] @string

(str_escaped_char) @string.escape

[
  (integer_literal)
  (real_literal)
  (hex_literal)
  (bin_literal)
  (oct_literal)
] @number

(boolean_literal) @constant.builtin

(nil_literal) @constant.builtin

; Types. Swift's grammar uses type_identifier for builtin and user
; types alike (Int vs Counter), so both take @type.
(type_identifier) @type

; Names (broad first)
(simple_identifier) @variable

; Member access is a property unless the navigation is called (the
; function.call pattern below comes later and wins that tie).
(navigation_expression
  suffix: (navigation_suffix
    suffix: (simple_identifier) @property))

(value_argument
  name: (value_argument_label) @property)

(function_declaration
  name: (simple_identifier) @function)

(call_expression
  (simple_identifier) @function.call)

(call_expression
  (navigation_expression
    suffix: (navigation_suffix
      suffix: (simple_identifier) @function.call))
  (call_suffix))

(parameter
  name: (simple_identifier) @variable.parameter)

(property_declaration
  name: (pattern
    bound_identifier: (simple_identifier) @variable))

(enum_entry
  name: (simple_identifier) @constant)

(import_declaration
  (identifier
    (simple_identifier) @module))

(attribute
  (user_type
    (type_identifier) @attribute))

(self_expression) @variable.parameter

; Keywords
[
  "func"
  "let"
  "var"
  "struct"
  "class"
  "enum"
  "protocol"
  "extension"
  "actor"
  "typealias"
  "associatedtype"
  "import"
  "init"
  "deinit"
  "subscript"
  "operator"
  "precedencegroup"
  "static"
  "final"
  "private"
  "fileprivate"
  "internal"
  "public"
  "open"
  "override"
  "weak"
  "unowned"
  "lazy"
  "mutating"
  "nonmutating"
  "indirect"
  "convenience"
  "required"
  "optional"
  "some"
  "any"
  "async"
  "await"
  "try"
  "as"
  "is"
  "in"
  "inout"
  "borrowing"
  "consuming"
  "copy"
  "macro"
] @keyword

[
  "if"
  "guard"
  "switch"
  "case"
  "for"
  "while"
  "repeat"
  "do"
  "return"
  "break"
  "continue"
  "fallthrough"
  "yield"
] @keyword.control

; In this grammar else/default/catch/throw are named nodes, not
; anonymous tokens, so they cannot appear in the token alternation.
[
  (else)
  (default_keyword)
  (catch_keyword)
  (throw_keyword)
] @keyword.control

; `where` is a named node in this grammar, like else/default above.
(where_keyword) @keyword

; Operators
(custom_operator) @operator

(bang) @operator

[
  "+"
  "-"
  "*"
  "/"
  "%"
  "="
  "=="
  "!="
  "==="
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
  "+="
  "-="
  "*="
  "/="
  "%="
  "->"
  "..."
  "..<"
  "??"
  "?"
  "."
] @operator
