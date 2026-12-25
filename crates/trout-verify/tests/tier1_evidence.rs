//! Every Tier 1 proof goes through `tier1::prove_tier1`: a certificate, from local cvc5 or from
//! a package's bundled evidence, counts only when every top-level `assume` it makes is asserted
//! by the regenerated VC, and a package's evidence discharges only that package's obligations.
//!
//! cvc5 is replaced by a script at the path in `TROUT_CVC5`. The environment of the test
//! process cannot be changed safely, so each test re-runs itself in a child process whose
//! `TROUT_CVC5`, `HOME` and `PATH` point into a fresh temporary directory: no real cvc5 is
//! discoverable there, and the test decides when the script exists and what it prints.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use trout_check::VerifierPolicy;
use trout_kernel::{ProofStatus, ProofTier, UnknownReason};
use trout_syntax::ast::SourceFile;
use trout_syntax::parse_source;
use trout_verify::smt::{SmtVcKind, emit_smtlib2_vc};
use trout_verify::tier1::{
    ProofEvidence, Tier1Evidence, canonical_vc, check_obligation_certificate, prove_tier1,
    take_tier1_rejections, vc_key, with_tier1_evidence, with_tier1_scope,
};
use trout_verify::{VerificationReport, verify_workspace};

const CASE_ENV: &str = "TROUT_TIER1_EVIDENCE_CASE";
const DIR_ENV: &str = "TROUT_TIER1_EVIDENCE_DIR";

/// Rational relaxation `x = y = 1/2` satisfies the precondition but no integer does, so the
/// postcondition obligation escalates to Tier 1.
const GAP_SRC: &str = "pub fn gap(x: i64, y: i64) -> i64\n  req x + y == 1 && x - y == 0\n  ens ret == 7\n{\n    5\n}\n";

/// A kernel-valid certificate of a contradiction no VC asserts.
const UNRELATED_CERT: &str = "(assume h1 (not (= 0 0)))\n(step t1 (= 0 0) :rule refl)\n(step t2 (cl) :rule resolution :premises (h1 t1))";

/// A real-unsat QF_LRA VC and a certificate that assumes only its asserts.
const UNSAT_VC: &str = "; Trout Tier 1 VC (synthetic)\n(set-logic QF_LRA)\n(declare-const x Real)\n(assert (>= x 1))\n(assert (not (>= x 1)))\n(check-sat)\n(get-proof)\n";
const UNSAT_CERT: &str = "(assume a0 (>= x 1))\n(assume a1 (not (>= x 1)))\n(step t1 (cl) :rule resolution :premises (a0 a1))";

/// Runs `body` in a child process with no cvc5 discoverable except the script the test
/// itself writes at `<dir>/cvc5` (the child's `TROUT_CVC5`).
fn isolated(name: &str, body: impl FnOnce(&Path)) {
    if std::env::var(CASE_ENV).as_deref() == Ok(name) {
        body(&PathBuf::from(std::env::var_os(DIR_ENV).unwrap()));
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "trout_tier1_evidence_{}_{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("home")).unwrap();
    fs::create_dir_all(dir.join("bin")).unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(CASE_ENV, name)
        .env(DIR_ENV, &dir)
        .env("TROUT_CVC5", dir.join("cvc5"))
        .env("HOME", dir.join("home"))
        .env("PATH", dir.join("bin"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "child `{name}` failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = fs::remove_dir_all(&dir);
}

/// Installs a fake cvc5 that saves its input VC to `<dir>/vc.smt2` and prints `stdout`.
fn install_fake_cvc5(dir: &Path, stdout: &str) {
    fs::write(dir.join("cvc5.out"), stdout).unwrap();
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'This is cvc5 version 1.3.2 [fake]'; exit 0; fi\n/bin/cat > '{}'\n/bin/cat '{}'\n",
        dir.join("vc.smt2").display(),
        dir.join("cvc5.out").display()
    );
    let bin = dir.join("cvc5");
    fs::write(&bin, script).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
}

fn remove_fake_cvc5(dir: &Path) {
    fs::remove_file(dir.join("cvc5")).unwrap();
}

fn gap_file(package: Option<&str>) -> SourceFile {
    let mut file = parse_source(GAP_SRC).unwrap();
    file.package_id = package.map(str::to_string);
    file
}

fn verify(files: &[SourceFile]) -> Vec<VerificationReport> {
    verify_workspace(files, &[], &VerifierPolicy::default())
}

fn report<'a>(reports: &'a [VerificationReport], symbol: &str) -> &'a VerificationReport {
    reports
        .iter()
        .find(|r| r.symbol == symbol)
        .unwrap_or_else(|| panic!("no report for `{symbol}`: {reports:?}"))
}

