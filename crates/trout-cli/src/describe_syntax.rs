//! `trout describe syntax [item]` — reserved keywords, contextual forms, operator precedence,
//! grammar constructs, and compiler-checked Trout examples.
//!
//! Reserved keywords are enumerated from [`trout_syntax::ALL_KEYWORDS`] and round-tripped
//! via [`trout_syntax::Keyword`]. Operator binding powers are pulled directly from
//! [`trout_syntax::bin_op_binding_power`], [`trout_syntax::CAST_LEFT_BP`], and
//! [`trout_syntax::PREFIX_RIGHT_BP`] with zero runtime maps in the parser.

use std::collections::BTreeMap;
use trout_core::JsonVal;
use trout_syntax::ast::BinOp;
use trout_syntax::{ALL_KEYWORDS, CAST_LEFT_BP, Keyword, PREFIX_RIGHT_BP, bin_op_binding_power};

use crate::describe_cmd::{
    AliasMatch, ItemLookup, TopicContent, TopicHandler, TopicSummary, resolve_with_aliases,
};

pub(crate) const TOPIC_HANDLER: TopicHandler = TopicHandler {
    meta: TopicSummary {
        id: "syntax",
        title: "Language Syntax, Keywords, Operator Precedence, and Checked Examples",
        summary: "40 reserved keywords, contextual forms, Pratt operator precedence, grammar constructs, and checked examples.",
        aliases: &["grammar", "operators", "keywords"],
    },
    list: list_syntax,
    lookup: lookup_syntax,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeywordEntry {
    pub(crate) word: &'static str,
    pub(crate) category: &'static str,
    pub(crate) summary: &'static str,
    pub(crate) construct_id: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ContextualForm {
    pub(crate) id: &'static str,
    pub(crate) spelling: &'static str,
    pub(crate) aliases: &'static [&'static str],
    pub(crate) context: &'static str,
    pub(crate) summary: &'static str,
    pub(crate) related_ids: &'static [&'static str],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OperatorEntry {
    pub(crate) id: &'static str,
    pub(crate) spelling: &'static str,
    pub(crate) aliases: &'static [&'static str],
    pub(crate) category: &'static str,
    pub(crate) position: &'static str, // "statement" | "infix" | "prefix" | "postfix"
    pub(crate) associativity: &'static str, // "none" | "left" | "right"
    pub(crate) left_bp: u8,
    pub(crate) right_bp: u8,
    pub(crate) newline_continues: bool,
    pub(crate) summary: &'static str,
    pub(crate) related_ids: &'static [&'static str],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SyntaxExample {
    pub(crate) title: &'static str,
    pub(crate) kind: &'static str,     // "standalone" | "fragment"
    pub(crate) expected: &'static str, // "parse_ok" | "check_ok" | "verify_ok" | "parse_fail" | "check_fail" | "verify_fail"
    pub(crate) code: &'static str,
    pub(crate) wrapper: Option<&'static str>,
    pub(crate) expected_code: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConstructEntry {
    pub(crate) id: &'static str,
    pub(crate) aliases: &'static [&'static str],
    pub(crate) title: &'static str,
    pub(crate) summary: &'static str,
    pub(crate) grammar: &'static str,
    pub(crate) related_ids: &'static [&'static str],
    pub(crate) examples: &'static [SyntaxExample],
}

/// Render a standalone or wrapped fragment example into compilable Trout source.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn render_example_source(example: &SyntaxExample) -> String {
    match example.wrapper {
        Some(template) => template.replace("{code}", example.code),
        None => example.code.to_string(),
    }
}

/// Return every example across all syntax constructs so tests and CI drift checks
/// validate them without duplicating code snippets.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn all_examples() -> Vec<(&'static str, &'static SyntaxExample)> {
    let mut out = Vec::new();
    for c in CONSTRUCTS {
        for ex in c.examples {
            out.push((c.id, ex));
        }
    }
    out
}

fn keyword_metadata(kw: Keyword) -> (&'static str, &'static str, &'static str) {
    match kw {
        Keyword::Spec => (
            "declarations",
            "Declare a behavioral contract or interface specification.",
            "contracts",
        ),
        Keyword::Impl => (
            "declarations",
            "Implement a spec or inherent methods on a type.",
            "types-and-records",
        ),
        Keyword::Fn => ("declarations", "Declare a function or method.", "functions"),
        Keyword::Ghost => (
            "declarations",
            "Declare a specification-only helper function (erased at runtime).",
            "contracts",
        ),
        Keyword::Struct => (
            "declarations",
            "Declare a product record type.",
            "types-and-records",
        ),
        Keyword::Enum => (
            "declarations",
            "Declare a tagged sum type.",
            "types-and-records",
        ),
        Keyword::Type => (
            "declarations",
            "Declare a type alias or associated type.",
            "declarations",
        ),
        Keyword::Const => (
            "declarations",
            "Declare a compile-time constant.",
            "declarations",
        ),
        Keyword::Pub => (
            "declarations",
            "Make a declaration public. Use pub(package) for access within its package.",
            "declarations",
        ),
        Keyword::Use => (
            "declarations",
            "Import a module or symbol path.",
            "declarations",
        ),
        Keyword::Let => (
            "bindings",
            "Introduce a local immutable or mutable binding.",
            "bindings",
        ),
        Keyword::Mut => (
            "bindings",
            "Mark a binding, parameter, or call argument as exclusively mutable.",
            "bindings",
        ),
        Keyword::Move => (
            "bindings",
            "Transfer ownership of a linear handle or value.",
            "bindings",
        ),
        Keyword::Pool => (
            "bindings",
            "Bind a scoped memory pool (for example `pool p = StackPool::fixed(4096)`).",
            "pools",
        ),
        Keyword::SelfKw => (
            "bindings",
            "Receiver parameter inside an `impl` method.",
            "functions",
        ),
        Keyword::If => (
            "control-flow",
            "Conditional expression or branch.",
            "control-flow",
        ),
        Keyword::Else => (
            "control-flow",
            "Alternative branch of an `if` expression.",
            "control-flow",
        ),
        Keyword::Match => (
            "control-flow",
            "Exhaustive pattern matching expression.",
            "match",
        ),
        Keyword::For => (
            "control-flow",
            "Counted range or iterator loop (`for i in 0..n`).",
            "control-flow",
        ),
        Keyword::While => (
            "control-flow",
            "Condition-controlled loop supporting `inv` and `dec` clauses.",
            "control-flow",
        ),
        Keyword::In => (
            "control-flow",
            "Range/sequence separator in `for` loops (and default read-only mode).",
            "control-flow",
        ),
        Keyword::Return => (
            "control-flow",
            "Early return from the enclosing function.",
            "control-flow",
        ),
        Keyword::Break => ("control-flow", "Exit the innermost loop.", "control-flow"),
        Keyword::Continue => (
            "control-flow",
            "Skip to the next iteration of the innermost loop.",
            "control-flow",
        ),
        Keyword::Async => (
            "async",
            "Introduce a structured `async scope(mut tasks) |s| { ... }` block.",
            "async",
        ),
        Keyword::Await => (
            "async",
            "Suspend on a future via postfix `.await` (requires `! Async`).",
            "async",
        ),
        Keyword::Scope => (
            "async",
            "Keyword in `async scope(...)`; also accepted contextually after `::` as `std::thread::scope`.",
            "async",
        ),
        Keyword::Req => (
            "contracts",
            "Function precondition clause checked at call sites.",
            "contracts",
        ),
        Keyword::Ens => (
            "contracts",
            "Function postcondition clause binding `ret`.",
            "contracts",
        ),
        Keyword::Inv => (
            "contracts",
            "Loop invariant clause proved across iterations.",
            "contracts",
        ),
        Keyword::Dec => (
            "contracts",
            "Measure that shows a loop or recursion ends (`dec expr`).",
            "contracts",
        ),
        Keyword::Old => (
            "contracts",
            "Refer to entry-state value inside `ens` (`old(expr)`).",
            "contracts",
        ),
        Keyword::Forall => (
            "contracts",
            "Universal quantifier in specification expressions.",
            "contracts",
        ),
        Keyword::Exists => (
            "contracts",
            "Existential quantifier in specification expressions.",
            "contracts",
        ),
        Keyword::Trusted => (
            "interop",
            "Mark an audited `trusted extern \"C\"` FFI boundary.",
            "interop",
        ),
        Keyword::Extern => (
            "interop",
            "Declare external C ABI functions (`trusted extern \"C\"`).",
            "interop",
        ),
        Keyword::Dyn => (
            "interop",
            "Dynamic spec dispatch type (`dyn Spec`).",
            "interop",
        ),
        Keyword::As => (
            "interop",
            "Explicit type cast operator (`expr as Type`, left_bp=19) or import alias (`use a as b`).",
            "declarations",
        ),
        Keyword::True => ("literals", "Boolean true literal.", "bindings"),
        Keyword::False => ("literals", "Boolean false literal.", "bindings"),
    }
}

