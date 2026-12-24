//! Tier 1 SMT-LIB2 Verification Condition Emitter & `cvc5` Alethe Subprocess Bridge.
//!
//! Translates verification conditions into deterministic SMT-LIB2 scripts, invokes
//! `cvc5 --produce-proofs --proof-format-mode=alethe --rlimit=<N>` when present,
//! and routes EVERY solver certificate directly through `trout-kernel::check_alethe_proof`
//! (never trusting raw solver `unsat` verdicts or `hole` steps).

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use trout_check::{POOL_SLICE_OVERHEAD, TARGET_ARITH_PROFILE, VerifierPolicy};
use trout_kernel::{
    ProofCacheKeyInput, ProofStatus, ProofTier, UnknownReason, check_alethe_proof,
    compute_proof_cache_key,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmtVcKind {
    LinearOverflow {
        symbol: String,
        max_len: i128,
        elem_min: i128,
        elem_max: i128,
    },
    PoolCapacity {
        symbol: String,
        elem_size: u64,
        elem_align: u64,
    },
    InventoryBounds {
        symbol: String,
    },
    /// Only the magnitude of the exact sum. This lemma alone cannot establish
    /// IEEE-754 rounding, the loop semantics or the result postcondition.
    MovingAvgBounded {
        symbol: String,
        max_window: u64,
        max_abs_f64: String,
    },
    FetchContextOutcome {
        symbol: String,
    },
}

fn smt_int(v: i128) -> String {
    if v < 0 {
        format!("(- {})", v.unsigned_abs())
    } else {
        v.to_string()
    }
}

// SMT-LIB has decimal literals but no scientific notation. Preserve the
// significand exactly, including digits beyond host floating-point precision.
fn smt_decimal(value: &str) -> String {
    if let Some((mantissa, exponent)) = value.split_once(['e', 'E'])
        && let Ok(exp) = exponent.parse::<i16>()
        && exp.unsigned_abs() <= 1024
    {
        let op = if exp < 0 { "/" } else { "*" };
        return format!(
            "({op} {mantissa} 1{}.0)",
            "0".repeat(exp.unsigned_abs() as usize)
        );
    }
    value.to_owned()
}

/// Generates a deterministic, self-contained SMT-LIB2 verification condition script.
///
/// Linear arithmetic VCs (`QF_LIA`) are emitted in `cvc5`'s canonical positive-leading-coefficient
/// `(>= <linear-vars> <const>)` / `(not (>= ...))` / `(= <linear-vars> <const>)` normal form
/// (variables ordered by declaration order) so `cvc5 1.3.2`'s Alethe proof generator emits
/// strictly hole-free certificates (zero `ARITH_POLY_NORM_REL` preprocessing holes).
pub fn emit_smtlib2_vc(vc: &SmtVcKind) -> String {
    match vc {
        SmtVcKind::LinearOverflow {
            symbol,
            max_len,
            elem_min,
            elem_max,
        } => {
            // Emitted in QF_LRA (Real relaxation, strictly stronger than QF_LIA since Z ⊂ R)
            // with monic (+1) leading coefficients in declaration order so cvc5 emits strictly
            // hole-free pure Farkas Alethe proofs.
            let max_len_plus_1 = smt_int(max_len + 1);
            let elem_max_plus_1 = smt_int(elem_max + 1);
            let min_i64 = smt_int(i64::MIN as i128);
            let max_bound_gt = (i64::MAX as i128) + 1;
            let acc_lower = if *elem_min < 0 {
                format!("(>= (+ n (* (/ 1 {}) acc)) 0)", -elem_min)
            } else {
                format!("(>= (+ acc (* {} n)) 0)", smt_int(-elem_min))
            };
            let acc_upper = if *elem_max > 0 {
                format!("(>= (+ n (* (/ (- 1) {}) acc)) 0)", elem_max)
            } else {
                format!("(>= (+ (* {} n) (* (- 1) acc)) 0)", smt_int(*elem_max))
            };
            format!(
                "; Trout Tier 1 VC: LinearOverflow ({symbol})\n\
                 (set-logic QF_LRA)\n\
                 (declare-const n Real)\n\
                 (declare-const acc Real)\n\
                 (declare-const x Real)\n\
                 (assert (>= n 0))\n\
                 (assert (not (>= n {max_len_plus_1})))\n\
                 (assert (>= x {}))\n\
                 (assert (not (>= x {elem_max_plus_1})))\n\
                 (assert {acc_lower})\n\
                 (assert {acc_upper})\n\
                 ; Negated safety obligation: acc + x overflows signed 64-bit integer\n\
                 (assert (or (not (>= (+ acc x) {min_i64})) (>= (+ acc x) {max_bound_gt})))\n\
                 (check-sat)\n\
                 (get-proof)\n",
                smt_int(*elem_min),
            )
        }
        SmtVcKind::PoolCapacity {
            symbol,
            elem_size,
            elem_align,
        } => {
            let overhead = elem_align.saturating_sub(1) + POOL_SLICE_OVERHEAD;
            format!(
                "; Trout Tier 1 VC: PoolCapacity ({symbol})\n\
                 (set-logic QF_LIA)\n\
                 (declare-const p_rem Int)\n\
                 (declare-const n Int)\n\
                 (assert (>= p_rem 0))\n\
                 (assert (>= n 0))\n\
                 (assert (>= (+ p_rem (* (- {elem_size}) n)) {overhead}))\n\
                 ; Negated allocation safety: p_rem < layout_bytes(n)\n\
                 (assert (not (>= (+ p_rem (* (- {elem_size}) n)) {overhead})))\n\
                 (check-sat)\n\
                 (get-proof)\n"
            )
        }
        SmtVcKind::InventoryBounds { symbol } => {
            // Emitted in QF_LRA (Real relaxation, strictly stronger than QF_LIA since Z ⊂ R)
            // with positive leading coefficients (after < avail < qty) so cvc5 produces a
            // strictly hole-free Farkas Alethe certificate verified by trout-kernel.
            format!(
                "; Trout Tier 1 VC: InventoryBounds ({symbol})\n\
                 (set-logic QF_LRA)\n\
                 (declare-const after Real)\n\
                 (declare-const avail Real)\n\
                 (declare-const qty Real)\n\
                 (assert (not (>= after 0)))\n\
                 (assert (>= avail 0))\n\
                 (assert (>= qty 1))\n\
                 (assert (>= (+ avail (* (- 1) qty)) 0))\n\
                 (assert (>= (+ after (* (- 1) avail) qty) 0))\n\
                 (check-sat)\n\
                 (get-proof)\n"
            )
        }
        SmtVcKind::MovingAvgBounded {
            symbol,
            max_window,
            max_abs_f64,
        } => {
            let max_abs_f64 = smt_decimal(max_abs_f64);
            let threshold = smt_decimal("1.0e300");
            format!(
                "; Trout Tier 1 VC: MovingAvgBounded ({symbol})\n\
                 (set-logic QF_NRA)\n\
                 (declare-const w Real)\n\
                 (declare-const max_elem Real)\n\
                 (declare-const win_sum Real)\n\
                 (assert (and (>= w 1.0) (<= w {max_window}.0)))\n\
                 (assert (= max_elem {max_abs_f64}))\n\
                 (assert (and (>= win_sum (* (- max_elem) w)) (<= win_sum (* max_elem w))))\n\
                 ; Negated finite-sum bound: |win_sum| exceeds binary64 finite threshold 1e300\n\
                 (assert (or (> win_sum {threshold}) (< win_sum (- {threshold}))))\n\
                 (check-sat)\n\
                 (get-proof)\n"
            )
        }
        SmtVcKind::FetchContextOutcome { symbol } => {
            format!(
                "; Trout Tier 1 VC: FetchContextOutcome ({symbol})\n\
                 (set-logic QF_UF)\n\
                 (declare-sort UserId 0)\n\
                 (declare-sort Str 0)\n\
                 (declare-fun model_prof (UserId) Str)\n\
                 (declare-fun model_mem (UserId) Str)\n\
                 (declare-const uid UserId)\n\
                 (declare-const prof Str)\n\
                 (declare-const mem Str)\n\
                 (assert (= prof (model_prof uid)))\n\
                 (assert (= mem (model_mem uid)))\n\
                 (assert (not (and (= prof (model_prof uid)) (= mem (model_mem uid)))))\n\
                 (check-sat)\n\
                 (get-proof)\n"
            )
        }
    }
}

fn executable_works(bin: &std::path::Path) -> bool {
    Command::new(bin)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Discovers a usable `cvc5` binary in priority order:
/// 1. `TROUT_CVC5` environment variable
/// 2. `~/.trout/bin/cvc5` (installed by `trout setup cvc5`)
/// 3. `cvc5` on `PATH`
/// 4. `/opt/homebrew/bin/cvc5` and `/usr/local/bin/cvc5`
pub fn discover_cvc5() -> Option<PathBuf> {
    if let Some(env_path) = std::env::var_os("TROUT_CVC5").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_path);
        if executable_works(&p) {
            return Some(p);
        }
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let p = PathBuf::from(home).join(".trout/bin/cvc5");
        if p.is_file() && executable_works(&p) {
            return Some(p);
        }
    }
    let bare = PathBuf::from("cvc5");
    if executable_works(&bare) {
        return Some(bare);
    }
    for candidate in ["/opt/homebrew/bin/cvc5", "/usr/local/bin/cvc5"] {
        let p = PathBuf::from(candidate);
        if p.is_file() && executable_works(&p) {
            return Some(p);
        }
    }
    None
}