/// The `vc_key` of `gap`'s escalated VC, read from what a fake cvc5 is given.
fn gap_vc_key(dir: &Path) -> String {
    install_fake_cvc5(dir, "unknown\n");
    let _ = verify(&[gap_file(None)]);
    remove_fake_cvc5(dir);
    let vc = fs::read_to_string(dir.join("vc.smt2")).expect("gap must escalate to Tier 1");
    vc_key(&canonical_vc(&vc).unwrap(), &VerifierPolicy::default())
}

fn evidence(package: &str, key: &str, cert: &str) -> Tier1Evidence {
    Tier1Evidence {
        by_package: BTreeMap::from([(
            package.to_string(),
            BTreeMap::from([(key.to_string(), cert.to_string())]),
        )]),
    }
}

fn unsat_vc_key() -> String {
    vc_key(&canonical_vc(UNSAT_VC).unwrap(), &VerifierPolicy::default())
}

#[test]
fn local_cvc5_certificate_with_unasserted_assumption_is_unknown() {
    isolated(
        "local_cvc5_certificate_with_unasserted_assumption_is_unknown",
        |dir| {
            install_fake_cvc5(dir, &format!("unsat\n{UNRELATED_CERT}\n"));
            let reports = verify(&[gap_file(None)]);
            let gap = report(&reports, "gap");
            assert!(
                matches!(
                    gap.overall,
                    ProofStatus::Unknown {
                        reason: UnknownReason::CertificateInvalid,
                        ..
                    }
                ),
                "{gap:?}"
            );
            assert!(gap.obligations.iter().all(|o| !o.status.is_proven()));
            assert!(gap.obligations.iter().all(|o| o.evidence.is_empty()));
        },
    );
}

#[test]
fn bundled_certificate_discharges_matching_vc_without_cvc5() {
    isolated(
        "bundled_certificate_discharges_matching_vc_without_cvc5",
        |_| {
            let ev = evidence("", &unsat_vc_key(), UNSAT_CERT);
            let (status, source) = with_tier1_evidence(ev, || {
                with_tier1_scope("", "synthetic", || {
                    assert!(trout_verify::tier1::tier1_available());
                    prove_tier1(UNSAT_VC, "sha256:test", &VerifierPolicy::default())
                })
            });
            assert!(
                matches!(
                    status,
                    ProofStatus::Proven {
                        tier: ProofTier::Tier1AletheKernel,
                        ..
                    }
                ),
                "{status:?}"
            );
            assert_eq!(source, Some(ProofEvidence::Bundled));
            assert!(take_tier1_rejections().is_empty());

            // The same VC without evidence and without cvc5 is not proven.
            let (status, source) = with_tier1_scope("", "synthetic", || {
                assert!(!trout_verify::tier1::tier1_available());
                prove_tier1(UNSAT_VC, "sha256:test", &VerifierPolicy::default())
            });
            assert!(!status.is_proven(), "{status:?}");
            assert_eq!(source, None);
        },
    );
}

#[test]
fn no_scope_uses_no_bundled_evidence() {
    isolated("no_scope_uses_no_bundled_evidence", |_| {
        // Evidence for the root package `""` is not used outside every `with_tier1_scope`.
        let (status, source) =
            with_tier1_evidence(evidence("", &unsat_vc_key(), UNSAT_CERT), || {
                assert!(!trout_verify::tier1::tier1_available());
                prove_tier1(UNSAT_VC, "sha256:test", &VerifierPolicy::default())
            });
        assert!(!status.is_proven(), "{status:?}");
        assert_eq!(source, None);
        assert!(take_tier1_rejections().is_empty());
    });
}

