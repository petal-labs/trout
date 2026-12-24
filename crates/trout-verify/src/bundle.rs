//! Proof bundles: Tier 1 certificates a package ships under `proofs/`, one file per VC.
//!
//! A bundle file is `proofs/<vc_key>.alethe` (see [`crate::tier1::vc_key`]). Its header starts
//! with `; trout-proof-bundle-v2` and `; vc_sha256: <vc_key>`, which must equal the file stem;
//! `; package:` and `; symbol:` lines are informative and never trusted. Nothing in a bundle
//! is believed: a certificate is used only when the verifier regenerates a VC of the same
//! package under the same key, and only after `trout-kernel` checks it against that VC
//! ([`crate::tier1::prove_tier1`]). Every function is still verified; a certificate that does
//! not match or does not check leaves its VC to local cvc5.

use crate::tier1::{Tier1Evidence, take_bundled_hits, take_tier1_rejections, with_tier1_evidence};
use crate::{VerificationReport, verify_workspace};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use trout_check::VerifierPolicy;
use trout_syntax::ast::SourceFile;

/// A captured certificate: `(package, symbol, certificate text)`, where package is `""` for
/// the root package.
pub type CapturedCert = (String, String, String);

thread_local! {
    static CERT_CAPTURE: RefCell<Option<BTreeMap<String, CapturedCert>>> = const { RefCell::new(None) };
}

/// Records a Tier 1 certificate that local cvc5 produced and that passed the obligation check,
/// under its VC's `vc_key`, attributed to the current package and symbol
/// (`tier1::with_tier1_scope`; `""` outside every scope), if a capture scope is active.
pub(crate) fn record_verified_cert(key: &str, cert_src: &str) {
    CERT_CAPTURE.with(|cell| {
        if let Some(map) = cell.borrow_mut().as_mut() {
            let (package, symbol) = crate::tier1::current_scope().unwrap_or_default();
            map.insert(key.to_string(), (package, symbol, cert_src.to_string()));
        }
    });
}

/// Runs `f` while capturing every certificate it records (see [`record_verified_cert`]):
/// `vc_key` → `(package, symbol, certificate)`.
pub fn capture_certs<R>(f: impl FnOnce() -> R) -> (R, BTreeMap<String, CapturedCert>) {
    CERT_CAPTURE.with(|cell| {
        *cell.borrow_mut() = Some(BTreeMap::new());
    });
    let res = f();
    let certs = CERT_CAPTURE.with(|cell| cell.borrow_mut().take().unwrap_or_default());
    (res, certs)
}

/// Bundled certificate use in one [`verify_workspace_with_bundles`] run, counted in VCs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BundleStats {
    /// VCs proven by a bundled certificate.
    pub bundled_hits: usize,
    /// Distinct VCs whose bundled certificate was rejected.
    pub bundled_rejected: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Warning,
    Error,
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Severity::Warning => "warning",
            Severity::Error => "error",
        })
    }
}

/// A problem with a bundle file: `V0105` (warning) for an ignored legacy v1 file, `V0106`
/// (error) for a file that is unreadable, malformed or misnamed, or whose certificate was
/// rejected for the VC its name keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleDiagnostic {
    pub package: String,
    pub path: PathBuf,
    pub severity: Severity,
    pub code: &'static str,
    pub message: String,
}

const V2_TAG: &str = "; trout-proof-bundle-v2";
const V1_TAG: &str = "; trout-proof-bundle-v1";
const VC_KEY_PREFIX: &str = "; vc_sha256:";

/// Formats a v2 bundle file for the Tier 1 VC keyed `vc_key`. `package` and `symbol` are
/// written for readers only and never trusted.
pub fn format_bundled_proof_v2(vc_key: &str, package: &str, symbol: &str, cert: &str) -> String {
    format!(
        "{V2_TAG}\n{VC_KEY_PREFIX} {vc_key}\n; package: {package}\n; symbol: {symbol}\n{}\n",
        cert.trim()
    )
}

enum BundleFile {
    Legacy,
    V2 { vc_key: String, cert: String },
}

