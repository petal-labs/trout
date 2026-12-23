; Scopes
[
  (source_file)
  (spec_body)
  (impl_body)
  (function_declaration)
  (ghost_function_declaration)
  (block)
  (for_expression)
  (while_expression)
  (async_scope_expression)
  (closure_expression)
  (quantifier_expression)
  (match_arm)
] @local.scope

; Definitions
(function_signature
  name: (identifier) @local.definition)

(named_parameter
  name: (identifier) @local.definition)

(generic_parameter
  name: (identifier) @local.definition)

(let_statement
  pattern: (identifier_pattern (identifier) @local.definition))

(let_statement
  pattern: (mut_identifier_pattern (identifier) @local.definition))

(pool_statement
  name: (identifier) @local.definition)

(for_expression
  var: (identifier) @local.definition)

(async_scope_expression
  scope_var: (identifier) @local.definition)

(quantifier_expression
  var: (identifier) @local.definition)

(struct_declaration
  name: (identifier) @local.definition)

(enum_declaration
  name: (identifier) @local.definition)

(type_alias_declaration
  name: (identifier) @local.definition)

(const_declaration
  name: (identifier) @local.definition)

; References
(identifier) @local.reference
