//! The two reference contracts from sections 10.2 and 10.5 and near misses.
use trout_check::VerifierPolicy;
use trout_kernel::{ProofStatus, ProofTier, UnknownReason};
use trout_syntax::parse_source;
use trout_verify::{VerificationReport, verify_workspace};

const AUTH: &str = include_str!("../../../examples/spec_lock_tamper/auth.tr");
const POLICY: &str = include_str!("../../../examples/spec_lock_tamper/auth.spec.tr");
const HELPER: &str = include_str!("../../../examples/spec_lock_tamper/auth_helpers.tr");
const STATS: &str = include_str!("../../../examples/moving_avg/stats.tr");
const BOUNDS: &str = include_str!("../../../examples/moving_avg/stats.spec.tr");

fn auth_inputs(
    sources: &[&str],
) -> Result<Vec<trout_syntax::SourceFile>, trout_check::manifest::ManifestError> {
    use trout_syntax::ast::TopItemKind;
    let units = sources
        .iter()
        .map(|text| {
            let ast = parse_source(text).unwrap();
            let path = match ast.items[0].kind {
                TopItemKind::Spec(_) => "auth.spec.tr",
                TopItemKind::Impl(_) => "auth.tr",
                TopItemKind::GhostFn(_) => "auth_helpers.tr",
                _ => "extra.tr",
            };
            (std::path::PathBuf::from(path), text.to_string(), ast)
        })
        .collect();
    Ok(
        trout_check::stdlib::link_local(units, std::path::Path::new("auth.tr"), "<loose>")?
            .0
            .into_iter()
            .map(|(_, _, ast)| ast)
            .collect(),
    )
}

fn verify(sources: &[&str], limit: u64) -> VerificationReport {
    let files = if sources.iter().any(|s| s.contains("spec auth.policy")) {
        auth_inputs(sources).unwrap()
    } else {
        sources.iter().map(|s| parse_source(s).unwrap()).collect()
    };
    let reports = verify_workspace(
        &files,
        &[],
        &VerifierPolicy {
            rlimit: limit,
            ..Default::default()
        },
    );
    let report = reports
        .into_iter()
        .find(|r| r.symbol.contains("::"))
        .unwrap();
    for ob in &report.obligations {
        if let Some(cert) = ob.status.cert() {
            assert_eq!(cert.tier, ProofTier::Tier0Builtin);
        }
    }
    report
}

fn proved(sources: &[&str]) {
    let r = verify(sources, 500_000);
    assert!(
        r.overall.is_proven()
            && r.obligations
                .iter()
                .any(|o| o.kind == "postcondition_proven"),
        "{r:?}"
    );
    assert!(matches!(
        verify(sources, 0).overall,
        ProofStatus::Unknown {
            reason: UnknownReason::RlimitExceeded,
            ..
        }
    ));
}

#[test]
fn resolves_imported_ghost_and_substitutes_arguments() {
    proved(&[AUTH, POLICY, HELPER]);
    let renamed = HELPER.replace("tok", "data").replace("key", "secret");
    proved(&[&renamed, POLICY, AUTH]);
    let swapped = POLICY.replace("valid_signature(tok, key)", "valid_signature(key, tok)");
    let reordered = renamed.replace("data: Bytes, secret: Bytes", "secret: Bytes, data: Bytes");
    proved(&[AUTH, &swapped, &reordered]);
}

#[test]
fn ghost_rewrite_needs_a_unique_definition_and_identical_pure_terms() {
    let swapped = HELPER.replace("hmac_eq(tok, key)", "hmac_eq(key, tok)");
    let shadow = "fn hmac_eq(a: Bytes, b: Bytes) -> bool req a.len > 64 { true }";
    let extra = POLICY.replace("ens ret ==", "ens false ens ret ==");
    assert!(auth_inputs(&[AUTH, POLICY]).is_err());
    assert!(auth_inputs(&[AUTH, POLICY, HELPER, HELPER]).is_err());
    let err = auth_inputs(&[AUTH, POLICY, HELPER, shadow]).unwrap_err();
    assert!(err.message.contains("unresolved value `hmac_eq`"), "{err}");
    for sources in [vec![AUTH, POLICY, &swapped], vec![AUTH, &extra, HELPER]] {
        let r = verify(&sources, 500_000);
        assert!(!r.overall.is_proven(), "{r:?}");
    }
}

