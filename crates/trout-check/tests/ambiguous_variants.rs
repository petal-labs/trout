//! A bare variant name that more than one enum defines (`E0180`) resolves from a qualifier or
//! from the expected type; otherwise `trout check` reports it and suggests `Enum::Variant`.

use std::{fs, path::Path};
use trout_check::{CheckOptions, check_workspace, stdlib};
use trout_syntax::parse_source;

const ENUMS: &str = "enum DemoMsg {\n    Add(i64),\n    Reset,\n}\n\n\
                     enum TodoMsg {\n    Add,\n    Toggle(i64),\n}\n\n";

const SHARED_RESET: &str = "enum DemoMsg {\n    Add(i64),\n    Reset,\n}\n\n\
                            enum TodoMsg {\n    Add,\n    Reset,\n    Toggle(i64),\n}\n\n";

fn diags(src: &str) -> Vec<(&'static str, String)> {
    let f = parse_source(src).unwrap();
    check_workspace(&[f], &[], CheckOptions::default())
        .diagnostics
        .into_iter()
        .map(|d| (d.code, d.message))
        .collect()
}

/// Checks `src` as `main.tr` with the std modules it imports linked in.
fn e0180_with_std(src: &str) -> Vec<String> {
    let ast = parse_source(src).unwrap();
    let files: Vec<_> = stdlib::link(vec![("main.tr".into(), src.to_owned(), ast)])
        .unwrap()
        .into_iter()
        .map(|(_, _, ast)| ast)
        .collect();
    assert!(files.len() > 1, "std was not linked");
    check_workspace(&files, &[], CheckOptions::default())
        .diagnostics
        .into_iter()
        .filter(|d| d.code == "E0180")
        .map(|d| format!("{}: {}", d.symbol, d.message))
        .collect()
}

fn e0180(src: &str) -> Vec<String> {
    diags(src)
        .into_iter()
        .filter(|(c, _)| *c == "E0180")
        .map(|(_, m)| m)
        .collect()
}

#[test]
fn bare_ambiguous_variant_is_e0180() {
    let src = format!("{ENUMS}fn main() -> i64 {{\n    let m = Add(5)\n    0\n}}\n");
    let found = e0180(&src);
    assert_eq!(found.len(), 1, "{:?}", diags(&src));
    let message = &found[0];
    assert!(message.contains("DemoMsg"), "{message}");
    assert!(message.contains("TodoMsg"), "{message}");
    assert!(message.contains("DemoMsg::Add"), "{message}");
}

#[test]
fn bare_ambiguous_unit_variant_is_e0180() {
    let src = format!("{SHARED_RESET}fn main() -> i64 {{\n    let r = Reset\n    0\n}}\n");
    let found = e0180(&src);
    assert_eq!(found.len(), 1, "{:?}", diags(&src));
    assert!(found[0].contains("DemoMsg") && found[0].contains("TodoMsg"));
    assert!(found[0].contains("::Reset"), "{}", found[0]);
}

#[test]
fn expected_type_disambiguates() {
    let cases = [
        format!("{ENUMS}fn main() -> i64 {{\n    let m: DemoMsg = Add(5)\n    0\n}}\n"),
        format!(
            "{ENUMS}fn pick(m: DemoMsg) -> i64 {{\n    0\n}}\n\n\
             fn main() -> i64 {{\n    pick(Add(5))\n}}\n"
        ),
        format!(
            "{ENUMS}fn make(n: i64) -> DemoMsg {{\n    if n > 0 {{\n        return Add(5)\n    }}\n    Add(n)\n}}\n\n\
             fn main() -> i64 {{\n    0\n}}\n"
        ),
        format!(
            "{ENUMS}struct Holder {{\n    msg: DemoMsg,\n}}\n\n\
             fn main() -> i64 {{\n    let h = Holder {{ msg: Add(5) }}\n    0\n}}\n"
        ),
        format!(
            "{SHARED_RESET}fn pick(m: DemoMsg) -> i64 {{\n    0\n}}\n\n\
             fn main() -> i64 {{\n    let r: TodoMsg = Reset\n    pick(Reset)\n}}\n"
        ),
    ];
    for src in &cases {
        assert!(e0180(src).is_empty(), "{src}\n{:?}", diags(src));
    }
}

#[test]
fn qualified_variants_never_ambiguous() {
    let src = format!(
        "{ENUMS}fn main() -> i64 {{\n    let d = DemoMsg::Add(5)\n    let t = TodoMsg::Add\n    0\n}}\n"
    );
    assert!(e0180(&src).is_empty(), "{:?}", diags(&src));
}