pub(crate) fn all_keywords() -> Vec<KeywordEntry> {
    ALL_KEYWORDS
        .iter()
        .map(|&word| {
            let kw = Keyword::from_ident(word)
                .expect("every entry in ALL_KEYWORDS must round-trip through Keyword::from_ident");
            let (category, summary, construct_id) = keyword_metadata(kw);
            KeywordEntry {
                word: kw.as_str(),
                category,
                summary,
                construct_id,
            }
        })
        .collect()
}

pub(crate) const CONTEXTUAL_FORMS: &[ContextualForm] = &[
    ContextualForm {
        id: "ctx.region_tag",
        spelling: "@p",
        aliases: &["region-tag", "@region"],
        context: "type annotation (`Str @p`, `Slice[i64] @p`)",
        summary: "Attaches a pool-backed view or handle type to region `p`.",
        related_ids: &["pools"],
    },
    ContextualForm {
        id: "ctx.stack_pool",
        spelling: "@stack",
        aliases: &["stack-pool-type"],
        context: "parameter type (`mut p: @stack`)",
        summary: "Parameter type for a caller-supplied bump stack pool.",
        related_ids: &["pools"],
    },
    ContextualForm {
        id: "ctx.ret",
        spelling: "ret",
        aliases: &["ens-ret"],
        context: "inside `ens` postcondition expressions",
        summary: "Names the function's return value inside an `ens` clause (not a reserved keyword elsewhere).",
        related_ids: &["contracts"],
    },
    ContextualForm {
        id: "ctx.attr_sim_test",
        spelling: "@sim_test",
        aliases: &["sim_test"],
        context: "top-level function attribute",
        summary: "Marks a deterministic simulation test run twice with the same seed to verify bit-identical traces.",
        related_ids: &["attributes", "async"],
    },
    ContextualForm {
        id: "ctx.attr_test",
        spelling: "@test",
        aliases: &["test-attr"],
        context: "top-level function attribute",
        summary: "Marks a unit test function executed by `trout test`.",
        related_ids: &["attributes"],
    },
    ContextualForm {
        id: "ctx.attr_unverified",
        spelling: "@unverified",
        aliases: &["unverified"],
        context: "top-level or impl item attribute",
        summary: "Exempts an item from formal verification and marks callers as transitively tainted unless trusted.",
        related_ids: &["attributes", "contracts"],
    },
    ContextualForm {
        id: "ctx.effect_bounds",
        spelling: "Sync / Async",
        aliases: &["Sync", "Async"],
        context: "effect variable bounds (`[!E: Sync]`, `[!E: Async]`)",
        summary: "Contextual bounds constraining whether an effect variable may instantiate with `! Async`.",
        related_ids: &["effects", "generics"],
    },
    ContextualForm {
        id: "ctx.wildcard",
        spelling: "_",
        aliases: &["wildcard"],
        context: "patterns and ignored bindings",
        summary: "Matches any value in a `match` arm or discards a binding.",
        related_ids: &["match", "bindings"],
    },
];

#[allow(clippy::too_many_arguments)]
const fn bin_op_entry(
    id: &'static str,
    spelling: &'static str,
    aliases: &'static [&'static str],
    category: &'static str,
    op: BinOp,
    newline_continues: bool,
    summary: &'static str,
    related_ids: &'static [&'static str],
) -> OperatorEntry {
    let (l, r) = bin_op_binding_power(op);
    OperatorEntry {
        id,
        spelling,
        aliases,
        category,
        position: "infix",
        associativity: "left",
        left_bp: l,
        right_bp: r,
        newline_continues,
        summary,
        related_ids,
    }
}

