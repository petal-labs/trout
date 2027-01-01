//! Unit operands in arithmetic and bitwise operators (`E0181`) and negation statements that
//! have no effect (`E0182`).

use std::{fs, path::Path};
use trout_check::{CheckOptions, check_workspace, stdlib};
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
fn negated_call_statement_is_discarded_not_effect_free() {
    let src = "fn g() -> i64 { 1 }\nfn f() -> i64 { -g()\n 0 }";
    let found = with_code(src, "E0182");
    assert_eq!(found.len(), 1, "{:?}", diags(src));
    let (_, message, _) = &found[0];
    assert!(message.contains("discarded"), "{message}");
    assert!(!message.contains("no effect"), "{message}");
    assert!(message.contains("previous line"), "{message}");
}

#[test]
fn pure_line_then_negated_tail_is_rejected() {
    for prev in ["a.n", "a.n * 2 + 1", "(a.n < 3)", "7", "a"] {
        let src =
            format!("struct P {{ n: i64 }}\nfn f(a: P, b: i64) -> i64 {{\n    {prev}\n    - b\n}}");
        let found = with_code(&src, "E0182");
        assert_eq!(found.len(), 1, "`{prev}`: {:?}", diags(&src));
        let (_, message, span) = &found[0];
        assert!(message.contains("previous line"), "{message}");
        assert_eq!(&src[span.start..span.end], "- b");
    }
}

#[test]
fn effectful_line_then_negated_tail_is_fine() {
    for src in [
        "fn g() { }\nfn f(b: i64) -> i64 {\n    g()\n    -b\n}",
        "fn f(a: i64, b: i64) -> i64 {\n    let x = a\n    -b\n}",
        "fn f(a: i64, b: i64) -> i64 {\n    let mut x = a\n    x = b\n    -x\n}",
        "struct P { n: i64 }\nimpl P { fn get(self) -> i64 { self.n } }\nfn f(p: P, b: i64) -> i64 {\n    p.get()\n    -b\n}",
    ] {
        assert!(
            with_code(src, "E0182").is_empty(),
            "{src}: {:?}",
            diags(src)
        );
    }
}

#[test]
fn negation_tail_is_fine() {
    let src = "fn f(x: i64) -> i64 { -x }";
    assert!(diags(src).is_empty(), "{:?}", diags(src));
}

fn e0181_count(src: &str) -> usize {
    with_code(src, "E0181").len()
}

#[test]
fn unit_call_operand_is_rejected() {
    let src = "fn g() { }\nfn f() -> i64 { g() - 1 }";
    assert_eq!(e0181_count(src), 1, "{:?}", diags(src));
    let src = "fn g() { }\nfn f() -> i64 { -g() }";
    assert_eq!(e0181_count(src), 1, "{:?}", diags(src));
}

#[test]
fn unit_match_and_block_operands_are_rejected() {
    let src = "fn f(x: i64) -> i64 { match x { 1 => { }, _ => { } } - 1 }";
    assert_eq!(e0181_count(src), 1, "{:?}", diags(src));
    let src = "fn f() -> i64 { let y = { let a = 1; } - 1; y }";
    assert_eq!(e0181_count(src), 1, "{:?}", diags(src));
}

#[test]
fn non_unit_operands_are_clean() {
    for src in [
        "fn id[T](x: T) -> T { x }\nfn f() -> i64 { id[i64](1) - 1 }",
        "fn h() -> i64 { 1 }\nfn f() -> i64 { h() - 1 }",
        "fn f(x: i64) -> i64 { match x { 1 => { 2 }, _ => { 3 } } - 1 }",
        "fn f() -> i64 { { let a = 1; a } - 1 }",
    ] {
        assert_eq!(e0181_count(src), 0, "{src}: {:?}", diags(src));
    }
}

fn tr_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            tr_files(&path, out);
        } else if path.extension().is_some_and(|x| x == "tr") {
            out.push(path);
        }
    }
}

/// Every `.tr` file in std, the examples and the benchmarks checks without `E0181` or
/// `E0182`, so neither rule rejects code the repository already relies on.
#[test]
fn corpus_has_no_unit_operand_or_negation_diagnostics() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for dir in ["std", "examples", "benchmarks"] {
        tr_files(&root.join(dir), &mut files);
    }
    files.sort();
    assert!(files.len() > 50, "corpus not found: {} files", files.len());
    let mut found = Vec::new();
    for path in &files {
        let src = fs::read_to_string(path).unwrap();
        let name = path.display().to_string();
        let ast = parse_source(&src).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let linked = if ast
            .module_imports()
            .any(|i| i.path.segments[0].name != "std")
        {
            if let Some(manifest) = path
                .ancestors()
                .map(|p| p.join("trout.toml"))
                .find(|p| p.is_file())
            {
                trout_check::resolve_project(&manifest).map(|project| project.files)
            } else {
                let entry = path.canonicalize().unwrap();
                trout_check::manifest::discover_loose_files(&entry, &[])
                    .and_then(|sources| stdlib::link_local(sources.units, &entry, "<loose>"))
                    .map(|(files, _)| files)
            }
        } else {
            stdlib::link(vec![(path.clone(), src, ast)])
        }
        .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let asts: Vec<_> = linked.into_iter().map(|(_, _, ast)| ast).collect();
        for d in check_workspace(&asts, &[], CheckOptions::default()).diagnostics {
            if d.code == "E0181" || d.code == "E0182" {
                found.push(format!("{name}: {} {}: {}", d.code, d.symbol, d.message));
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
}