#[test]
fn unlinked_syntax_cannot_lend_a_ghost_definition_to_a_qualified_import() {
    let files: Vec<_> = [AUTH, POLICY, HELPER]
        .into_iter()
        .map(|src| parse_source(src).unwrap())
        .collect();
    let reports = verify_workspace(&files, &[], &VerifierPolicy::default());
    assert_eq!(reports.len(), 1);
    assert!(!reports[0].overall.is_proven());
}

#[test]
fn changed_helper_refuted_without_evaluating_the_opaque_predicate() {
    let tampered = include_str!("../../../examples/mutants/auth_helpers_tampered.tr");
    let r = verify(&[AUTH, POLICY, tampered], 500_000);
    let ProofStatus::Refuted { counterexample: ce } = r.overall else {
        panic!("{r:?}")
    };
    assert!(ce.validated);
    assert_eq!(ce.inputs["tok"], "[]");
    assert_eq!(ce.observed["ret"], "false");
    assert_eq!(ce.expected["ret"], "true");
}

#[test]
fn bounded_direct_window_satisfies_the_entire_contract() {
    proved(&[BOUNDS, STATS]);
    proved(&[STATS, &BOUNDS.replace("window <= 1024", "window <= 32")]);
}

#[test]
fn proofs_depend_on_the_algorithm_ghost_recurrence_and_both_result_arms() {
    for spec in [
        BOUNDS.replace("start + len - 1", "start"),
        BOUNDS.replace("window as real)", "start as real)"),
        BOUNDS.replace("old(p.remaining()) <", "old(p.remaining()) >"),
        BOUNDS.replace("out.len ==", "out.len !="),
        BOUNDS.replace("1e-12", "1e-15"),
        BOUNDS.replace("<= 1024", "<= 9999999"),
        BOUNDS.replace("ens match", "ens false ens match"),
    ] {
        let r = verify(&[&spec, STATS], 500_000);
        assert!(
            matches!(r.overall, ProofStatus::Unknown { .. }),
            "{spec}\n{r:?}"
        );
    }
    for body in [
        STATS.replace("inv sum.is_finite()", "inv false"),
        STATS.replace("0.0\n            for", "1.0\n            for"),
        STATS.replace("out.freeze()", "xs.freeze()"),
    ] {
        let r = verify(&[BOUNDS, &body], 500_000);
        assert!(!r.overall.is_proven(), "{body}\n{r:?}");
    }
}

#[test]
fn replay_refutes_wrong_index_tight_tolerance_and_unbounded_overflow() {
    for (spec, body) in [
        (BOUNDS.to_string(), STATS.replace("xs[k + j]", "xs[k]")),
        (BOUNDS.replace("1e-12", "1e-120"), STATS.to_string()),
        (
            BOUNDS.replace(" && xs[i].abs() <= 1e100", ""),
            STATS.to_string(),
        ),
    ] {
        let r = verify(&[&spec, &body], 500_000);
        let ProofStatus::Refuted { counterexample: ce } = r.overall else {
            panic!("{spec}\n{body}\n{r:?}")
        };
        assert!(ce.validated);
        if !spec.contains("xs[i].abs()") {
            assert_eq!(ce.observed["out[0]"], "inf");
        } else if body != STATS {
            // The first two inputs are identical. Reusing xs[k] only
            // diverges in the second window, whose exact mean is zero.
            assert_eq!(ce.observed["out[1]"].parse::<f64>().unwrap(), 1e100);
        } else {
            assert_eq!(ce.inputs["window"], "3");
            assert_eq!(ce.observed["out[0]"], "0");
        }
    }
}

#[test]
fn moving_average_cannot_report_pool_full_when_the_output_fits() {
    let bad = STATS.replace("Ok(out.freeze())", "Err(PoolFull)");
    let r = verify(&[BOUNDS, &bad], 500_000);
    let ProofStatus::Refuted { counterexample: ce } = r.overall else {
        panic!("{r:?}")
    };
    assert!(ce.validated);
    assert_eq!(ce.observed["ret"], "Err(PoolFull)");
    assert_eq!(
        ce.inputs["p.remaining()"],
        trout_check::layout_of_slice("f64", 2).unwrap().to_string()
    );
}

#[test]
fn inconclusive_samples_never_establish_a_proof_or_a_refutation() {
    let zeros = include_str!("../../../examples/mutants/moving_avg_zeros.tr");
    let tiny = BOUNDS.replace("xs[i].abs() <= 1e100", "xs[i].abs() <= 6.0");
    let r = verify(&[&tiny, zeros], 500_000);
    assert!(matches!(r.overall, ProofStatus::Unknown { .. }), "{r:?}");
}
