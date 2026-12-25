//! Live check that real cvc5 1.3.2 Alethe certificates pass the Tier 1 assumption check:
//! every top-level `assume` cvc5 emits must structurally equal a formula the regenerated VC
//! asserts (anchor-local assumptions are scoped and discharged inside the kernel), and each
//! benchmark certificate round-trips through a proof bundle export and import.
//! Skipped when no cvc5 binary is discoverable.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use trout_check::VerifierPolicy;
use trout_syntax::ast::TopItemKind;
use trout_syntax::parse_source;
use trout_verify::ProofEvidence;
use trout_verify::bundle::{export_bundle_from_certs, read_package_evidence};
use trout_verify::smt::{SmtVcKind, discover_cvc5, emit_smtlib2_vc, run_cvc5_alethe};
use trout_verify::tier1::{
    Tier1Evidence, canonical_vc, check_obligation_certificate, prove_tier1, vc_key,
    with_tier1_evidence, with_tier1_scope,
};
use trout_verify::vc_gen::extract_monic_smtlib2_vcs;

/// Monic benchmark functions from the existing live AST-to-SMT test, all of which cvc5 proves.
const BENCHMARK_SRC: &str = r#"
pub fn clamp(x: i64, lo: i64, hi: i64) -> i64
  req lo <= hi
  ens ret >= lo && ret <= hi
{
    if x < lo {
        lo
    } else if x > hi {
        hi
    } else {
        x
    }
}

pub fn reserve_units(avail: i64, qty: i64) -> i64
  req avail >= 0 && qty >= 1 && qty <= avail
  ens ret >= 0 && ret < avail
{
    let rem = avail - qty
    rem
}

pub fn deposit(mut bal: i64, amt: i64) -> i64
  req bal >= 0 && amt >= 1
  ens ret == old(bal) + amt
  ens ret > old(bal)
{
    bal += amt
    bal
}

pub fn transitive_bound(a: i64, b: i64, c: i64) -> i64
  req a >= b && b >= c
  ens ret >= c
{
    a
}
"#;

fn monic_vcs(label: &str, src: &str) -> Vec<(String, String)> {
    let file = parse_source(src).unwrap_or_else(|e| panic!("{label} must parse: {e:?}"));
    let mut out = Vec::new();
    for item in &file.items {
        if let TopItemKind::Fn(decl) = &item.kind
            && let Some(vcs) = extract_monic_smtlib2_vcs(&decl.sig, decl)
        {
            for (i, vc) in vcs.into_iter().enumerate() {
                out.push((format!("{label}::{} #{i}", decl.sig.name), vc));
            }
        }
    }
    out
}

fn collect_tr_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|e| e.expect("dir entry").path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect_tr_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "tr") {
            out.push(p);
        }
    }
}

/// Runs the production cvc5 invocation and returns its certificate text when cvc5 says
/// `unsat`; `None` when it does not prove the VC.
fn cvc5_certificate(vc: &str) -> Option<String> {
    let cvc5 = discover_cvc5().expect("cvc5 is installed");
    run_cvc5_alethe(&cvc5, vc, &VerifierPolicy::default()).ok()
}

/// Exports `certs` (label → VC source and certificate) as a proof bundle of package `live`,
/// imports it, and requires each VC to be proven by its bundled certificate.
fn assert_bundle_round_trip(certs: &[(String, String, String)]) {
    let policy = VerifierPolicy::default();
    let pkg = Path::new(env!("CARGO_TARGET_TMPDIR")).join("tier1_live_bundle");
    if pkg.exists() {
        fs::remove_dir_all(&pkg).expect("clear the previous bundle");
    }
    let mut by_key = BTreeMap::new();
    for (label, vc_src, cert) in certs {
        let key = vc_key(&canonical_vc(vc_src).unwrap(), &policy);
        by_key.insert(key, (label.clone(), cert.clone()));
    }
    let written = export_bundle_from_certs(&pkg.join("proofs"), "live", &by_key)
        .unwrap_or_else(|e| panic!("export: {e}"));
    assert_eq!(written.len(), by_key.len());

    let (imported, diags) = read_package_evidence(&pkg);
    assert!(diags.is_empty(), "{diags:?}");
    assert_eq!(imported.len(), by_key.len());
    let evidence = Tier1Evidence {
        by_package: BTreeMap::from([("live".to_string(), imported)]),
    };
    for (label, vc_src, _) in certs {
        let (status, source) = with_tier1_evidence(evidence.clone(), || {
            with_tier1_scope("live", label, || prove_tier1(vc_src, "spec", &policy))
        });
        assert!(status.is_proven(), "tier1 proof was not proven");
        assert_eq!(source, Some(ProofEvidence::Bundled), "{label}");
    }
}

#[test]
fn live_cvc5_certificate_passes_assumption_check_when_installed() {
    if discover_cvc5().is_none() {
        eprintln!("SKIPPED: cvc5 is not installed");
        return;
    }

    let mut required = monic_vcs("benchmark", BENCHMARK_SRC);
    for (label, kind) in [
        (
            "PoolCapacity",
            SmtVcKind::PoolCapacity {
                symbol: "math.prefix::prefix_sums".into(),
                elem_size: 8,
                elem_align: 8,
            },
        ),
        (
            "InventoryBounds",
            SmtVcKind::InventoryBounds {
                symbol: "inventory::reserve".into(),
            },
        ),
        (
            "LinearOverflow",
            SmtVcKind::LinearOverflow {
                symbol: "math.prefix::prefix_sums".into(),
                max_len: 1_000_000,
                elem_min: -1_000_000,
                elem_max: 1_000_000,
            },
        ),
        (
            "FetchContextOutcome",
            SmtVcKind::FetchContextOutcome {
                symbol: "agent.planner::fetch_context".into(),
            },
        ),
    ] {
        required.push((label.to_string(), emit_smtlib2_vc(&kind)));
    }
    assert_eq!(required.len(), 12, "{required:?}");

    let mut proven = Vec::new();
    for (label, vc_src) in &required {
        let cert = cvc5_certificate(vc_src)
            .unwrap_or_else(|| panic!("cvc5 must prove benchmark VC {label}"));
        let vc = canonical_vc(vc_src).unwrap_or_else(|e| panic!("{label}: {e}"));
        check_obligation_certificate(&cert, &vc).unwrap_or_else(|e| {
            panic!(
                "{label}: real certificate rejected: {e:?} (certificate redacted, {} bytes)",
                cert.len()
            )
        });
        proven.push((label.clone(), vc_src.clone(), cert));
    }
    assert_bundle_round_trip(&proven);

    // Every monic VC from `examples/` that cvc5 proves (these are the escalation shapes).
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let mut files = Vec::new();
    collect_tr_files(&examples, &mut files);
    let mut checked = 0usize;
    for path in files {
        let src = fs::read_to_string(&path).expect("read example");
        for (label, vc_src) in monic_vcs(&path.display().to_string(), &src) {
            let Some(cert) = cvc5_certificate(&vc_src) else {
                continue;
            };
            let vc = canonical_vc(&vc_src).unwrap_or_else(|e| panic!("{label}: {e}"));
            check_obligation_certificate(&cert, &vc).unwrap_or_else(|e| {
                panic!(
                    "{label}: real certificate rejected: {e:?} (certificate redacted, {} bytes)",
                    cert.len()
                )
            });
            checked += 1;
        }
    }
    assert!(checked > 0, "no example VC was proven by cvc5");
    eprintln!(
        "tier1 live: {} benchmark VCs (exported and re-imported) and {checked} example VCs passed",
        required.len()
    );
}
