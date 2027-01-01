//! Receiverless impl functions of one name on two types are checked as themselves: a call
//! by path gets its own function's effects and trust, never the other's, and a call by a
//! name they share is refused.

use trout_check::{CheckOptions, check_workspace};
use trout_syntax::parse_source;

const TYPES: &str = "struct S {\n    v: i64,\n}\n\nstruct T {\n    v: i64,\n}\n\n";
const QUIET_T: &str = "impl T {\n    pub fn new() -> i64 {\n        2\n    }\n}\n\n";
const LOUD_S: &str =
    "impl S {\n    pub fn new() -> i64 ! IO {\n        println(1)\n        1\n    }\n}\n\n";

fn codes(src: &str) -> Vec<(&'static str, String)> {
    let f = parse_source(src).unwrap();
    check_workspace(&[f], &[], CheckOptions::default())
        .diagnostics
        .into_iter()
        .map(|d| (d.code, d.message))
        .collect()
}

#[test]
fn a_call_by_path_needs_its_own_functions_effects() {
    let caller = "pub fn caller() -> i64 {\n    S::new()\n}\n";
    for impls in [format!("{QUIET_T}{LOUD_S}"), format!("{LOUD_S}{QUIET_T}")] {
        let diags = codes(&format!("{TYPES}{impls}{caller}"));
        assert!(
            diags
                .iter()
                .any(|(c, m)| *c == "E0316" && m.contains("S::new") && m.contains("IO")),
            "caller without `! IO` accepted: {diags:?}"
        );
    }
    let ok = codes(&format!(
        "{TYPES}{QUIET_T}{LOUD_S}pub fn caller() -> i64 ! IO {{\n    S::new() + T::new()\n}}\n"
    ));
    assert!(ok.is_empty(), "{ok:?}");
}

#[test]
fn a_call_by_a_shared_name_is_refused() {
    let diags = codes(&format!(
        "{TYPES}{QUIET_T}{LOUD_S}pub fn caller() -> i64 ! IO {{\n    new()\n}}\n"
    ));
    assert!(
        diags
            .iter()
            .any(|(c, m)| *c == "E0319" && m.contains("ambiguous reference to `new`")),
        "{diags:?}"
    );
}

#[test]
fn a_verified_call_by_path_of_an_unverified_function_is_tainted() {
    let unverified_s =
        "impl S {\n    @unverified\n    pub fn new() -> i64 {\n        1\n    }\n}\n\n";
    let diags = codes(&format!(
        "{TYPES}{QUIET_T}{unverified_s}pub fn caller() -> i64 {{\n    S::new()\n}}\n\n\
         pub fn other() -> i64 {{\n    T::new()\n}}\n"
    ));
    let v0301: Vec<&String> = diags
        .iter()
        .filter(|(c, _)| *c == "V0301")
        .map(|(_, m)| m)
        .collect();
    assert_eq!(v0301.len(), 1, "{diags:?}");
    assert!(v0301[0].contains("`caller`"), "{diags:?}");
}

#[test]
fn a_shared_name_passed_as_a_value_is_refused() {
    let apply = "fn apply(f: fn() -> i64) -> i64 {\n    f()\n}\n\n";
    for arg in ["new", "U::new"] {
        let diags = codes(&format!(
            "{TYPES}{QUIET_T}{LOUD_S}{apply}pub fn caller() -> i64 ! IO {{\n    apply({arg})\n}}\n"
        ));
        assert!(
            diags
                .iter()
                .any(|(c, m)| *c == "E0319"
                    && m.contains(&format!("ambiguous reference to `{arg}`"))),
            "{arg}: {diags:?}"
        );
    }
    // By its own path it is fine, and a method's `Type::name` is no receiverless path.
    let ok = codes(&format!(
        "{TYPES}{QUIET_T}{LOUD_S}{apply}pub fn caller() -> i64 ! IO {{\n    apply(S::new)\n}}\n"
    ));
    assert!(!ok.iter().any(|(c, _)| *c == "E0319"), "{ok:?}");
}

