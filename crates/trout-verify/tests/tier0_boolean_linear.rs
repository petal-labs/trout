//! Regression tests for Tier 0 boolean-linear equivalences, implications,
//! piecewise boolean returns, call-site predicate propagation, and 3-valued soundness.
//!
//! Every proven verdict is explicitly asserted to be `ProofTier::Tier0Builtin`.

use std::path::PathBuf;
use trout_check::VerifierPolicy;
use trout_kernel::{ProofStatus, ProofTier, UnknownReason};
use trout_syntax::parse_source;
use trout_verify::{VerificationReport, verify_workspace};

fn verify_tier0_only(src: &str) -> Vec<VerificationReport> {
    let ast = parse_source(src).expect("parse Trout source");
    verify_workspace(&[ast], &[], &VerifierPolicy::default())
}

/// Checks the proven verdict of one report without naming symbols.
///
/// Every verdict and obligation must be proven, and every certificate that is present must be
/// a Tier 0 one with a `sha256:` hash. The overall verdict carries a certificate exactly when
/// there are obligations and every one of them carries one.
fn assert_proven_tier0(rep: &VerificationReport) {
    assert!(
        rep.overall.is_proven(),
        "expected `{}` to be proven",
        rep.symbol
    );
    let check_cert = |status: &ProofStatus, what: &str| {
        if let Some(cert) = status.cert() {
            assert_eq!(
                cert.tier,
                ProofTier::Tier0Builtin,
                "{what} of `{}` is not Tier0Builtin",
                rep.symbol
            );
            assert!(
                cert.hash.starts_with("sha256:"),
                "{what} of `{}` has an invalid cert hash",
                rep.symbol
            );
        }
    };
    check_cert(&rep.overall, "overall verdict");
    for ob in &rep.obligations {
        assert!(
            ob.status.is_proven(),
            "obligation `{}` ({}) of `{}` is not proven",
            ob.kind,
            ob.code,
            rep.symbol
        );
        check_cert(&ob.status, "obligation");
    }
    // The report carries a certificate exactly when every obligation does.
    let all_certified =
        !rep.obligations.is_empty() && rep.obligations.iter().all(|o| o.status.cert().is_some());
    assert_eq!(
        rep.overall.cert().is_some(),
        all_certified,
        "certificate presence of `{}` disagrees with its obligations",
        rep.symbol
    );
}

#[test]
fn all_std_modules_including_net_valid_count_and_rand_reduce_verify_strictly_on_tier0() {
    let std_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("std");
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&std_dir)
        .expect("read std/")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("tr"))
        .collect();
    entries.sort();
    assert!(!entries.is_empty(), "expected std/*.tr files");

    let mut saw_valid_count = false;
    let mut saw_reduce = false;
    let mut saw_cert = false;

    let inputs = entries
        .into_iter()
        .map(|path| {
            let src = std::fs::read_to_string(&path).expect("read std module");
            let file = parse_source(&src)
                .unwrap_or_else(|e| panic!("failed to parse {}: {e:?}", path.display()));
            (path, src, file)
        })
        .collect();
    let files: Vec<_> = trout_check::stdlib::link(inputs)
        .expect("bind standard library")
        .into_iter()
        .map(|(_, _, file)| file)
        .collect();
    for rep in verify_workspace(&files, &[], &VerifierPolicy::default()) {
        saw_valid_count |= rep.symbol == "std__net__valid_count";
        saw_reduce |= rep.symbol == "std__rand__reduce";
        saw_cert |= rep.overall.cert().is_some();
        assert_proven_tier0(&rep);
    }
    assert!(saw_cert, "expected at least one Tier0 certificate");

    assert!(
        saw_valid_count,
        "expected to verify std/net.tr::valid_count"
    );
    assert!(saw_reduce, "expected to verify std/rand.tr::reduce");
}

