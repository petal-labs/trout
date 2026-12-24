//! Duplicate definitions (`E0319`): the verifier, the checker and lowering each index
//! functions by name and methods by `(type, method)`, so two definitions under one key would
//! let callers be proven against one body while the build runs the other.

use trout_check::{CheckOptions, check_workspace};
use trout_syntax::parse_source;

fn codes(src: &str) -> Vec<(&'static str, String)> {
    let f = parse_source(src).unwrap();
    check_workspace(&[f], &[], CheckOptions::default())
        .diagnostics
        .into_iter()
        .map(|d| (d.code, d.message))
        .collect()
}

fn assert_duplicate(src: &str, name: &str) {
    let diags = codes(src);
    assert!(
        diags
            .iter()
            .any(|(c, m)| *c == "E0319" && m.contains(&format!("`{name}`"))),
        "expected E0319 for `{name}`, got {diags:?}"
    );
}

#[test]
fn duplicate_methods_across_impl_blocks_are_refused() {
    assert_duplicate(
        "struct S {\n    v: i64,\n}\n\n\
         impl S {\n    fn get(self) -> i64\n      ens ret == 1\n    {\n        1\n    }\n}\n\n\
         impl S {\n    fn get(self) -> i64\n      ens ret == 2\n    {\n        2\n    }\n}\n",
        "S::get",
    );
}

#[test]
fn a_test_member_shadowing_a_method_is_refused() {
    assert_duplicate(
        "struct S {\n    v: i64,\n}\n\n\
         impl S {\n    fn get(self) -> i64 {\n        1\n    }\n}\n\n\
         @test\nimpl S {\n    fn get(self) -> i64\n      ens ret == 2\n    {\n        2\n    }\n}\n",
        "S::get",
    );
    assert_duplicate(
        "struct S {\n    v: i64,\n}\n\n\
         impl S {\n    fn get(self) -> i64 {\n        1\n    }\n\n    \
         @test\n    fn get(self) -> i64 {\n        2\n    }\n}\n",
        "S::get",
    );
}

#[test]
fn duplicate_top_level_functions_are_refused() {
    assert_duplicate(
        "fn f() -> i64 {\n    1\n}\n\nfn f() -> i64 {\n    2\n}\n",
        "f",
    );
    assert_duplicate(
        "fn f() -> i64 {\n    1\n}\n\n@test\nfn f() -> i64 {\n    2\n}\n",
        "f",
    );
}

#[test]
fn distinct_methods_and_functions_are_accepted() {
    let diags = codes(
        "struct S {\n    v: i64,\n}\n\nstruct T {\n    v: i64,\n}\n\n\
         impl S {\n    fn get(self) -> i64 {\n        1\n    }\n}\n\n\
         impl T {\n    fn get(self) -> i64 {\n        2\n    }\n}\n\n\
         impl S {\n    fn put(self) -> i64 {\n        3\n    }\n}\n\n\
         fn get() -> i64 {\n    4\n}\n",
    );
    assert!(!diags.iter().any(|(c, _)| *c == "E0319"), "{diags:?}");
}

/// Lowering keys a receiverless impl function by its bare name, so it shares one key
/// space with top-level functions and with other types' receiverless functions.
#[test]
fn a_receiverless_impl_function_and_a_function_of_one_name_are_refused() {
    assert_duplicate(
        "struct S {\n    v: i64,\n}\n\nfn f() -> i64 {\n    1\n}\n\n\
         impl S {\n    fn f() -> i64 {\n        2\n    }\n}\n",
        "f",
    );
    assert_duplicate(
        "struct S {\n    v: i64,\n}\n\nimpl S {\n    fn f() -> i64 {\n        2\n    }\n}\n\n\
         fn f() -> i64 {\n    1\n}\n",
        "f",
    );
}

#[test]
fn receiverless_functions_of_two_types_with_one_name_are_refused() {
    assert_duplicate(
        "struct S {\n    v: i64,\n}\n\nstruct T {\n    v: i64,\n}\n\n\
         impl S {\n    fn new() -> i64 {\n        1\n    }\n}\n\n\
         impl T {\n    fn new() -> i64 {\n        2\n    }\n}\n",
        "new",
    );
}

/// The verifier keys every member `Type::name`, receiver or not.
#[test]
fn a_method_and_a_receiverless_function_of_one_type_are_refused() {
    assert_duplicate(
        "struct S {\n    v: i64,\n}\n\nimpl S {\n    fn g(self) -> i64 {\n        1\n    }\n}\n\n\
         impl S {\n    fn g() -> i64 {\n        2\n    }\n}\n",
        "S::g",
    );
}

#[test]
fn an_extern_function_and_a_function_of_one_name_are_refused() {
    let ext = "trusted extern \"C\" {\n    fn hook(x: i64) -> i64 ! FFI\n}\n";
    let fun = "fn hook(x: i64) -> i64 {\n    x\n}\n";
    assert_duplicate(&format!("{ext}\n{fun}"), "hook");
    assert_duplicate(&format!("{fun}\n{ext}"), "hook");
}

/// Lowering puts a receiver method of an impl whose `for` type is not a named type on the
/// struct its path names, so `impl S for (i64, i64) { fn get(self) }` is lowered as
/// `S__get`, which a top-level `S__get` would collide with.
#[test]
fn an_impl_for_a_tuple_shares_lowering_keys_with_its_path_struct() {
    let imp = "impl S for (i64, i64) {\n    fn get(self) -> i64 {\n        1\n    }\n}\n";
    let fun = "fn S__get() -> i64 {\n    2\n}\n";
    let st = "struct S {\n    v: i64,\n}\n\n";
    assert_duplicate(&format!("{st}{imp}\n{fun}"), "S__get");
    assert_duplicate(&format!("{st}{fun}\n{imp}"), "S::get");
}
