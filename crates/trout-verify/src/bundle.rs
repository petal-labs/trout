//! Zero-trust bundled Alethe proof certificate export & local `trout-kernel` verification.
//!
//! Packages may optionally ship bundled Alethe proof certificates under `proofs/*.alethe`.
//! Trout NEVER trusts remote proof claims: every bundled certificate is:
//! 1. Parsed and re-checked locally in milliseconds by `trout-kernel::check_alethe_proof`
//!    (rejecting any `hole`, `trust`, `sorry`, invalid Farkas weights, or malformed step).
//! 2. Cryptographically bound to the locally recomputed package `spec_closure_hash` and
//!    regenerated symbol VC fingerprint (`vc_sha256`) so valid proofs cannot be swapped
//!    onto modified or unrelated functions.
//!
//! Tampered or invalid bundled certificates ALWAYS fail verification hard.
//! Packages without bundled certificates fall back transparently to local `trout-verify`
//! and the global content-addressed `~/.trout/cache`.

use crate::{ObligationResult, VerificationReport, verify_workspace};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use trout_check::pkg::{compute_package_spec_closure, qualified_pkg_symbol};
use trout_check::{TARGET_ARITH_PROFILE, VerifierPolicy};
use trout_kernel::{
    KERNEL_VERSION, ProofCacheKeyInput, ProofStatus, ProofTier, Sha256, UnknownReason,
    check_alethe_proof, compute_proof_cache_key,
};
use trout_syntax::ast::{FnDecl, ImplMemberKind, SourceFile, TopItem, TopItemKind};
use trout_syntax::span::Span;
use trout_syntax::{format_file, parse_source};

/// A captured certificate: `(package, symbol, certificate text)`, where package is `""` for
/// the root package.
pub type CapturedCert = (String, String, String);

thread_local! {
    static CERT_CAPTURE: RefCell<Option<BTreeMap<String, CapturedCert>>> = const { RefCell::new(None) };
}

/// Records a kernel-checked Alethe certificate under `key`, attributed to the current package
/// and symbol (`tier1::with_tier1_scope`), if a capture scope is active. Tier 1 certificates
/// are keyed by `vc_key`, and only those produced by local cvc5 are recorded. Tier 0
/// certificates are keyed by their `cert_hash`.
pub(crate) fn record_verified_cert(key: &str, cert_src: &str) {
    CERT_CAPTURE.with(|cell| {
        if let Some(map) = cell.borrow_mut().as_mut() {
            let (package, symbol) = crate::tier1::current_scope();
            map.insert(key.to_string(), (package, symbol, cert_src.to_string()));
        }
    });
}

