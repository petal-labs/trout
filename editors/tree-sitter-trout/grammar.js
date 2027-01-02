/// <reference types="tree-sitter-cli/dsl" />
// @ts-check
//
// Tree-sitter grammar for Trout (Spec v0.1 / v0.2).
// Covers all 40 reserved keywords, contracts (`req`/`ens`/`inv`/`dec`/`old`/`forall`/`exists`),
// `@stack` pool annotations and `@p` region qualifiers, explicit effect clauses (`! ...`),
// MVS parameter/argument modes (`mut`/`move`), `async scope`, and `trusted extern` FFI blocks.

const PREC = {
  CLOSURE: 1,
  QUANT: 1,
  RETURN: 1,
  OR: 2,
  AND: 3,
  CMP: 4,
  RANGE: 5,
  BIT_OR: 6,
  BIT_XOR: 7,
  BIT_AND: 8,
  ADD: 9,
  MUL: 10,
  CAST: 11,
  UNARY: 12,
  POSTFIX: 13,
};

/**
 * @param {RuleOrLiteral} rule
 */
function commaSep(rule) {
  return optional(commaSep1(rule));
}

/**
 * @param {RuleOrLiteral} rule
 */
function commaSep1(rule) {
  return seq(rule, repeat(seq(',', rule)), optional(','));
}

