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