fn parse_bundle_file(src: &str) -> Result<BundleFile, String> {
    let mut lines = src.lines();
    match lines.next().map(str::trim) {
        Some(V1_TAG) => return Ok(BundleFile::Legacy),
        Some(V2_TAG) => {}
        _ => return Err(format!("the first line is not `{V2_TAG}`")),
    }
    let vc_key = lines
        .next()
        .and_then(|l| l.trim().strip_prefix(VC_KEY_PREFIX))
        .map(|k| k.trim().to_string())
        .ok_or_else(|| format!("the second line is not `{VC_KEY_PREFIX} <vc_key>`"))?;
    let cert: Vec<&str> = lines
        .skip_while(|l| {
            let l = l.trim();
            l.is_empty() || l.starts_with(';')
        })
        .collect();
    Ok(BundleFile::V2 {
        vc_key,
        cert: cert.join("\n").trim().to_string(),
    })
}

fn is_vc_key(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn diagnostic(
    path: &Path,
    severity: Severity,
    code: &'static str,
    message: String,
) -> BundleDiagnostic {
    BundleDiagnostic {
        package: String::new(),
        path: path.to_path_buf(),
        severity,
        code,
        message,
    }
}

fn error(path: &Path, message: String) -> BundleDiagnostic {
    diagnostic(path, Severity::Error, "V0106", message)
}

/// Turns bundle files (path and contents) into `vc_key` → certificate. The diagnostics'
/// `package` is left empty.
fn collect_evidence(
    files: Vec<(PathBuf, std::io::Result<String>)>,
) -> (BTreeMap<String, String>, Vec<BundleDiagnostic>) {
    let mut certs = BTreeMap::new();
    let mut conflicted = BTreeSet::new();
    let mut diags = Vec::new();
    for (path, contents) in files {
        let src = match contents {
            Ok(src) => src,
            Err(e) => {
                diags.push(error(
                    &path,
                    format!("cannot read bundled certificate: {e}"),
                ));
                continue;
            }
        };
        let (vc_key, cert) = match parse_bundle_file(&src) {
            Ok(BundleFile::V2 { vc_key, cert }) => (vc_key, cert),
            Ok(BundleFile::Legacy) => {
                diags.push(diagnostic(
                    &path,
                    Severity::Warning,
                    "V0105",
                    "legacy v1 proof bundle file ignored; re-export it with `trout verify --emit-proofs`".to_string(),
                ));
                continue;
            }
            Err(e) => {
                diags.push(error(&path, format!("malformed bundled certificate: {e}")));
                continue;
            }
        };
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if !is_vc_key(stem) || stem != vc_key {
            // The header is a dependency's text: echo it only when it is a well-formed key.
            let claimed = if is_vc_key(&vc_key) {
                vc_key.as_str()
            } else {
                "<invalid>"
            };
            diags.push(error(
                &path,
                format!(
                    "bundled certificate file name must be its `vc_sha256` ({claimed}) as 64 lowercase hex digits"
                ),
            ));
            continue;
        }
        if conflicted.contains(&vc_key) {
            continue;
        }
        match certs.get(&vc_key) {
            Some(existing) if *existing != cert => {
                certs.remove(&vc_key);
                diags.push(error(
                    &path,
                    format!("conflicting bundled certificates for VC {vc_key}; none is used"),
                ));
                conflicted.insert(vc_key);
            }
            Some(_) => {}
            None => {
                certs.insert(vc_key, cert);
            }
        }
    }
    (certs, diags)
}

/// Reads a package's `proofs/*.alethe` into `vc_key` → certificate text. A file is used only
/// if its header is v2 and its `vc_sha256` is its stem, 64 lowercase hex digits. Legacy v1
/// files give a `V0105` warning. Only regular files of at most 16 MiB are read (symlinks are
/// not followed); other entries, unreadable directory entries, unreadable, malformed or
/// misnamed files and conflicting certificates for one key (the key is dropped) give a
/// `V0106` error. Certificates are not checked here: [`crate::tier1::prove_tier1`] checks one against the VC it is used for. The
/// diagnostics' `package` is left empty for the caller to fill in.
pub fn read_package_evidence(pkg_dir: &Path) -> (BTreeMap<String, String>, Vec<BundleDiagnostic>) {
    read_evidence_dir(pkg_dir, MAX_BUNDLE_FILE_BYTES)
}

/// The largest bundle file read, in bytes.
const MAX_BUNDLE_FILE_BYTES: u64 = 16 * 1024 * 1024;

fn read_evidence_dir(
    pkg_dir: &Path,
    max_bytes: u64,
) -> (BTreeMap<String, String>, Vec<BundleDiagnostic>) {
    let proofs_dir = pkg_dir.join("proofs");
    if !proofs_dir.is_dir() {
        return (BTreeMap::new(), Vec::new());
    }
    let entries = match fs::read_dir(&proofs_dir) {
        Ok(entries) => entries,
        Err(e) => {
            return (
                BTreeMap::new(),
                vec![error(
                    &proofs_dir,
                    format!("cannot read proof bundle directory: {e}"),
                )],
            );
        }
    };
    let mut entry_errors = Vec::new();
    let mut paths = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("alethe") {
                    paths.push(path);
                }
            }
            Err(e) => entry_errors.push(error(
                &proofs_dir,
                format!("cannot read proof bundle directory entry: {e}"),
            )),
        }
    }
    paths.sort();
    let (certs, mut diags) = collect_evidence(
        paths
            .into_iter()
            .map(|p| {
                let contents = read_bundle_file(&p, max_bytes);
                (p, contents)
            })
            .collect(),
    );
    entry_errors.append(&mut diags);
    (certs, entry_errors)
}

