; Comments
(line_comment) @comment

; Literals
(string_literal) @string
(escape_sequence) @string.escape
(integer_literal) @number
(float_literal) @number.float
(boolean_literal) @boolean

; Attributes
(attribute
  "@" @attribute
  name: (identifier) @attribute)

; Stack pool & region annotations
(stack_pool_type) @type.builtin
(inline_region_annotation
  region: (identifier) @label)
(region_annotation
  "@" @label
  region: (identifier) @label)

; Effect clauses
(effect_clause "!" @punctuation.special)
(effect_spec
  name: (identifier) @type.qualifier
  arg: (identifier)? @variable.parameter)
(effect_type_arg
  "!" @punctuation.special
  name: (identifier) @type.qualifier)

; Verification & contract keywords (distinct highlight group)
[
  "req"
  "ens"
  "inv"
  "dec"
  "old"
  "forall"
  "exists"
  "ghost"
] @keyword.directive

; Control-flow keywords
[
  "if"
  "else"
  "match"
  "for"
  "while"
  "in"
  "return"
] @keyword.control

[
  (break_expression)
  (continue_expression)
] @keyword.control

; Async & concurrency keywords
[
  "async"
  "await"
  "scope"
] @keyword.coroutine

; MVS & pool keywords
[
  "let"
  "mut"
  "pool"
] @keyword.storage

(param_mode) @keyword.storage

; Declaration & module keywords
[
  "spec"
  "impl"
  "fn"
  "struct"
  "enum"
  "type"
  "const"
  "use"
  "trusted"
  "extern"
  "dyn"
  "as"
] @keyword

(visibility) @keyword
(public_use_declaration "pub" @keyword)

; Receiver
(self) @variable.builtin
(self_parameter "self" @variable.builtin)

; Builtin primitive types
((type_identifier) @type.builtin
  (#match? @type.builtin "^(bool|i8|i16|i32|i64|i128|isize|u8|u16|u32|u64|u128|usize|f32|f64|char|int|real|unit)$"))

; Builtin generic/pool/collection types
((type_identifier) @type.builtin
  (#match? @type.builtin "^(Self|Slice|Str|Bytes|Option|Result|Box|StackPool|SlotPool|SlicePool|ArenaPool|SharedPool|TaskPool|PoolFull|DetachedHandle|DetachedSpan)$"))

(type_identifier) @type

; Declarations
(function_signature
  name: (identifier) @function)

(struct_declaration
  name: (identifier) @type.definition)

(enum_declaration
  name: (identifier) @type.definition)

(enum_variant
  name: (identifier) @constructor)

(type_alias_declaration
  name: (identifier) @type.definition)

(const_declaration
  name: (identifier) @constant)

(generic_parameter
  name: (identifier) @type.parameter)

(named_parameter
  name: (identifier) @variable.parameter)

(field_declaration
  name: (identifier) @property)

(struct_literal_field
  name: (identifier) @property)

(field_expression
  field: (identifier) @property)

(call_expression
  callee: (identifier) @function.call)

(call_expression
  callee: (field_expression
    field: (identifier) @function.method.call))

(call_expression
  callee: (scoped_path
    (identifier) @function.call .))

(pool_statement
  name: (identifier) @variable)

; Operators
[
  "+"
  "-"
  "*"
  "/"
  "%"
  "+%"
  "-%"
  "*%"
  "+|"
  "-|"
  "*|"
  "+?"
  "-?"
  "*?"
  "=="
  "!="
  "<"
  "<="
  ">"
  ">="
  "&&"
  "||"
  "!"
  "~"
  "&"
  "^"
  "<<"
  ">>"
  ".."
  "="
  "+="
  "-="
  "*="
  "/="
  "->"
  "=>"
  "?"
] @operator

; Punctuation
[
  "("
  ")"
  "{"
  "}"
  "["
  "]"
] @punctuation.bracket

[
  ","
  "."
  ":"
  "::"
  ";"
  "|"
] @punctuation.delimiter

(binary_expression
  operator: "|" @operator)