#[test]
fn positive_boolean_linear_equivalences_connectives_and_tautologies_prove_on_tier0() {
    let src = r#"
pub fn valid_count(n: i64, capacity: i64) -> bool
  ens ret == (n >= 0 && n <= capacity)
{
    n >= 0 && n <= capacity
}

pub fn valid_count_swapped_and_strict(n: i64, capacity: i64) -> bool
  ens (n >= 0 && n <= capacity) == ret
{
    n > -1 && n < capacity + 1
}

pub fn disjunction_and_negation(x: i64, lo: i64, hi: i64) -> bool
  ens ret == (x < lo || x > hi)
  ens !ret == (x >= lo && x <= hi)
{
    !(x >= lo && x <= hi)
}

pub fn boolean_xor_and_demorgan(a: bool, b: bool) -> bool
  ens ret == (a != b)
  ens ret == ((a || b) && !(a && b))
{
    (a && !b) || (!a && b)
}

pub fn double_negation_and_locals(n: i64, cap: i64) -> bool
  ens ret == (n >= 0 && n <= cap)
{
    let non_neg = n >= 0
    let mut within = false
    within = n <= cap
    !!(non_neg && within)
}

pub fn flip_mut_bool(mut flag: bool) -> bool
  ens ret == !old(flag)
  ens flag == !old(flag)
{
    flag = !flag
    flag
}

pub fn constant_tautologies() -> bool
  ens ret == true
  ens ret
{
    true
}

pub fn constant_false() -> bool
  ens !ret
  ens ret == false
{
    false
}
"#;
    let reports = verify_tier0_only(src);
    assert_eq!(reports.len(), 8);
    assert!(
        reports.iter().any(|r| r.overall.cert().is_some()),
        "expected at least one Tier0 certificate"
    );
    for rep in &reports {
        assert_proven_tier0(rep);
    }
}

#[test]
fn positive_piecewise_if_else_and_implication_boolean_returns_prove_on_tier0() {
    let src = r#"
pub fn and_piecewise(a: bool, b: bool) -> bool
  ens ret == (a && b)
{
    if a {
        b
    } else {
        false
    }
}

pub fn or_piecewise(a: bool, b: bool) -> bool
  ens ret == (a || b)
{
    if a {
        true
    } else {
        b
    }
}

pub fn valid_count_piecewise(n: i64, capacity: i64) -> bool
  ens ret == (n >= 0 && n <= capacity)
  ens !ret || (n >= 0 && n <= capacity)
  ens if ret { n >= 0 && n <= capacity } else { true }
{
    if n < 0 {
        false
    } else if n > capacity {
        false
    } else {
        true
    }
}

pub fn valid_count_early_return(n: i64, capacity: i64) -> bool
  ens ret == (n >= 0 && n <= capacity)
{
    if n < 0 {
        return false
    }
    if n > capacity {
        return false
    }
    true
}

pub fn implication_only(n: i64, cap: i64) -> bool
  ens !ret || (n >= 0 && n <= cap)
{
    if n < 0 {
        false
    } else if n <= cap {
        n > 0
    } else {
        false
    }
}

pub fn nested_dead_branch(a: bool, n: i64) -> bool
  req n >= 0
  ens ret == a
{
    if a {
        if a {
            if n < 0 { false } else { true }
        } else {
            false
        }
    } else {
        false
    }
}
"#;
    let reports = verify_tier0_only(src);
    assert_eq!(reports.len(), 6);
    assert!(
        reports.iter().any(|r| r.overall.cert().is_some()),
        "expected at least one Tier0 certificate"
    );
    for rep in &reports {
        assert_proven_tier0(rep);
    }
}

