use trout_check::VerifierPolicy;
use trout_kernel::ProofStatus;
use trout_syntax::parse_source;
use trout_verify::{VerificationReport, verify_workspace};

#[test]
fn ordinary_calls_check_the_requirement_at_the_call_site() {
    let src = "fn spend(left: i64) -> i64 req left >= 1 ens ret >= 0 { left - 1 }
        fn main() -> i64 ! IO { println(spend(0))\n 0 }";
    let reports = verify_workspace(
        &[parse_source(src).unwrap()],
        &[],
        &VerifierPolicy::default(),
    );
    assert_invalid_spend(&reports, src, src, "spend(0)");
}

#[test]
fn named_call_checks_the_spec_even_when_it_follows_the_impl_in_another_file() {
    let src = "impl Budget { pub fn spend(left: i64) -> i64 { left - 1 } }
        fn main() -> i64 ! IO { println(Budget::spend(0))\n 0 }";
    let spec = "spec Budget {
        pub fn spend(left: i64) -> i64 req left >= 1 ens ret >= 0 ens ret == left - 1
    }";
    let reports = verify_workspace(
        &[parse_source(src).unwrap(), parse_source(spec).unwrap()],
        &[],
        &VerifierPolicy::default(),
    );
    assert_invalid_spend(&reports, src, spec, "Budget::spend(0)");
}

fn assert_invalid_spend(reports: &[VerificationReport], src: &str, spec: &str, expr: &str) {
    assert!(reports[0].overall.is_proven());
    let caller = &reports[1];
    let ProofStatus::Refuted { counterexample } = &caller.overall else {
        panic!("invalid call accepted or inconclusive: {caller:?}");
    };
    assert!(counterexample.validated);
    assert_eq!(counterexample.inputs["left"], "0");
    let [call] = caller.obligations.as_slice() else {
        panic!("expected one call precondition: {caller:?}");
    };
    assert_eq!(call.kind, "call_precondition");
    assert_eq!(call.code, "V0101");
    assert_eq!(call.status, caller.overall);
    assert_eq!(&src[call.span.start..call.span.end], expr);
    assert!(call.message.contains(&reports[0].symbol));
    let req = call.contract_span.unwrap();
    assert_eq!(&spec[req.start..req.end], "req left >= 1");
}

#[test]
fn named_calls_use_the_qualified_contract_and_caller_facts() {
    let src = "spec Budget { pub fn spend(left: i64) -> i64 req left >= 1 ens ret >= 0 }
        impl Budget { pub fn spend(left: i64) -> i64 { left - 1 } }
        spec savings.Budget { pub fn spend(left: i64) -> i64 req left >= 2 }
        impl savings.Budget { pub fn spend(left: i64) -> i64 { left - 2 } }
        fn spend(left: i64) -> i64 req left >= 0 { left }
        fn boundary() -> i64 { Budget::spend(1) }
        fn guarded(n: i64) -> i64 {
            if n < 1 { return 0 }
            Budget::spend(n)
        }
        fn free() -> i64 { spend(0) }
        fn too_low() -> i64 { savings::Budget::spend(1) }";
    let reports = verify_workspace(
        &[parse_source(src).unwrap()],
        &[],
        &VerifierPolicy::default(),
    );
    for caller in &reports[3..6] {
        assert!(caller.overall.is_proven(), "{caller:?}");
        assert!(
            caller
                .obligations
                .iter()
                .any(|o| o.kind == "call_precondition"),
            "{caller:?}"
        );
    }
    assert!(
        matches!(reports[6].overall, ProofStatus::Refuted { .. }),
        "{:?}",
        reports[6]
    );
}

#[test]
fn named_spec_methods_still_resolve_by_receiver_type() {
    let src = "struct Budget { id: i64 }
        spec finance.Budget { pub fn spend(self, left: i64) -> i64 req left >= 1 }
        impl finance.Budget { pub fn spend(self, left: i64) -> i64 { left - 1 } }
        fn ok(b: Budget) -> i64 { b.spend(1) }
        fn too_low(b: Budget) -> i64 { b.spend(0) }";
    let reports = verify_workspace(
        &[parse_source(src).unwrap()],
        &[],
        &VerifierPolicy::default(),
    );
    assert!(reports[1].overall.is_proven(), "{:?}", reports[1]);
    assert_eq!(reports[1].obligations[0].kind, "call_precondition");
    assert!(
        matches!(reports[2].overall, ProofStatus::Refuted { .. }),
        "{:?}",
        reports[2]
    );
}