#[test]
fn user_variant_named_like_std() {
    let choice = "enum Choice {\n    Some(i64),\n    None,\n}\n\n";
    let clean = format!(
        "{choice}fn main() -> i64 {{\n    let o: Option[i64] = Some(1)\n    let c: Choice = Some(2)\n    0\n}}\n"
    );
    assert!(e0180(&clean).is_empty(), "{:?}", diags(&clean));
    let bare = format!("{choice}fn main() -> i64 {{\n    let x = Some(3)\n    0\n}}\n");
    let found = e0180(&bare);
    assert_eq!(found.len(), 1, "{:?}", diags(&bare));
    assert!(found[0].contains("Option") && found[0].contains("Choice"));
}

/// A user enum named `Result` or `Option` is the one enum its variants build, not a second
/// candidate beside the built-in of the same name.
#[test]
fn user_enum_named_like_builtin_is_not_ambiguous() {
    let src = "enum Result[T, E] {\n    Ok(T),\n    Err(E),\n}\n\n\
               enum Option[T] {\n    Some(T),\n    None,\n}\n\n\
               fn main() -> i64 {\n    let r = Ok(3)\n    let o = Some(4)\n    let n = None\n    0\n}\n";
    assert!(e0180(src).is_empty(), "{:?}", diags(src));
}

/// A user enum that declares `None` or `Ok` must not make std's own bare `None` or `Ok`
/// ambiguous: in std code only built-in and std enums are candidates.
#[test]
fn user_none_variant_does_not_break_std() {
    let slot = "enum Slot {\n    None,\n    Empty,\n}\n\n";
    let main = "fn main() -> i64 {\n    0\n}\n";
    for module in ["collections", "log", "http"] {
        let src = format!("use std::{module}\n\n{slot}{main}");
        assert!(
            e0180_with_std(&src).is_empty(),
            "{module}: {:?}",
            e0180_with_std(&src)
        );
    }
    let status = "enum Status {\n    Ok(i64),\n    Failed,\n}\n\n";
    let src = format!("use std::result\n\n{status}{main}");
    assert!(
        e0180_with_std(&src).is_empty(),
        "{:?}",
        e0180_with_std(&src)
    );
    // User code keeps the rule: a bare `None` needs an expected type to choose.
    let bare =
        format!("use std::collections\n\n{slot}fn main() -> i64 {{\n    let s = None\n    0\n}}\n");
    let found = e0180_with_std(&bare);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].starts_with("main:"), "{found:?}");
    let typed = format!(
        "use std::collections\n\n{slot}fn main() -> i64 {{\n    let s: Option[i64] = None\n    let t: Slot = None\n    0\n}}\n"
    );
    assert!(
        e0180_with_std(&typed).is_empty(),
        "{:?}",
        e0180_with_std(&typed)
    );
}

/// Every std module at once, beside a user enum declaring `Some`, `None`, `Ok` and `Err`.
#[test]
fn user_builtin_variant_names_do_not_break_any_std_module() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../std");
    let mut modules: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "tr"))
        .map(|p| p.file_stem().unwrap().to_str().unwrap().to_owned())
        .collect();
    modules.sort();
    let uses: String = modules.iter().map(|m| format!("use std::{m}\n")).collect();
    let src = format!(
        "{uses}\nenum Mine {{\n    Some(i64),\n    None,\n    Ok(i64),\n    Err(i64),\n}}\n\n\
         fn main() -> i64 {{\n    0\n}}\n"
    );
    assert!(
        e0180_with_std(&src).is_empty(),
        "{:?}",
        e0180_with_std(&src)
    );
}

#[test]
fn generic_struct_literal_field_uses_expected_type() {
    let wrap = "struct Wrap[T] {\n    v: T,\n}\n\nstruct Pair[T] {\n    a: T,\n    b: T,\n}\n\n";
    let clean = format!(
        "{ENUMS}{wrap}fn make(d: DemoMsg) -> i64 {{\n    let w: Wrap[DemoMsg] = Wrap {{ v: Add(8) }}\n    let p = Pair {{ a: d, b: Add(1) }}\n    0\n}}\n"
    );
    assert!(e0180(&clean).is_empty(), "{:?}", diags(&clean));
    // With no binding for `T`, the field has no expected type.
    let unbound =
        format!("{ENUMS}{wrap}fn main() -> i64 {{\n    let w = Wrap {{ v: Add(8) }}\n    0\n}}\n");
    assert_eq!(e0180(&unbound).len(), 1, "{:?}", diags(&unbound));
}