pub(crate) const OPERATORS: &[OperatorEntry] = &[
    // Statement-level assignments (precedence 0; not expression operators)
    OperatorEntry {
        id: "op.assign",
        spelling: "=",
        aliases: &["assign"],
        category: "assignment",
        position: "statement",
        associativity: "none",
        left_bp: 0,
        right_bp: 0,
        newline_continues: false,
        summary: "Assign a new value to a mutable binding or projection (statement only).",
        related_ids: &["bindings"],
    },
    OperatorEntry {
        id: "op.add_assign",
        spelling: "+=",
        aliases: &["add-assign"],
        category: "assignment",
        position: "statement",
        associativity: "none",
        left_bp: 0,
        right_bp: 0,
        newline_continues: false,
        summary: "Checked in-place addition assignment (statement only).",
        related_ids: &["bindings", "op.add"],
    },
    OperatorEntry {
        id: "op.sub_assign",
        spelling: "-=",
        aliases: &["sub-assign"],
        category: "assignment",
        position: "statement",
        associativity: "none",
        left_bp: 0,
        right_bp: 0,
        newline_continues: false,
        summary: "Checked in-place subtraction assignment (statement only).",
        related_ids: &["bindings", "op.sub"],
    },
    OperatorEntry {
        id: "op.mul_assign",
        spelling: "*=",
        aliases: &["mul-assign"],
        category: "assignment",
        position: "statement",
        associativity: "none",
        left_bp: 0,
        right_bp: 0,
        newline_continues: false,
        summary: "Checked in-place multiplication assignment (statement only).",
        related_ids: &["bindings", "op.mul"],
    },
    OperatorEntry {
        id: "op.div_assign",
        spelling: "/=",
        aliases: &["div-assign"],
        category: "assignment",
        position: "statement",
        associativity: "none",
        left_bp: 0,
        right_bp: 0,
        newline_continues: false,
        summary: "In-place division assignment (statement only).",
        related_ids: &["bindings", "op.div"],
    },
    // Binary operators (derived directly from `trout_syntax::bin_op_binding_power`)
    bin_op_entry(
        "op.or",
        "||",
        &["logical-or"],
        "logical",
        BinOp::Or,
        true,
        "Short-circuit logical OR.",
        &["op.and", "op.not"],
    ),
    bin_op_entry(
        "op.and",
        "&&",
        &["logical-and"],
        "logical",
        BinOp::And,
        true,
        "Short-circuit logical AND.",
        &["op.or", "op.not"],
    ),
    bin_op_entry(
        "op.eq",
        "==",
        &["eq"],
        "comparison",
        BinOp::Eq,
        true,
        "Equality comparison (binds looser than bitwise ops).",
        &["op.ne", "op.bit_and"],
    ),
    bin_op_entry(
        "op.ne",
        "!=",
        &["ne"],
        "comparison",
        BinOp::Ne,
        true,
        "Inequality comparison.",
        &["op.eq"],
    ),
    bin_op_entry(
        "op.lt",
        "<",
        &["lt"],
        "comparison",
        BinOp::Lt,
        true,
        "Less-than comparison.",
        &["op.le", "op.gt"],
    ),
    bin_op_entry(
        "op.le",
        "<=",
        &["le"],
        "comparison",
        BinOp::Le,
        true,
        "Less-than-or-equal comparison.",
        &["op.lt", "op.ge"],
    ),
    bin_op_entry(
        "op.gt",
        ">",
        &["gt"],
        "comparison",
        BinOp::Gt,
        true,
        "Greater-than comparison.",
        &["op.lt", "op.ge"],
    ),
    bin_op_entry(
        "op.ge",
        ">=",
        &["ge"],
        "comparison",
        BinOp::Ge,
        true,
        "Greater-than-or-equal comparison.",
        &["op.le", "op.gt"],
    ),
    bin_op_entry(
        "op.range",
        "..",
        &["range"],
        "range",
        BinOp::Range,
        false,
        "Half-open range (`start..end`) used in `for` loops and slicing.",
        &["control-flow"],
    ),
    bin_op_entry(
        "op.bit_or",
        "|",
        &["bit-or"],
        "bitwise",
        BinOp::BitOr,
        false,
        "Bitwise OR on fixed-width integers (binds tighter than `==`).",
        &["op.bit_xor", "op.bit_and", "op.bit_not"],
    ),
    bin_op_entry(
        "op.bit_xor",
        "^",
        &["bit-xor"],
        "bitwise",
        BinOp::BitXor,
        false,
        "Bitwise XOR on fixed-width integers.",
        &["op.bit_or", "op.bit_and"],
    ),
    bin_op_entry(
        "op.bit_and",
        "&",
        &["bit-and"],
        "bitwise",
        BinOp::BitAnd,
        false,
        "Bitwise AND on fixed-width integers (`x & 1 == 0` parses as `(x & 1) == 0`).",
        &["op.bit_or", "op.bit_xor", "op.eq"],
    ),
    bin_op_entry(
        "op.add",
        "+",
        &["add"],
        "additive",
        BinOp::Add,
        true,
        "Addition (overflow-checked for fixed-width integers).",
        &["op.add_wrap", "op.add_sat", "op.add_chk"],
    ),
    bin_op_entry(
        "op.sub",
        "-",
        &["sub", "infix-minus", "-"],
        "additive",
        BinOp::Sub,
        false,
        "Infix subtraction (does not continue across newlines; a leading `-` on a new line parses as unary negation).",
        &["op.neg", "op.sub_wrap", "op.sub_sat", "op.sub_chk"],
    ),
    bin_op_entry(
        "op.add_wrap",
        "+%",
        &["add-wrap", "wrapping-add"],
        "additive",
        BinOp::AddWrap,
        false,
        "Wrapping (modular) integer addition.",
        &["op.add", "op.sub_wrap", "op.mul_wrap"],
    ),
    bin_op_entry(
        "op.sub_wrap",
        "-%",
        &["sub-wrap", "wrapping-sub"],
        "additive",
        BinOp::SubWrap,
        false,
        "Wrapping (modular) integer subtraction.",
        &["op.sub", "op.add_wrap"],
    ),
    bin_op_entry(
        "op.add_sat",
        "+|",
        &["add-sat", "saturating-add"],
        "additive",
        BinOp::AddSat,
        false,
        "Saturating integer addition clamping at MIN/MAX.",
        &["op.add", "op.sub_sat", "op.mul_sat"],
    ),
    bin_op_entry(
        "op.sub_sat",
        "-|",
        &["sub-sat", "saturating-sub"],
        "additive",
        BinOp::SubSat,
        false,
        "Saturating integer subtraction clamping at MIN/MAX.",
        &["op.sub", "op.add_sat"],
    ),
    bin_op_entry(
        "op.add_chk",
        "+?",
        &["add-chk", "checked-add"],
        "additive",
        BinOp::AddChk,
        false,
        "Checked fallible addition returning `Option[T]` (`None` on overflow).",
        &["op.add", "op.sub_chk", "op.mul_chk"],
    ),
    bin_op_entry(
        "op.sub_chk",
        "-?",
        &["sub-chk", "checked-sub"],
        "additive",
        BinOp::SubChk,
        false,
        "Checked fallible subtraction returning `Option[T]` (`None` on overflow).",
        &["op.sub", "op.add_chk"],
    ),
    bin_op_entry(
        "op.mul",
        "*",
        &["mul"],
        "multiplicative",
        BinOp::Mul,
        true,
        "Multiplication (overflow-checked for fixed-width integers).",
        &["op.mul_wrap", "op.mul_sat", "op.mul_chk"],
    ),
    bin_op_entry(
        "op.div",
        "/",
        &["div"],
        "multiplicative",
        BinOp::Div,
        true,
        "Division (division by zero and signed MIN/-1 trap unless proved safe).",
        &["op.mul", "op.rem"],
    ),
    bin_op_entry(
        "op.rem",
        "%",
        &["rem", "mod"],
        "multiplicative",
        BinOp::Rem,
        false,
        "Remainder operator.",
        &["op.div"],
    ),
    bin_op_entry(
        "op.mul_wrap",
        "*%",
        &["mul-wrap", "wrapping-mul"],
        "multiplicative",
        BinOp::MulWrap,
        false,
        "Wrapping (modular) integer multiplication.",
        &["op.mul", "op.add_wrap"],
    ),
    bin_op_entry(
        "op.mul_sat",
        "*|",
        &["mul-sat", "saturating-mul"],
        "multiplicative",
        BinOp::MulSat,
        false,
        "Saturating integer multiplication clamping at MIN/MAX.",
        &["op.mul", "op.add_sat"],
    ),
    bin_op_entry(
        "op.mul_chk",
        "*?",
        &["mul-chk", "checked-mul"],
        "multiplicative",
        BinOp::MulChk,
        false,
        "Checked fallible multiplication returning `Option[T]`.",
        &["op.mul", "op.add_chk"],
    ),
    bin_op_entry(
        "op.shl",
        "<<",
        &["shl", "shift-left"],
        "shift",
        BinOp::Shl,
        false,
        "Left bit shift (same precedence as `*`, `/`, `%`).",
        &["op.shr", "op.bit_and"],
    ),
    bin_op_entry(
        "op.shr",
        ">>",
        &["shr", "shift-right"],
        "shift",
        BinOp::Shr,
        false,
        "Right bit shift (arithmetic on signed, logical on unsigned; same precedence as `*`, `/`, `%`).",
        &["op.shl", "op.bit_and"],
    ),
    // Cast (`CAST_LEFT_BP = 19`)
    OperatorEntry {
        id: "op.cast",
        spelling: "as",
        aliases: &["cast"],
        category: "cast",
        position: "infix",
        associativity: "left",
        left_bp: CAST_LEFT_BP,
        right_bp: CAST_LEFT_BP,
        newline_continues: false,
        summary: "Explicit numeric or primitive type conversion (`expr as Type`, tighter than `*` and looser than unary `-`).",
        related_ids: &["op.neg", "op.mul"],
    },
    // Prefix unary (`PREFIX_RIGHT_BP = 21`)
    OperatorEntry {
        id: "op.neg",
        spelling: "-",
        aliases: &["neg", "prefix-minus", "unary-minus", "-"],
        category: "unary",
        position: "prefix",
        associativity: "right",
        left_bp: 0,
        right_bp: PREFIX_RIGHT_BP,
        newline_continues: false,
        summary: "Prefix numeric negation (binds tighter than `as` and `*`).",
        related_ids: &["op.sub", "op.cast"],
    },
    OperatorEntry {
        id: "op.not",
        spelling: "!",
        aliases: &["not", "logical-not"],
        category: "unary",
        position: "prefix",
        associativity: "right",
        left_bp: 0,
        right_bp: PREFIX_RIGHT_BP,
        newline_continues: false,
        summary: "Prefix boolean negation (`!cond`). In function signatures, `!` introduces the effect list.",
        related_ids: &["op.and", "op.or", "effects"],
    },
    OperatorEntry {
        id: "op.bit_not",
        spelling: "~",
        aliases: &["bit-not", "bitwise-not", "complement"],
        category: "unary",
        position: "prefix",
        associativity: "right",
        left_bp: 0,
        right_bp: PREFIX_RIGHT_BP,
        newline_continues: false,
        summary: "Prefix bitwise complement on fixed-width integers (masks narrow unsigned types to their width).",
        related_ids: &["op.bit_and", "op.bit_or", "op.bit_xor"],
    },
    // Postfix (> PREFIX_RIGHT_BP)
    OperatorEntry {
        id: "op.postfix_field",
        spelling: ".field",
        aliases: &["field-access", "."],
        category: "postfix",
        position: "postfix",
        associativity: "left",
        left_bp: 23,
        right_bp: 0,
        newline_continues: true,
        summary: "Field access and method call receiver projection (continues across newlines).",
        related_ids: &["op.postfix_await", "functions"],
    },
    OperatorEntry {
        id: "op.postfix_await",
        spelling: ".await",
        aliases: &["await-op"],
        category: "postfix",
        position: "postfix",
        associativity: "left",
        left_bp: 23,
        right_bp: 0,
        newline_continues: true,
        summary: "Suspend on a future inside a function with `! Async` authority.",
        related_ids: &["async", "effects"],
    },
    OperatorEntry {
        id: "op.try",
        spelling: "?",
        aliases: &["try", "propagate"],
        category: "postfix",
        position: "postfix",
        associativity: "left",
        left_bp: 23,
        right_bp: 0,
        newline_continues: false,
        summary: "Early-return propagation on `Result[T, E]` and `Option[T]` values.",
        related_ids: &["functions", "match"],
    },
    OperatorEntry {
        id: "op.call",
        spelling: "()",
        aliases: &["call"],
        category: "postfix",
        position: "postfix",
        associativity: "left",
        left_bp: 23,
        right_bp: 0,
        newline_continues: false,
        summary: "Function or method invocation with explicit `mut`/`move` call-site annotations.",
        related_ids: &["functions", "bindings"],
    },
    OperatorEntry {
        id: "op.index",
        spelling: "[]",
        aliases: &["index", "generic-args"],
        category: "postfix",
        position: "postfix",
        associativity: "left",
        left_bp: 23,
        right_bp: 0,
        newline_continues: false,
        summary: "Bounds-checked slice indexing (`xs[i]`) or generic specialization before a call (`f[T](x)`).",
        related_ids: &["generics", "pools"],
    },
];

