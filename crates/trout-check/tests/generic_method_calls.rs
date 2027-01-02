//! A call of a generic method is checked against that method: its effects and its trust,
//! never those of another callable that shares its name.

use trout_check::{CheckOptions, check_workspace};
use trout_syntax::parse_source;

const TYPES: &str = "struct S {\n    v: i64,\n}\n\nstruct W {\n    v: i64,\n}\n\n";
const LOUD_GENERIC: &str = "impl S {\n    pub fn m[T](self, x: T) -> i64 ! IO {\n        println(4242)\n        1\n    }\n}\n\n";
const UNVERIFIED_GENERIC: &str =
    "impl S {\n    @unverified\n    pub fn m[T](self, x: T) -> i64 {\n        1\n    }\n}\n\n";
const FREE_M: &str = "pub fn m() -> i64 {\n    0\n}\n\n";
const STATIC_M: &str = "impl W {\n    pub fn m() -> i64 {\n        0\n    }\n}\n\n";
const CALLER: &str = "pub fn caller(s: S) -> i64 {\n    s.m(1)\n}\n";

/// The diagnostics of `check` under `--strict` (the default options).
fn codes(src: &str) -> Vec<(&'static str, String)> {
    let f = parse_source(src).unwrap();
    check_workspace(&[f], &[], CheckOptions::default())
        .diagnostics
        .into_iter()
        .map(|d| (d.code, d.message))
        .collect()
}

