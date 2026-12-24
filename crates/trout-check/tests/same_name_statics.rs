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
            .any(|(c, m)| *c == "E0319" && m.contains("ambiguous call of `new`")),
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
