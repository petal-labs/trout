[
  (block)
  (spec_body)
  (impl_body)
  (struct_declaration)
  (enum_declaration)
  (extern_block)
  (match_expression)
  (parameter_list)
  (struct_literal)
  (array_literal)
  (tuple_expression)
] @indent.begin

[
  "}"
  ")"
  "]"
] @indent.end

[
  "}"
  ")"
  "]"
] @indent.branch

(contract_clause) @indent.align
(line_comment) @indent.ignore
