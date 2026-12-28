//! Unit operands in arithmetic and bitwise operators (`E0181`) and negation statements that
//! have no effect (`E0182`).

use trout_check::{CheckOptions, check_workspace};
use trout_syntax::{Span, parse_source};

fn diags(src: &str) -> Vec<(&'static str, String, Span)> {
    let f = parse_source(src).unwrap();
    check_workspace(&[f], &[], CheckOptions::default())
        .diagnostics
        .into_iter()
        .map(|d| (d.code, d.message, d.span))
        .collect()
}

fn with_code(src: &str, code: &str) -> Vec<(&'static str, String, Span)> {
    diags(src)
        .into_iter()
        .filter(|(c, _, _)| *c == code)
        .collect()
}

#[test]
fn unit_operand_in_arithmetic_is_rejected() {
    for (op, name) in [("-", "-"), ("+", "+"), ("*", "*"), ("&", "&"), ("<<", "<<")] {
        let src = format!("fn f() -> i64 {{ while false {{ }} {op} 1 }}");
        let found = with_code(&src, "E0181");
        assert_eq!(found.len(), 1, "`{op}`: {:?}", diags(&src));
        let (_, message, span) = &found[0];
        assert!(message.contains(&format!("`{name}`")), "{message}");
        assert!(message.contains("unit"), "{message}");
        let start = src.find("while").unwrap();
        assert_eq!(span.start, start, "`{op}` span {span:?}");
        assert!(src[span.start..span.end].contains(&format!(" {op} ")));
    }
    let tilde = "fn f() -> i64 { ~while false { } }";
    let found = with_code(tilde, "E0181");
    assert_eq!(found.len(), 1, "{:?}", diags(tilde));
    assert!(found[0].1.contains("`~`") && found[0].1.contains("unit"));
}

#[test]
fn unit_comparisons_untouched() {
    for src in [
        "fn f() -> bool { () == () }",
        "fn f() -> bool { () != () }",
        "fn f(a: bool) -> bool { a && a || a }",
    ] {
        assert!(
            with_code(src, "E0181").is_empty(),
            "{src}: {:?}",
            diags(src)
        );
    }
}

#[test]
fn negation_statement_has_no_effect() {
    let src = "fn f(total: i64, discount: i64) -> i64 { let t = total\n -discount\n t }";
    let found = with_code(src, "E0182");
    assert_eq!(found.len(), 1, "{:?}", diags(src));
    let (_, message, span) = &found[0];
    assert!(message.contains("no effect"), "{message}");
    assert!(message.contains("previous line"), "{message}");
    assert_eq!(&src[span.start..span.end], "-discount");
}

#[test]
fn negation_tail_is_fine() {
    let src = "fn f(x: i64) -> i64 { -x }";
    assert!(diags(src).is_empty(), "{:?}", diags(src));
}