/// Checks whether a `cvc5` binary is available via `TROUT_CVC5`, `~/.trout/bin`, `PATH`, or Homebrew.
pub fn cvc5_available() -> bool {
    discover_cvc5().is_some()
}

/// Runs `cvc5` with strict deterministic `rlimit` (never wall-clock timeout) and verifies
/// the resulting Alethe proof certificate through `trout-kernel::check_alethe_proof`.
pub fn solve_with_cvc5_alethe(
    smt_src: &str,
    spec_hash: &str,
    policy: &VerifierPolicy,
) -> ProofStatus {
    if policy.rlimit == 0 {
        return ProofStatus::Unknown {
            reason: UnknownReason::RlimitExceeded,
            detail: "rlimit 0 exhausted before invoking cvc5".to_string(),
        };
    }

    let cvc5_bin = discover_cvc5().unwrap_or_else(|| PathBuf::from("cvc5"));
    let mut child = match Command::new(&cvc5_bin)
        .args([
            "--lang",
            "smt2",
            "--produce-proofs",
            "--proof-format-mode=alethe",
            "--proof-alethe-res-pivots",
            "--proof-granularity=dsl-rewrite",
            "--simplification=none",
            "--rlimit",
            &policy.rlimit.to_string(),
            "--seed=0",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => {
            return ProofStatus::Unknown {
                reason: UnknownReason::UnsupportedTheory,
                detail: "Tier 1 SMT solver `cvc5` not found on PATH".to_string(),
            };
        }
    };

    if let Some(mut stdin) = child.stdin.take()
        && stdin.write_all(smt_src.as_bytes()).is_err()
    {
        return ProofStatus::Unknown {
            reason: UnknownReason::CertificateInvalid,
            detail: "failed writing SMT-LIB2 payload to cvc5 stdin".to_string(),
        };
    }

    let output = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => {
            return ProofStatus::Unknown {
                reason: UnknownReason::CertificateInvalid,
                detail: format!("failed waiting on cvc5: {e}"),
            };
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines();
    let verdict = lines.next().unwrap_or("").trim();

    match verdict {
        "unsat" => {
            let proof_text: String = lines.collect::<Vec<_>>().join("\n");
            verify_solver_alethe_certificate(&proof_text, smt_src, spec_hash, policy)
        }
        "unknown" => ProofStatus::Unknown {
            reason: UnknownReason::RlimitExceeded,
            detail: format!("cvc5 returned `unknown` under rlimit {}", policy.rlimit),
        },
        "sat" => ProofStatus::Unknown {
            reason: UnknownReason::CounterexampleSpurious,
            detail: "cvc5 returned `sat` without independently validated concrete witness"
                .to_string(),
        },
        other => ProofStatus::Unknown {
            reason: UnknownReason::CertificateInvalid,
            detail: format!("unexpected cvc5 output header `{other}`"),
        },
    }
}

/// Validates any Tier 1 Alethe proof certificate through `trout-kernel` (strictly hole-free!).
pub fn verify_solver_alethe_certificate(
    alethe_cert: &str,
    vc_smt: &str,
    spec_hash: &str,
    policy: &VerifierPolicy,
) -> ProofStatus {
    let cache_key = compute_proof_cache_key(&ProofCacheKeyInput {
        regenerated_vc_sexpr: vc_smt,
        target_arith_profile: TARGET_ARITH_PROFILE,
        transitive_def_hashes: &[spec_hash.to_string()],
        verifier_policy: &policy.canonical_str(),
    });
    match check_alethe_proof(alethe_cert) {
        Ok(checked) => {
            crate::bundle::record_verified_cert(&checked.cert_hash, alethe_cert);
            ProofStatus::Proven {
                cert_hash: checked.cert_hash,
                tier: ProofTier::Tier1AletheKernel,
                cache_key,
            }
        }
        Err(err) => ProofStatus::Unknown {
            reason: err.reason,
            detail: err.message,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_sum_lemma_uses_smt_real_literals() {
        let vc = emit_smtlib2_vc(&SmtVcKind::MovingAvgBounded {
            symbol: "math.stats::moving_avg".into(),
            max_window: 1024,
            max_abs_f64: "1.0e100".into(),
        });
        assert!(vc.contains(&format!("(* 1.0 1{}.0)", "0".repeat(100))));
        assert!(!vc.contains("1.0e"));
        assert_eq!(smt_decimal("1.23e-2"), "(/ 1.23 100.0)");
    }

    #[test]
    fn discover_cvc5_is_consistent_with_cvc5_available() {
        assert_eq!(discover_cvc5().is_some(), cvc5_available());
    }

    #[test]
    fn live_cvc5_alethe_bridge_smoke_when_installed() {
        if !cvc5_available() {
            // Skipped gracefully on hosts without `cvc5`; exercised live in GitHub Actions CI.
            return;
        }
        let vcs = [
            (
                "PoolCapacity",
                emit_smtlib2_vc(&SmtVcKind::PoolCapacity {
                    symbol: "math.prefix::prefix_sums".into(),
                    elem_size: 8,
                    elem_align: 8,
                }),
            ),
            (
                "InventoryBounds",
                emit_smtlib2_vc(&SmtVcKind::InventoryBounds {
                    symbol: "inventory::reserve".into(),
                }),
            ),
            (
                "LinearOverflow",
                emit_smtlib2_vc(&SmtVcKind::LinearOverflow {
                    symbol: "math.prefix::prefix_sums".into(),
                    max_len: 1_000_000,
                    elem_min: -1_000_000,
                    elem_max: 1_000_000,
                }),
            ),
            (
                "FetchContextOutcome",
                emit_smtlib2_vc(&SmtVcKind::FetchContextOutcome {
                    symbol: "agent.planner::fetch_context".into(),
                }),
            ),
        ];

        for (label, vc) in vcs {
            let status = solve_with_cvc5_alethe(&vc, "sha256:ci-live", &VerifierPolicy::default());
            assert!(
                !matches!(status, ProofStatus::Refuted { .. }),
                "valid VC `{label}` must never be refuted by cvc5 bridge: {status:?}"
            );
            eprintln!("live cvc5 [{label}] -> {status:?}");
            if !matches!(
                status,
                ProofStatus::Proven {
                    tier: ProofTier::Tier1AletheKernel,
                    ..
                }
            ) {
                // Emit raw cvc5 Alethe proof on failure/unknown for transparent CI diagnosis.
                if let Ok(mut child) = Command::new("cvc5")
                    .args([
                        "--lang",
                        "smt2",
                        "--produce-proofs",
                        "--proof-format-mode=alethe",
                        "--proof-alethe-res-pivots",
                        "--proof-granularity=dsl-rewrite",
                        "--simplification=none",
                        "--rlimit",
                        "500000",
                        "--seed=0",
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(vc.as_bytes());
                    }
                    if let Ok(out) = child.wait_with_output() {
                        eprintln!(
                            "--- raw cvc5 proof [{label}] ---\n{}",
                            String::from_utf8_lossy(&out.stdout)
                        );
                    }
                }
            }
            if matches!(
                label,
                "FetchContextOutcome" | "PoolCapacity" | "InventoryBounds" | "LinearOverflow"
            ) {
                assert!(
                    matches!(
                        status,
                        ProofStatus::Proven {
                            tier: ProofTier::Tier1AletheKernel,
                            ..
                        }
                    ),
                    "live cvc5 `{label}` proof MUST verify hole-free through trout-kernel: {status:?}"
                );
            }
        }
    }
}