pub(crate) const CONSTRUCTS: &[ConstructEntry] = &[
    ConstructEntry {
        id: "attributes",
        aliases: &["attr", "attrs"],
        title: "Item Attributes",
        summary: "Attach compiler metadata (`@test`, `@sim_test`, `@unverified`) immediately before declarations.",
        grammar: "@<ident> (fn | impl | struct | ...)",
        related_ids: &["functions", "contracts", "async"],
        examples: &[SyntaxExample {
            title: "Unit test attribute",
            kind: "standalone",
            expected: "check_ok",
            code: "@test\nfn adds_two() {\n    assert(1 + 1 == 2)\n}\n",
            wrapper: None,
            expected_code: None,
        }],
    },
    ConstructEntry {
        id: "async",
        aliases: &["async-scope", "concurrency"],
        title: "Structured Async & `.await`",
        summary: "Stackless `! Async` functions, `async scope(mut tasks) |s|`, and postfix `.await`.",
        grammar: "async scope(mut <tasks>) |<scope_var>| { ... } ; <expr>.await",
        related_ids: &["effects", "pools", "functions"],
        examples: &[SyntaxExample {
            title: "Async function and scope fragment",
            kind: "fragment",
            expected: "parse_ok",
            code: "let (a, b) = async scope(mut tasks) |s| {\n    let h1 = s.spawn(step(1))\n    let h2 = s.spawn(step(2))\n    s.try_join(h1, h2).await\n}?",
            wrapper: Some(
                "fn step(x: i64) -> Result[i64, i64] ! Async { Ok(x) }\n\
                 fn run(mut tasks: TaskPool) -> Result[(i64, i64), i64] ! Async {\n\
                 {code}\n\
                 Ok((a, b))\n\
                 }\n",
            ),
            expected_code: None,
        }],
    },
    ConstructEntry {
        id: "bindings",
        aliases: &["let", "mut", "move", "assignment"],
        title: "Bindings, Mutability, and Moves",
        summary: "Immutable-by-default `let`, exclusive `let mut` projections, explicit `move` for linear handles, and statement-only assignments.",
        grammar: "let [mut] <pat> [: <Type>] = <expr> ; <place> (=|+=|-=|*=|/=) <expr>",
        related_ids: &["functions", "pools", "op.assign"],
        examples: &[SyntaxExample {
            title: "Mutable binding and compound assignment",
            kind: "fragment",
            expected: "check_ok",
            code: "let mut acc: i64 = 1\nacc += 2\nacc",
            wrapper: Some("pub fn sum_demo() -> i64 {\n{code}\n}\n"),
            expected_code: None,
        }],
    },
    ConstructEntry {
        id: "contracts",
        aliases: &["spec", "req", "ens", "inv", "dec", "old", "ghost"],
        title: "Contracts, Specs, and Verification Clauses",
        summary: "Separate `spec`/`impl` declarations or inline `req`, `ens` (with `ret` and `old(...)`), `inv`, `dec`, and `ghost fn` helpers.",
        grammar: "spec Name { pub fn f(...) -> T req <bool> ens <bool> dec <int> }\nwhile <cond> inv <bool> dec <int> { ... }",
        related_ids: &["functions", "attributes"],
        examples: &[
            SyntaxExample {
                title: "Verified contract with req and ens",
                kind: "standalone",
                expected: "verify_ok",
                code: "pub fn dec_positive(x: i64) -> i64\n  req x >= 1\n  ens ret >= 0\n{\n    x - 1\n}\n",
                wrapper: None,
                expected_code: None,
            },
            SyntaxExample {
                title: "Verified recursion with dec",
                kind: "standalone",
                expected: "verify_ok",
                code: "pub fn steps(n: i64) -> i64\n  req n >= 0 && n <= 1_000\n  ens ret == n\n  dec n\n{\n    if n == 0 {\n        0\n    } else {\n        steps(n - 1) + 1\n    }\n}\n",
                wrapper: None,
                expected_code: None,
            },
            SyntaxExample {
                title: "Refuted postcondition (expected verification failure)",
                kind: "standalone",
                expected: "verify_fail",
                code: "pub fn broken_dec(x: i64) -> i64\n  req x >= 1\n  ens ret >= 0\n{\n    x - 2\n}\n",
                wrapper: None,
                expected_code: Some("V0104"),
            },
        ],
    },
    ConstructEntry {
        id: "control-flow",
        aliases: &["if", "for", "while", "loops"],
        title: "Control Flow (`if`, `for`, `while`)",
        summary: "Expression-oriented `if`/`else`, half-open `for i in 0..n` loops, and `while` loops with optional `inv`/`dec` clauses.",
        grammar: "if <cond> { ... } else { ... } ; for <ident> in <lo>..<hi> { ... } ; while <cond> { ... }",
        related_ids: &["match", "contracts", "op.range"],
        examples: &[SyntaxExample {
            title: "Verified bounded loop with inv and dec",
            kind: "standalone",
            expected: "verify_ok",
            code: "pub fn count_to(n: i64) -> i64\n  req n >= 0 && n <= 100\n  ens ret == n\n{\n    let mut i: i64 = 0\n    while i < n\n      inv i >= 0 && i <= n\n      dec n - i\n    {\n        i += 1\n    }\n    i\n}\n",
            wrapper: None,
            expected_code: None,
        }],
    },
    ConstructEntry {
        id: "declarations",
        aliases: &["items", "use", "const", "type", "pub"],
        title: "Top-Level Declarations & Imports",
        summary: "File modules use exact paths. Grouped imports and public re-exports share declaration identities. Aliases introduce explicit local names.",
        grammar: "[pub] use path [as name] | [pub] use path::{name [as alias], ...} | [pub] (const | type | struct | enum | spec | impl | [ghost] fn) ...",
        related_ids: &["functions", "types-and-records", "contracts"],
        examples: &[SyntaxExample {
            title: "Constant and type alias declarations",
            kind: "standalone",
            expected: "check_ok",
            code: "pub type Score = i64\npub const MAX_SCORE: Score = 100\npub fn cap(x: Score) -> Score {\n    if x > MAX_SCORE { MAX_SCORE } else { x }\n}\n",
            wrapper: None,
            expected_code: None,
        }],
    },
    ConstructEntry {
        id: "effects",
        aliases: &["effect-clauses", "effect-polymorphism"],
        title: "Effect Clauses & Effect Polymorphism",
        summary: "Functions are pure unless declaring `! Effect1, Effect2` after the return type; higher-order functions abstract over effects via `[!E]`, `[!E: Sync]`, or `[!E: Async]`.",
        grammar: "fn name[!E[: Sync|Async]](...) -> T ! Alloc(p), IO, E { ... }",
        related_ids: &["functions", "generics", "async", "pools"],
        examples: &[SyntaxExample {
            title: "Effect-polymorphic higher-order function",
            kind: "standalone",
            expected: "check_ok",
            code: "pub fn apply[!E](x: i64, f: fn(i64) -> i64 ! E) -> i64 ! E {\n    f(x)\n}\n",
            wrapper: None,
            expected_code: None,
        }],
    },
    ConstructEntry {
        id: "functions",
        aliases: &["fn", "closures", "methods"],
        title: "Functions, Parameter Modes, and Closures",
        summary: "Functions take read-only (`in`, default), exclusive mutable (`mut`), or owned (`move`) parameters; callers repeat `mut`/`move` at call sites.",
        grammar: "[pub] fn name[T](in_x: A, mut y: B, move h: H) -> R [! Effects] { ... }\n|x| expr",
        related_ids: &["bindings", "effects", "generics", "contracts"],
        examples: &[SyntaxExample {
            title: "Mutable parameter with call-site `mut`",
            kind: "standalone",
            expected: "check_ok",
            code: "fn bump(mut x: i64) {\n    x += 1\n}\npub fn demo() -> i64 {\n    let mut v: i64 = 41\n    bump(mut v)\n    v\n}\n",
            wrapper: None,
            expected_code: None,
        }],
    },
    ConstructEntry {
        id: "generics",
        aliases: &["type-params"],
        title: "Generic Parameters & Bounds",
        summary: "Square-bracket type and effect parameters (`[T]`, `[T: Spec]`, `[!E]`) on functions, structs, enums, specs, and `impl` blocks.",
        grammar: "struct Pair[A, B] { first: A, second: B }\npub fn id[T](x: T) -> T { x }",
        related_ids: &["types-and-records", "effects", "functions"],
        examples: &[SyntaxExample {
            title: "Generic struct and identity function",
            kind: "standalone",
            expected: "check_ok",
            code: "pub struct Pair[A, B] {\n    first: A,\n    second: B,\n}\npub fn first_of[A, B](p: Pair[A, B]) -> A {\n    p.first\n}\n",
            wrapper: None,
            expected_code: None,
        }],
    },
    ConstructEntry {
        id: "interop",
        aliases: &["ffi", "extern", "trusted", "dyn"],
        title: "C FFI (`trusted extern \"C\"`) and `dyn` Dispatch",
        summary: "Quarantined C foreign declarations requiring `! FFI` and root `[trust]`, plus dynamic `dyn Spec` dispatch.",
        grammar: "trusted extern \"C\" { [@link_name(\"c_symbol\")] fn name(x: i64) -> i64 }\nfn use_iface(x: dyn MySpec) -> i64",
        related_ids: &["effects", "declarations"],
        examples: &[SyntaxExample {
            title: "Trusted extern C declaration",
            kind: "standalone",
            expected: "parse_ok",
            code: "trusted extern \"C\" {\n    @link_name(\"labs\")\n    fn abs_i64(x: i64) -> i64\n}\n",
            wrapper: None,
            expected_code: None,
        }],
    },
    ConstructEntry {
        id: "match",
        aliases: &["patterns", "pattern-matching"],
        title: "Pattern Matching (`match`)",
        summary: "Exhaustive `match` expressions over enum variants, integer/boolean literals, tuples, mutable bindings, and `_` wildcards.",
        grammar: "match <expr> { Pat => expr, Variant(x) => { ... }, _ => expr }",
        related_ids: &["types-and-records", "control-flow"],
        examples: &[
            SyntaxExample {
                title: "Exhaustive enum match",
                kind: "standalone",
                expected: "check_ok",
                code: "pub enum Sign {\n    Neg,\n    Zero,\n    Pos,\n}\npub fn to_i64(s: Sign) -> i64 {\n    match s {\n        Sign::Neg => -1,\n        Sign::Zero => 0,\n        Sign::Pos => 1,\n    }\n}\n",
                wrapper: None,
                expected_code: None,
            },
            SyntaxExample {
                title: "Invalid pattern after unary minus (expected parse error)",
                kind: "fragment",
                expected: "parse_fail",
                code: "match x { -y => 0, _ => 1 }",
                wrapper: Some("pub fn bad_pat(x: i64) -> i64 {\n{code}\n}\n"),
                expected_code: Some("E0109"),
            },
        ],
    },
    ConstructEntry {
        id: "pools",
        aliases: &["pool", "regions", "stack-pool"],
        title: "Pool Declarations & `@p` Region Tags",
        summary: "Declare local pools with `pool p = StackPool::fixed(N)`, accept caller pools via `mut p: @stack`, tag returned views with `@p`, and declare `! Alloc(p)`.",
        grammar: "pool p = StackPool::fixed(4096)\npub fn make(mut p: @stack) -> Result[Slice[i64] @p, PoolFull] ! Alloc(p)",
        related_ids: &["bindings", "effects", "contracts"],
        examples: &[SyntaxExample {
            title: "Fallible stack pool slice allocation",
            kind: "standalone",
            expected: "check_ok",
            code: "pub fn alloc_pair(mut p: @stack) -> Result[Slice[i64] @p, PoolFull] ! Alloc(p) {\n    let mut xs = p.try_alloc_slice[i64](2, 0)?\n    xs[0] = 10\n    xs[1] = 20\n    Ok(xs.freeze())\n}\n",
            wrapper: None,
            expected_code: None,
        }],
    },
    ConstructEntry {
        id: "types-and-records",
        aliases: &["structs", "enums", "struct", "enum"],
        title: "Structs, Enums, and `impl` Blocks",
        summary: "Value-semantic `struct` records, tagged `enum` unions, and inherent or spec `impl` method blocks.",
        grammar: "[pub] struct Name { field: Type }\n[pub] enum Name { Unit, Payload(Type) }\nimpl Name { pub fn method(self) -> T { ... } }",
        related_ids: &["generics", "match", "declarations"],
        examples: &[SyntaxExample {
            title: "Struct with inherent impl method",
            kind: "standalone",
            expected: "check_ok",
            code: "pub struct Point {\n    x: i64,\n    y: i64,\n}\nimpl Point {\n    pub fn manhattan(self) -> i64 {\n        self.x + self.y\n    }\n}\n",
            wrapper: None,
            expected_code: None,
        }],
    },
];

