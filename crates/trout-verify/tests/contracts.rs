use trout_check::VerifierPolicy;
use trout_kernel::ProofStatus;
use trout_syntax::parse_source;
use trout_verify::verify_workspace;

#[test]
fn ordinary_calls_check_the_requirement_at_the_call_site() {
    let src = "fn spend(left: i64) -> i64 req left >= 1 ens ret >= 0 { left - 1 }
        fn main() -> i64 ! IO { println(spend(0))\n 0 }";
    let reports = verify_workspace(
        &[parse_source(src).unwrap()],
        &[],
        &VerifierPolicy::default(),
    );
    assert!(reports[0].overall.is_proven());
    let caller = &reports[1];
    let ProofStatus::Refuted { counterexample } = &caller.overall else {
        panic!("invalid call accepted or inconclusive: {caller:?}");
    };
    assert!(counterexample.validated);
    assert_eq!(counterexample.inputs["left"], "0");
    let obligation = caller
        .obligations
        .iter()
        .find(|o| o.kind == "call_precondition")
        .unwrap();
    assert_eq!(obligation.code, "V0101");
    assert_eq!(obligation.status, caller.overall);
    assert_eq!(&src[obligation.span.start..obligation.span.end], "spend(0)");
    let req = obligation.contract_span.unwrap();
    assert_eq!(&src[req.start..req.end], "req left >= 1");
}

#[test]
fn ordinary_call_proofs_use_caller_facts_and_actual_arguments() {
    let src = "fn debit(left: i64, amount: i64) -> i64 req amount > 0 req left >= amount { left - amount }
        fn boundary() -> i64 { debit(1, 1) }
        fn guarded(n: i64) -> i64 {
            if n < 1 { return 0 }
            let balance = n
            debit(balance, 1)
        }
        fn forwarded(x: i64) -> i64 req x >= 2 ens ret >= 0 { debit(x, 2) }
        fn unchecked(n: i64) -> i64 { debit(n, 1) }
        fn swapped() -> i64 { debit(1, 2) }";
    let reports = verify_workspace(
        &[parse_source(src).unwrap()],
        &[],
        &VerifierPolicy::default(),
    );
    for report in &reports[1..4] {
        assert!(report.overall.is_proven(), "{report:?}");
        assert_eq!(
            report
                .obligations
                .iter()
                .filter(|o| o.kind == "call_precondition")
                .count(),
            2,
            "{report:?}"
        );
    }
    assert!(
        matches!(reports[4].overall, ProofStatus::Unknown { .. }),
        "{reports:?}"
    );
    assert!(
        matches!(reports[5].overall, ProofStatus::Refuted { .. }),
        "{reports:?}"
    );
}

#[test]
fn direct_calls_respect_evaluation_order_and_reachability() {
    let src = "fn spend(left: i64) -> i64 req left >= 1 { left - 1 }
        fn grouped() -> i64 { (spend)(0) }
        fn nested() -> i64 { spend(spend(1)) }
        fn changed() -> i64 { let mut x = 1\n x -= 1\n spend(x) }
        fn later() -> i64 { spend(10) + spend(0) }
        fn dead() -> i64 { if false { spend(0) } else { 0 } }
        fn short() -> i64 { if true || spend(0) > 0 { 1 } else { 0 } }
        fn guarded(n: i64) -> i64 { if n >= 1 && spend(n) > 0 { 1 } else { 0 } }";
    let reports = verify_workspace(
        &[parse_source(src).unwrap()],
        &[],
        &VerifierPolicy::default(),
    );
    for r in &reports[1..5] {
        assert!(matches!(r.overall, ProofStatus::Refuted { .. }), "{r:?}");
    }
    for r in &reports[5..] {
        assert!(r.overall.is_proven(), "{r:?}");
        assert!(
            r.obligations.iter().any(|o| o.kind == "call_precondition"),
            "{r:?}"
        );
    }
}

#[test]
fn verifies_affine_updates_and_replays_counterexamples_at_the_boundary() {
    let body = "let mut n = x\n n *= 3\n n += 2\n n -= x\n if n > 6 { return n }\n n";
    for (post, proven) in [
        ("ret == 2 * x + 2", true),
        ("ret < 2 || ret >= 2", true),
        ("!(ret != (2 * x + 2))", true),
        ("ret == 2 * x + 1", false),
        ("ret < 10 && ret > 2", false),
    ] {
        let src =
            format!("fn scaled(x: i64) -> i64 req (x >= 0 && x <= 4) ens {post} {{ {body} }}");
        let ast = parse_source(&src).unwrap();
        let reports = verify_workspace(&[ast], &[], &VerifierPolicy::default());
        match (&reports[0].overall, proven) {
            (ProofStatus::Proven { .. }, true) => {}
            (ProofStatus::Refuted { counterexample }, false) => {
                assert!(counterexample.validated);
                assert!(counterexample.inputs.contains_key("x"));
            }
            (other, _) => panic!("{post}: {other:?}"),
        }
    }
}

