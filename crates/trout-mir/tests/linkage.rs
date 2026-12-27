//! Which lowered functions are visible outside the module (#146): the entry point,
//! tests, and `pub fn`s of root files. Everything else is internal.

use trout_mir::{MirModule, lower_to_mir, lower_to_mir_with_tests};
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