#[test]
fn positive_call_site_propagation_of_proved_boolean_predicates_on_tier0() {
    let src = r#"
fn valid_count(n: i64, capacity: i64) -> bool
  ens ret == (n >= 0 && n <= capacity)
{
    n >= 0 && n <= capacity
}

fn implies_valid(n: i64, capacity: i64) -> bool
  ens !ret || (n >= 0 && n <= capacity)
{
    if n < 0 {
        false
    } else {
        n <= capacity
    }
}

fn check_upper(n: i64, capacity: i64) -> bool
  req n >= 0
  ens ret == (n <= capacity)
{
    n <= capacity
}

fn require_valid(n: i64, capacity: i64) -> i64
  req n >= 0 && n <= capacity
  ens ret == n
{
    n
}

pub fn clamp_via_predicate(n: i64, capacity: i64) -> i64
  req capacity >= 0
  ens ret >= 0 && ret <= capacity
{
    if valid_count(n, capacity) {
        n
    } else {
        0
    }
}

pub fn guarded_call_with_ens(n: i64, capacity: i64) -> i64
  req capacity >= 0
  ens ret >= 0 && ret <= capacity
{
    let ok = valid_count(n, capacity)
    if !ok {
        return 0
    }
    require_valid(n, capacity)
}

pub fn guarded_call_no_ens(n: i64, capacity: i64) -> i64 {
    if valid_count(n, capacity) {
        require_valid(n, capacity)
    } else {
        0
    }
}

pub fn guarded_call_via_implication(n: i64, capacity: i64) -> i64 {
    if implies_valid(n, capacity) {
        require_valid(n, capacity)
    } else {
        0
    }
}

pub fn predicate_in_contract(n: i64, capacity: i64) -> bool
  ens ret == valid_count(n, capacity)
{
    n >= 0 && n <= capacity
}

pub fn short_circuit_and_call(n: i64, capacity: i64) -> bool
  ens ret == (n >= 0 && n <= capacity)
{
    n >= 0 && check_upper(n, capacity)
}

pub fn short_circuit_or_call(n: i64, capacity: i64) -> bool
  ens ret == (n < 0 || n <= capacity)
{
    n < 0 || check_upper(n, capacity)
}
"#;
    let reports = verify_tier0_only(src);
    assert_eq!(reports.len(), 11);
    assert!(
        reports.iter().any(|r| r.overall.cert().is_some()),
        "expected at least one Tier0 certificate"
    );
    for rep in &reports {
        assert_proven_tier0(rep);
    }

    // Verify call-precondition obligations were actually generated and proven.
    for sym in [
        "guarded_call_with_ens",
        "guarded_call_no_ens",
        "guarded_call_via_implication",
        "short_circuit_and_call",
        "short_circuit_or_call",
    ] {
        let rep = reports.iter().find(|r| r.symbol == sym).unwrap();
        assert!(
            rep.obligations
                .iter()
                .any(|o| o.kind == "call_precondition" && o.code == "V0101"),
            "expected V0101 call_precondition obligation in `{sym}`, got: {rep:#?}"
        );
    }
}

#[test]
fn positive_sound_remainder_bounds_prove_on_tier0() {
    let src = r#"
pub fn reduce_u64(value: u64, limit: u64) -> u64
  req limit > 0
  ens ret >= 0 && ret < limit
{
    value % limit
}

pub fn reduce_signed_pos_divisor(value: i64, limit: i64) -> i64
  req limit > 0
  ens ret < limit
{
    value % limit
}
"#;
    let reports = verify_tier0_only(src);
    assert_eq!(reports.len(), 2);
    assert!(
        reports.iter().any(|r| r.overall.cert().is_some()),
        "expected at least one Tier0 certificate"
    );
    for rep in &reports {
        assert_proven_tier0(rep);
    }
}

