//! Trout syntax crate: lexer, AST, parser, and zero-config canonical formatter.

pub mod ast;
pub mod fmt;
pub mod lexer;
pub mod parser;
pub mod span;

pub use ast::SourceFile;
pub use fmt::format_file;
pub use lexer::{ALL_KEYWORDS, Keyword, LexError, Token, TokenKind, lex};
pub use parser::{ParseError, is_primitive_type, parse_source};
pub use span::{LineCol, SourceFileMap, Span};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::PathBuf;

    #[test]
    fn exact_40_unique_reserved_keywords() {
        assert_eq!(ALL_KEYWORDS.len(), 40);
        let uniq: HashSet<&str> = ALL_KEYWORDS.iter().copied().collect();
        assert_eq!(uniq.len(), 40);
        for kw in ALL_KEYWORDS {
            let parsed = Keyword::from_ident(kw).expect("keyword must round-trip");
            assert_eq!(parsed.as_str(), kw);
        }
    }

    #[test]
    fn lexes_range_method_on_int_and_scientific_floats() {
        let toks = lex("0..xs.len 100.ms 1e100 1e-12 0xA1B2_C3D4 +% +| +?").unwrap();
        let kinds: Vec<_> = toks.iter().map(|t| &t.kind).collect();
        assert_eq!(kinds[0], &TokenKind::IntLit("0".into()));
        assert_eq!(kinds[1], &TokenKind::DotDot);
        assert_eq!(kinds[2], &TokenKind::Ident("xs".into()));
        assert_eq!(kinds[5], &TokenKind::IntLit("100".into()));
        assert_eq!(kinds[6], &TokenKind::Dot);
        assert_eq!(kinds[7], &TokenKind::Ident("ms".into()));
        assert_eq!(kinds[8], &TokenKind::FloatLit("1e100".into()));
        assert_eq!(kinds[9], &TokenKind::FloatLit("1e-12".into()));
        assert_eq!(kinds[10], &TokenKind::IntLit("0xA1B2_C3D4".into()));
        assert_eq!(kinds[11], &TokenKind::PlusWrap);
        assert_eq!(kinds[12], &TokenKind::PlusSat);
        assert_eq!(kinds[13], &TokenKind::PlusChk);
    }

    #[test]
    fn parse_and_format_roundtrip_all_five_reference_benchmarks() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("examples");

        let files = [
            "prefix_sums/prefix.spec.tr",
            "prefix_sums/prefix.tr",
            "moving_avg/stats.spec.tr",
            "moving_avg/stats.tr",
            "task_graph/task_graph.tr",
            "fetch_context/planner.spec.tr",
            "fetch_context/planner.tr",
            "spec_lock_tamper/auth.spec.tr",
            "spec_lock_tamper/auth_helpers.tr",
            "spec_lock_tamper/auth.tr",
            "mutants/prefix_sums_wrong_len.tr",
            "mutants/prefix_sums_overflow.tr",
            "mutants/prefix_sums_pool_too_small.tr",
            "mutants/task_graph_no_rollback.tr",
            "mutants/auth_helpers_tampered.tr",
        ];

        for rel in files {
            let full = root.join(rel);
            let src = std::fs::read_to_string(&full)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", full.display()));
            let ast1 = parse_source(&src)
                .unwrap_or_else(|e| panic!("parse failed on {rel}: {} ({:?})", e.message, e.span));
            let formatted1 = format_file(&ast1);
            let ast2 = parse_source(&formatted1).unwrap_or_else(|e| {
                panic!(
                    "re-parse after fmt failed on {rel}: {} ({:?})\n---\n{formatted1}",
                    e.message, e.span
                )
            });
            let formatted2 = format_file(&ast2);
            assert_eq!(
                formatted1, formatted2,
                "trout fmt must be strictly idempotent on {rel}"
            );
        }
    }

    #[test]
    fn leading_minus_on_new_line_does_not_continue_previous_statement() {
        // Regression test for #185 (UI C1): `let b = a\n-1` must NOT parse as `let b = a - 1`.
        let src = "\
fn f(a: i64) -> i64 {
    let b = a
    -1
}
";
        let file = parse_source(src).expect("should parse");
        let ast::TopItemKind::Fn(func) = &file.items[0].kind else {
            panic!("expected fn item");
        };
        assert_eq!(func.body.stmts.len(), 1);
        match &func.body.stmts[0].kind {
            ast::StmtKind::Let { value, .. } => {
                assert!(
                    matches!(&value.kind, ast::ExprKind::Ident(name) if name == "a"),
                    "expected `let b = a`, got {:?}",
                    value.kind
                );
            }
            other => panic!("expected let stmt, got {other:?}"),
        }
        let tail = func.body.tail.as_deref().expect("expected `-1` tail expr");
        assert!(
            matches!(
                &tail.kind,
                ast::ExprKind::Unary {
                    op: ast::UnaryOp::Neg,
                    expr,
                } if matches!(&expr.kind, ast::ExprKind::IntLit(v) if v == "1")
            ),
            "expected unary `-1` tail, got {:?}",
            tail.kind
        );

        // Formatter must round-trip without re-joining `-1` onto `let b = a`.
        let formatted = format_file(&file);
        assert_eq!(formatted, src);
        let reparsed = parse_source(&formatted).expect("reparse should succeed");
        assert_eq!(format_file(&reparsed), formatted);
    }

    #[test]
    fn leading_minus_after_expr_stmt_starts_new_statement() {
        let src = "\
fn f(a: i64) -> i64 {
    side_effect(a)
    -1
}
";
        let file = parse_source(src).expect("should parse");
        let ast::TopItemKind::Fn(func) = &file.items[0].kind else {
            panic!("expected fn item");
        };
        assert_eq!(func.body.stmts.len(), 1);
        assert!(matches!(
            &func.body.stmts[0].kind,
            ast::StmtKind::Expr(e) if matches!(&e.kind, ast::ExprKind::Call { .. })
        ));
        let tail = func.body.tail.as_deref().expect("expected `-1` tail expr");
        assert!(matches!(
            &tail.kind,
            ast::ExprKind::Unary {
                op: ast::UnaryOp::Neg,
                ..
            }
        ));
        assert_eq!(format_file(&file), src);
    }

    #[test]
    fn trailing_minus_and_delimited_minus_continue_as_subtraction() {
        // Spec v0.1 §2.2: trailing binary `-` and leading `-` inside `(...)`/`[...]` continue,
        // while a `{ ... }` block nested inside `(...)` resets statement termination.
        let src = "\
fn f(a: i64, xs: Slice[i64]) -> i64 {
    let trailing = a -
        1
    let grouped = (
        a
        - 1
    )
    let call_arg = g(
        a
        - 1,
    )
    let indexed = xs[
        a
        - 1
    ]
    let nested_block = g({
        let b = a
        -1
    })
    trailing + grouped + call_arg + indexed + nested_block
}
";
        let file = parse_source(src).expect("should parse");
        let ast::TopItemKind::Fn(func) = &file.items[0].kind else {
            panic!("expected fn item");
        };
        assert_eq!(func.body.stmts.len(), 5);

        let is_sub = |e: &ast::Expr| {
            matches!(
                &e.kind,
                ast::ExprKind::Binary {
                    op: ast::BinOp::Sub,
                    ..
                }
            )
        };

        // 0: `let trailing = a -\n 1`
        let ast::StmtKind::Let { value, .. } = &func.body.stmts[0].kind else {
            panic!("expected let");
        };
        assert!(is_sub(value), "expected binary sub for trailing `-`");

        // 1: `let grouped = (a\n - 1)`
        let ast::StmtKind::Let { value, .. } = &func.body.stmts[1].kind else {
            panic!("expected let");
        };
        assert!(
            matches!(&value.kind, ast::ExprKind::Grouped(inner) if is_sub(inner)),
            "expected grouped binary sub, got {:?}",
            value.kind
        );

        // 2: `let call_arg = g(a\n - 1,)`
        let ast::StmtKind::Let { value, .. } = &func.body.stmts[2].kind else {
            panic!("expected let");
        };
        assert!(
            matches!(&value.kind, ast::ExprKind::Call { args, .. } if args.len() == 1 && is_sub(&args[0].expr)),
            "expected call arg binary sub, got {:?}",
            value.kind
        );

        // 3: `let indexed = xs[a\n - 1]`
        let ast::StmtKind::Let { value, .. } = &func.body.stmts[3].kind else {
            panic!("expected let");
        };
        assert!(
            matches!(
                &value.kind,
                ast::ExprKind::Bracket { items, .. }
                    if items.len() == 1
                        && matches!(&items[0], ast::BracketItem::Expr(e) if is_sub(e))
            ),
            "expected bracket index binary sub, got {:?}",
            value.kind
        );

        // 4: `let nested_block = g({ let b = a\n -1 })` -> `let b = a` + tail `-1`
        let ast::StmtKind::Let { value, .. } = &func.body.stmts[4].kind else {
            panic!("expected let");
        };
        let ast::ExprKind::Call { args, .. } = &value.kind else {
            panic!("expected call");
        };
        let ast::ExprKind::Block(blk) = &args[0].expr.kind else {
            panic!("expected block arg");
        };
        assert_eq!(blk.stmts.len(), 1);
        assert!(matches!(
            &blk.stmts[0].kind,
            ast::StmtKind::Let { value, .. } if matches!(&value.kind, ast::ExprKind::Ident(n) if n == "a")
        ));
        assert!(matches!(
            blk.tail.as_deref().map(|e| &e.kind),
            Some(ast::ExprKind::Unary {
                op: ast::UnaryOp::Neg,
                ..
            })
        ));

        // Formatter idempotency
        let formatted = format_file(&file);
        let reparsed = parse_source(&formatted).expect("reparse should succeed");
        assert_eq!(format_file(&reparsed), formatted);
    }
}

pub mod visit;