#[test]
fn bundled_certificate_for_another_package_is_not_used() {
    isolated(
        "bundled_certificate_for_another_package_is_not_used",
        |dir| {
            // A valid certificate in package `a` does not prove the same VC for package `b`.
            let ev = evidence("a", &unsat_vc_key(), UNSAT_CERT);
            let (status, source) = with_tier1_evidence(ev, || {
                with_tier1_scope("b", "synthetic", || {
                    prove_tier1(UNSAT_VC, "sha256:test", &VerifierPolicy::default())
                })
            });
            assert!(matches!(status, ProofStatus::Unknown { .. }), "{status:?}");
            assert_eq!(source, None);

            // Through the verifier, `b`'s file never consults `a`'s evidence (no rejection is
            // recorded), while its own evidence for the same key is consulted.
            let key = gap_vc_key(dir);
            let reports = with_tier1_evidence(evidence("a", &key, UNRELATED_CERT), || {
                verify(&[gap_file(Some("b"))])
            });
            assert!(
                matches!(report(&reports, "gap").overall, ProofStatus::Unknown { .. }),
                "{reports:?}"
            );
            assert!(take_tier1_rejections().is_empty());
            let _ = with_tier1_evidence(evidence("b", &key, UNRELATED_CERT), || {
                verify(&[gap_file(Some("b"))])
            });
            let rejections = take_tier1_rejections();
            assert_eq!(rejections.len(), 1, "{rejections:?}");
            assert_eq!(rejections[0].0, "b");
            assert_eq!(rejections[0].1, key);
        },
    );
}

#[test]
fn bad_bundled_certificate_falls_back_and_is_reported() {
    isolated(
        "bad_bundled_certificate_falls_back_and_is_reported",
        |dir| {
            let key = gap_vc_key(dir);
            let reports = with_tier1_evidence(evidence("", &key, UNRELATED_CERT), || {
                verify(&[gap_file(None)])
            });
            let gap = report(&reports, "gap");
            assert!(
                matches!(gap.overall, ProofStatus::Unknown { .. }),
                "{gap:?}"
            );
            assert!(gap.obligations.iter().all(|o| o.evidence.is_empty()));
            let rejections = take_tier1_rejections();
            assert_eq!(rejections.len(), 1, "{rejections:?}");
            assert_eq!(rejections[0].0, "");
            assert_eq!(rejections[0].1, key);
            assert!(
                rejections[0].2.contains("does not assert"),
                "{rejections:?}"
            );
        },
    );
}

#[test]
fn fetch_context_is_not_proven_by_name() {
    isolated("fetch_context_is_not_proven_by_name", |dir| {
        let vc = emit_smtlib2_vc(&SmtVcKind::FetchContextOutcome {
            symbol: "agent.planner::fetch_context".into(),
        });
        let asserts = canonical_vc(&vc).unwrap().asserts;
        let [a0, a1, a2] = [0, 1, 2].map(|i| asserts[i].canonical());
        let SmtAnd(c0, c1) = split_and(&asserts[2]);
        let cert = format!(
            "(assume a0 {a0})\n(assume a1 {a1})\n(assume a2 {a2})\n\
             (step t1 (cl (and {c0} {c1}) (not {c0}) (not {c1})) :rule and_neg)\n\
             (step t2 (cl) :rule resolution :premises (t1 a0 a1 a2))"
        );
        // The fake's certificate is a valid proof of the template's VC.
        check_obligation_certificate(&cert, &canonical_vc(&vc).unwrap()).unwrap();
        install_fake_cvc5(dir, &format!("unsat\n{cert}\n"));

        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/fetch_context");
        let files: Vec<SourceFile> = ["planner.spec.tr", "planner.tr"]
            .iter()
            .map(|f| parse_source(&fs::read_to_string(root.join(f)).unwrap()).unwrap())
            .collect();
        let reports = verify(&files);
        let fetch = report(&reports, "agent.planner::fetch_context");
        for ob in &fetch.obligations {
            assert!(
                !matches!(
                    ob.status,
                    ProofStatus::Proven {
                        tier: ProofTier::Tier1AletheKernel,
                        ..
                    }
                ),
                "{fetch:?}"
            );
            assert!(
                !ob.evidence.contains(&ProofEvidence::LocalTier1)
                    && !ob.evidence.contains(&ProofEvidence::Bundled),
                "{fetch:?}"
            );
        }
        assert!(!fetch.overall.is_proven(), "{fetch:?}");
    });
}

/// The two conjuncts of `(not (and c0 c1))`, canonically printed.
struct SmtAnd(String, String);

fn split_and(negated: &trout_kernel::SExpr) -> SmtAnd {
    let not = negated.as_list().unwrap();
    let and = not[1].as_list().unwrap();
    SmtAnd(and[1].canonical(), and[2].canonical())
}