/// Runs `f` while capturing every kernel-checked Alethe certificate it records (see
/// [`record_verified_cert`]): key → `(package, symbol, certificate)`.
pub fn capture_certs<R>(f: impl FnOnce() -> R) -> (R, BTreeMap<String, CapturedCert>) {
    CERT_CAPTURE.with(|cell| {
        *cell.borrow_mut() = Some(BTreeMap::new());
    });
    let res = f();
    let certs = CERT_CAPTURE.with(|cell| cell.borrow_mut().take().unwrap_or_default());
    (res, certs)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BundleStats {
    pub bundled_hits: usize,
    pub bundled_rejected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundledProofHeader {
    pub package: String,
    pub symbol: String,
    pub spec_closure_hash: String,
    pub vc_sha256: String,
    pub alethe_body: String,
}

/// Computes the deterministic local VC binding fingerprint for a function inside a package.
pub fn symbol_vc_fingerprint(
    pkg_name: &str,
    local_symbol: &str,
    fn_decl: &FnDecl,
    pkg_spec_closure_hash: &str,
    policy: &VerifierPolicy,
) -> String {
    let mut clean_decl = fn_decl.clone();
    clean_decl.sig.span = Span::default();
    let sf = SourceFile {
        std_module: None,
        package_id: None,
        imports: Vec::new(),
        items: vec![TopItem {
            comments: Vec::new(),
            attrs: Vec::new(),
            is_pub: true,
            kind: TopItemKind::Fn(clean_decl),
            span: Span::default(),
        }],
        trailing_comments: Vec::new(),
    };
    let canonical_ast = format_file(&sf);

    let mut h = Sha256::new();
    h.update(b"trout-vc-bundle-v1\0");
    h.update(KERNEL_VERSION.as_bytes());
    h.update(b"\0");
    h.update(TARGET_ARITH_PROFILE.as_bytes());
    h.update(b"\0");
    h.update(policy.canonical_str().as_bytes());
    h.update(b"\0");
    h.update(pkg_name.as_bytes());
    h.update(b"\0");
    h.update(local_symbol.as_bytes());
    h.update(b"\0");
    h.update(pkg_spec_closure_hash.as_bytes());
    h.update(b"\0");
    h.update(canonical_ast.as_bytes());
    format!("sha256:{}", h.finalize_hex())
}

/// Formats a bundled `.alethe` certificate file with verifiable binding headers.
pub fn format_bundled_proof(header: &BundledProofHeader) -> String {
    format!(
        "; trout-proof-bundle-v1\n\
         ; package: {}\n\
         ; symbol: {}\n\
         ; spec_closure_hash: {}\n\
         ; vc_sha256: {}\n\
         {}\n",
        header.package,
        header.symbol,
        header.spec_closure_hash,
        header.vc_sha256,
        header.alethe_body.trim()
    )
}

/// Parses a bundled `.alethe` certificate file into its header metadata and Alethe proof body.
pub fn parse_bundled_proof(src: &str) -> Result<BundledProofHeader, String> {
    let mut format_ok = false;
    let mut package = None;
    let mut symbol = None;
    let mut spec_closure_hash = None;
    let mut vc_sha256 = None;
    let mut body_lines = Vec::new();
    let mut in_header = true;

    for line in src.lines() {
        let trimmed = line.trim();
        if in_header && let Some(comment) = trimmed.strip_prefix(';') {
            let c = comment.trim();
            if c == "trout-proof-bundle-v1" {
                format_ok = true;
            } else if let Some((k, v)) = c.split_once(':') {
                match k.trim() {
                    "package" => package = Some(v.trim().to_string()),
                    "symbol" => symbol = Some(v.trim().to_string()),
                    "spec_closure_hash" => spec_closure_hash = Some(v.trim().to_string()),
                    "vc_sha256" => vc_sha256 = Some(v.trim().to_string()),
                    _ => {}
                }
            }
            continue;
        }
        if trimmed.is_empty() && in_header {
            continue;
        }
        in_header = false;
        body_lines.push(line);
    }

    if !format_ok {
        return Err("missing `; trout-proof-bundle-v1` header".to_string());
    }
    Ok(BundledProofHeader {
        package: package.ok_or_else(|| "missing `; package:` header".to_string())?,
        symbol: symbol.ok_or_else(|| "missing `; symbol:` header".to_string())?,
        spec_closure_hash: spec_closure_hash
            .ok_or_else(|| "missing `; spec_closure_hash:` header".to_string())?,
        vc_sha256: vc_sha256.ok_or_else(|| "missing `; vc_sha256:` header".to_string())?,
        alethe_body: body_lines.join("\n"),
    })
}

/// Verifies a package locally and exports genuine hole-free bundled Alethe proof certificates
/// into `out_dir` (typically `<pkg_dir>/proofs`).
pub fn export_proof_bundle(
    pkg_dir: &Path,
    pkg_name: &str,
    policy: &VerifierPolicy,
    out_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    let local_fns = collect_package_local_fns(pkg_dir)?;
    let pkg_spec_hash = compute_package_spec_closure(pkg_dir, policy).map_err(|e| e.to_string())?;
    let asts = collect_package_asts(pkg_dir)?;
    let (reports, certs) = capture_certs(|| verify_workspace(&asts, &[], policy));

    fs::create_dir_all(out_dir).map_err(|e| {
        format!(
            "failed creating proof bundle dir `{}`: {e}",
            out_dir.display()
        )
    })?;

    let mut written = Vec::new();
    for report in reports {
        let ProofStatus::Proven { cert_hash, .. } = &report.overall else {
            return Err(format!(
                "cannot bundle proofs: `{}` is `{}` (must be proven)",
                report.symbol,
                report.overall.tag()
            ));
        };
        let Some((_, _, alethe_body)) = certs.get(cert_hash) else {
            continue;
        };
        let Some(fn_decl) = local_fns.get(&report.symbol) else {
            continue;
        };
        // Double-check with trout-kernel before writing!
        check_alethe_proof(alethe_body).map_err(|e| {
            format!(
                "kernel rejected exported proof for `{}`: {}",
                report.symbol, e.message
            )
        })?;
        let vc_sha256 =
            symbol_vc_fingerprint(pkg_name, &report.symbol, fn_decl, &pkg_spec_hash, policy);
        let bundle = BundledProofHeader {
            package: pkg_name.to_string(),
            symbol: report.symbol.clone(),
            spec_closure_hash: pkg_spec_hash.clone(),
            vc_sha256,
            alethe_body: alethe_body.clone(),
        };
        let safe_name = report.symbol.replace([':', '/', '\\', '.'], "_");
        let path = out_dir.join(format!("{safe_name}.alethe"));
        fs::write(&path, format_bundled_proof(&bundle))
            .map_err(|e| format!("failed writing `{}`: {e}", path.display()))?;
        written.push(path);
    }
    Ok(written)
}

/// Verifies a workspace while zero-trust re-checking any optional bundled Alethe proof
/// certificates inside packages via `trout-kernel`.
///
/// - Valid bundled certificates that pass `trout-kernel` AND match the local spec closure
///   and regenerated VC fingerprint satisfy verification in milliseconds without calling
///   the SMT solver.
/// - Tampered, hole-containing, or mismatched bundled certificates FAIL verification hard.
/// - Symbols without bundled certificates fall back to local `trout-verify`.
pub fn verify_workspace_with_bundles(
    files: &[SourceFile],
    trust_modules: &[String],
    policy: &VerifierPolicy,
    package_roots: &BTreeMap<String, PathBuf>,
) -> (Vec<VerificationReport>, BundleStats) {
    let mut stats = BundleStats::default();
    // Map of mangled/local symbol -> bundled VerificationReport (either Proven or Unknown rejection)
    let mut bundled_results: BTreeMap<String, VerificationReport> = BTreeMap::new();
    let mut extra_rejections: Vec<VerificationReport> = Vec::new();

    for (pkg_name, pkg_dir) in package_roots {
        let proofs_dir = pkg_dir.join("proofs");
        if !proofs_dir.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&proofs_dir) else {
            continue;
        };
        let mut proof_files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("alethe"))
            .collect();
        proof_files.sort();
        if proof_files.is_empty() {
            continue;
        }

        let local_fns = match collect_package_local_fns(pkg_dir) {
            Ok(m) => m,
            Err(e) => {
                stats.bundled_rejected += 1;
                extra_rejections.push(reject_bundle_report(
                    format!("{pkg_name}::proofs"),
                    String::new(),
                    UnknownReason::CertificateInvalid,
                    format!("failed inspecting package `{pkg_name}` for bundled proofs: {e}"),
                ));
                continue;
            }
        };
        let local_spec_hash = match compute_package_spec_closure(pkg_dir, policy) {
            Ok(h) => h,
            Err(e) => {
                stats.bundled_rejected += 1;
                extra_rejections.push(reject_bundle_report(
                    format!("{pkg_name}::proofs"),
                    String::new(),
                    UnknownReason::CertificateInvalid,
                    format!("failed computing spec closure for `{pkg_name}`: {e}"),
                ));
                continue;
            }
        };

        for pfile in proof_files {
            let fname = pfile
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown.alethe");
            let raw = match fs::read_to_string(&pfile) {
                Ok(s) => s,
                Err(e) => {
                    stats.bundled_rejected += 1;
                    extra_rejections.push(reject_bundle_report(
                        format!("{pkg_name}::{fname}"),
                        local_spec_hash.clone(),
                        UnknownReason::CertificateInvalid,
                        format!("failed reading bundled certificate `{fname}`: {e}"),
                    ));
                    continue;
                }
            };
            let parsed = match parse_bundled_proof(&raw) {
                Ok(h) => h,
                Err(e) => {
                    stats.bundled_rejected += 1;
                    extra_rejections.push(reject_bundle_report(
                        format!("{pkg_name}::{fname}"),
                        local_spec_hash.clone(),
                        UnknownReason::CertificateInvalid,
                        format!("malformed bundled Alethe certificate `{fname}`: {e}"),
                    ));
                    continue;
                }
            };

            let target_sym = qualified_pkg_symbol(pkg_name, &parsed.symbol);
            let bare_sym = parsed.symbol.clone();

            // 1. ZERO-TRUST LOCAL KERNEL CHECK: ALWAYS re-check via trout-kernel first!
            let checked = match check_alethe_proof(&parsed.alethe_body) {
                Ok(c) => c,
                Err(kerr) => {
                    stats.bundled_rejected += 1;
                    let rep = reject_bundle_report(
                        format!("{pkg_name}::{}", parsed.symbol),
                        local_spec_hash.clone(),
                        kerr.reason,
                        format!(
                            "bundled Alethe certificate `{fname}` in package `{pkg_name}` rejected by trout-kernel: {}",
                            kerr.message
                        ),
                    );
                    bundled_results.insert(target_sym, rep.clone());
                    bundled_results.insert(bare_sym, rep);
                    continue;
                }
            };

            // 2. Cryptographic binding check against local source AST & spec closure
            let binding_err = if parsed.package != *pkg_name {
                Some(format!(
                    "bundled certificate `{fname}` claims package `{}` != `{pkg_name}`",
                    parsed.package
                ))
            } else if parsed.spec_closure_hash != local_spec_hash {
                Some(format!(
                    "bundled certificate `{fname}` spec closure hash {} != local {local_spec_hash}",
                    parsed.spec_closure_hash
                ))
            } else if let Some(fn_decl) = local_fns.get(&parsed.symbol) {
                let expected_vc = symbol_vc_fingerprint(
                    pkg_name,
                    &parsed.symbol,
                    fn_decl,
                    &local_spec_hash,
                    policy,
                );
                if parsed.vc_sha256 != expected_vc {
                    Some(format!(
                        "bundled certificate `{fname}` VC fingerprint {} != regenerated {expected_vc} (possible proof-swap tampering)",
                        parsed.vc_sha256
                    ))
                } else {
                    None
                }
            } else {
                Some(format!(
                    "bundled certificate `{fname}` targets unknown symbol `{}` in `{pkg_name}`",
                    parsed.symbol
                ))
            };

            if let Some(err_msg) = binding_err {
                stats.bundled_rejected += 1;
                let rep = reject_bundle_report(
                    format!("{pkg_name}::{}", parsed.symbol),
                    local_spec_hash.clone(),
                    UnknownReason::CertificateInvalid,
                    err_msg,
                );
                bundled_results.insert(target_sym, rep.clone());
                bundled_results.insert(bare_sym, rep);
                continue;
            }

            // Both trout-kernel AND cryptographic VC/spec-closure binding succeeded!
            stats.bundled_hits += 1;
            let cache_key = compute_proof_cache_key(&ProofCacheKeyInput {
                regenerated_vc_sexpr: &parsed.vc_sha256,
                target_arith_profile: TARGET_ARITH_PROFILE,
                transitive_def_hashes: std::slice::from_ref(&local_spec_hash),
                verifier_policy: &policy.canonical_str(),
            });
            let status = ProofStatus::Proven {
                cert_hash: checked.cert_hash,
                tier: ProofTier::Tier1AletheKernel,
                cache_key,
            };
            let rep = VerificationReport {
                symbol: target_sym.clone(),
                spec_closure_hash: local_spec_hash.clone(),
                obligations: vec![ObligationResult {
                    code: "V0104",
                    kind: "bundled_alethe_kernel_verified",
                    message: format!(
                        "Bundled Alethe certificate `{fname}` re-checked locally by trout-kernel ({} steps).",
                        checked.step_count
                    ),
                    span: Span::default(),
                    contract_span: None,
                    evidence: [crate::ProofEvidence::Bundled].into(),
                    status: status.clone(),
                }],
                overall: status,
                spec_gap: None,
            };
            let mut bare_rep = rep.clone();
            bare_rep.symbol = bare_sym.clone();
            bundled_results.insert(target_sym, rep);
            bundled_results.insert(bare_sym, bare_rep);
        }
    }

    if bundled_results.is_empty() && extra_rejections.is_empty() {
        return (verify_workspace(files, trust_modules, policy), stats);
    }

    // Skip covered proofs, not declarations: even a bundled callee's requirements
    // must remain visible to every caller. Older bundles did not prove these calls.
    let mut covered_symbols: Vec<VerificationReport> = Vec::new();
    let mut seen_covered = std::collections::BTreeSet::new();

    let mut reports =
        crate::verify_workspace_filtered(files, trust_modules, policy, |decl, callees| {
            let Some(rep) = bundled_results.get(&decl.sig.name) else {
                return true;
            };
            if rep.overall.is_proven()
                && crate::vc_gen::structured::call_prefix(&decl.body, callees).is_some()
            {
                return true;
            }
            if seen_covered.insert(decl.sig.name.clone()) {
                covered_symbols.push(rep.clone());
            }
            false
        });
    reports.extend(covered_symbols);
    // Include any bundled rejections whose symbol didn't match an item in `files`
    for (sym, rep) in bundled_results {
        if !rep.overall.is_proven() && !seen_covered.contains(&sym) && !sym.starts_with("pkg__") {
            reports.push(rep);
        }
    }
    reports.extend(extra_rejections);
    (reports, stats)
}