#[test]
fn a_methods_type_path_is_not_an_exact_receiverless_path() {
    let src = format!(
        "{TYPES}{QUIET_T}{LOUD_S}spec Mk {{\n    fn new(self) -> i64\n}}\n\n\
         struct U {{\n    v: i64,\n}}\n\n\
         impl Mk for U {{\n    fn new(self) -> i64 {{\n        3\n    }}\n}}\n\n\
         pub fn caller() -> i64 {{\n    U::new()\n}}\n"
    );
    let diags = codes(&src);
    assert!(
        diags
            .iter()
            .any(|(c, m)| *c == "E0319" && m.contains("ambiguous reference to `U::new`")),
        "{diags:?}"
    );
}

/// A method call `s.m()` needs the method's own effects, never a same-name static's.
#[test]
fn a_method_call_needs_the_methods_effects_beside_a_same_name_static() {
    let src = "struct S {\n    v: i64,\n}\n\nstruct T {\n    v: i64,\n}\n\n\
        impl S {\n    pub fn m(self) -> i64 ! IO {\n        println(4242)\n        1\n    }\n}\n\n\
        impl T {\n    pub fn m() -> i64 {\n        2\n    }\n}\n\n\
        pub fn caller(s: S) -> i64 {\n    s.m()\n}\n";
    let diags = codes(src);
    assert!(
        diags
            .iter()
            .any(|(c, m)| *c == "E0316" && m.contains("call to m requires ! IO")),
        "{diags:?}"
    );
}

/// A free function checks its bounds and modes only for calls that resolve to it.
#[test]
fn a_qualified_call_of_a_top_level_function_checks_bounds_and_modes() {
    let show = "spec Show {\n    fn show(self) -> i64\n}\n\nstruct S {\n    v: i64,\n}\n\n\
        fn f[T: Show](x: T) -> i64 {\n    x.show()\n}\n\n";
    let modes = "fn f[T](mut x: T) -> i64 {\n    1\n}\n\n";
    for (decls, body, message) in [
        (show, "api::f(S { v: 1 })", "does not implement `Show`"),
        (show, "f(S { v: 1 })", "does not implement `Show`"),
        (
            modes,
            "let y = 3\n    api::f(y)",
            "requires a `mut` argument",
        ),
        (modes, "let y = 3\n    f(y)", "requires a `mut` argument"),
    ] {
        let diags = codes(&format!(
            "{decls}pub fn caller() -> i64 {{\n    {body}\n}}\n"
        ));
        assert!(
            diags.iter().any(|(c, m)| if body.contains("api::") {
                *c == "E0319" && m.contains("api::f")
            } else {
                *c == "E0216" && m.contains(message)
            }),
            "{body}: {diags:?}"
        );
    }
}

/// `T::run[!Async]` checks `T::run`'s own `Sync` bound, even beside a same-name `U::run`.
#[test]
fn a_sync_bound_is_checked_on_the_static_a_path_names() {
    let t = "impl T {\n    pub fn run[!E: Sync](g: fn() -> i64 ! E) -> i64 ! E {\n        g()\n    }\n}\n\n";
    let u =
        "impl U {\n    pub fn run[!E](g: fn() -> i64 ! E) -> i64 ! E {\n        g()\n    }\n}\n\n";
    let rest = "fn pure() -> i64 {\n    1\n}\n\n\
        pub fn caller() -> i64 ! Async {\n    T::run[!Async](pure)\n}\n";
    let types = "struct T {\n    v: i64,\n}\n\nstruct U {\n    v: i64,\n}\n\n";
    for impls in [format!("{t}{u}"), format!("{u}{t}"), t.to_string()] {
        let diags = codes(&format!("{types}{impls}{rest}"));
        assert!(
            diags.iter().any(|(c, m)| *c == "E0313"
                && m.contains("cannot instantiate sync-bounded effect variable")),
            "{impls}: {diags:?}"
        );
    }
}