module.exports = grammar({
  name: 'trout',

  extras: $ => [
    /\s/,
    $.line_comment,
  ],

  externals: $ => [
    $._same_line_at,
    $._same_line_lbracket,
  ],

  word: $ => $.identifier,

  supertypes: $ => [
    $._top_item,
    $._statement,
    $._expression,
    $._type,
    $._pattern,
  ],

  conflicts: $ => [
    [$._non_struct_expression, $.struct_literal],
    [$.path, $.scoped_path],
    [$.import_path],
    [$.qualified_type_path, $._type_identifier],
    [$.qualified_type_path, $._non_struct_expression],
    [$._type_identifier, $._non_struct_expression],
    [$.tuple_type, $.tuple_expression],
    [$.scoped_path, $.qualified_type_path],
    [$.effect_clause],
  ],

  rules: {
    source_file: $ => repeat(choice(
      $.use_declaration,
      $.public_use_declaration,
      $._top_item,
    )),

    line_comment: _ => token(seq('//', /[^\n]*/)),

    // -------------------------------------------------------------------------
    // Imports & Paths
    // -------------------------------------------------------------------------

    public_use_declaration: $ => seq('pub', $.use_declaration),

    use_declaration: $ => seq(
      'use',
      field('path', alias($.import_path, $.path)),
      optional(choice(
        seq('as', field('alias', $.identifier)),
        seq('::', field('group', $.import_group)),
      )),
      optional(';'),
    ),

    import_path: $ => seq($.identifier, repeat(seq(choice('::', '.'), $.identifier))),

    import_group: $ => seq('{', $.import_member, repeat(seq(',', $.import_member)), optional(','), '}'),

    import_member: $ => seq(field('name', $.identifier), optional(seq('as', field('alias', $.identifier)))),

    path: $ => prec.right(seq(
      $.identifier,
      repeat(seq(choice('::', '.'), $.identifier)),
    )),

    scoped_path: $ => prec.right(seq(
      $.identifier,
      repeat1(seq('::', $.identifier)),
    )),

    // -------------------------------------------------------------------------
    // Attributes
    // -------------------------------------------------------------------------

    attribute: $ => seq(
      '@',
      field('name', $.identifier),
      optional(seq(
        '(',
        commaSep($._expression),
        ')',
      )),
    ),

    // -------------------------------------------------------------------------
    // Top-level Items
    // -------------------------------------------------------------------------

    _top_item: $ => choice(
      $.spec_declaration,
      $.impl_declaration,
      $.ghost_function_declaration,
      $.function_declaration,
      $.struct_declaration,
      $.enum_declaration,
      $.type_alias_declaration,
      $.const_declaration,
      $.extern_block,
    ),

    visibility: _ => seq('pub', optional(seq('(', 'package', ')'))),

    spec_declaration: $ => seq(
      repeat($.attribute),
      optional($.visibility),
      'spec',
      field('name', $.path),
      optional(field('generics', $.generic_parameters)),
      optional(seq(':', commaSep1($.path))),
      field('body', $.spec_body),
    ),

    spec_body: $ => seq(
      '{',
      repeat(choice(
        $.use_declaration,
        $.spec_member,
      )),
      '}',
    ),

    spec_member: $ => choice(
      $.ghost_function_declaration,
      $.function_signature_item,
      $.struct_declaration,
      $.enum_declaration,
      $.type_alias_declaration,
      $.const_declaration,
    ),

    function_signature_item: $ => seq(
      repeat($.attribute),
      optional($.visibility),
      $.function_signature,
    ),

    impl_declaration: $ => seq(
      repeat($.attribute),
      optional($.visibility),
      'impl',
      optional(field('generics', $.generic_parameters)),
      field('target', $.path),
      optional(field('arguments', $.type_arguments)),
      optional(seq('for', field('for_type', $._type))),
      field('body', $.impl_body),
    ),

    impl_body: $ => seq(
      '{',
      repeat(choice(
        $.use_declaration,
        $.ghost_function_declaration,
        $.function_declaration,
        $.const_declaration,
      )),
      '}',
    ),

    extern_block: $ => seq(
      repeat($.attribute),
      optional($.visibility),
      'trusted',
      'extern',
      field('abi', $.string_literal),
      '{',
      repeat(seq(
        optional($.visibility),
        $.function_signature,
      )),
      '}',
    ),

    ghost_function_declaration: $ => seq(
      repeat($.attribute),
      optional($.visibility),
      'ghost',
      $.function_signature,
      field('body', $.block),
    ),

    function_declaration: $ => seq(
      repeat($.attribute),
      optional($.visibility),
      $.function_signature,
      field('body', $.block),
    ),

    function_signature: $ => seq(
      'fn',
      field('name', $.identifier),
      optional(field('generics', $.generic_parameters)),
      field('parameters', $.parameter_list),
      optional(seq('->', field('return_type', $._type))),
      optional(field('effects', $.effect_clause)),
      repeat($.contract_clause),
    ),

    // -------------------------------------------------------------------------
    // Generics, Parameters, Effects, Contracts
    // -------------------------------------------------------------------------

    generic_parameters: $ => seq(
      '[',
      commaSep1($.generic_parameter),
      ']',
    ),

    generic_parameter: $ => seq(
      optional('!'),
      field('name', $.identifier),
      optional(seq(
        ':',
        $.path,
        repeat(seq('+', $.path)),
      )),
    ),

    parameter_list: $ => seq(
      '(',
      commaSep($.parameter),
      ')',
    ),

    parameter: $ => choice(
      $.self_parameter,
      $.named_parameter,
    ),

    param_mode: _ => choice('mut', 'move'),

    self_parameter: $ => seq(
      optional(field('mode', $.param_mode)),
      'self',
    ),

    named_parameter: $ => seq(
      optional(field('mode', $.param_mode)),
      field('name', $.identifier),
      ':',
      field('type', choice($.stack_pool_type, $._type)),
    ),

    stack_pool_type: _ => seq('@', 'stack'),

    effect_clause: $ => seq(
      '!',
      $.effect_spec,
      repeat(seq(',', $.effect_spec)),
    ),

    effect_spec: $ => prec.right(seq(
      field('name', $.identifier),
      optional(seq('(', field('arg', $.identifier), ')')),
    )),

    contract_clause: $ => seq(
      field('kind', choice('req', 'ens', 'inv', 'dec')),
      field('expr', $._non_struct_expression),
    ),

    // -------------------------------------------------------------------------
    // Structs, Enums, Type Aliases, Consts
    // -------------------------------------------------------------------------

    struct_declaration: $ => seq(
      repeat($.attribute),
      optional($.visibility),
      'struct',
      field('name', $.identifier),
      optional(field('generics', $.generic_parameters)),
      optional(field('region', $.region_annotation)),
      '{',
      repeat(choice(
        $.struct_invariant,
        $.field_declaration,
      )),
      '}',
    ),

    struct_invariant: $ => seq(
      'inv',
      field('expr', $._non_struct_expression),
    ),

    field_declaration: $ => seq(
      optional($.visibility),
      field('name', $.identifier),
      ':',
      field('type', $._type),
      optional(','),
    ),

    enum_declaration: $ => seq(
      repeat($.attribute),
      optional($.visibility),
      'enum',
      field('name', $.identifier),
      optional(field('generics', $.generic_parameters)),
      optional(field('region', $.region_annotation)),
      '{',
      repeat($.enum_variant),
      '}',
    ),

    enum_variant: $ => seq(
      field('name', $.identifier),
      optional(seq('(', commaSep($._type), ')')),
      optional(','),
    ),

    type_alias_declaration: $ => seq(
      repeat($.attribute),
      optional($.visibility),
      'type',
      field('name', $.identifier),
      optional(field('generics', $.generic_parameters)),
      optional(seq('=', field('target', $._type))),
    ),

    const_declaration: $ => seq(
      repeat($.attribute),
      optional($.visibility),
      'const',
      field('name', $.identifier),
      ':',
      field('type', $._type),
      '=',
      field('value', $._expression),
    ),

    // -------------------------------------------------------------------------
    // Types
    // -------------------------------------------------------------------------

    _type: $ => choice(
      $.array_type,
      $.tuple_type,
      $.dyn_type,
      $.function_type,
      $.named_type,
    ),

    array_type: $ => seq(
      '[',
      field('element', $._type),
      ';',
      field('length', $._expression),
      ']',
    ),

    tuple_type: $ => seq(
      '(',
      commaSep($._type),
      ')',
    ),

    dyn_type: $ => seq(
      'dyn',
      field('spec', $.path),
    ),

    function_type: $ => prec.right(seq(
      'fn',
      '(',
      commaSep(seq(optional(field('mode', 'mut')), $._type)),
      ')',
      optional(seq('->', field('return_type', $._type))),
      optional(field('effects', $.effect_clause)),
    )),

    named_type: $ => prec.right(seq(
      field('path', choice($._type_identifier, $.qualified_type_path)),
      optional(seq(
        field('arguments', $.type_arguments),
        optional(seq('.', field('member', $.identifier))),
      )),
      optional(field('region', $.inline_region_annotation)),
    )),

    qualified_type_path: $ => prec.right(seq(
      $.identifier,
      repeat1(seq(choice('::', '.'), $.identifier)),
    )),

    _type_identifier: $ => alias($.identifier, $.type_identifier),

    type_arguments: $ => seq(
      '[',
      commaSep1($.type_argument),
      ']',
    ),

    type_argument: $ => choice(
      $.effect_type_arg,
      $._type,
    ),

    effect_type_arg: $ => prec(1, seq('!', field('name', $.identifier))),

    // Same-line `@p` region annotation on types so a following `@attr` on a new line
    // is never mistakenly consumed as a region qualifier.
    inline_region_annotation: $ => seq(
      alias($._same_line_at, '@'),
      field('region', $.identifier),
    ),

    region_annotation: $ => seq(
      '@',
      field('region', $.identifier),
    ),

    // -------------------------------------------------------------------------
    // Blocks & Statements
    // -------------------------------------------------------------------------

    block: $ => seq(
      '{',
      repeat($._statement),
      '}',
    ),

    _statement: $ => choice(
      $.let_statement,
      $.pool_statement,
      $.assignment_statement,
      $.expression_statement,
    ),

    let_statement: $ => seq(
      'let',
      field('pattern', $._pattern),
      optional(seq(':', field('type', $._type))),
      '=',
      field('value', $._expression),
      optional(';'),
    ),

    pool_statement: $ => seq(
      'pool',
      field('name', $.identifier),
      '=',
      field('value', $._expression),
      optional(';'),
    ),

    assignment_statement: $ => seq(
      field('target', $._expression),
      field('operator', choice('=', '+=', '-=', '*=', '/=')),
      field('value', $._expression),
      optional(';'),
    ),

    expression_statement: $ => seq(
      $._expression,
      optional(';'),
    ),

    // -------------------------------------------------------------------------
    // Patterns
    // -------------------------------------------------------------------------

    _pattern: $ => choice(
      $.mut_identifier_pattern,
      $.wildcard_pattern,
      $.boolean_literal,
      $.negative_integer_pattern,
      $.integer_literal,
      $.tuple_pattern,
      $.pattern_variant,
      $.scoped_path,
      $.identifier_pattern,
    ),

    mut_identifier_pattern: $ => seq('mut', $.identifier),
    wildcard_pattern: _ => '_',
    negative_integer_pattern: $ => seq('-', $.integer_literal),

    tuple_pattern: $ => seq(
      '(',
      commaSep($._pattern),
      ')',
    ),

    pattern_variant: $ => seq(
      field('path', $.path),
      '(',
      commaSep($._pattern),
      ')',
    ),

    identifier_pattern: $ => $.identifier,

    // -------------------------------------------------------------------------
    // Expressions
    // -------------------------------------------------------------------------

    _expression: $ => choice(
      $.struct_literal,
      $._non_struct_expression,
    ),

    _non_struct_expression: $ => choice(
      $.integer_literal,
      $.float_literal,
      $.string_literal,
      $.boolean_literal,
      $.self,
      $.break_expression,
      $.continue_expression,
      $.return_expression,
      $.old_expression,
      $.quantifier_expression,
      $.if_expression,
      $.match_expression,
      $.for_expression,
      $.while_expression,
      $.async_scope_expression,
      $.closure_expression,
      $.block,
      $.tuple_expression,
      $.grouped_expression,
      $.array_literal,
      $.scoped_path,
      $.identifier,
      $.unary_expression,
      $.binary_expression,
      $.cast_expression,
      $.await_expression,
      $.field_expression,
      $.try_expression,
      $.call_expression,
      $.bracket_expression,
    ),

    self: _ => 'self',
    break_expression: _ => 'break',
    continue_expression: _ => 'continue',

    return_expression: $ => prec.right(PREC.RETURN, seq(
      'return',
      optional($._expression),
    )),

    old_expression: $ => seq(
      'old',
      '(',
      field('expr', $._expression),
      ')',
    ),

    quantifier_expression: $ => prec.right(PREC.QUANT, seq(
      field('kind', choice('forall', 'exists')),
      field('var', $.identifier),
      'in',
      field('domain', $._non_struct_expression),
      '=>',
      field('body', $._non_struct_expression),
    )),

    if_expression: $ => seq(
      'if',
      field('condition', $._non_struct_expression),
      field('consequence', $.block),
      optional(seq(
        'else',
        field('alternative', choice($.if_expression, $.block)),
      )),
    ),

    match_expression: $ => seq(
      'match',
      field('scrutinee', $._non_struct_expression),
      '{',
      repeat($.match_arm),
      '}',
    ),

    match_arm: $ => seq(
      field('pattern', $._pattern),
      '=>',
      field('body', $._expression),
      optional(','),
    ),

    for_expression: $ => seq(
      'for',
      field('var', $.identifier),
      'in',
      field('iterator', $._non_struct_expression),
      repeat($.contract_clause),
      field('body', $.block),
    ),

    while_expression: $ => seq(
      'while',
      field('condition', $._non_struct_expression),
      repeat($.contract_clause),
      field('body', $.block),
    ),

    async_scope_expression: $ => seq(
      'async',
      'scope',
      '(',
      field('pool', $.call_argument),
      ')',
      '|',
      field('scope_var', $.identifier),
      '|',
      field('body', $.block),
    ),

    closure_expression: $ => prec.right(PREC.CLOSURE, seq(
      '|',
      commaSep(seq(optional(field('mode', 'mut')), $.identifier)),
      '|',
      field('body', $._expression),
    )),

    tuple_expression: $ => choice(
      seq('(', ')'),
      seq('(', $._expression, ',', commaSep($._expression), ')'),
    ),

    grouped_expression: $ => seq('(', $._expression, ')'),

    array_literal: $ => seq(
      '[',
      commaSep($._expression),
      ']',
    ),

    struct_literal: $ => seq(
      field('type', choice($.scoped_path, $.identifier)),
      '{',
      commaSep($.struct_literal_field),
      '}',
    ),

    struct_literal_field: $ => seq(
      field('name', $.identifier),
      ':',
      field('value', $._expression),
    ),

    unary_expression: $ => prec(PREC.UNARY, seq(
      field('operator', choice('-', '!', '~')),
      field('operand', $._non_struct_expression),
    )),

    cast_expression: $ => prec.left(PREC.CAST, seq(
      field('expr', $._non_struct_expression),
      'as',
      field('type', $._type),
    )),

    binary_expression: $ => {
      /** @type {Array<[number, RuleOrLiteral]>} */
      const table = [
        [PREC.OR, '||'],
        [PREC.AND, '&&'],
        [PREC.CMP, choice('==', '!=', '<', '<=', '>', '>=')],
        [PREC.RANGE, '..'],
        [PREC.BIT_OR, '|'],
        [PREC.BIT_XOR, '^'],
        [PREC.BIT_AND, '&'],
        [PREC.ADD, choice('+', '-', '+%', '-%', '+|', '-|', '+?', '-?')],
        [PREC.MUL, choice('*', '/', '%', '*%', '*|', '*?', '<<', '>>')],
      ];
      return choice(...table.map(([precedence, operator]) =>
        prec.left(precedence, seq(
          field('left', $._non_struct_expression),
          field('operator', operator),
          field('right', $._non_struct_expression),
        )),
      ));
    },

    await_expression: $ => prec.left(PREC.POSTFIX, seq(
      field('expr', $._non_struct_expression),
      '.',
      'await',
    )),

    field_expression: $ => prec.left(PREC.POSTFIX, seq(
      field('target', $._non_struct_expression),
      '.',
      field('field', $.identifier),
    )),

    try_expression: $ => prec.left(PREC.POSTFIX, seq(
      field('expr', $._non_struct_expression),
      '?',
    )),

    call_expression: $ => prec.left(PREC.POSTFIX, seq(
      field('callee', $._non_struct_expression),
      '(',
      commaSep($.call_argument),
      ')',
    )),

    call_argument: $ => seq(
      optional(field('mode', $.param_mode)),
      field('value', $._expression),
    ),

    // Same-line `[` for postfix indexing / generic arguments so a `[...]` array
    // literal on the next line after an expression statement is not consumed as
    // a postfix bracket expression (matching trout-syntax's newline rule).
    bracket_expression: $ => prec.left(PREC.POSTFIX, seq(
      field('target', $._non_struct_expression),
      alias($._same_line_lbracket, '['),
      commaSep1($.bracket_item),
      ']',
    )),

    bracket_item: $ => choice(
      $.effect_type_arg,
      $._type,
      $._expression,
    ),

    // -------------------------------------------------------------------------
    // Literals & Identifiers
    // -------------------------------------------------------------------------

    boolean_literal: _ => choice('true', 'false'),

    integer_literal: _ => token(choice(
      /0[xX][0-9a-fA-F_]+/,
      /[0-9][0-9_]*/,
    )),

    float_literal: _ => token(choice(
      /[0-9][0-9_]*\.[0-9][0-9_]*([eE][+-]?[0-9][0-9_]*)?/,
      /[0-9][0-9_]*[eE][+-]?[0-9][0-9_]*/,
    )),

    string_literal: $ => seq(
      '"',
      repeat(choice(
        $.escape_sequence,
        token.immediate(prec(1, /[^"\\\n]+/)),
      )),
      '"',
    ),

    escape_sequence: _ => token.immediate(/\\([nrt\\"]|x[0-7][0-9A-Fa-f]|u\{[0-9A-Fa-f]{1,6}\})/),

    identifier: _ => /[a-zA-Z_][a-zA-Z0-9_]*/,
  },
});
