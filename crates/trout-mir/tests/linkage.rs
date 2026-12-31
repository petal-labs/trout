//! Which lowered functions are visible outside the module (#146): the entry point,
//! tests, and `pub fn`s of root files. Everything else is internal.

use std::collections::BTreeSet;

use trout_mir::{
    MirModule, lower_to_mir, lower_to_mir_with_selected_tests, lower_to_mir_with_tests,
};
use trout_syntax::parse_source;

const SRC: &str = "pub fn a() -> i64 { 1 }\n\
fn b() -> i64 { 2 }\n\
fn main() -> i64 { a() + b() }\n\
@test\nfn t() { assert(a() == 1) }\n";

fn exported(mir: &MirModule) -> Vec<&str> {
    let mut v: Vec<&str> = mir
        .functions
        .iter()
        .filter(|f| f.exported)
        .map(|f| f.export_name.as_str())
        .collect();
    v.sort();
    v
}

#[test]
fn entry_and_root_pub_fns_are_exported() {
    let file = parse_source(SRC).unwrap();
    let mir = lower_to_mir("m", &[file], &Default::default()).unwrap();
    assert_eq!(exported(&mir), ["trout_a", "trout_main"]);
    assert!(mir.functions.iter().any(|f| f.export_name == "trout_b"));
}

#[test]
fn tests_are_exported_in_test_lowering() {
    let file = parse_source(SRC).unwrap();
    let mir = lower_to_mir_with_tests("m", &[file], &Default::default()).unwrap();
    assert_eq!(exported(&mir), ["trout_a", "trout_main", "trout_t"]);
}

#[test]
fn std_functions_are_not_exported() {
    let src = "use std::hash\n\npub fn h() -> u32 {\n    pool p = StackPool::fixed(64)\n    let data = match Bytes::from_str(mut p, \"ab\") {\n        Ok(v) => v,\n        Err(_) => return 0,\n    }\n    hash::xxhash32(data, 0)\n}\nfn main() -> i64 { 0 }\n";
    let file = parse_source(src).unwrap();
    let mir = lower_to_mir("m", &[file], &Default::default()).unwrap();
    assert!(
        mir.functions
            .iter()
            .any(|f| f.export_name.contains("xxhash32")),
        "std function was pulled in"
    );
    assert_eq!(exported(&mir), ["trout_h", "trout_main"]);
}

#[test]
fn std_tests_are_exported_in_test_lowering_but_std_helpers_are_not() {
    let src = "use std::hash\n\nfn main() -> i64 {\n    pool p = StackPool::fixed(64)\n    let data = match Bytes::from_str(mut p, \"ab\") {\n        Ok(v) => v,\n        Err(_) => return 0,\n    }\n    hash::xxhash32(data, 0) as i64\n}\n";
    let file = parse_source(src).unwrap();
    let mir = lower_to_mir_with_tests("m", &[file], &Default::default()).unwrap();
    let names = exported(&mir);
    assert!(
        names.iter().any(|n| n.starts_with("trout_std__hash__")),
        "{names:?}"
    );
    assert!(!names.iter().any(|n| n.contains("xxhash32")), "{names:?}");
}

fn select(src: &str, tests: &[&str]) -> MirModule {
    let file = parse_source(src).unwrap();
    let tests: BTreeSet<String> = tests.iter().map(|t| t.to_string()).collect();
    lower_to_mir_with_selected_tests("m", &[file], &Default::default(), &tests).unwrap()
}

#[test]
fn tests_of_imported_modules_are_not_compiled() {
    let src = "use std::hash\n\n@test\nfn t() {\n    pool p = StackPool::fixed(64)\n    match Bytes::from_str(mut p, \"ab\") {\n        Ok(v) => assert(hash::xxhash32(v, 0) != 0),\n        Err(_) => assert(false),\n    }\n}\n";
    let file = parse_source(src).unwrap();
    let all = lower_to_mir_with_tests("m", &[file], &Default::default()).unwrap();
    let selected = select(src, &["t"]);
    // Every `std::hash` export is a test, because its helpers stay internal.
    let std_tests: Vec<&str> = exported(&all)
        .into_iter()
        .filter(|n| n.starts_with("trout_std__"))
        .collect();
    assert!(!std_tests.is_empty());
    for name in std_tests {
        assert!(
            selected.functions.iter().all(|f| f.export_name != name),
            "{name} was compiled"
        );
    }
    assert_eq!(exported(&selected), ["trout_t"]);
    assert!(
        selected
            .functions
            .iter()
            .any(|f| f.export_name.contains("xxhash32"))
    );
}

#[test]
fn a_selected_test_keeps_the_tests_it_calls() {
    let src = "@test\nfn helper() { assert(true) }\n@test\nfn t() { helper() }\n@test\nfn unused() { assert(true) }\n";
    let mir = select(src, &["t"]);
    assert_eq!(exported(&mir), ["trout_t"]);
    let compiled = |name: &str| mir.functions.iter().any(|f| f.export_name == name);
    assert!(compiled("trout_helper"));
    assert!(!compiled("trout_unused"));
}