#[test]
fn negative_mutants_are_refuted_with_independently_validated_counterexamples() {
    // 1. Off-by-one boundary mutant: `>` instead of `>=` on `valid_count`
    let mutant_gt = r#"
pub fn valid_count_bad_gt(n: i64, capacity: i64) -> bool
  ens ret == (n > 0 && n <= capacity)
{
    n >= 0 && n <= capacity
}
"#;
    let r = verify_tier0_only(mutant_gt);
    match &r[0].overall {
        ProofStatus::Refuted { counterexample } => {
            assert!(counterexample.validated);
            let n: i128 = counterexample.inputs["n"].parse().unwrap();
            let cap: i128 = counterexample.inputs["capacity"].parse().unwrap();
            assert_eq!(n, 0);
            assert!(cap >= 0);
            assert_eq!(counterexample.observed["ret"], "true");
        }
        other => panic!("expected Refuted for off-by-one mutant, got {other:?}"),
    }

    // 2. Disjunction vs conjunction mutant: `||` instead of `&&`
    let mutant_or = r#"
pub fn bad_or_vs_and(a: bool, b: bool) -> bool
  ens ret == (a && b)
{
    a || b
}
"#;
    let r = verify_tier0_only(mutant_or);
    match &r[0].overall {
        ProofStatus::Refuted { counterexample } => {
            assert!(counterexample.validated);
            let a: bool = counterexample.inputs["a"].parse().unwrap();
            let b: bool = counterexample.inputs["b"].parse().unwrap();
            assert_ne!(a || b, a && b);
            assert_eq!(counterexample.observed["ret"], "true");
        }
        other => panic!("expected Refuted for || vs && mutant, got {other:?}"),
    }

    // 3. Inverted negation mutant
    let mutant_neg = r#"
pub fn bad_neg(n: i64) -> bool
  ens ret == !(n < 0)
{
    n < 0
}
"#;
    let r = verify_tier0_only(mutant_neg);
    assert!(matches!(
        &r[0].overall,
        ProofStatus::Refuted { counterexample } if counterexample.validated
    ));

    // 4. Broken piecewise if/else mutant
    let mutant_if = r#"
pub fn bad_piecewise(a: bool, b: bool) -> bool
  ens ret == (a && b)
{
    if a {
        true
    } else {
        b
    }
}
"#;
    let r = verify_tier0_only(mutant_if);
    assert!(matches!(
        &r[0].overall,
        ProofStatus::Refuted { counterexample } if counterexample.validated
    ));

    // 5. Broken implication mutant
    let mutant_imp = r#"
pub fn bad_implication(n: i64, cap: i64) -> bool
  ens !ret || (n > 0 && n <= cap)
{
    n >= 0 && n <= cap
}
"#;
    let r = verify_tier0_only(mutant_imp);
    assert!(matches!(
        &r[0].overall,
        ProofStatus::Refuted { counterexample } if counterexample.validated
    ));

    // 6. Broken call-site propagation (both with and without caller `ens`)
    let mutant_caller = r#"
fn valid_count(n: i64, capacity: i64) -> bool
  ens ret == (n >= 0 && n <= capacity)
{
    n >= 0 && n <= capacity
}

fn require_valid(n: i64, capacity: i64) -> i64
  req n >= 0 && n <= capacity
  ens ret == n
{
    n
}

pub fn bad_caller_with_ens(n: i64, capacity: i64) -> i64
  ens ret >= 0
{
    if !valid_count(n, capacity) {
        require_valid(n, capacity)
    } else {
        0
    }
}

pub fn bad_caller_no_ens(n: i64, capacity: i64) -> i64 {
    if !valid_count(n, capacity) {
        require_valid(n, capacity)
    } else {
        0
    }
}
"#;
    let r = verify_tier0_only(mutant_caller);
    assert!(
        r[..2].iter().any(|x| x.overall.cert().is_some()),
        "expected at least one Tier0 certificate"
    );
    assert_proven_tier0(&r[0]);
    assert_proven_tier0(&r[1]);
    for sym in ["bad_caller_with_ens", "bad_caller_no_ens"] {
        let rep = r.iter().find(|x| x.symbol == sym).unwrap();
        match &rep.overall {
            ProofStatus::Refuted { counterexample } => {
                assert!(counterexample.validated);
                assert!(rep.obligations.iter().any(|o| o.code == "V0101"));
            }
            other => panic!("expected Refuted V0101 for `{sym}`, got {other:?}"),
        }
    }

    // 7. Mutated remainder postconditions (unsigned too tight, signed negative dividend)
    let mutant_rem = r#"
pub fn bad_reduce_u64(value: u64, limit: u64) -> u64
  req limit > 0
  ens ret < limit - 1
{
    value % limit
}

pub fn bad_reduce_signed(value: i64, limit: i64) -> i64
  req limit > 0
  ens ret >= 0
{
    value % limit
}
"#;
    let r = verify_tier0_only(mutant_rem);
    for rep in &r {
        assert!(
            matches!(
                &rep.overall,
                ProofStatus::Refuted { counterexample } if counterexample.validated
            ),
            "expected Refuted for `{}`, got {rep:?}",
            rep.symbol
        );
    }

    // 8. Boolean vacuous precondition (`req a && !a`) rejected with V0201
    let vacuous_bool = r#"
pub fn vacuous_bool(a: bool) -> bool
  req a && !a
  ens ret == a
{
    a
}
"#;
    let r = verify_tier0_only(vacuous_bool);
    assert!(matches!(r[0].overall, ProofStatus::Refuted { .. }));
    assert!(r[0].obligations.iter().any(|o| o.code == "V0201"));
}