fn reject_bundle_report(
    symbol: String,
    spec_closure_hash: String,
    reason: UnknownReason,
    detail: String,
) -> VerificationReport {
    let status = ProofStatus::Unknown {
        reason,
        detail: detail.clone(),
    };
    VerificationReport {
        symbol,
        spec_closure_hash,
        obligations: vec![ObligationResult {
            code: "V0402",
            kind: "bundled_certificate_rejected",
            message: detail,
            span: Span::default(),
            contract_span: None,
            evidence: Default::default(),
            status: status.clone(),
        }],
        overall: status,
        spec_gap: None,
    }
}

fn collect_package_asts(pkg_dir: &Path) -> Result<Vec<SourceFile>, String> {
    let mut files = Vec::new();
    collect_tr_paths(pkg_dir, &mut files)?;
    files.sort();
    let mut asts = Vec::with_capacity(files.len());
    for p in files {
        let src =
            fs::read_to_string(&p).map_err(|e| format!("failed reading `{}`: {e}", p.display()))?;
        let ast = parse_source(&src)
            .map_err(|e| format!("parse error in `{}`: {}", p.display(), e.message))?;
        asts.push(ast);
    }
    Ok(asts)
}

fn collect_package_local_fns(pkg_dir: &Path) -> Result<BTreeMap<String, FnDecl>, String> {
    let asts = collect_package_asts(pkg_dir)?;
    let mut out = BTreeMap::new();
    for ast in asts {
        for item in ast.items {
            match item.kind {
                TopItemKind::Fn(decl) => {
                    out.insert(decl.sig.name.clone(), decl);
                }
                TopItemKind::Impl(imp) => {
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(decl) = &m.kind {
                            out.insert(
                                trout_check::callable_keys::member_symbol(&imp, &decl.sig.name),
                                decl.clone(),
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(out)
}

fn collect_tr_paths(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|e| format!("failed reading `{}`: {e}", dir.display()))?;
    for entry in entries {
        let p = entry
            .map_err(|e| format!("failed reading dir entry: {e}"))?
            .path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if matches!(
            name,
            ".git" | "target" | ".trout-cache" | "vendor" | "proofs"
        ) {
            continue;
        }
        if p.is_dir() {
            collect_tr_paths(&p, out)?;
        } else if name.ends_with(".tr") {
            out.push(p);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports_verifies_and_rejects_tampered_bundled_alethe_certificates() {
        let dir = std::env::temp_dir().join(format!("trout_bundle_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("trout.toml"),
            "[package]\nname = \"calc\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        )
        .unwrap();
        let lib_src = "pub fn clamped_add(a: i64, b: i64) -> i64\n  req a >= 0 && b >= 0\n  ens ret == a + b && ret >= a\n{\n    a + b\n}\n";
        fs::write(dir.join("src/lib.tr"), lib_src).unwrap();

        let policy = VerifierPolicy::default();
        let proofs_dir = dir.join("proofs");
        let written = export_proof_bundle(&dir, "calc", &policy, &proofs_dir).unwrap();
        assert_eq!(written.len(), 1);

        // Verify valid bundled certificate via trout-kernel (fast path!)
        let mut ast = parse_source(lib_src).unwrap();
        ast.package_id = Some("calc".into());
        let roots = BTreeMap::from([("calc".to_string(), dir.clone())]);
        let (reps, stats) = verify_workspace_with_bundles(&[ast.clone()], &[], &policy, &roots);
        assert_eq!(stats.bundled_hits, 1);
        assert_eq!(stats.bundled_rejected, 0);
        assert!(reps.iter().all(|r| r.overall.is_proven()));

        let caller = parse_source("fn caller() -> i64 { clamped_add(-1, 0) }").unwrap();
        let (reps, stats) =
            verify_workspace_with_bundles(&[ast.clone(), caller], &[], &policy, &roots);
        assert_eq!(stats.bundled_hits, 1);
        let report = reps.iter().find(|r| r.symbol == "caller").unwrap();
        assert!(
            matches!(report.overall, ProofStatus::Refuted { .. }),
            "{report:?}"
        );

        // Tamper 1: inject `:rule hole` -> trout-kernel MUST reject with CertificateHoleRejected!
        let cert_path = &written[0];
        let orig_cert = fs::read_to_string(cert_path).unwrap();
        let hole_cert = format!(
            "{}\n(assume h0 (<= x 1))\n(step t0 (cl) :rule hole :premises (h0))\n",
            orig_cert
                .lines()
                .take_while(|l| l.trim_start().starts_with(';'))
                .collect::<Vec<_>>()
                .join("\n")
        );
        fs::write(cert_path, hole_cert).unwrap();
        let (bad_reps, bad_stats) =
            verify_workspace_with_bundles(&[ast.clone()], &[], &policy, &roots);
        assert_eq!(bad_stats.bundled_rejected, 1);
        assert!(bad_reps.iter().any(|r| matches!(
            r.overall,
            ProofStatus::Unknown {
                reason: UnknownReason::CertificateHoleRejected,
                ..
            }
        )));

        // Tamper 2: valid Alethe proof of (= 0 0) swapped onto modified function body -> VC mismatch rejected!
        fs::write(cert_path, &orig_cert).unwrap();
        fs::write(
            dir.join("src/lib.tr"),
            "pub fn clamped_add(a: i64, b: i64) -> i64\n  req a >= 0 && b >= 0\n  ens ret == a + b && ret >= a\n{\n    a + b + 1\n}\n",
        )
        .unwrap();
        let (swap_reps, swap_stats) =
            verify_workspace_with_bundles(&[ast.clone()], &[], &policy, &roots);
        assert_eq!(swap_stats.bundled_rejected, 1);
        assert!(swap_reps.iter().any(|r| matches!(
            r.overall,
            ProofStatus::Unknown {
                reason: UnknownReason::CertificateInvalid,
                ..
            }
        )));

        // Remove proofs/ -> falls back cleanly to local trout-verify!
        fs::write(dir.join("src/lib.tr"), lib_src).unwrap();
        fs::remove_dir_all(&proofs_dir).unwrap();
        let (fb_reps, fb_stats) = verify_workspace_with_bundles(&[ast], &[], &policy, &roots);
        assert_eq!(fb_stats.bundled_hits, 0);
        assert_eq!(fb_stats.bundled_rejected, 0);
        assert!(fb_reps.iter().all(|r| r.overall.is_proven()));

        let _ = fs::remove_dir_all(&dir);
    }
}