fn str_array_json(items: &[&str]) -> JsonVal {
    JsonVal::Array(
        items
            .iter()
            .map(|s| JsonVal::Str((*s).to_string()))
            .collect(),
    )
}

fn opt_str_json(v: Option<&str>) -> JsonVal {
    match v {
        Some(s) => JsonVal::Str(s.to_string()),
        None => JsonVal::Null,
    }
}

fn keyword_to_json(k: &KeywordEntry) -> JsonVal {
    let mut obj = BTreeMap::new();
    obj.insert("category".into(), JsonVal::Str(k.category.into()));
    obj.insert("construct_id".into(), JsonVal::Str(k.construct_id.into()));
    obj.insert("reserved".into(), JsonVal::Bool(true));
    obj.insert("summary".into(), JsonVal::Str(k.summary.into()));
    obj.insert("word".into(), JsonVal::Str(k.word.into()));
    JsonVal::Object(obj)
}

fn contextual_to_json(c: &ContextualForm) -> JsonVal {
    let mut obj = BTreeMap::new();
    obj.insert("aliases".into(), str_array_json(c.aliases));
    obj.insert("context".into(), JsonVal::Str(c.context.into()));
    obj.insert("id".into(), JsonVal::Str(c.id.into()));
    obj.insert("related_ids".into(), str_array_json(c.related_ids));
    obj.insert("reserved".into(), JsonVal::Bool(false));
    obj.insert("spelling".into(), JsonVal::Str(c.spelling.into()));
    obj.insert("summary".into(), JsonVal::Str(c.summary.into()));
    JsonVal::Object(obj)
}

