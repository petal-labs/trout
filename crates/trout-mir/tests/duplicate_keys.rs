//! The definitions the duplicate-definition check (`E0319`) refuses still collapse in
//! lowering: one key keeps one body, so a call cannot reach the other. Same-name
//! receiverless functions of two types stay apart, and each spelling reaches the body the
//! shared resolver names.

use std::collections::BTreeMap;
use trout_mir::{interp::run_mir_main, lower_to_mir};
use trout_syntax::parse_source;

const TYPES: &str = "struct S {\n    v: i64,\n}\n\nstruct T {\n    v: i64,\n}\n\n";

/// Lowers `items` and `main` returning `body`, without the checker, and runs it.
fn run(items: &str, body: &str) -> i64 {
    let src = format!("{TYPES}{items}\nfn main() -> i64 {{\n    {body}\n}}\n");
    let file = parse_source(&src).unwrap();
    let mir = lower_to_mir("entry", &[file], &BTreeMap::new()).unwrap();
    run_mir_main(&mir, 50_000).unwrap().ret_i64
}

#[test]
fn receiverless_functions_of_two_types_stay_apart() {
    let items = "impl S {\n    fn new() -> i64 {\n        1\n    }\n}\n\n\
                 impl T {\n    fn new() -> i64 {\n        2\n    }\n}\n\n\
                 fn new() -> i64 {\n    3\n}\n";
    assert_eq!(run(items, "S::new() * 100 + T::new() * 10 + new()"), 123);
}

#[test]
fn two_methods_of_one_type_collapse() {
    let one = "impl S {\n    fn get(self) -> i64 {\n        1\n    }\n}\n";
    let two = "impl S {\n    fn get(self) -> i64 {\n        2\n    }\n}\n";
    let call = "let s = S { v: 0 }\n    s.get()";
    // Whichever comes last answers every call: the other body is unreachable.
    assert_eq!(run(&format!("{one}\n{two}"), call), 2);
    assert_eq!(run(&format!("{two}\n{one}"), call), 1);
}

#[test]
fn two_receiverless_functions_with_one_call_path_collapse() {
    let one = "impl S {\n    fn new() -> i64 {\n        1\n    }\n}\n";
    let two = "impl S {\n    fn new() -> i64 {\n        2\n    }\n}\n";
    // One body answers `S::new` in either order: the other is unreachable.
    assert_eq!(run(&format!("{one}\n{two}"), "S::new()"), 1);
    assert_eq!(run(&format!("{two}\n{one}"), "S::new()"), 2);
}

/// `S::new` of `impl Make for S` is a spelling of its call path `Make::new`, so it
/// reaches its own body even beside `T::new`.
#[test]
fn a_spec_impl_receiverless_function_called_by_type_reaches_its_own_body() {
    let items = "spec Make {\n    pub fn new() -> i64\n}\n\n\
                 impl Make for S {\n    pub fn new() -> i64 {\n        1\n    }\n}\n\n\
                 impl T {\n    pub fn new() -> i64 {\n        2\n    }\n}\n";
    assert_eq!(run(items, "S::new() * 10 + T::new()"), 12);
}

const SHARED_VARIANTS: &str = "enum DemoMsg {\n    Add(i64),\n    Reset,\n}\n\n\
                               enum TodoMsg {\n    Toggle(i64),\n    Add,\n    Reset,\n}\n\n\
                               fn pick(m: DemoMsg) -> i64 {\n    match m {\n        Add(n) => n,\n        Reset => 100,\n    }\n}\n";

/// `TodoMsg` is indexed last, so a bare-name table would build `TodoMsg::Add` (tag 1, no
/// payload). The parameter type names `DemoMsg`, which is the enum the variant must come from.
#[test]
fn shared_variant_name_lowers_by_expected_type() {
    assert_eq!(run(SHARED_VARIANTS, "pick(Add(5))"), 5);
    assert_eq!(run(SHARED_VARIANTS, "pick(Reset)"), 100);
    assert_eq!(
        run(SHARED_VARIANTS, "let m: DemoMsg = Add(7)\n    pick(m)"),
        7
    );
    let src = format!("{TYPES}{SHARED_VARIANTS}\nfn main() -> i64 {{\n    pick(Add(5))\n}}\n");
    let file = parse_source(&src).unwrap();
    let mir = lower_to_mir("entry", &[file], &BTreeMap::new()).unwrap();
    let main = mir.functions.iter().find(|f| f.name == "main").unwrap();
    let dump = format!("{main:?}");
    // `DemoMsg::Add` is tag 0 with a one-word payload; `TodoMsg::Add` would be tag 1.
    let tag = "StoreI64 { base: \"en_Add_0\", idx: ConstI64(0), val: ConstI64(0),";
    let payload = "StoreI64 { base: \"en_Add_0\", idx: ConstI64(1), val: ConstI64(5),";
    assert!(dump.contains(tag) && dump.contains(payload), "{dump}");
}

/// With no expected type, two candidates is an internal error: `trout check` reports E0180
/// first, so lowering never guesses.
#[test]
fn ambiguous_variant_without_expected_type_is_an_internal_error() {
    let src =
        format!("{TYPES}{SHARED_VARIANTS}\nfn main() -> i64 {{\n    let m = Add(5)\n    0\n}}\n");
    let file = parse_source(&src).unwrap();
    let e = lower_to_mir("entry", &[file], &BTreeMap::new()).unwrap_err();
    assert!(format!("{e}").contains("ambiguous variant `Add`"), "{e}");
}

/// A program whose variant names are unique lowers to the same MIR as before shared
/// variant names were resolved by expected type (dump made at 93e7beb).
#[test]
fn no_duplicate_variants_mir_unchanged() {
    let src = include_str!("fixtures/unique_variants.tr");
    let file = parse_source(src).unwrap();
    let mir = lower_to_mir("entry", &[file], &BTreeMap::new()).unwrap();
    assert_eq!(
        format!("{mir:#?}\n"),
        include_str!("fixtures/unique_variants.mir.txt")
    );
    assert_eq!(run_mir_main(&mir, 50_000).unwrap().ret_i64, 31);
}