#[test]
fn named_predicate_guards_a_call_and_replays_a_failing_branch() {
    let src = "spec Budget {
            pub fn enough(left: i64) -> bool ens ret == (left >= 1)
            pub fn spend(left: i64) -> i64 req left >= 1 ens ret == left - 1
        }
        impl Budget {
            pub fn enough(left: i64) -> bool { left >= 1 }
            pub fn spend(left: i64) -> i64 { left - 1 }
        }
        fn guarded(n: i64) -> i64 ens ret >= 0 {
            if Budget::enough(n) { Budget::spend(n) } else { 0 }
        }
        fn inverted(n: i64) -> i64 {
            if !Budget::enough(n) { Budget::spend(n) } else { 0 }
        }";
    let reports = verify_workspace(
        &[parse_source(src).unwrap()],
        &[],
        &VerifierPolicy::default(),
    );
    let guarded = &reports[2];
    assert!(guarded.overall.is_proven(), "{guarded:?}");
    assert!(
        guarded
            .obligations
            .iter()
            .any(|o| o.kind == "call_precondition")
    );
    let inverted = &reports[3];
    let ProofStatus::Refuted { counterexample } = &inverted.overall else {
        panic!("expected the inverted guard to fail: {inverted:?}");
    };
    assert!(counterexample.validated);
    assert!(counterexample.inputs["n"].parse::<i64>().unwrap() < 1);
    assert!(
        inverted
            .obligations
            .iter()
            .any(|o| o.code == "V0101" && o.status == inverted.overall)
    );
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
    let ProofStatus::Refuted { counterexample } = &reports[4].overall else {
        panic!("expected a replayable debit failure: {:?}", reports[4]);
    };
    assert!(counterexample.validated);
    assert!(counterexample.inputs["n"].parse::<i64>().unwrap() < 1);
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

