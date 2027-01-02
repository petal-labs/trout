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

fn assert_accepted(src: &str) {
    let diags = codes(src);
    assert!(!diags.iter().any(|(c, _)| *c == "E0319"), "{diags:?}");
}

/// A receiverless impl function is lowered under a key of its own and called by its path,
/// so it may share its name with a top-level function or another type's function.
#[test]
fn receiverless_impl_functions_of_one_name_on_two_types_or_next_to_a_function_are_accepted() {
    assert_accepted(
        "struct S {\n    v: i64,\n}\n\nfn f() -> i64 {\n    1\n}\n\n\
         impl S {\n    fn f() -> i64 {\n        2\n    }\n}\n",
    );
    assert_accepted(
        "struct S {\n    v: i64,\n}\n\nstruct T {\n    v: i64,\n}\n\n\
         impl S {\n    fn new() -> i64 {\n        1\n    }\n}\n\n\
         impl T {\n    fn new() -> i64 {\n        2\n    }\n}\n",
    );
}

/// Two receiverless functions called by one path (two `impl S` blocks, or two impls of one
/// spec) share lowering's and the verifier's key for that path.
#[test]
fn receiverless_functions_with_one_call_path_are_refused() {
    assert_duplicate(
        "struct S {\n    v: i64,\n}\n\n\
         impl S {\n    fn new() -> i64 {\n        1\n    }\n}\n\n\
         impl S {\n    fn new() -> i64 {\n        2\n    }\n}\n",
        "S::new",
    );
    // Two types may implement one spec function. Each is called by its type's path, so the
    // spec's path names neither, and an inherent function can't take the same one.
    let two = "struct S {\n    v: i64,\n}\n\nstruct T {\n    v: i64,\n}\n\n\
         spec Make {\n    pub fn new() -> i64\n}\n\n\
         impl Make for S {\n    pub fn new() -> i64 {\n        1\n    }\n}\n\n\
         impl Make for T {\n    pub fn new() -> i64 {\n        2\n    }\n}\n\n";
    assert_accepted(&format!(
        "{two}fn calls() -> i64 {{\n    S::new() + T::new()\n}}\n"
    ));
    assert_duplicate(
        &format!("{two}fn call() -> i64 {{\n    Make::new()\n}}\n"),
        "Make::new",
    );
    assert_duplicate(
        &format!("{two}impl S {{\n    fn new() -> i64 {{\n        3\n    }}\n}}\n"),
        "S::new",
    );
}

/// A receiverless function of `impl Make for S` is called by its own spellings (`Make::new`,
/// `S::new`), so it may share its name with another type's static or a top-level function;
/// only a bare reference several of them could mean is refused (`ambiguous reference`).
#[test]
fn a_spec_impl_receiverless_function_sharing_its_name_is_accepted() {
    let spec = "struct S {\n    v: i64,\n}\n\nstruct T {\n    v: i64,\n}\n\n\
        spec Make {\n    pub fn new() -> i64\n}\n\n\
        impl Make for S {\n    pub fn new() -> i64 {\n        1\n    }\n}\n\n";
    let calls = "fn calls() -> i64 {\n    S::new() + Make::new() + T::new()\n}\n";
    assert_accepted(&format!(
        "{spec}impl T {{\n    fn new() -> i64 {{\n        2\n    }}\n}}\n{calls}"
    ));
    assert_accepted(&format!("{spec}fn new() -> i64 {{\n    2\n}}\n"));
    assert_accepted(spec);
}

/// A method and a receiverless function of one type share the report symbol `S::g`, which
/// keys verdicts and cached proofs.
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

/// Lowering keys a receiver method of an impl whose receiver type is not a struct by its
/// bare name, so `impl S for (i64, i64) { fn get(self) }` collides with a function `get`.
#[test]
fn a_method_of_an_impl_for_a_tuple_shares_lowering_keys_with_functions() {
    let imp = "impl S for (i64, i64) {\n    fn get(self) -> i64 {\n        1\n    }\n}\n";
    let fun = "fn get() -> i64 {\n    2\n}\n";
    let st = "struct S {\n    v: i64,\n}\n\n";
    assert_duplicate(&format!("{st}{imp}\n{fun}"), "get");
    assert_duplicate(&format!("{st}{fun}\n{imp}"), "get");
}

/// The trust audit (and so a release record's `unverified`) names a spec impl's member by
/// its report symbol, so two impls of one spec stay apart there too.
#[test]
fn trust_audit_names_spec_impl_members_by_their_report_symbol() {
    let src = "spec Scorer {\n    fn score(self) -> i64\n}\n\nstruct A {\n    v: i64,\n}\n\nstruct B {\n    v: i64,\n}\n\n\
               impl Scorer for A {\n    @unverified\n    fn score(self) -> i64 {\n        1\n    }\n}\n\n\
               impl Scorer for B {\n    fn score(self) -> i64 {\n        2\n    }\n}\n";
    let f = parse_source(src).unwrap();
    let audit: Vec<String> = check_workspace(&[f], &[], CheckOptions::default())
        .trust_audit
        .into_iter()
        .filter(|e| e.kind == "unverified")
        .map(|e| e.symbol)
        .collect();
    assert_eq!(audit, vec!["A::Scorer::score"]);
}