fn operator_to_json(o: &OperatorEntry) -> JsonVal {
    let mut aliases: Vec<&str> = o.aliases.to_vec();
    aliases.sort_unstable();
    aliases.dedup();
    let mut obj = BTreeMap::new();
    obj.insert("aliases".into(), str_array_json(&aliases));
    obj.insert("associativity".into(), JsonVal::Str(o.associativity.into()));
    obj.insert("category".into(), JsonVal::Str(o.category.into()));
    obj.insert("id".into(), JsonVal::Str(o.id.into()));
    obj.insert("left_bp".into(), JsonVal::Int(i128::from(o.left_bp)));
    obj.insert(
        "newline_continues".into(),
        JsonVal::Bool(o.newline_continues),
    );
    obj.insert("position".into(), JsonVal::Str(o.position.into()));
    obj.insert("related_ids".into(), str_array_json(o.related_ids));
    obj.insert("right_bp".into(), JsonVal::Int(i128::from(o.right_bp)));
    obj.insert("spelling".into(), JsonVal::Str(o.spelling.into()));
    obj.insert("summary".into(), JsonVal::Str(o.summary.into()));
    JsonVal::Object(obj)
}

fn example_to_json(e: &SyntaxExample) -> JsonVal {
    let mut obj = BTreeMap::new();
    obj.insert("code".into(), JsonVal::Str(e.code.into()));
    obj.insert("expected".into(), JsonVal::Str(e.expected.into()));
    obj.insert("expected_code".into(), opt_str_json(e.expected_code));
    obj.insert("kind".into(), JsonVal::Str(e.kind.into()));
    obj.insert("title".into(), JsonVal::Str(e.title.into()));
    obj.insert("wrapper".into(), opt_str_json(e.wrapper));
    JsonVal::Object(obj)
}

fn construct_to_json(c: &ConstructEntry) -> JsonVal {
    let mut aliases: Vec<&str> = c.aliases.to_vec();
    aliases.sort_unstable();
    aliases.dedup();
    let mut obj = BTreeMap::new();
    obj.insert("aliases".into(), str_array_json(&aliases));
    obj.insert(
        "examples".into(),
        JsonVal::Array(c.examples.iter().map(example_to_json).collect()),
    );
    obj.insert("grammar".into(), JsonVal::Str(c.grammar.into()));
    obj.insert("id".into(), JsonVal::Str(c.id.into()));
    obj.insert("related_ids".into(), str_array_json(c.related_ids));
    obj.insert("summary".into(), JsonVal::Str(c.summary.into()));
    obj.insert("title".into(), JsonVal::Str(c.title.into()));
    JsonVal::Object(obj)
}

fn render_syntax_list_text(keywords: &[KeywordEntry]) -> String {
    let mut out = String::new();
    out.push_str(&format!("RESERVED KEYWORDS ({}):\n  ", keywords.len()));
    out.push_str(
        &keywords
            .iter()
            .map(|k| k.word)
            .collect::<Vec<_>>()
            .join(", "),
    );
    out.push_str("\n\nCONTEXTUAL FORMS (not reserved):\n");
    for c in CONTEXTUAL_FORMS {
        out.push_str(&format!(
            "  {:<14} ({}) {}\n",
            c.spelling, c.context, c.summary
        ));
    }
    out.push_str("\nCONSTRUCTS:\n");
    for c in CONSTRUCTS {
        out.push_str(&format!("  {:<18} {}\n", c.id, c.summary));
    }
    out.push_str("\nOPERATORS (lowest to highest binding power):\n");
    for o in OPERATORS {
        out.push_str(&format!(
            "  {:<16} {:<7} {:<9} bp=({:>2},{:>2}) assoc={:<5} {}\n",
            o.id, o.spelling, o.position, o.left_bp, o.right_bp, o.associativity, o.summary
        ));
    }
    out.push_str(
        "\nRun `trout describe syntax <construct|keyword|operator>` (use `-- -` for `-` disambiguation).\n",
    );
    out
}

fn render_construct_text(c: &ConstructEntry) -> String {
    let mut out = format!("Construct: {} ({})\n", c.id, c.title);
    out.push_str(&format!("Summary: {}\n", c.summary));
    out.push_str(&format!("Grammar: {}\n", c.grammar));
    if !c.related_ids.is_empty() {
        out.push_str(&format!("Related: {}\n", c.related_ids.join(", ")));
    }
    for ex in c.examples {
        out.push_str(&format!(
            "\nExample ({}, {}, expected={}):\n{}\n",
            ex.title, ex.kind, ex.expected, ex.code
        ));
    }
    out
}