/// A test member is never a callee: non-test builds strip it, so a caller verified against
/// a test member's contract (here: no requirement) would run the real method, whose
/// requirement it never checked.
#[test]
fn a_test_member_never_stands_in_for_the_method_callers_run() {
    for test_code in [
        "@test\nimpl S {\n    fn get(self) -> i64 {\n        2\n    }\n}\n",
        "impl S {\n    @test\n    fn get(self) -> i64 {\n        2\n    }\n}\n",
    ] {
        let src = format!(
            "struct S {{\n    v: i64,\n}}\n\n\
             impl S {{\n    fn get(self) -> i64\n      req self.v >= 1\n    {{\n        1\n    }}\n}}\n\n\
             {test_code}\n\
             fn caller(s: S) -> i64 {{\n    s.get()\n}}\n"
        );
        let reports = verify_workspace(
            &[parse_source(&src).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        let caller = reports.iter().find(|r| r.symbol == "caller").unwrap();
        assert!(
            !caller.overall.is_proven(),
            "caller proven against a test member:\n{src}\n{caller:?}"
        );
    }
}

fn report<'a>(
    reports: &'a [trout_verify::VerificationReport],
    symbol: &str,
) -> &'a trout_verify::VerificationReport {
    reports
        .iter()
        .find(|r| r.symbol == symbol)
        .unwrap_or_else(|| panic!("no report for `{symbol}`: {reports:?}"))
}

/// A test attribute on a spec never removes its contract: the impl is still verified
/// against the spec the lock covers.
#[test]
fn a_test_attribute_never_removes_a_spec_from_verification() {
    for attr in ["@test\n", "@sim_test\n", ""] {
        let src = format!(
            "{attr}spec pol {{\n    pub fn f(x: i64) -> i64\n      ens ret >= 1\n}}\n\n\
             impl pol {{\n    fn f(x: i64) -> i64 {{\n        0\n    }}\n}}\n"
        );
        let reports = verify_workspace(
            &[parse_source(&src).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        let imp = report(&reports, "pol::f");
        assert!(
            !imp.overall.is_proven(),
            "impl proven without its spec:\n{src}\n{imp:?}"
        );
    }
}

/// An impl of a spec the lock covers, for which no signature was indexed, is never
/// verified against its own (weaker) signature.
#[test]
fn an_impl_of_a_locked_spec_without_signatures_is_unproven() {
    let src = "spec pol {\n    ghost fn g(x: i64) -> i64 {\n        x\n    }\n}\n\n\
               impl pol {\n    fn f(x: i64) -> i64 {\n        x\n    }\n}\n";
    let reports = verify_workspace(
        &[parse_source(src).unwrap()],
        &[],
        &VerifierPolicy::default(),
    );
    let imp = report(&reports, "pol::f");
    assert!(!imp.overall.is_proven(), "{imp:?}");
}

const POL: &str = "spec pol {\n    pub fn f(x: i64) -> i64\n      ens ret >= 1\n}\n\n";

fn pol_reports(imp: &str) -> Vec<trout_verify::VerificationReport> {
    verify_workspace(
        &[parse_source(&format!("{POL}impl pol {{\n{imp}}}\n")).unwrap()],
        &[],
        &VerifierPolicy::default(),
    )
}

/// A `pub` member of a spec impl that the spec does not declare is never verified
/// against its own signature as if it implemented the spec.
#[test]
fn a_pub_spec_impl_member_the_spec_does_not_declare_is_unproven() {
    let reports = pol_reports(
        "    pub fn f(x: i64) -> i64 {\n        1\n    }\n\n    \
         pub fn g(x: i64) -> i64 {\n        0\n    }\n",
    );
    assert!(
        report(&reports, "pol::f").overall.is_proven(),
        "{reports:?}"
    );
    let g = report(&reports, "pol::g");
    assert!(!g.overall.is_proven(), "{g:?}");
    assert_eq!(g.obligations[0].kind, "spec_signature_missing", "{g:?}");
}

/// A private helper of a spec impl is verified against its own contract, as before, and
/// is reported under the workspace hash, not the spec's closure.
#[test]
fn a_private_helper_of_a_spec_impl_keeps_its_own_contract() {
    let reports = pol_reports(
        "    pub fn f(x: i64) -> i64 {\n        1\n    }\n\n    \
         fn h(x: i64) -> i64 {\n        x\n    }\n",
    );
    let h = report(&reports, "pol::h");
    assert!(h.overall.is_proven(), "{h:?}");
    assert_ne!(
        h.spec_closure_hash,
        report(&reports, "pol::f").spec_closure_hash
    );
}

/// A spec function its impl omits (or renames) keeps its contract: it is reported
/// unproven instead of silently disappearing.
#[test]
fn a_spec_function_missing_from_its_impl_is_unproven() {
    for imp in [
        "    fn h(x: i64) -> i64 {\n        x\n    }\n",
        "    pub fn f_renamed(x: i64) -> i64 {\n        1\n    }\n",
    ] {
        let reports = pol_reports(imp);
        let f = report(&reports, "pol::f");
        assert!(!f.overall.is_proven(), "{imp}\n{f:?}");
        assert_eq!(f.obligations[0].kind, "spec_member_missing", "{f:?}");
    }
}

/// Completeness is driven by the specs: a spec whose impl is renamed, deleted or marked
/// `@test` keeps its contract and is reported unproven.
#[test]
fn a_spec_without_a_non_test_impl_is_unproven() {
    for rest in [
        "impl pol_renamed {\n    pub fn f(x: i64) -> i64 {\n        1\n    }\n}\n",
        "",
        "@test\nimpl pol {\n    pub fn f(x: i64) -> i64 {\n        1\n    }\n}\n",
    ] {
        let reports = verify_workspace(
            &[parse_source(&format!("{POL}{rest}")).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        let f = report(&reports, "pol::f");
        assert!(!f.overall.is_proven(), "{rest}\n{f:?}");
        assert_eq!(f.obligations[0].kind, "spec_member_missing", "{f:?}");
        assert_eq!(f.obligations[0].code, "V0403", "{f:?}");
        assert_eq!(
            reports.iter().filter(|r| r.symbol == "pol::f").count(),
            1,
            "{reports:?}"
        );
    }
}