#[test]
fn nonlinear_and_out_of_fragment_predicates_return_unknown_never_proven() {
    let src = r#"
pub fn nonlinear_mul(x: i64, y: i64) -> bool
  ens ret == (x * y >= 0)
{
    x * y >= 0
}

pub fn rem_without_pos_divisor(value: u64, limit: u64) -> u64
  ens ret < limit
{
    value % limit
}

pub fn rem_exact_in_ens(value: u64, limit: u64) -> u64
  req limit > 0
  ens ret == value % limit
{
    value % limit
}

pub fn float_predicate(x: f64) -> bool
  ens ret == (x >= 0.0)
{
    x >= 0.0
}
"#;
    let reports = verify_tier0_only(src);
    assert_eq!(reports.len(), 4);
    for rep in &reports {
        assert!(
            matches!(
                rep.overall,
                ProofStatus::Unknown {
                    reason: UnknownReason::UnsupportedTheory,
                    ..
                }
            ),
            "expected Unknown(UnsupportedTheory) for out-of-fragment `{}`, got {:?}",
            rep.symbol,
            rep.overall
        );
    }
}

#[test]
fn implication_only_callee_does_not_unsoundly_assume_converse() {
    let src = r#"
fn implies_valid(n: i64, capacity: i64) -> bool
  ens !ret || (n >= 0 && n <= capacity)
{
    if n < 0 {
        false
    } else if n <= capacity {
        n > 0
    } else {
        false
    }
}

pub fn assumes_false_converse(n: i64, capacity: i64) -> bool
  ens ret == (n < 0 || n > capacity)
{
    !implies_valid(n, capacity)
}
"#;
    let reports = verify_tier0_only(src);
    assert!(
        reports[0].overall.cert().is_some(),
        "expected a Tier0 certificate"
    );
    assert_proven_tier0(&reports[0]);
    assert!(
        matches!(
            &reports[1].overall,
            ProofStatus::Refuted { counterexample } if counterexample.validated
        ),
        "expected Refuted when caller assumes converse of implication-only callee, got {:?}",
        reports[1]
    );
}

