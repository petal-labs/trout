//! `trusted extern` signature checking (`E0328`, `E0216`): invalid ABI strings, signatures
//! and calls fail in `trout check` rather than in lowering or code generation.

use trout_check::{CheckOptions, TargetProfile, check_extern_target, check_workspace};
use trout_syntax::{SourceFile, parse_source};

const TRUSTED: &[String] = &[];

fn check(files: &[SourceFile]) -> Vec<(&'static str, String)> {
    check_workspace(files, TRUSTED, CheckOptions::default())
        .diagnostics
        .into_iter()
        .filter(|d| d.code != "L0102")
        .map(|d| (d.code, d.message))
        .collect()
}

fn codes(src: &str) -> Vec<(&'static str, String)> {
    check(&[parse_source(src).unwrap()])
}

fn assert_refused(src: &str, code: &str, needle: &str) {
    let diags = codes(src);
    assert!(
        diags.iter().any(|(c, m)| *c == code && m.contains(needle)),
        "expected {code} containing `{needle}`, got {diags:?}"
    );
}

#[test]
fn a_valid_signature_and_call_pass() {
    let diags = codes(
        "trusted extern \"C\" {\n    fn add(a: i32, b: i32) -> i32 ! FFI\n}\n\
         @unverified pub fn go() -> i32 ! FFI { add(1, 2) }\n",
    );
    assert!(diags.is_empty(), "{diags:?}");
}

#[test]
fn unknown_abi_is_refused() {
    assert_refused(
        "trusted extern \"bogus\" {\n    fn f() ! FFI\n}\n",
        "E0328",
        "unsupported ABI \"bogus\"",
    );
}

#[test]
fn unsupported_signature_shapes_are_refused_even_when_unused() {
    for (decl, needle) in [
        ("fn f(p: @stack) ! FFI", "@stack"),
        ("fn f(s: Str) ! FFI", "not a C ABI scalar"),
        ("fn f(h: fn(i64) -> i64) ! FFI", "a function type"),
        ("fn f() -> Str ! FFI", "return type"),
        ("fn f(mut x: i64) ! FFI", "by value"),
        ("fn f(move x: i64) ! FFI", "by value"),
        ("fn f[T](x: T) ! FFI", "generic"),
        ("fn f(self) ! FFI", "receiver"),
        ("fn trout_rt_alloc() ! FFI", "reserved"),
        ("fn trout_main() ! FFI", "reserved"),
    ] {
        assert_refused(
            &format!("trusted extern \"C\" {{\n    {decl}\n}}\n"),
            "E0328",
            needle,
        );
    }
}

#[test]
fn calls_must_match_the_c_signature() {
    let decl = "trusted extern \"C\" {\n    fn add(a: i64, b: i64) -> i64 ! FFI\n}\n";
    for (body, needle) in [
        ("add(1)", "expects 2 arguments, got 1"),
        ("add(1, 2, 3)", "expects 2 arguments, got 3"),
        ("add(1.5, 2)", "expected `i64`"),
        ("add(1, true)", "expected `i64`"),
        ("add(mut 1, 2)", "by value"),
    ] {
        assert_refused(
            &format!("{decl}pub fn go() -> i64 ! FFI {{ {body} }}\n"),
            "E0216",
            needle,
        );
    }
}

#[test]
fn a_wrapper_named_like_a_trout_function_is_not_a_collision() {
    let diags = codes(
        "trusted extern \"C\" {\n    fn foo() -> i64 ! FFI\n}\n\
         pub fn ffi_foo() -> i64 { 1 }\n\
         @unverified pub fn go() -> i64 ! FFI { foo() + ffi_foo() }\n",
    );
    assert!(diags.is_empty(), "{diags:?}");
}

fn in_package(src: &str, pkg: &str) -> SourceFile {
    let mut f = parse_source(src).unwrap();
    f.package_id = Some(pkg.into());
    f
}

#[test]
fn two_packages_may_bind_one_c_symbol_when_they_agree() {
    let a = in_package(
        "trusted extern \"C\" {\n    fn zversion() -> i64 ! FFI\n}\n",
        "a",
    );
    let b = in_package(
        "trusted extern \"C\" {\n    fn zversion() -> i64 ! FFI\n}\n",
        "b",
    );
    assert!(check(&[a.clone(), b]).is_empty());

    let clash = in_package(
        "trusted extern \"C\" {\n    fn zversion() -> i32 ! FFI\n}\n",
        "c",
    );
    let diags = check(&[a, clash]);
    assert!(
        diags
            .iter()
            .any(|(c, m)| *c == "E0328" && m.contains("conflicting signatures")),
        "{diags:?}"
    );
}

#[test]
fn one_package_cannot_declare_a_c_symbol_twice() {
    let a = in_package(
        "trusted extern \"C\" {\n    fn zversion() -> i64 ! FFI\n    fn zversion() -> i64 ! FFI\n}\n",
        "a",
    );
    assert!(check(&[a]).iter().any(|(c, _)| *c == "E0319"));
}

#[test]
fn wasm_targets_refuse_trusted_extern() {
    let f = parse_source("trusted extern \"C\" {\n    fn f() ! FFI\n}\n").unwrap();
    for target in [TargetProfile::WASM32_WASIP1, TargetProfile::WASM32_UNKNOWN] {
        let diags = check_extern_target(std::slice::from_ref(&f), target);
        assert_eq!(diags.len(), 1, "{}", target.triple);
        assert!(diags[0].message.contains("native targets only"));
    }
    assert!(check_extern_target(&[f], TargetProfile::LINUX_X64).is_empty());
}

