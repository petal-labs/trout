//! A bare variant name that more than one enum defines (`E0180`) resolves from a qualifier or
//! from the expected type; otherwise `trout check` reports it and suggests `Enum::Variant`.

use trout_check::{CheckOptions, check_workspace};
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
