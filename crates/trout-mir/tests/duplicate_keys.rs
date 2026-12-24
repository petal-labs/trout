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