/// Reads a bundle file that is a regular file (a symlink is not followed) of at most
/// `max_bytes` bytes.
fn read_bundle_file(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    use std::io::{Error, ErrorKind, Read};
    let not_regular = || Error::new(ErrorKind::InvalidInput, "not a regular file");
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(not_regular());
    }
    let file = fs::File::open(path)?;
    // The entry may have been replaced since it was inspected.
    if !file.metadata()?.file_type().is_file() {
        return Err(not_regular());
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("larger than {max_bytes} bytes"),
        ));
    }
    String::from_utf8(bytes).map_err(|e| Error::new(ErrorKind::InvalidData, e))
}

/// Writes one v2 bundle file `<out_dir>/<vc_key>.alethe` per certificate
/// (`vc_key` → `(symbol, certificate)`), attributed to `package` in its informative header.
pub fn export_bundle_from_certs(
    out_dir: &Path,
    package: &str,
    certs: &BTreeMap<String, (String, String)>,
) -> Result<Vec<PathBuf>, String> {
    fs::create_dir_all(out_dir).map_err(|e| {
        format!(
            "failed creating proof bundle dir `{}`: {e}",
            out_dir.display()
        )
    })?;
    let mut written = Vec::with_capacity(certs.len());
    for (vc_key, (symbol, cert)) in certs {
        if !is_vc_key(vc_key) {
            return Err(format!("`{vc_key}` is not a VC key"));
        }
        let path = out_dir.join(format!("{vc_key}.alethe"));
        fs::write(
            &path,
            format_bundled_proof_v2(vc_key, package, symbol, cert),
        )
        .map_err(|e| format!("failed writing `{}`: {e}", path.display()))?;
        written.push(path);
    }
    Ok(written)
}

