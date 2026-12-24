//! Live check that real cvc5 1.3.2 Alethe certificates pass the Tier 1 assumption check:
//! every top-level `assume` cvc5 emits must structurally equal a formula the regenerated VC
//! asserts (anchor-local assumptions are scoped and discharged inside the kernel).
//! Skipped when no cvc5 binary is discoverable.

use std::fs;
use std::path::{Path, PathBuf};
use trout_check::VerifierPolicy;
use trout_kernel::ProofStatus;
use trout_syntax::ast::TopItemKind;
use trout_syntax::parse_source;
use trout_verify::bundle::capture_certs;
use trout_verify::smt::{SmtVcKind, discover_cvc5, emit_smtlib2_vc, solve_with_cvc5_alethe};
use trout_verify::tier1::{canonical_vc, check_obligation_certificate};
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
    let Ok(file) = parse_source(src) else {
        return Vec::new();
    };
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

/// Runs the production cvc5 invocation and returns the kernel-checked certificate text.
fn cvc5_certificate(vc: &str) -> Option<String> {
    let (status, certs) = capture_certs(|| {
        solve_with_cvc5_alethe(vc, "sha256:tier1-live", &VerifierPolicy::default())
    });
    match status {
        ProofStatus::Proven { cert_hash, .. } => certs.get(&cert_hash).cloned(),
        _ => None,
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
    assert!(!required.is_empty());

    for (label, vc_src) in &required {
        let cert = cvc5_certificate(vc_src)
            .unwrap_or_else(|| panic!("cvc5 must prove benchmark VC {label}"));
        let vc = canonical_vc(vc_src).unwrap_or_else(|e| panic!("{label}: {e}"));
        check_obligation_certificate(&cert, &vc)
            .unwrap_or_else(|e| panic!("{label}: real certificate rejected: {e:?}\n{cert}"));
    }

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
            check_obligation_certificate(&cert, &vc)
                .unwrap_or_else(|e| panic!("{label}: real certificate rejected: {e:?}\n{cert}"));
            checked += 1;
        }
    }
    eprintln!(
        "tier1 live: {} benchmark VCs and {checked} example VCs passed",
        required.len()
    );
}