/// Every case of `generic` beside another callable named `m` (none, a top-level function,
/// a static on another type; either order) whose diagnostics fail `refused`.
fn accepted(generic: &str, refused: impl Fn(&[(&'static str, String)]) -> bool) -> Vec<String> {
    let mut accepted = Vec::new();
    for (other, what) in [("", "alone"), (FREE_M, "free fn"), (STATIC_M, "static")] {
        for (order, src) in [
            ("method first", format!("{TYPES}{generic}{other}{CALLER}")),
            ("method last", format!("{TYPES}{other}{generic}{CALLER}")),
        ] {
            let diags = codes(&src);
            if !refused(&diags) {
                accepted.push(format!("{what}, {order}: {diags:?}"));
            }
        }
    }
    accepted
}

#[test]
fn a_pure_caller_of_an_io_generic_method_is_refused_beside_a_same_name_callable() {
    let accepted = accepted(LOUD_GENERIC, |diags| {
        diags
            .iter()
            .any(|(c, m)| *c == "E0316" && m.contains("call to S::m requires ! IO"))
    });
    assert!(
        accepted.is_empty(),
        "caller without `! IO` accepted: {accepted:#?}"
    );
}

#[test]
fn a_verified_caller_of_an_unverified_generic_method_is_tainted_beside_a_same_name_callable() {
    let accepted = accepted(UNVERIFIED_GENERIC, |diags| {
        diags.iter().any(|(c, m)| {
            *c == "V0301" && m.contains("`caller`") && m.contains("@unverified `S::m`")
        })
    });
    assert!(
        accepted.is_empty(),
        "no V0301 under --strict: {accepted:#?}"
    );
}

/// The same-name callable is not what gets tainted or charged: calling it stays clean.
#[test]
fn the_same_name_callable_keeps_its_own_effects_and_trust() {
    for generic in [LOUD_GENERIC, UNVERIFIED_GENERIC] {
        let free = codes(&format!(
            "{TYPES}{generic}{FREE_M}pub fn caller() -> i64 {{\n    m()\n}}\n"
        ));
        assert!(free.is_empty(), "{free:?}");
        let stat = codes(&format!(
            "{TYPES}{generic}{STATIC_M}pub fn caller() -> i64 {{\n    W::m()\n}}\n"
        ));
        assert!(stat.is_empty(), "{stat:?}");
    }
}

/// A generic method's calls are rewritten to `Type::name`, so it never stands for the bare
/// method name: `u.m(1)` is the IO method on `U`, whichever impl comes first.
#[test]
fn a_pure_generic_method_never_hides_a_same_name_io_method() {
    let types = "struct S {\n    v: i64,\n}\n\nstruct U {\n    v: i64,\n}\n\n";
    let quiet_generic = "impl S {\n    pub fn m[T](self, x: T) -> i64 {\n        1\n    }\n}\n\n";
    let loud = "impl U {\n    pub fn m(self, x: i64) -> i64 ! IO {\n        println(4242)\n        2\n    }\n}\n\n";
    let caller = "pub fn caller(u: U) -> i64 {\n    u.m(1)\n}\n";
    for impls in [
        format!("{quiet_generic}{loud}"),
        format!("{loud}{quiet_generic}"),
    ] {
        let diags = codes(&format!("{types}{impls}{caller}"));
        assert!(
            diags
                .iter()
                .any(|(c, m)| *c == "E0316" && m.contains("call to m requires ! IO")),
            "caller without `! IO` accepted: {diags:?}"
        );
    }
}

const APPLY: &str = "fn apply(s: S, f: fn(S) -> i64) -> i64 {\n    f(s)\n}\n\n";
const CLOSURE_CALLER: &str =
    "pub fn caller(s: S) -> i64 {\n    let f = |x| {\n        x.m(1)\n    }\n    apply(s, f)\n}\n";
const LOOP_CALLER: &str =
    "pub fn caller(xs: Slice[S]) -> i64 {\n    for x in xs {\n        x.m(1)\n    }\n    0\n}\n";

/// A `.m()` call whose receiver type the checker does not know (the parameter of a
/// closure with a name, a
/// loop variable) is not rewritten. It still answers for every generic method named `m`.
#[test]
fn an_unknown_receiver_call_answers_for_the_generic_methods_of_its_name() {
    let mut accepted = Vec::new();
    for (what, caller) in [
        (
            "named closure parameter",
            format!("{APPLY}{CLOSURE_CALLER}"),
        ),
        ("loop variable", LOOP_CALLER.to_owned()),
    ] {
        let io = codes(&format!("{TYPES}{LOUD_GENERIC}{caller}"));
        if !io
            .iter()
            .any(|(c, m)| *c == "E0316" && m.contains("call to m requires ! IO"))
        {
            accepted.push(format!("{what}, ! IO: {io:?}"));
        }
        let unverified = codes(&format!("{TYPES}{UNVERIFIED_GENERIC}{caller}"));
        if !unverified.iter().any(|(c, m)| {
            *c == "V0301" && m.contains("`caller`") && m.contains("@unverified `S::m`")
        }) {
            accepted.push(format!("{what}, @unverified: {unverified:?}"));
        }
    }
    assert!(accepted.is_empty(), "accepted: {accepted:#?}");
}

/// A non-generic method keeps its own signature for the checks on its arguments, and
/// gains only the effects of the generic methods that share its name.
#[test]
fn an_unknown_receiver_call_adds_generic_effects_to_the_first_method() {
    let types = "struct S {\n    v: i64,\n}\n\nstruct U {\n    v: i64,\n}\n\n";
    let quiet = "impl U {\n    pub fn m(self, x: i64) -> i64 {\n        2\n    }\n}\n\n";
    let apply = "fn apply(u: U, f: fn(U) -> i64) -> i64 {\n    f(u)\n}\n\n";
    let caller = "pub fn caller(u: U) -> i64 {\n    let f = |x| {\n        x.m(1)\n    }\n    apply(u, f)\n}\n";
    let alone = codes(&format!("{types}{quiet}{apply}{caller}"));
    assert!(alone.is_empty(), "{alone:?}");
    for impls in [
        format!("{quiet}{LOUD_GENERIC}"),
        format!("{LOUD_GENERIC}{quiet}"),
    ] {
        let diags = codes(&format!("{types}{impls}{apply}{caller}"));
        assert!(
            diags
                .iter()
                .any(|(c, m)| *c == "E0316" && m.contains("call to m requires ! IO")),
            "{diags:?}"
        );
    }
}

/// A call with explicit brackets is rewritten even when its method is not generic, and is
/// still checked against that method.
#[test]
fn a_bracketed_call_of_a_plain_method_needs_the_methods_effects() {
    let loud = "impl S {\n    pub fn m(self, x: i64) -> i64 ! IO {\n        println(4242)\n        1\n    }\n}\n\n";
    let diags = codes(&format!(
        "{TYPES}{loud}{FREE_M}pub fn caller(s: S) -> i64 ! Async {{\n    s.m[!Async](1)\n}}\n"
    ));
    assert!(
        diags
            .iter()
            .any(|(c, m)| *c == "E0316" && m.contains("call to S::m requires ! IO")),
        "{diags:?}"
    );
    assert!(!diags.iter().any(|(c, _)| *c == "E0216"), "{diags:?}");
}