#[test]
fn link_name_binds_a_c_symbol_under_another_trout_name() {
    let diags = codes(
        "trusted extern \"C\" {\n    @link_name(\"zlibVersion\")\n    fn zlib_version() -> i64 ! FFI\n\n    \
         @link_name(\"trout_clash\")\n    fn clash() ! FFI\n}\n\
         @unverified pub fn go() -> i64 ! FFI { zlib_version() }\n",
    );
    // The reserved prefix is judged on the C symbol, not on the Trout name.
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert!(diags[0].1.contains("reserved `trout_`"), "{diags:?}");
    let diags = codes(
        "trusted extern \"C\" {\n    @link_name(\"trout_ok_name\")\n    fn renamed() ! FFI\n    fn trout_bad() ! FFI\n}\n",
    );
    assert_eq!(diags.len(), 2, "{diags:?}");
}

#[test]
fn packages_may_bind_one_c_symbol_under_different_names_but_not_one_name_to_two_symbols() {
    let a = in_package(
        "trusted extern \"C\" {\n    @link_name(\"zversion\")\n    fn a_version() -> i64 ! FFI\n}\n",
        "a",
    );
    let b = in_package(
        "trusted extern \"C\" {\n    @link_name(\"zversion\")\n    fn b_version() -> i64 ! FFI\n}\n",
        "b",
    );
    assert!(check(&[a.clone(), b]).is_empty());
    let c = in_package(
        "trusted extern \"C\" {\n    @link_name(\"other\")\n    fn a_version() -> i64 ! FFI\n}\n",
        "c",
    );
    let diags = check(&[a, c]);
    assert!(
        diags
            .iter()
            .any(|(_, m)| m.contains("already bound to `zversion`")),
        "{diags:?}"
    );
}

#[test]
fn malformed_link_names_are_parse_errors_and_round_trip_through_the_formatter() {
    for attr in [
        "@link_name",
        "@link_name(1)",
        "@link_name(\"a\", \"b\")",
        "@link_name(\"not valid\")",
        "@link_name(\"\")",
        "@link_name(\"a\") @link_name(\"b\")",
        "@unverified",
    ] {
        let src = format!("trusted extern \"C\" {{\n    {attr}\n    fn f() ! FFI\n}}\n");
        assert!(parse_source(&src).is_err(), "{attr}");
    }
    let src = "trusted extern \"C\" {\n    @link_name(\"zlibVersion\")\n    fn zlib_version() -> i64 ! FFI\n}\n";
    let formatted = trout_syntax::format_file(&parse_source(src).unwrap());
    assert_eq!(formatted, src);
}

#[test]
fn guards_outside_the_runtime_subset_are_refused() {
    let decl = |g: &str| {
        format!("trusted extern \"C\" {{\n    fn f(x: i64) -> i64 ! FFI\n      {g}\n}}\n")
    };
    assert_refused(&decl("req nope > 0"), "E0328", "unknown name `nope`");
    assert_refused(&decl("ens ret == old(x)"), "V0302", "old");
    assert_refused(
        &decl("ens forall i in 0..3 => ret > i"),
        "V0302",
        "quantifiers",
    );
    assert!(codes(&decl("req x > 0\n      ens ret > x")).is_empty());
}

#[test]
fn extern_effects_and_verified_callers_are_checked() {
    assert_refused(
        "trusted extern \"C\" {\n    fn c_net() ! FFI, Net\n}\n@unverified pub fn go() ! FFI { c_net() }\n",
        "E0316",
        "Net",
    );
    assert_refused(
        "trusted extern \"C\" {\n    fn c() ! FFI\n}\npub fn go() ! FFI { c() }\n",
        "V0301",
        "c",
    );
}

#[test]
fn reverse_call_chain_is_audited() {
    let file = parse_source(
        "trusted extern \"C\" {\n    fn c_sum(a: i64) -> i64 ! FFI\n}\n\
         @unverified pub fn wrap() -> i64 ! FFI { c_sum(1) }\n\
         @unverified pub fn main() ! FFI { let _ = wrap() }\n",
    )
    .unwrap();
    let r = check_workspace(&[file], TRUSTED, CheckOptions::default());
    for who in ["wrap", "main"] {
        assert!(
            r.trust_audit
                .iter()
                .any(|e| e.kind == "reverse_caller" && e.symbol.ends_with(who)),
            "{who}: {:?}",
            r.trust_audit
        );
    }
}

#[test]
fn blocking_needs_one_integer_parameter_and_an_integer_result() {
    let ok = codes("trusted extern \"C\" {\n    @blocking\n    fn work(a: i32) -> i32 ! FFI\n}\n");
    assert!(ok.is_empty(), "{ok:?}");
    for decl in [
        "fn work(a: i32, b: i32) -> i32 ! FFI",
        "fn work(a: f64) -> i32 ! FFI",
        "fn work(a: i32) ! FFI",
        "fn work() -> i32 ! FFI",
    ] {
        assert_refused(
            &format!("trusted extern \"C\" {{\n    @blocking\n    {decl}\n}}\n"),
            "E0328",
            "`@blocking`",
        );
    }
}
