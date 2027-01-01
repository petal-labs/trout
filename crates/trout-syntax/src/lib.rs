//! Trout syntax crate: lexer, AST, parser, and zero-config canonical formatter.

pub mod ast;
pub mod fmt;
pub mod lexer;
pub mod parser;
pub mod span;

pub use ast::SourceFile;
pub use fmt::format_file;
pub use lexer::{ALL_KEYWORDS, Keyword, LexError, Token, TokenKind, lex};
pub use parser::{
    CAST_LEFT_BP, PREFIX_RIGHT_BP, ParseError, bin_op_binding_power, is_primitive_type,
    parse_source,
};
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
    fn public_imports_roundtrip_only_at_file_scope() {
        let text = "// public name\npub use response::Response as Reply\nuse router\n";
        let file = parse_source(text).unwrap();
        assert!(file.imports[0].reexport);
        assert_eq!(
            &text[file.imports[0].span.start..file.imports[0].span.end],
            "pub use response::Response as Reply"
        );
        assert!(!file.imports[1].reexport);
        let formatted = format_file(&file);
        assert!(formatted.contains("// public name\npub use response::Response as Reply"));
        assert_eq!(format_file(&parse_source(&formatted).unwrap()), formatted);
        for invalid in [
            "spec S { pub use owner::f }",
            "impl S { pub use owner::f }",
            "pub use owner::*",
            "pub use owner::{a, b}",
        ] {
            assert!(parse_source(invalid).is_err(), "{invalid}");
        }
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
}

#[cfg(test)]
mod newline_tests {
    use crate::ast::*;
    use crate::{format_file, parse_source};

    fn body(src: &str) -> Block {
        let file = parse_source(src).unwrap_or_else(|e| panic!("{}: {src}", e.message));
        for item in file.items {
            if let TopItemKind::Fn(f) = item.kind {
                return f.body;
            }
        }
        panic!("no fn in {src}");
    }