/// Verifies the whole workspace with each package's bundled certificates as Tier 1 evidence
/// for that package's own obligations (`package_roots`: package id → package directory).
///
/// Every function is verified. A bundled certificate proves a VC only when its key is the
/// regenerated VC's `vc_key` and it passes the obligation-certificate check; a rejected one
/// gives a `V0106` diagnostic and its VC falls back to local cvc5.
pub fn verify_workspace_with_bundles(
    files: &[SourceFile],
    trust_modules: &[String],
    policy: &VerifierPolicy,
    package_roots: &BTreeMap<String, PathBuf>,
) -> (Vec<VerificationReport>, BundleStats, Vec<BundleDiagnostic>) {
    let _ = take_tier1_rejections();
    let _ = take_bundled_hits();

    let mut evidence = Tier1Evidence::default();
    let mut diags = Vec::new();
    for (package, pkg_dir) in package_roots {
        let (certs, pkg_diags) = read_package_evidence(pkg_dir);
        diags.extend(pkg_diags.into_iter().map(|d| BundleDiagnostic {
            package: package.clone(),
            ..d
        }));
        if !certs.is_empty() {
            evidence.by_package.insert(package.clone(), certs);
        }
    }

    let reports = with_tier1_evidence(evidence, || verify_workspace(files, trust_modules, policy));

    let bundled_hits = take_bundled_hits();
    let mut rejected = BTreeSet::new();
    for (package, vc_key, message) in take_tier1_rejections() {
        if !rejected.insert((package.clone(), vc_key.clone())) {
            continue;
        }
        let path = package_roots
            .get(&package)
            .map(|dir| dir.join("proofs").join(format!("{vc_key}.alethe")))
            .unwrap_or_default();
        diags.push(BundleDiagnostic {
            package,
            path,
            severity: Severity::Error,
            code: "V0106",
            message: format!("bundled certificate rejected: {message}"),
        });
    }
    let stats = BundleStats {
        bundled_hits,
        bundled_rejected: rejected.len(),
    };
    (reports, stats, diags)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::tier1::{
        ProofEvidence, canonical_vc, prove_tier1, take_tier1_rejections, vc_key,
        with_tier1_evidence, with_tier1_scope,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use trout_kernel::{ProofStatus, ProofTier};
    use trout_syntax::parse_source;

    const CASE_ENV: &str = "TROUT_BUNDLE_V2_CASE";
    const DIR_ENV: &str = "TROUT_BUNDLE_V2_DIR";

    /// A real-unsat QF_LRA VC and a certificate that assumes only its asserts.
    const UNSAT_VC: &str = "; Trout Tier 1 VC (synthetic)\n(set-logic QF_LRA)\n(declare-const x Real)\n(assert (>= x 1))\n(assert (not (>= x 1)))\n(check-sat)\n(get-proof)\n";
    const UNSAT_CERT: &str = "(assume a0 (>= x 1))\n(assume a1 (not (>= x 1)))\n(step t1 (cl) :rule resolution :premises (a0 a1))";
    /// A kernel-valid certificate of a contradiction no VC asserts.
    const UNRELATED_CERT: &str = "(assume h1 (not (= 0 0)))\n(step t1 (= 0 0) :rule refl)\n(step t2 (cl) :rule resolution :premises (h1 t1))";

    /// Rational relaxation `x = y = 1/2` satisfies the precondition but no integer does, so the
    /// postcondition obligation escalates to Tier 1.
    const GAP_SRC: &str = "pub fn gap(x: i64, y: i64) -> i64\n  req x + y == 1 && x - y == 0\n  ens ret == 7\n{\n    5\n}\n";
    /// `f` has a refuted call precondition.
    const REFUTED_SRC: &str = "fn need_pos(a: i64) -> i64\n  req a >= 0\n  ens ret == a\n{\n    a\n}\npub fn f(x: i64) -> i64\n  ens 2 * ret != 1\n{\n    let _c = need_pos(x)\n    x\n}\n";

    /// Runs `body` in a child process with no cvc5 discoverable except the script the test
    /// itself writes at `<dir>/cvc5` (the child's `TROUT_CVC5`).
    fn isolated(name: &str, body: impl FnOnce(&Path)) {
        if std::env::var(CASE_ENV).as_deref() == Ok(name) {
            body(&PathBuf::from(std::env::var_os(DIR_ENV).unwrap()));
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("trout_bundle_v2_{}_{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("home")).unwrap();
        fs::create_dir_all(dir.join("bin")).unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                &format!("bundle::tests::{name}"),
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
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

    fn policy() -> VerifierPolicy {
        VerifierPolicy::default()
    }

    fn unsat_vc_key() -> String {
        vc_key(&canonical_vc(UNSAT_VC).unwrap(), &policy())
    }

    fn file_in(src: &str, package: &str) -> SourceFile {
        let mut file = parse_source(src).unwrap();
        file.package_id = Some(package.to_string());
        file
    }

    /// The `vc_key` of the VC a fake cvc5 is given while `src` is verified.
    fn escalated_vc_key(dir: &Path, src: &str) -> String {
        let _ = fs::remove_file(dir.join("vc.smt2"));
        install_fake_cvc5(dir, "unknown\n");
        let _ = verify_workspace(&[parse_source(src).unwrap()], &[], &policy());
        remove_fake_cvc5(dir);
        let vc = fs::read_to_string(dir.join("vc.smt2")).expect("source must escalate to Tier 1");
        vc_key(&canonical_vc(&vc).unwrap(), &policy())
    }

    /// Writes `proofs/<key>.alethe` with `contents` under `pkg_dir`.
    fn write_proof(pkg_dir: &Path, stem: &str, contents: &str) -> PathBuf {
        fs::create_dir_all(pkg_dir.join("proofs")).unwrap();
        let path = pkg_dir.join("proofs").join(format!("{stem}.alethe"));
        fs::write(&path, contents).unwrap();
        path
    }

    fn prove_unsat_in(package: &str, ev: Tier1Evidence) -> (ProofStatus, Option<ProofEvidence>) {
        with_tier1_evidence(ev, || {
            with_tier1_scope(package, "synthetic", || {
                prove_tier1(UNSAT_VC, "sha256:test", &policy())
            })
        })
    }

    fn evidence_of(package: &str, pkg_dir: &Path) -> Tier1Evidence {
        let (certs, diags) = read_package_evidence(pkg_dir);
        assert!(diags.is_empty(), "{diags:?}");
        Tier1Evidence {
            by_package: BTreeMap::from([(package.to_string(), certs)]),
        }
    }

    fn assert_bundled_proven((status, source): (ProofStatus, Option<ProofEvidence>)) {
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
    }

    fn report<'a>(reports: &'a [VerificationReport], symbol: &str) -> &'a VerificationReport {
        reports
            .iter()
            .find(|r| r.symbol == symbol)
            .unwrap_or_else(|| panic!("no report for `{symbol}`: {reports:?}"))
    }

    fn no_bundled_evidence(reports: &[VerificationReport]) {
        for r in reports {
            for ob in &r.obligations {
                assert!(!ob.evidence.contains(&ProofEvidence::Bundled), "{r:?}");
            }
        }
    }

    #[test]
    fn v2_round_trip_discharges_without_cvc5() {
        isolated("v2_round_trip_discharges_without_cvc5", |dir| {
            install_fake_cvc5(dir, &format!("unsat\n{UNSAT_CERT}\n"));
            let ((status, source), certs) = capture_certs(|| {
                with_tier1_scope("", "synthetic", || {
                    prove_tier1(UNSAT_VC, "sha256:test", &policy())
                })
            });
            assert!(status.is_proven(), "expected proof status to be proven");
            assert_eq!(source, Some(ProofEvidence::LocalTier1));
            remove_fake_cvc5(dir);

            let key = unsat_vc_key();
            assert_eq!(certs.keys().collect::<Vec<_>>(), [&key]);
            let own: BTreeMap<String, (String, String)> = certs
                .into_iter()
                .map(|(k, (_, symbol, cert))| (k, (symbol, cert)))
                .collect();
            let pkg = dir.join("pkg");
            let written = export_bundle_from_certs(&pkg.join("proofs"), "calc", &own).unwrap();
            assert_eq!(written, [pkg.join("proofs").join(format!("{key}.alethe"))]);
            let text = fs::read_to_string(&written[0]).unwrap();
            assert!(
                text.starts_with(&format!("; trout-proof-bundle-v2\n; vc_sha256: {key}\n")),
                "{text}"
            );

            let ev = evidence_of("calc", &pkg);
            assert_bundled_proven(prove_unsat_in("calc", ev));
            assert!(take_tier1_rejections().is_empty());
        });
    }

    #[test]
    fn v1_bundle_is_ignored_with_warning() {
        let dir = std::env::temp_dir().join(format!("trout_bundle_v1_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = write_proof(
            &dir,
            "f",
            &format!(
                "; trout-proof-bundle-v1\n; package: calc\n; symbol: f\n; spec_closure_hash: sha256:00\n; vc_sha256: sha256:00\n{UNSAT_CERT}\n"
            ),
        );
        let (certs, diags) = read_package_evidence(&dir);
        assert!(
            certs.is_empty(),
            "expected no certs, got {}",
            certs.len()
        );
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].severity, Severity::Warning);
        assert_eq!(diags[0].code, "V0105");
        assert_eq!(diags[0].path, path);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stem_must_equal_vc_sha256() {
        let dir = std::env::temp_dir().join(format!("trout_bundle_stem_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let key = unsat_vc_key();
        let body = format_bundled_proof_v2(&key, "calc", "f", UNSAT_CERT);
        let renamed = write_proof(&dir, &"0".repeat(64), &body);
        let not_hex = write_proof(&dir, "f", &body);
        let (certs, diags) = read_package_evidence(&dir);
        assert!(certs.is_empty(), "expected no bundled certs");
        let mut paths: Vec<&PathBuf> = diags.iter().map(|d| &d.path).collect();
        paths.sort();
        let mut expected = vec![&renamed, &not_hex];
        expected.sort();
        assert_eq!(paths, expected, "{diags:?}");
        assert!(
            diags
                .iter()
                .all(|d| d.severity == Severity::Error && d.code == "V0106"),
            "{diags:?}"
        );
        // The same file under its own key is used.
        fs::remove_dir_all(dir.join("proofs")).unwrap();
        write_proof(&dir, &key, &body);
        let (certs, diags) = read_package_evidence(&dir);
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(certs.get(&key).map(String::as_str), Some(UNSAT_CERT));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_small_regular_files_are_read() {
        let dir = std::env::temp_dir().join(format!("trout_bundle_files_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let key = unsat_vc_key();
        let body = format_bundled_proof_v2(&key, "calc", "f", UNSAT_CERT);
        let target = dir.join("target.alethe");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&target, &body).unwrap();
        write_proof(&dir, &key, &body);
        let proofs = dir.join("proofs");
        let link = proofs.join(format!("{}.alethe", "1".repeat(64)));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let subdir = proofs.join("x.alethe");
        fs::create_dir_all(&subdir).unwrap();
        let rejected = |cap: u64| {
            let (certs, diags) = read_evidence_dir(&dir, cap);
            assert!(
                diags
                    .iter()
                    .all(|d| d.code == "V0106" && d.severity == Severity::Error),
                "{diags:?}"
            );
            let mut paths: Vec<PathBuf> = diags.into_iter().map(|d| d.path).collect();
            paths.sort();
            (certs, paths)
        };

        let (certs, paths) = rejected(MAX_BUNDLE_FILE_BYTES);
        assert_eq!(certs.get(&key).map(String::as_str), Some(UNSAT_CERT));
        let mut expected = vec![link.clone(), subdir.clone()];
        expected.sort();
        assert_eq!(paths, expected);

        // A file one byte over the cap is rejected; one at the cap is read.
        let len = body.len() as u64;
        let (certs, paths) = rejected(len - 1);
        assert!(
            certs.is_empty(),
            "unexpected bundled cert entries: {}",
            certs.len()
        );
        assert!(
            paths.contains(&proofs.join(format!("{key}.alethe"))),
            "{paths:?}"
        );
        let (certs, _) = rejected(len);
        assert_eq!(certs.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn conflicting_duplicate_drops_key() {
        let key = unsat_vc_key();
        let path = PathBuf::from("proofs").join(format!("{key}.alethe"));
        let file = |cert: &str| {
            (
                path.clone(),
                Ok(format_bundled_proof_v2(&key, "p", "s", cert)),
            )
        };
        let (certs, diags) = collect_evidence(vec![file(UNSAT_CERT), file(UNSAT_CERT)]);
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(certs.len(), 1);

        let (certs, diags) = collect_evidence(vec![
            file(UNSAT_CERT),
            file(UNRELATED_CERT),
            file(UNSAT_CERT),
        ]);
        assert!(certs.is_empty(), "expected no certificates after conflicting duplicate evidence");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].code, "V0106");
        assert_eq!(diags[0].severity, Severity::Error);
    }

    #[test]
    fn misnamed_file_echoes_only_a_well_formed_header_key() {
        let key = unsat_vc_key();
        let misnamed = PathBuf::from("proofs").join("misnamed.alethe");
        let message = |header_key: &str| {
            let src = format_bundled_proof_v2(header_key, "p", "s", UNSAT_CERT);
            let (certs, diags) = collect_evidence(vec![(misnamed.clone(), Ok(src))]);
            assert!(
                certs.is_empty(),
                "expected no captured certs, got {}",
                certs.len()
            );
            assert_eq!(diags.len(), 1, "{diags:?}");
            assert_eq!(diags[0].code, "V0106");
            diags[0].message.clone()
        };
        let expected = |shown: &str| {
            format!(
                "bundled certificate file name must be its `vc_sha256` ({shown}) as 64 lowercase hex digits"
            )
        };
        assert_eq!(message(&key), expected(&key));
        for hostile in [
            "\u{1b}[31mred\u{1b}[0m",
            "abc",
            &key.to_uppercase(),
            &format!("{key}0"),
            &format!("{}\u{7}", &key[1..]),
        ] {
            assert_eq!(message(hostile), expected("<invalid>"), "{hostile:?}");
        }
    }

    #[test]
    fn forged_header_symbol_and_package_are_ignored() {
        isolated("forged_header_symbol_and_package_are_ignored", |dir| {
            let key = unsat_vc_key();
            let pkg = dir.join("pkg");
            let forged = format_bundled_proof_v2(&key, "someone_else", "not::this::fn", UNSAT_CERT)
                .replace(
                    "; symbol: not::this::fn\n",
                    "; symbol: not::this::fn\n; package: also_wrong\n; symbol: other\n",
                );
            write_proof(&pkg, &key, &forged);
            assert_bundled_proven(prove_unsat_in("calc", evidence_of("calc", &pkg)));
            assert!(take_tier1_rejections().is_empty());
        });
    }

    #[test]
    fn cross_package_identical_vc_not_shared() {
        isolated("cross_package_identical_vc_not_shared", |dir| {
            let key = unsat_vc_key();
            let a = dir.join("a");
            let certs = BTreeMap::from([(key.clone(), ("s".to_string(), UNSAT_CERT.to_string()))]);
            export_bundle_from_certs(&a.join("proofs"), "a", &certs).unwrap();
            let ev = evidence_of("a", &a);
            let (status, source) = prove_unsat_in("b", ev.clone());
            assert!(!status.is_proven(), "{status:?}");
            assert_eq!(source, None);
            assert!(take_tier1_rejections().is_empty());
            assert_bundled_proven(prove_unsat_in("a", ev));
        });
    }

    #[test]
    fn workspace_evidence_is_keyed_by_each_root_package() {
        isolated("workspace_evidence_is_keyed_by_each_root_package", |dir| {
            let key = escalated_vc_key(dir, GAP_SRC);
            let (a, b) = (dir.join("a"), dir.join("b"));
            fs::create_dir_all(&b).unwrap();
            let in_a = write_proof(
                &a,
                &key,
                &format_bundled_proof_v2(&key, "a", "gap", UNRELATED_CERT),
            );
            let roots =
                BTreeMap::from([("a".to_string(), a.clone()), ("b".to_string(), b.clone())]);
            let files = [file_in(GAP_SRC, "a"), file_in(GAP_SRC, "b")];

            let (reports, stats, diags) =
                verify_workspace_with_bundles(&files, &[], &policy(), &roots);
            assert_eq!(
                reports.iter().filter(|r| r.symbol == "gap").count(),
                2,
                "{reports:?}"
            );
            no_bundled_evidence(&reports);
            // Only `a`'s file consulted `a`'s certificate.
            assert_eq!(diags.len(), 1, "{diags:?}");
            assert_eq!(diags[0].package, "a");
            assert_eq!(diags[0].path, in_a);
            assert_eq!(diags[0].code, "V0106");
            assert_eq!(
                stats,
                BundleStats {
                    bundled_hits: 0,
                    bundled_rejected: 1
                }
            );
            assert!(take_tier1_rejections().is_empty(), "rejections are drained");

            // Moved to `b`, the certificate is consulted for `b`'s file only.
            fs::rename(a.join("proofs"), b.join("proofs")).unwrap();
            let (_, _, diags) = verify_workspace_with_bundles(&files, &[], &policy(), &roots);
            assert_eq!(diags.len(), 1, "{diags:?}");
            assert_eq!(diags[0].package, "b");
            assert_eq!(
                diags[0].path,
                b.join("proofs").join(format!("{key}.alethe"))
            );
        });
    }

    #[test]
    fn stale_bundle_after_body_edit_is_unused() {
        isolated("stale_bundle_after_body_edit_is_unused", |dir| {
            let src = GAP_SRC.replace("    5\n", "    x + 5\n");
            let edited_src = GAP_SRC.replace("    5\n", "    y + 5\n");
            let key = escalated_vc_key(dir, &src);
            assert_ne!(
                key,
                escalated_vc_key(dir, &edited_src),
                "the edit changes the VC"
            );
            let pkg = dir.join("calc");
            write_proof(
                &pkg,
                &key,
                &format_bundled_proof_v2(&key, "calc", "gap", UNSAT_CERT),
            );
            let roots = BTreeMap::from([("calc".to_string(), pkg)]);

            let (reports, stats, diags) = verify_workspace_with_bundles(
                &[file_in(&edited_src, "calc")],
                &[],
                &policy(),
                &roots,
            );
            let gap = report(&reports, "gap");
            assert!(
                matches!(gap.overall, ProofStatus::Unknown { .. }),
                "{gap:?}"
            );
            no_bundled_evidence(&reports);
            // The stale key is never looked up.
            assert!(diags.is_empty(), "{diags:?}");
            assert_eq!(stats, BundleStats::default());

            // Before the edit, the same file is looked up (and rejected: it proves nothing).
            let (reports, stats, diags) =
                verify_workspace_with_bundles(&[file_in(&src, "calc")], &[], &policy(), &roots);
            no_bundled_evidence(&reports);
            assert_eq!(stats.bundled_rejected, 1, "{diags:?}");
        });
    }

    #[test]
    fn function_is_never_skipped() {
        isolated("function_is_never_skipped", |dir| {
            let key = escalated_vc_key(dir, GAP_SRC);
            let pkg = dir.join("calc");
            // A file naming `f` in its header, keyed by a VC of the package.
            write_proof(
                &pkg,
                &key,
                &format_bundled_proof_v2(&key, "calc", "f", UNRELATED_CERT),
            );
            let roots = BTreeMap::from([("calc".to_string(), pkg)]);
            let files = [file_in(REFUTED_SRC, "calc"), file_in(GAP_SRC, "calc")];

            let (reports, _, diags) = verify_workspace_with_bundles(&files, &[], &policy(), &roots);
            for symbol in ["need_pos", "f", "gap"] {
                assert_eq!(
                    reports.iter().filter(|r| r.symbol == symbol).count(),
                    1,
                    "`{symbol}` must be verified exactly once: {reports:?}"
                );
            }
            no_bundled_evidence(&reports);
            let f = report(&reports, "f");
            assert!(matches!(f.overall, ProofStatus::Refuted { .. }), "{f:?}");
            assert!(
                f.obligations
                    .iter()
                    .any(|o| matches!(o.status, ProofStatus::Refuted { .. })),
                "{f:?}"
            );
            assert!(f.obligations.len() >= 2, "{f:?}");
            assert!(matches!(
                report(&reports, "gap").overall,
                ProofStatus::Unknown { .. }
            ));
            assert_eq!(diags.len(), 1, "{diags:?}");
        });
    }

    /// Writes a package `name` at `<dir>/<name>` with `src` as its entry and `deps` as path
    /// dependencies.
    fn write_package(dir: &Path, name: &str, entry: &str, src: &str, deps: &[&str]) -> PathBuf {
        let root = dir.join(name);
        fs::create_dir_all(root.join("src")).unwrap();
        let mut toml =
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nentry = \"src/{entry}\"\n");
        if !deps.is_empty() {
            toml.push_str("\n[dependencies]\n");
            for dep in deps {
                toml.push_str(&format!("{dep} = {{ path = \"../{dep}\" }}\n"));
            }
        }
        fs::write(root.join("trout.toml"), toml).unwrap();
        fs::write(root.join("src").join(entry), src).unwrap();
        root.join("trout.toml")
    }

    /// The `vc_key` of the one VC a fake cvc5 is given while the project at `manifest` is
    /// verified, and the verified symbols.
    fn project_vc_key(dir: &Path, manifest: &Path) -> (String, Vec<String>) {
        let proj = trout_check::resolve_project(manifest).unwrap();
        let policy = proj.manifest.verifier_policy();
        let files: Vec<SourceFile> = proj.files.into_iter().map(|(_, _, f)| f).collect();
        let _ = fs::remove_file(dir.join("vc.smt2"));
        install_fake_cvc5(dir, "unknown\n");
        let reports = verify_workspace(&files, &[], &policy);
        remove_fake_cvc5(dir);
        let vc = fs::read_to_string(dir.join("vc.smt2")).expect("`gap` must escalate to Tier 1");
        let key = vc_key(&canonical_vc(&vc).unwrap(), &policy);
        (key, reports.into_iter().map(|r| r.symbol).collect())
    }

    /// The key a package exports for its own VC is the key the same VC regenerates under when
    /// the package is a dependency, whose symbols are renamed `pkg__<pkg>__…`.
    #[test]
    fn same_vc_key_root_and_dependency() {
        isolated("same_vc_key_root_and_dependency", |dir| {
            let calc = write_package(dir, "calc", "lib.tr", GAP_SRC, &[]);
            let app = write_package(
                dir,
                "app",
                "main.tr",
                "use calc\npub fn main() -> i64 { 0 }\n",
                &["calc"],
            );
            let (root_key, root_symbols) = project_vc_key(dir, &calc);
            let (dep_key, dep_symbols) = project_vc_key(dir, &app);
            assert!(
                root_symbols.contains(&"gap".to_string()),
                "{root_symbols:?}"
            );
            assert!(
                dep_symbols.contains(&"pkg__calc__gap".to_string()),
                "{dep_symbols:?}"
            );
            assert_eq!(root_key, dep_key);
        });
    }
}