fn render_operator_text(o: &OperatorEntry) -> String {
    format!(
        "Operator: {} (`{}`)\nCategory: {}\nPosition: {} (associativity: {}, left_bp: {}, right_bp: {}, newline_continues: {})\nSummary: {}\nRelated: {}\n",
        o.id,
        o.spelling,
        o.category,
        o.position,
        o.associativity,
        o.left_bp,
        o.right_bp,
        o.newline_continues,
        o.summary,
        o.related_ids.join(", ")
    )
}

fn render_keyword_text(k: &KeywordEntry) -> String {
    format!(
        "Keyword: `{}` (reserved, category: {})\nSummary: {}\nConstruct: {}\n",
        k.word, k.category, k.summary, k.construct_id
    )
}

fn render_contextual_text(c: &ContextualForm) -> String {
    format!(
        "Contextual form: {} (`{}` — not reserved)\nContext: {}\nSummary: {}\nRelated: {}\n",
        c.id,
        c.spelling,
        c.context,
        c.summary,
        c.related_ids.join(", ")
    )
}

fn list_syntax() -> TopicContent {
    let keywords = all_keywords();
    let mut results = BTreeMap::new();
    results.insert(
        "constructs".into(),
        JsonVal::Array(CONSTRUCTS.iter().map(construct_to_json).collect()),
    );
    results.insert(
        "contextual_forms".into(),
        JsonVal::Array(CONTEXTUAL_FORMS.iter().map(contextual_to_json).collect()),
    );
    results.insert(
        "keywords".into(),
        JsonVal::Array(keywords.iter().map(keyword_to_json).collect()),
    );
    results.insert(
        "operators".into(),
        JsonVal::Array(OPERATORS.iter().map(operator_to_json).collect()),
    );

    TopicContent {
        results_json: JsonVal::Object(results),
        text_body: render_syntax_list_text(&keywords),
    }
}