#[test]
fn exercises_bool_param_callees_general_int_callees_and_public_vc_apis() {
    let src = r#"
fn both(a: bool, b: bool) -> bool
  ens ret == (a && b)
{
    a && b
}

fn nonneg(x: i64) -> i64
  req true
  ens ret >= 0
{
    if x < 0 { -x } else { x }
}

fn bounded_u64(x: u64) -> u64
  ens ret >= 0
{
    x
}

fn opaque_helper(x: i64) -> i64 {
    x + 1
}

pub fn call_bool_pred_in_body_and_contract(a: bool, b: bool) -> bool
  ens ret == both(a, b)
{
    let mut out = false
    if a {
        out = b
    }
    out
}

pub fn call_non_equiv_int_callees(x: i64, y: u64) -> i64
  req x >= -1000 && x <= 1000 && y <= 1000
  ens ret >= 0
{
    if both(true, true) {
        let a = nonneg(x)
        let b = bounded_u64(y)
        let _c = opaque_helper(x)
        a + b
    } else {
        0
    }
}

pub fn bool_eq_ne_in_body(n: i64, cap: i64) -> bool
  ens ret == ((n >= 0) == (n <= cap))
{
    !((n >= 0) != (n <= cap))
}

pub fn mut_bool_and_if_contract_mutant(mut flag: bool, n: i64, cap: i64) -> bool
  ens if ret { n > 0 && n <= cap && !old(flag) } else { true }
{
    let ok = n >= 0 && n <= cap
    flag = !flag
    if !ok {
        return false
    }
    flag
}

pub fn contract_call_mutant(a: bool, b: bool) -> bool
  ens ret == both(a, b)
{
    a || b
}
"#;
    let ast = parse_source(src).unwrap();
    let reports = verify_tier0_only(src);

    for sym in [
        "both",
        "nonneg",
        "bounded_u64",
        "opaque_helper",
        "call_bool_pred_in_body_and_contract",
        "call_non_equiv_int_callees",
        "bool_eq_ne_in_body",
    ] {
        let rep = reports.iter().find(|r| r.symbol == sym).unwrap();
        assert_proven_tier0(rep);
    }
    assert!(
        reports.iter().any(|r| r.overall.cert().is_some()),
        "expected at least one Tier0 certificate"
    );

    // `nonneg` has `req true`, so its call-site precondition is discharged by simplification
    // alone: the obligation is proven and carries no certificate.
    let caller = reports
        .iter()
        .find(|r| r.symbol == "call_non_equiv_int_callees")
        .unwrap();
    let call_obs: Vec<_> = caller
        .obligations
        .iter()
        .filter(|o| o.kind == "call_precondition")
        .collect();
    assert_eq!(
        call_obs.len(),
        1,
        "expected one call_precondition obligation"
    );
    assert_eq!(call_obs[0].code, "V0101");
    assert!(call_obs[0].status.is_proven());
    assert!(call_obs[0].status.cert().is_none());

    for sym in ["mut_bool_and_if_contract_mutant", "contract_call_mutant"] {
        let rep = reports.iter().find(|r| r.symbol == sym).unwrap();
        assert!(
            matches!(
                &rep.overall,
                ProofStatus::Refuted { counterexample } if counterexample.validated
            ),
            "expected Refuted for `{sym}`, got {rep:?}"
        );
    }

    // Exercise public 5-arg `verify_general_fn` and 1-arg `check_relational_vacuity` directly.
    if let trout_syntax::ast::TopItemKind::Fn(decl) = &ast.items[0].kind {
        let obs = trout_verify::vc_gen::verify_general_fn(
            "both",
            &decl.sig,
            decl,
            "sha256:test",
            &VerifierPolicy::default(),
        )
        .expect("verify_general_fn should prove `both`");
        assert!(obs.iter().all(|o| o.status.is_proven()));
    }
    let vac_src = "fn bad_req(x: i64) -> i64 req x > 5 && x < 2 ens ret == 0 { 0 }";
    let vac_ast = parse_source(vac_src).unwrap();
    if let trout_syntax::ast::TopItemKind::Fn(decl) = &vac_ast.items[0].kind {
        assert!(trout_verify::vc_gen::check_relational_vacuity(&decl.sig.contracts).is_some());
    }
}

#[test]
fn positive_certified_mul_sign_bounds_and_book_total_cents_prove_on_tier0() {
    let src = r#"
pub fn total_cents(unit_price: i64, qty: i64) -> i64
  req unit_price >= 0 && unit_price <= 10_000
  req qty >= 0 && qty <= 1_000
  ens ret >= 0
{
    unit_price * qty
}

pub fn nonpos_product(a: i64, b: i64) -> i64
  req a <= 0 && b <= 0
  ens ret >= 0
{
    a * b
}

pub fn mixed_sign_product(a: i64, b: i64) -> i64
  req a >= 0 && b <= 0
  ens ret <= 0
{
    a * b
}

pub fn total_cents_mutant(unit_price: i64, qty: i64) -> i64
  req unit_price >= 0 && unit_price <= 10_000
  req qty >= 0 && qty <= 1_000
  ens ret >= 1
{
    unit_price * qty
}
"#;
    let reports = verify_tier0_only(src);
    assert!(
        reports.iter().any(|r| r.overall.cert().is_some()),
        "expected at least one Tier0 certificate"
    );
    for sym in ["total_cents", "nonpos_product", "mixed_sign_product"] {
        let rep = reports.iter().find(|r| r.symbol == sym).unwrap();
        assert_proven_tier0(rep);
    }
    let mutant = reports
        .iter()
        .find(|r| r.symbol == "total_cents_mutant")
        .unwrap();
    assert!(
        matches!(
            &mutant.overall,
            ProofStatus::Refuted { counterexample } if counterexample.validated
        ),
        "expected validated Refuted for total_cents_mutant, got {mutant:?}"
    );
}
