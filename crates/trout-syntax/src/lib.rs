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
}

pub mod visit;