fn lookup_syntax(selector: &str) -> ItemLookup {
    // 1. Exact construct ID match (e.g., `match`, `contracts`, `pools`, `async`).
    if let Some(c) = CONSTRUCTS.iter().find(|c| c.id == selector) {
        let mut results = BTreeMap::new();
        results.insert("entry_kind".into(), JsonVal::Str("construct".into()));
        results.insert("construct".into(), construct_to_json(c));
        return ItemLookup::Found {
            canonical_id: c.id.to_string(),
            content: TopicContent {
                results_json: JsonVal::Object(results),
                text_body: render_construct_text(c),
            },
        };
    }

    // 2. Exact operator ID or spelling/alias lookup (handles `-` ambiguity between `op.neg` and `op.sub`).
    if let Some(op) = OPERATORS.iter().find(|o| o.id == selector) {
        let mut results = BTreeMap::new();
        results.insert("entry_kind".into(), JsonVal::Str("operator".into()));
        results.insert("operator".into(), operator_to_json(op));
        return ItemLookup::Found {
            canonical_id: op.id.to_string(),
            content: TopicContent {
                results_json: JsonVal::Object(results),
                text_body: render_operator_text(op),
            },
        };
    }

    let mut matching_ops: Vec<&OperatorEntry> = OPERATORS
        .iter()
        .filter(|o| o.spelling == selector || o.aliases.contains(&selector))
        .collect();
    if matching_ops.len() > 1 {
        let mut candidates: Vec<&'static str> = matching_ops.iter().map(|o| o.id).collect();
        candidates.sort_unstable();
        candidates.dedup();
        return ItemLookup::Ambiguous { candidates };
    }
    if let Some(op) = matching_ops.pop() {
        // For keyword `as`, return the operator entry (which documents both cast bp and keyword).
        let mut results = BTreeMap::new();
        results.insert("entry_kind".into(), JsonVal::Str("operator".into()));
        results.insert("operator".into(), operator_to_json(op));
        return ItemLookup::Found {
            canonical_id: op.id.to_string(),
            content: TopicContent {
                results_json: JsonVal::Object(results),
                text_body: render_operator_text(op),
            },
        };
    }

    // 3. Exact reserved keyword lookup (via `Keyword::from_ident`).
    if let Some(kw) = Keyword::from_ident(selector) {
        let (category, summary, construct_id) = keyword_metadata(kw);
        let entry = KeywordEntry {
            word: kw.as_str(),
            category,
            summary,
            construct_id,
        };
        let mut results = BTreeMap::new();
        results.insert("entry_kind".into(), JsonVal::Str("keyword".into()));
        results.insert("keyword".into(), keyword_to_json(&entry));
        return ItemLookup::Found {
            canonical_id: entry.word.to_string(),
            content: TopicContent {
                results_json: JsonVal::Object(results),
                text_body: render_keyword_text(&entry),
            },
        };
    }

    // 4. Contextual form lookup (id, spelling, or alias).
    if let Some(ctx) = CONTEXTUAL_FORMS
        .iter()
        .find(|c| c.id == selector || c.spelling == selector || c.aliases.contains(&selector))
    {
        let mut results = BTreeMap::new();
        results.insert("entry_kind".into(), JsonVal::Str("contextual_form".into()));
        results.insert("contextual_form".into(), contextual_to_json(ctx));
        return ItemLookup::Found {
            canonical_id: ctx.id.to_string(),
            content: TopicContent {
                results_json: JsonVal::Object(results),
                text_body: render_contextual_text(ctx),
            },
        };
    }

    // 5. Construct aliases (deterministic ambiguity check).
    match resolve_with_aliases(selector, CONSTRUCTS, |c| c.id, |c| c.aliases) {
        AliasMatch::Exact(id) | AliasMatch::Alias(id) => {
            let c = CONSTRUCTS
                .iter()
                .find(|x| x.id == id)
                .expect("resolved construct id must exist");
            let mut results = BTreeMap::new();
            results.insert("entry_kind".into(), JsonVal::Str("construct".into()));
            results.insert("construct".into(), construct_to_json(c));
            ItemLookup::Found {
                canonical_id: c.id.to_string(),
                content: TopicContent {
                    results_json: JsonVal::Object(results),
                    text_body: render_construct_text(c),
                },
            }
        }
        AliasMatch::Ambiguous(candidates) => ItemLookup::Ambiguous { candidates },
        AliasMatch::NotFound => ItemLookup::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use trout_check::{CheckOptions, VerifierPolicy, check_workspace};
    use trout_syntax::ast::{ExprKind, TopItemKind, UnaryOp};
    use trout_syntax::parse_source;
    use trout_verify::verify_workspace;

    fn parse_single_expr(expr: &str) -> trout_syntax::ast::Expr {
        let src = format!("fn f(x: i64, y: i64, z: i64) -> i64 {{\n    {expr}\n}}\n");
        let file = parse_source(&src).unwrap_or_else(|e| panic!("failed to parse `{expr}`: {e:?}"));
        let TopItemKind::Fn(f) = &file.items[0].kind else {
            panic!("expected fn item");
        };
        f.body
            .tail
            .as_deref()
            .expect("expected trailing expression in block")
            .clone()
    }

    #[test]
    fn all_40_reserved_keywords_round_trip_and_resolve() {
        let kws = all_keywords();
        assert_eq!(kws.len(), 40);
        assert_eq!(kws.len(), ALL_KEYWORDS.len());

        let mut seen = BTreeSet::new();
        for k in &kws {
            assert!(seen.insert(k.word), "duplicate keyword {}", k.word);
            let parsed = Keyword::from_ident(k.word).expect("must parse as Keyword");
            assert_eq!(parsed.as_str(), k.word);
            assert!(
                matches!(lookup_syntax(k.word), ItemLookup::Found { .. }),
                "keyword `{}` must resolve cleanly",
                k.word
            );
        }

        // Contextual forms must NOT be in ALL_KEYWORDS.
        for ctx in CONTEXTUAL_FORMS {
            assert!(
                Keyword::from_ident(ctx.spelling).is_none(),
                "contextual form `{}` should not be a reserved keyword",
                ctx.spelling
            );
            assert!(matches!(
                lookup_syntax(ctx.spelling),
                ItemLookup::Found { .. }
            ));
        }
    }

    #[test]
    fn operator_lookups_cover_ambiguity_and_all_families() {
        // `-` is intentionally ambiguous between prefix negation and infix subtraction.
        assert_eq!(
            lookup_syntax("-"),
            ItemLookup::Ambiguous {
                candidates: vec!["op.neg", "op.sub"]
            }
        );

        // Unambiguous IDs and spellings resolve deterministically.
        for (query, expected_id) in [
            ("op.neg", "op.neg"),
            ("prefix-minus", "op.neg"),
            ("op.sub", "op.sub"),
            ("infix-minus", "op.sub"),
            ("+%", "op.add_wrap"),
            ("-?", "op.sub_chk"),
            ("*|", "op.mul_sat"),
            ("<<", "op.shl"),
            (">>", "op.shr"),
            ("..", "op.range"),
            ("as", "op.cast"),
            ("match", "match"),
            ("contracts", "contracts"),
        ] {
            assert!(
                matches!(lookup_syntax(query), ItemLookup::Found { ref canonical_id, .. } if canonical_id == expected_id),
                "expected `{query}` -> `{expected_id}`, got {:?}",
                lookup_syntax(query)
            );
        }

        assert_eq!(lookup_syntax("not_a_syntax_item"), ItemLookup::NotFound);
    }

    #[test]
    fn ast_grouping_matches_catalog_binding_powers() {
        let bp = |id: &str| {
            let op = OPERATORS.iter().find(|o| o.id == id).unwrap();
            (op.left_bp, op.right_bp)
        };

        // `x & 1 == 0` -> `(x & 1) == 0` because BitAnd (13,14) > Eq (5,6).
        assert!(bp("op.bit_and").0 > bp("op.eq").0);
        let e1 = parse_single_expr("x & 1 == 0");
        assert!(matches!(
            e1.kind,
            ExprKind::Binary {
                op: BinOp::Eq,
                lhs,
                ..
            } if matches!(lhs.kind, ExprKind::Binary { op: BinOp::BitAnd, .. })
        ));

        // `x +% y *% z` -> `x +% (y *% z)` because MulWrap (17,18) > AddWrap (15,16).
        assert!(bp("op.mul_wrap").0 > bp("op.add_wrap").0);
        let e2 = parse_single_expr("x +% y *% z");
        assert!(matches!(
            e2.kind,
            ExprKind::Binary {
                op: BinOp::AddWrap,
                rhs,
                ..
            } if matches!(rhs.kind, ExprKind::Binary { op: BinOp::MulWrap, .. })
        ));

        // `x + y << 1` -> `x + (y << 1)` because Shl (17,18) > Add (15,16).
        assert!(bp("op.shl").0 > bp("op.add").0);
        let e3 = parse_single_expr("x + y << 1");
        assert!(matches!(
            e3.kind,
            ExprKind::Binary {
                op: BinOp::Add,
                rhs,
                ..
            } if matches!(rhs.kind, ExprKind::Binary { op: BinOp::Shl, .. })
        ));

        // `-x as i64` -> `(-x) as i64` because prefix Neg right_bp (21) > Cast left_bp (19).
        assert!(bp("op.neg").1 > bp("op.cast").0);
        let e4 = parse_single_expr("-x as i64");
        assert!(matches!(
            e4.kind,
            ExprKind::Cast { expr, .. }
                if matches!(expr.kind, ExprKind::Unary { op: UnaryOp::Neg, .. })
        ));

        // `x..y | 1` -> `x..(y | 1)` because BitOr (9,10) > Range (7,8).
        assert!(bp("op.bit_or").0 > bp("op.range").0);
        let e5 = parse_single_expr("x..y | 1");
        assert!(matches!(
            e5.kind,
            ExprKind::Binary {
                op: BinOp::Range,
                rhs,
                ..
            } if matches!(rhs.kind, ExprKind::Binary { op: BinOp::BitOr, .. })
        ));
    }

    #[test]
    fn all_syntax_examples_validate_through_real_frontend_and_verifier() {
        let examples = all_examples();
        assert!(!examples.is_empty());

        let mut verified_fail_seen = false;
        let mut parse_fail_seen = false;

        for (construct_id, ex) in examples {
            let src = render_example_source(ex);
            match ex.expected {
                "parse_ok" => {
                    parse_source(&src).unwrap_or_else(|e| {
                        panic!(
                            "example `{}` ({construct_id}) failed to parse: {e:?}",
                            ex.title
                        )
                    });
                }
                "parse_fail" => {
                    parse_fail_seen = true;
                    let err = parse_source(&src).expect_err(&format!(
                        "example `{}` ({construct_id}) was expected to fail parsing",
                        ex.title
                    ));
                    if let Some(code) = ex.expected_code {
                        assert_eq!(
                            err.code, code,
                            "example `{}` parse error code mismatch",
                            ex.title
                        );
                    }
                }
                "check_ok" => {
                    let file = parse_source(&src).unwrap_or_else(|e| {
                        panic!(
                            "example `{}` ({construct_id}) failed to parse: {e:?}",
                            ex.title
                        )
                    });
                    let checked = check_workspace(&[file], &[], CheckOptions::default());
                    assert!(
                        checked.diagnostics.is_empty(),
                        "example `{}` ({construct_id}) failed check: {:?}",
                        ex.title,
                        checked.diagnostics
                    );
                }
                "verify_ok" => {
                    let file = parse_source(&src).unwrap();
                    let checked =
                        check_workspace(std::slice::from_ref(&file), &[], CheckOptions::default());
                    assert!(
                        checked.diagnostics.is_empty(),
                        "example `{}` ({construct_id}) failed check: {:?}",
                        ex.title,
                        checked.diagnostics
                    );
                    let reports = verify_workspace(&[file], &[], &VerifierPolicy::default());
                    assert!(!reports.is_empty());
                    for r in &reports {
                        assert!(
                            r.overall.is_proven(),
                            "example `{}` ({construct_id}) did not verify: {:?}",
                            ex.title,
                            r
                        );
                    }
                }
                "verify_fail" => {
                    verified_fail_seen = true;
                    let file = parse_source(&src).unwrap();
                    let checked =
                        check_workspace(std::slice::from_ref(&file), &[], CheckOptions::default());
                    assert!(checked.diagnostics.is_empty());
                    let reports = verify_workspace(&[file], &[], &VerifierPolicy::default());
                    let failed_codes: Vec<&str> = reports
                        .iter()
                        .flat_map(|r| r.obligations.iter())
                        .filter(|o| !o.status.is_proven())
                        .map(|o| o.code)
                        .collect();
                    assert!(
                        !failed_codes.is_empty(),
                        "example `{}` ({construct_id}) was expected to fail verification",
                        ex.title
                    );
                    if let Some(code) = ex.expected_code {
                        assert!(
                            failed_codes.contains(&code),
                            "example `{}` expected code `{code}`, got {:?}",
                            ex.title,
                            failed_codes
                        );
                    }
                }
                other => panic!("unexpected example expected mode `{other}`"),
            }
        }

        assert!(
            verified_fail_seen,
            "expected at least one verify_fail example"
        );
        assert!(parse_fail_seen, "expected at least one parse_fail example");
    }
}