/// Completeness is driven by the specs: a spec implemented only by test code (a `@test`
/// impl, or a `@test` member) keeps its contract and is reported unproven.
#[test]
fn a_spec_implemented_only_by_test_code_is_unproven() {
    for rest in [
        "@test\nimpl pol {\n    pub fn f(x: i64) -> i64 {\n        1\n    }\n}\n",
        "impl pol {\n    @test\n    fn f(x: i64) -> i64 {\n        1\n    }\n}\n",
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

/// A spec with no impl at all (none written, or the impl renamed so it implements another
/// path) is a declaration: no gap is reported for it.
#[test]
fn a_spec_without_any_impl_is_a_declaration() {
    for rest in [
        "",
        "impl pol_renamed {\n    pub fn f(x: i64) -> i64 {\n        1\n    }\n}\n",
    ] {
        let reports = verify_workspace(
            &[parse_source(&format!("{POL}{rest}")).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        assert!(
            reports.iter().all(|r| r.symbol != "pol::f"),
            "{rest}\n{reports:?}"
        );
        assert!(
            reports.iter().all(|r| r.overall.is_proven()),
            "{rest}\n{reports:?}"
        );
    }
}

/// A call of an `@unverified` (or test) receiverless function by its path has no contract:
/// it never falls back to another type's same-name function, nor does a bare name shared
/// by several of them pick one.
#[test]
fn a_call_of_an_excluded_static_never_borrows_another_types_contract() {
    let types = "struct S {\n    v: i64,\n}\n\nstruct T {\n    v: i64,\n}\n\n\
        impl T {\n    pub fn new() -> i64\n      ens ret == 2\n    {\n        2\n    }\n}\n\n";
    for (label, member, call) in [
        ("unverified", "@unverified\n    pub fn new", "S::new()"),
        ("test", "@test\n    pub fn new", "S::new()"),
        ("bare", "pub fn new", "new()"),
    ] {
        let src = format!(
            "{types}impl S {{\n    {member}() -> i64 {{\n        0 - 5\n    }}\n}}\n\n\
             pub fn caller() -> i64\n  ens ret == 2\n{{\n    {call}\n}}\n"
        );
        let reports = verify_workspace(
            &[parse_source(&src).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        let caller = reports.iter().find(|r| r.symbol == "caller").unwrap();
        assert!(
            !caller.overall.is_proven(),
            "{label}: caller proven through `T::new`'s contract: {caller:?}"
        );
    }
}

/// A bare call of an `@unverified` (or test) top-level function never resolves to a
/// same-name receiverless function's contract.
#[test]
fn a_bare_call_of_an_excluded_function_never_borrows_a_static_contract() {
    let t = "struct T {\n    v: i64,\n}\n\n\
        impl T {\n    pub fn new() -> i64\n      ens ret == 2\n    {\n        2\n    }\n}\n\n";
    for attr in ["@unverified", "@test"] {
        let src = format!(
            "{t}{attr}\nfn new() -> i64 {{\n    0 - 5\n}}\n\n\
             pub fn caller() -> i64\n  ens ret == 2\n{{\n    new()\n}}\n"
        );
        let reports = verify_workspace(
            &[parse_source(&src).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        let caller = reports.iter().find(|r| r.symbol == "caller").unwrap();
        assert!(
            !caller.overall.is_proven(),
            "{attr}: caller proven through `T::new`'s contract: {caller:?}"
        );
    }
}

/// A spec declaration alone verifies (an interface-only file), and a named call through it
/// keeps its obligations.
#[test]
fn spec_only_file_verifies_and_constrains_callers() {
    let spec = "spec Budget {\n    pub fn spend(left: i64) -> i64\n      req left >= 1\n      ens ret >= 0\n}\n";
    let alone = verify_workspace(
        &[parse_source(spec).unwrap()],
        &[],
        &VerifierPolicy::default(),
    );
    assert!(alone.iter().all(|r| r.overall.is_proven()), "{alone:?}");

    let caller = "fn main() -> i64 ! IO {\n    println(Budget::spend(0))\n    0\n}\n";
    let reports = verify_workspace(
        &[parse_source(spec).unwrap(), parse_source(caller).unwrap()],
        &[],
        &VerifierPolicy::default(),
    );
    assert!(
        reports
            .iter()
            .all(|r| r.symbol == "main" || r.overall.is_proven()),
        "{reports:?}"
    );
    let main = reports.iter().find(|r| r.symbol == "main").unwrap();
    let ProofStatus::Refuted { counterexample } = &main.overall else {
        panic!("a call breaking the declaration's `req` accepted: {main:?}");
    };
    assert!(counterexample.validated, "{main:?}");
}

/// An `@unverified` receiverless function named like a spec declaration with no impl is the
/// body a build reaches: a bare, partial-path or callback reference never borrows the
/// declaration's contract.
#[test]
fn an_excluded_static_never_borrows_an_unimplemented_declarations_contract() {
    let decl = "spec pol {\n    pub fn f(x: i64) -> i64\n      req x >= 1\n      ens ret >= 1\n}\n\n\
        impl pol_renamed {\n    @unverified\n    pub fn f(x: i64) -> i64 {\n        0 - 7\n    }\n}\n\n\
        fn apply(g: fn(i64) -> i64) -> i64 {\n    g(1)\n}\n\n";
    for (label, body) in [
        ("bare", "f(1)"),
        ("partial path", "x::f(1)"),
        ("callback", "apply(f)"),
    ] {
        let src = format!("{decl}pub fn caller() -> i64\n  ens ret >= 1\n{{\n    {body}\n}}\n");
        let reports = verify_workspace(
            &[parse_source(&src).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        let caller = reports.iter().find(|r| r.symbol == "caller").unwrap();
        assert!(
            !caller.overall.is_proven(),
            "{label}: caller proven through `pol::f`'s declaration: {caller:?}"
        );
    }
}

/// Two specs declare `f`: a bare `f(1)` borrows neither declaration's contract, whichever
/// comes first.
#[test]
fn a_bare_name_two_specs_declare_borrows_no_contract() {
    let q = "spec q {\n    pub fn f(x: i64) -> i64\n}\n\n";
    let pol =
        "spec pol {\n    pub fn f(x: i64) -> i64\n      req x >= 1\n      ens ret >= 1\n}\n\n";
    let rest = "struct S {\n    v: i64,\n}\n\n\
        impl q for S {\n    @unverified\n    pub fn f(x: i64) -> i64 {\n        0 - 7\n    }\n}\n\n\
        pub fn caller() -> i64\n  ens ret >= 1\n{\n    f(1)\n}\n";
    for specs in [format!("{q}{pol}"), format!("{pol}{q}")] {
        let reports = verify_workspace(
            &[parse_source(&format!("{specs}{rest}")).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        let caller = reports.iter().find(|r| r.symbol == "caller").unwrap();
        assert!(!caller.overall.is_proven(), "{specs}\n{caller:?}");
    }
}
