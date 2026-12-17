; GDScript highlights for tree-sitter-gdscript (it ships no queries). Written for Dirigent; capture names are
; the ones `NAMES` in src/lib.rs knows. Earlier patterns win.

(comment) @comment
[(string) (string_name) (node_path) (get_node)] @string
(escape_sequence) @escape
(integer) @number
(float) @float
[(true) (false)] @boolean
(null) @constant

(function_definition name: (name) @function)
(signal_statement name: (name) @function)
(class_name_statement name: (name) @type)
(class_definition name: (name) @type)
(enum_definition name: (name) @type)
(const_statement name: (name) @constant)
(enumerator left: (identifier) @constant)
(type) @type
(annotation "@" @attribute (identifier) @attribute)
(typed_parameter (identifier) @variable.parameter)
(typed_default_parameter (identifier) @variable.parameter)
(default_parameter (identifier) @variable.parameter)
(parameters (identifier) @variable.parameter)
(call (identifier) @function)
(attribute_call (identifier) @method)
(base_call (identifier) @method)

((identifier) @variable.builtin (#eq? @variable.builtin "self"))
((identifier) @constant (#match? @constant "^[A-Z][A-Z0-9_]+$"))

[
  "and" "as" "await" "break" "class" "class_name" "const" "continue" "elif" "else" "enum" "export" "extends"
  "for" "func" "get" "if" "in" "is" "match" "not" "onready" "or" "pass" "return" "set" "setget" "signal" "var"
  "when" "while" "remote" "remotesync" "master" "mastersync" "puppet" "puppetsync"
  (static_keyword) (breakpoint_statement)
] @keyword

[
  "!" "!=" "%" "%=" "&" "&&" "&=" "*" "**" "**=" "*=" "+" "+=" "-" "-=" "->" "/" "/=" ":=" "<" "<<" "<<="
  "<=" "=" "==" ">" ">=" ">>" ">>=" "^" "^=" "|" "|=" "||" "~"
] @operator

["(" ")" "[" "]" "{" "}" "," ":" "." ";"] @punctuation