    // Spans move when formatting rewrites the text, so compare Debug output
    // with the span fields removed.
    fn shape(b: &Block) -> String {
        let dbg = format!("{b:#?}");
        let mut out = String::new();
        let mut skip_indent: Option<usize> = None;
        for line in dbg.lines() {
            let indent = line.len() - line.trim_start().len();
            if let Some(i) = skip_indent {
                if indent == i && line.trim_start().starts_with('}') {
                    skip_indent = None;
                }
                continue;
            }
            if line.trim_end().ends_with("Span {") {
                skip_indent = Some(indent);
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    fn assert_round_trips(src: &str) {
        let formatted = format_file(&parse_source(src).unwrap());
        assert_eq!(
            shape(&body(src)),
            shape(&body(&formatted)),
            "{src}\n---\n{formatted}"
        );
        assert_eq!(format_file(&parse_source(&formatted).unwrap()), formatted);
    }

    fn is_neg_int(e: &Expr, n: &str) -> bool {
        matches!(&e.kind, ExprKind::Unary { op: UnaryOp::Neg, expr }
            if matches!(&expr.kind, ExprKind::IntLit(v) if v == n))
    }

    #[test]
    fn leading_minus_after_block_starts_new_expression() {
        let src = "fn f(n: i64) -> i64 {\n let mut i: i64 = 0\n while i < n {\n i += 1\n }\n -1\n}";
        let b = body(src);
        assert!(
            b.stmts.iter().any(
                |s| matches!(&s.kind, StmtKind::Expr(e) if matches!(e.kind, ExprKind::While { .. }))
            ),
            "{b:#?}"
        );
        assert!(is_neg_int(b.tail.as_ref().expect("tail"), "1"), "{b:#?}");
        assert_round_trips(src);
    }

    #[test]
    fn leading_minus_after_plain_expr_starts_new_expression() {
        let b = body("fn f(x: i64, n: i64) -> i64 {\n x\n -n\n}");
        assert_eq!(b.stmts.len(), 1);
        assert!(
            matches!(&b.stmts[0].kind, StmtKind::Expr(e) if matches!(&e.kind, ExprKind::Ident(_)))
        );
        let tail = b.tail.expect("tail");
        assert!(
            matches!(&tail.kind, ExprKind::Unary { op: UnaryOp::Neg, expr }
            if matches!(&expr.kind, ExprKind::Ident(_)))
        );
    }

    #[test]
    fn let_then_leading_minus_round_trips() {
        let src = "fn f(a: i64) -> i64 {\n let x = a;\n -x\n}";
        let b = body(src);
        assert_eq!(b.stmts.len(), 1);
        assert!(matches!(b.stmts[0].kind, StmtKind::Let { .. }));
        assert!(matches!(
            &b.tail.as_ref().expect("tail").kind,
            ExprKind::Unary {
                op: UnaryOp::Neg,
                ..
            }
        ));
        assert_round_trips(src);
    }

    #[test]
    fn same_line_block_binary_still_binary() {
        let b = body("fn f(c: bool) -> i64 {\n if c { 1 } else { 2 } + 10\n}");
        let tail = b.tail.expect("tail");
        match &tail.kind {
            ExprKind::Binary {
                op: BinOp::Add,
                lhs,
                rhs,
            } => {
                assert!(matches!(lhs.kind, ExprKind::If { .. }));
                assert!(matches!(&rhs.kind, ExprKind::IntLit(v) if v == "10"));
            }
            other => panic!("{other:#?}"),
        }
    }

    #[test]
    fn unary_minus_after_open_delimiters() {
        let b = body("fn f() {\n foo(\n -1)\n}");
        let e = match &b.tail {
            Some(t) => t.as_ref().clone(),
            None => match &b.stmts[0].kind {
                StmtKind::Expr(e) => e.clone(),
                other => panic!("{other:#?}"),
            },
        };
        match &e.kind {
            ExprKind::Call { args, .. } => {
                assert_eq!(args.len(), 1);
                assert!(format!("{:?}", args[0]).contains("Neg"), "{args:#?}");
            }
            other => panic!("{other:#?}"),
        }

        let b = body("fn f() {\n let x =\n -1\n x\n}");
        match &b.stmts[0].kind {
            StmtKind::Let { value, .. } => assert!(is_neg_int(value, "1"), "{value:#?}"),
            other => panic!("{other:#?}"),
        }

        let b = body("fn f() {\n let x = [1,\n -2]\n x\n}");
        match &b.stmts[0].kind {
            StmtKind::Let { value, .. } => match &value.kind {
                ExprKind::ArrayLit(items) => {
                    assert_eq!(items.len(), 2);
                    assert!(matches!(&items[0].kind, ExprKind::IntLit(v) if v == "1"));
                    assert!(is_neg_int(&items[1], "2"));
                }
                other => panic!("{other:#?}"),
            },
            other => panic!("{other:#?}"),
        }
    }

    #[test]
    fn dot_continuation_after_brace_kept() {
        let b = body("fn f(v: i64) -> i64 {\n { v }\n .len()\n}");
        assert!(b.stmts.is_empty(), "{b:#?}");
        let tail = b.tail.expect("tail");
        match &tail.kind {
            ExprKind::Call { callee, .. } => match &callee.kind {
                ExprKind::Field { target, name } => {
                    assert_eq!(name, "len");
                    assert!(matches!(target.kind, ExprKind::Block(_)));
                }
                other => panic!("{other:#?}"),
            },
            other => panic!("{other:#?}"),
        }
    }

    #[test]
    fn trailing_expr_stmt_keeps_semicolon() {
        let formatted = format_file(&parse_source("fn f() { g(); }").unwrap());
        assert!(formatted.contains("g();"), "{formatted}");
        let b = body(&formatted);
        assert!(b.tail.is_none(), "{b:#?}");
        assert_eq!(b.stmts.len(), 1);
        assert_eq!(format_file(&parse_source(&formatted).unwrap()), formatted);
    }
}

pub mod visit;
