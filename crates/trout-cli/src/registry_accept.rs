//! Acceptance of registry packages for `trout add`, `remove`, `update` and `fetch`: a
//! resolution is accepted only after the checker, the record comparison and local
//! verification of every obligation of every new or changed registry package pass. Then
//! `trout.toml` and `trout.lock` are written by atomic replace.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use trout_check::pkg::{
    Lockfile, ResolveOptions, ResolvedPackage, ResolvedWorkspace, display_pkg_symbol,
    resolve_workspace, write_atomic,
};
use trout_check::{CheckOptions, ManifestError};
use trout_db::TroutDb;
use trout_kernel::ProofStatus;
use trout_syntax::ast::{Attr, ImplMemberKind, SourceFile, TopItemKind};
use trout_verify::smt::cvc5_available;
use trout_verify::{ObligationResult, VerificationReport};

/// An accepted resolution and the `trout.lock` it replaces, if there was one.
pub(crate) struct Accepted {
    pub ws: ResolvedWorkspace,
    pub prev_lock: Option<Lockfile>,
}

/// Resolves for a new lock and accepts the result only after every check passes, in order:
/// resolution and materialization (without writing `trout.lock`), the checker, the record
/// comparison, and local verification of every obligation of every registry package that
/// is new or changed compared with the existing `trout.lock`. The caller writes the lock
/// afterwards.
pub(crate) fn resolve_and_accept(
    manifest_path: &Path,
    mut opts: ResolveOptions,
) -> Result<Accepted, String> {
    opts.write_lock = false;
    opts.relock = true;
    crate::registry_backend::with_registry(&mut opts);
    let ws = resolve_workspace(manifest_path, &opts).map_err(|e| e.to_string())?;
    let prev_lock = match fs::read_to_string(&ws.lockfile_path) {
        Ok(text) => Some(Lockfile::parse_toml(&text).map_err(|e| e.to_string())?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!(
                "failed reading `{}`: {e}",
                ws.lockfile_path.display()
            ));
        }
    };
    let registry_pkgs: BTreeSet<&str> = ws
        .packages
        .values()
        .filter(|p| p.registry.is_some())
        .map(|p| p.name.as_str())
        .collect();
    if registry_pkgs.is_empty() {
        return Ok(Accepted { ws, prev_lock });
    }
    let mut dbs = Vec::new();
    for member in &ws.member_names {
        let proj = ws.project_for_member(member).map_err(|e| e.to_string())?;
        let mut db = TroutDb::new();
        db.set_resolved_project(proj);
        let checked = db.check(CheckOptions::default());
        if !checked.diagnostics.is_empty() {
            return Err(checked
                .diagnostics
                .iter()
                .map(|d| format!("{} [{}] {}: {}", d.severity, d.code, d.symbol, d.message))
                .collect::<Vec<_>>()
                .join("\n"));
        }
        dbs.push(db);
    }
    crate::registry_backend::compare_registry_packages(&ws.packages, opts.registry.as_ref())
        .map_err(|e| e.to_string())?;

    let mut pending: BTreeSet<&str> = registry_pkgs
        .iter()
        .copied()
        .filter(|name| registry_selection_changed(&ws.packages[*name], prev_lock.as_ref()))
        .collect();
    for db in &mut dbs {
        let in_db: BTreeSet<&str> = db
            .files()
            .iter()
            .filter_map(|f| f.package_id.as_deref())
            .filter_map(|id| pending.get(id).copied())
            .collect();
        if in_db.is_empty() {
            continue;
        }
        verify_registry_packages(db, &in_db, &registry_pkgs, &ws.packages)
            .map_err(|e| e.to_string())?;
        pending.retain(|name| !in_db.contains(name));
    }
    ensure_none_pending(&pending).map_err(|e| e.to_string())?;
    Ok(Accepted { ws, prev_lock })
}

/// Whether `pkg`, a registry package, is selected at a release `prev_lock` does not pin.
fn registry_selection_changed(pkg: &ResolvedPackage, prev_lock: Option<&Lockfile>) -> bool {
    match prev_lock.and_then(|l| l.find_package(&pkg.name)) {
        None => true,
        Some(locked) => {
            locked.version != pkg.version.to_string() || locked.registry != pkg.registry
        }
    }
}

/// E0177 for a registry package that needed verification but whose sources no member
/// loaded: it was never verified, so it is not accepted.
fn ensure_none_pending(pending: &BTreeSet<&str>) -> Result<(), ManifestError> {
    match pending.first() {
        None => Ok(()),
        Some(name) => Err(ManifestError {
            code: "E0177",
            message: format!(
                "registry package `{name}` failed local verification: no workspace member loads its sources, so its obligations were never verified"
            ),
        }),
    }
}

/// Runs the local verifier over `db` and fails unless every obligation-bearing function of
/// the registry packages `pkgs` has a proven report. Shipped proofs of registry packages
/// (`proofs/*.alethe`) are never used: their roots are left out of bundle checking.
fn verify_registry_packages(
    db: &mut TroutDb,
    pkgs: &BTreeSet<&str>,
    registry_pkgs: &BTreeSet<&str>,
    packages: &BTreeMap<String, ResolvedPackage>,
) -> Result<(), ManifestError> {
    let files = db.files();
    let trusted_unverified: BTreeSet<&str> = pkgs
        .iter()
        .copied()
        .filter(|p| {
            db.package_policy
                .packages
                .get(*p)
                .is_some_and(|dp| dp.trusted_unverified)
        })
        .collect();
    let declared_unverified: BTreeMap<&str, Vec<String>> = pkgs
        .iter()
        .map(|p| {
            let list = packages
                .get(*p)
                .and_then(|rp| rp.declared.as_ref())
                .map(|d| d.unverified.clone())
                .unwrap_or_default();
            (*p, list)
        })
        .collect();
    let obligations =
        registry_obligations(&files, pkgs, &trusted_unverified, &declared_unverified)?;
    db.package_roots
        .retain(|name, _| !registry_pkgs.contains(name.as_str()));
    let reports = crate::verify_with_cache(db);
    check_coverage(&obligations, &reports)
}

/// Where a verified symbol comes from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SymbolOwner {
    package: String,
    module: String,
    symbol: String,
}

/// The verifier symbols that must be proven, by owner, and every other function symbol in
/// the files (code of the root, path dependencies or unchanged registry packages).
#[derive(Debug, Default)]
struct Obligations {
    owned: BTreeMap<String, SymbolOwner>,
    others: BTreeSet<String>,
}

/// The obligation-bearing functions of packages `pkgs` in `files`, named as the verifier
/// names them. Functions the verifier skips must be accounted for:
/// - an `@unverified` function needs the root's `[trust].unverified` for its package and
///   must be listed in the record's `unverified`;
/// - an `@test` or `@sim_test` function must be private and not referenced from any
///   non-test function, or it is refused (it would run unverified in non-test code).
fn registry_obligations(
    files: &[SourceFile],
    pkgs: &BTreeSet<&str>,
    trusted_unverified: &BTreeSet<&str>,
    declared_unverified: &BTreeMap<&str, Vec<String>>,
) -> Result<Obligations, ManifestError> {
    let mut obligations = Obligations::default();
    let mut non_test_bodies: Option<String> = None;
    for file in files {
        let pkg = file.package_id.as_deref().filter(|p| pkgs.contains(p));
        for item in &file.items {
            let skipped = skip_kind(&item.attrs);
            let mut names: Vec<(String, Option<&'static str>)> = Vec::new();
            match &item.kind {
                TopItemKind::Fn(decl) => names.push((decl.sig.name.clone(), skipped)),
                TopItemKind::Impl(imp) => {
                    let sp = imp.path.display_str();
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(decl) = &m.kind {
                            let member_skip = skipped.or_else(|| {
                                m.attrs
                                    .iter()
                                    .any(|a| a.name == "unverified")
                                    .then_some("unverified")
                            });
                            names.push((format!("{sp}::{}", decl.sig.name), member_skip));
                        }
                    }
                }
                _ => continue,
            }
            for (name, skip) in names {
                let Some(pkg) = pkg else {
                    obligations.others.insert(name);
                    continue;
                };
                let owner = owner(pkg, &name);
                match skip {
                    None => {
                        obligations.owned.insert(name, owner);
                    }
                    Some("unverified") => {
                        let listed = declared_unverified.get(pkg).is_some_and(|list| {
                            list.iter().any(|d| unverified_name_matches(d, &owner))
                        });
                        if !trusted_unverified.contains(pkg) || !listed {
                            return Err(not_verified(
                                &owner,
                                "is `@unverified` without the root's `[trust].unverified` for the package and a matching entry in the record's `unverified`",
                            ));
                        }
                    }
                    Some(_) => {
                        let bodies =
                            non_test_bodies.get_or_insert_with(|| non_test_fn_bodies(files));
                        if item.is_pub || bodies.contains(&format!("{name:?}")) {
                            return Err(not_verified(
                                &owner,
                                "is a test function reachable from non-test code",
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(obligations)
}

/// Why the verifier skips an item with these attributes, if it does.
fn skip_kind(attrs: &[Attr]) -> Option<&'static str> {
    if attrs.iter().any(|a| a.name == "unverified") {
        Some("unverified")
    } else if attrs
        .iter()
        .any(|a| a.name == "test" || a.name == "sim_test")
    {
        Some("test")
    } else {
        None
    }
}

/// The debug form of every non-test function body in `files`: any reference to a function
/// by name appears in it as a quoted string.
fn non_test_fn_bodies(files: &[SourceFile]) -> String {
    let mut out = String::new();
    for file in files {
        for item in &file.items {
            if skip_kind(&item.attrs) == Some("test") {
                continue;
            }
            match &item.kind {
                TopItemKind::Fn(decl) => out.push_str(&format!("{:?}", decl.body)),
                TopItemKind::Impl(imp) => {
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(decl) = &m.kind {
                            out.push_str(&format!("{:?}", decl.body));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// The package, module and readable symbol of the verifier symbol `name` in `pkg`.
fn owner(pkg: &str, name: &str) -> SymbolOwner {
    let shown = display_pkg_symbol(name, Some(pkg));
    let (module, symbol) = shown
        .rsplit_once("::")
        .map(|(m, s)| (m.to_string(), s.to_string()))
        .unwrap_or_else(|| (pkg.to_string(), shown.clone()));
    SymbolOwner {
        package: pkg.to_string(),
        module,
        symbol,
    }
}

/// Whether the record's `unverified` entry `declared` (named as in the package's own
/// build) names `owner`'s function.
fn unverified_name_matches(declared: &str, owner: &SymbolOwner) -> bool {
    let full = format!("{}::{}", owner.module, owner.symbol);
    let local = full
        .strip_prefix(&format!("{}::", owner.package))
        .unwrap_or(&full);
    declared == owner.symbol || declared == local || declared == full
}

/// Fails unless every owned symbol has a report and every report for an owned symbol is
/// proven. A non-proven report that belongs to no known function is refused too: it cannot
/// be shown not to belong to a registry package.
fn check_coverage(
    obligations: &Obligations,
    reports: &[VerificationReport],
) -> Result<(), ManifestError> {
    let mut reported = BTreeSet::new();
    let mut failures: Vec<(&SymbolOwner, &VerificationReport)> = Vec::new();
    for report in reports {
        if let Some(owner) = obligations.owned.get(&report.symbol) {
            reported.insert(report.symbol.as_str());
            if !report.overall.is_proven() {
                failures.push((owner, report));
            }
        } else if !obligations.others.contains(&report.symbol) && !report.overall.is_proven() {
            return Err(ManifestError {
                code: "E0177",
                message: format!(
                    "registry packages failed local verification: the {} report for `{}` belongs to no known function, so it cannot be shown not to belong to a registry package",
                    report.overall.tag(),
                    report.symbol
                ),
            });
        }
    }
    failures.sort_by(|a, b| a.0.cmp(b.0));
    if let Some((owner, report)) = failures.first() {
        return Err(obligation_failure(owner, report));
    }
    if let Some((_, owner)) = obligations
        .owned
        .iter()
        .find(|(name, _)| !reported.contains(name.as_str()))
    {
        return Err(not_verified(owner, "has no verification report"));
    }
    Ok(())
}

/// E0177 naming the package, module and symbol.
fn not_verified(owner: &SymbolOwner, why: &str) -> ManifestError {
    let SymbolOwner {
        package,
        module,
        symbol,
    } = owner;
    ManifestError {
        code: "E0177",
        message: format!(
            "registry package `{package}` failed local verification: module `{module}`, symbol `{symbol}` {why}"
        ),
    }
}

/// The failure for a non-proven report: the cvc5-missing diagnostic (E0178) when Tier 0
/// left the obligation undecided and no cvc5 is installed, otherwise E0177. Both name the
/// package, module, symbol and obligation.
fn obligation_failure(owner: &SymbolOwner, report: &VerificationReport) -> ManifestError {
    let obligation = report.obligations.iter().find(|o| !o.status.is_proven());
    let (code, kind, message, status) = match obligation {
        Some(ob) => (ob.code, ob.kind, ob.message.as_str(), &ob.status),
        None => ("-", "verdict", "", &report.overall),
    };
    let SymbolOwner {
        package,
        module,
        symbol,
    } = owner;
    if obligation.is_some_and(needs_tier1) && !cvc5_available() {
        return ManifestError {
            code: "E0178",
            message: format!(
                "{}: required to verify registry package `{package}` (module `{module}`, symbol `{symbol}`, obligation {code} ({kind}))",
                crate::publish_cmd::CVC5_MISSING
            ),
        };
    }
    let detail = if message.is_empty() {
        String::new()
    } else {
        format!(": {message}")
    };
    ManifestError {
        code: "E0177",
        message: format!(
            "registry package `{package}` failed local verification: module `{module}`, symbol `{symbol}`, obligation {code} ({kind}) is {}{detail}",
            status.tag()
        ),
    }
}

/// An obligation that Tier 0 left undecided and only Tier 1 (cvc5) can decide.
fn needs_tier1(ob: &ObligationResult) -> bool {
    ob.code == "V0402" && matches!(ob.status, ProofStatus::Unknown { .. })
}

/// The canonical `trout.toml` path a pending edit of `manifest_path` replaces, for
/// `ResolveOptions::manifest_override`.
pub(crate) fn manifest_override(
    manifest_path: &Path,
    text: &str,
) -> Result<(PathBuf, String), String> {
    let dir = manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dir = dir
        .canonicalize()
        .map_err(|e| format!("cannot locate `{}`: {e}", manifest_path.display()))?;
    Ok((dir.join("trout.toml"), text.to_string()))
}

/// Writes `trout.lock` by atomic replace.
pub(crate) fn write_lock(ws: &ResolvedWorkspace) -> Result<(), String> {
    write_atomic(&ws.lockfile_path, ws.lockfile.to_toml().as_bytes())
        .map_err(|e| format!("failed writing `{}`: {e}", ws.lockfile_path.display()))
}

/// Writes the edited `trout.toml` and then `trout.lock`, each by atomic replace. If the
/// lock cannot be written, `trout.toml` is restored to `orig_toml`.
pub(crate) fn commit_manifest_and_lock(
    manifest_path: &Path,
    updated_toml: &str,
    orig_toml: &str,
    ws: &ResolvedWorkspace,
) -> Result<(), String> {
    commit_two(
        (manifest_path, updated_toml.as_bytes(), orig_toml.as_bytes()),
        (&ws.lockfile_path, ws.lockfile.to_toml().as_bytes()),
        write_atomic,
    )
}

/// Writes `first` (path, new, original) then `second` (path, new) through `write`. When
/// the second write fails, the first file is restored to its original bytes.
fn commit_two(
    first: (&Path, &[u8], &[u8]),
    second: (&Path, &[u8]),
    mut write: impl FnMut(&Path, &[u8]) -> io::Result<()>,
) -> Result<(), String> {
    let (first_path, first_new, first_orig) = first;
    let (second_path, second_new) = second;
    write(first_path, first_new)
        .map_err(|e| format!("failed writing `{}`: {e}", first_path.display()))?;
    if let Err(e) = write(second_path, second_new) {
        let mut msg = format!("failed writing `{}`: {e}", second_path.display());
        if let Err(r) = write(first_path, first_orig) {
            msg.push_str(&format!(
                "; restoring `{}` also failed: {r}",
                first_path.display()
            ));
        }
        return Err(msg);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use trout_kernel::{ProofTier, ValidatedCounterexample};
    use trout_syntax::parse_source;

    fn file(pkg: Option<&str>, src: &str) -> SourceFile {
        let mut f = parse_source(src).unwrap();
        f.package_id = pkg.map(str::to_string);
        f
    }

    fn report(symbol: &str, overall: ProofStatus) -> VerificationReport {
        VerificationReport {
            symbol: symbol.into(),
            spec_closure_hash: String::new(),
            obligations: vec![],
            overall,
        }
    }

    fn proven() -> ProofStatus {
        ProofStatus::Proven {
            cert_hash: String::new(),
            tier: ProofTier::Tier0Builtin,
            cache_key: String::new(),
        }
    }

    fn refuted() -> ProofStatus {
        ProofStatus::Refuted {
            counterexample: ValidatedCounterexample {
                validated: true,
                inputs: BTreeMap::new(),
                observed: BTreeMap::new(),
                expected: BTreeMap::new(),
            },
        }
    }

    fn obligations(files: &[SourceFile]) -> Result<Obligations, ManifestError> {
        registry_obligations(
            files,
            &BTreeSet::from(["dep"]),
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
    }

    const DEP: &str = "pub fn f() -> i64 {\n    1\n}\n\npub fn g() -> i64 {\n    2\n}\n";

    #[test]
    fn a_registry_symbol_without_a_report_fails() {
        let files = [file(Some("dep"), DEP)];
        let obl = obligations(&files).unwrap();
        let err = check_coverage(&obl, &[report("f", proven())]).unwrap_err();
        assert_eq!(err.code, "E0177", "{err}");
        assert!(
            err.message
                .contains("symbol `g` has no verification report"),
            "{err}"
        );
        check_coverage(&obl, &[report("f", proven()), report("g", proven())]).unwrap();
    }

    #[test]
    fn non_proven_reports_fail_unless_they_belong_to_other_code() {
        let files = [
            file(Some("dep"), DEP),
            file(None, "pub fn root_fn() -> i64 {\n    3\n}\n"),
        ];
        let obl = obligations(&files).unwrap();
        let ok = [report("f", proven()), report("g", proven())];
        // The root's own failure is not the registry package's.
        let mut with_root = ok.to_vec();
        with_root.push(report("root_fn", refuted()));
        check_coverage(&obl, &with_root).unwrap();
        // A failure nobody owns is refused.
        let mut stray = ok.to_vec();
        stray.push(report("dep::proofs", refuted()));
        let err = check_coverage(&obl, &stray).unwrap_err();
        assert!(
            err.message.contains("belongs to no known function"),
            "{err}"
        );
        // A second, failing report for a registry symbol is not hidden by a proven one.
        let mut twice = ok.to_vec();
        twice.push(report("g", refuted()));
        let err = check_coverage(&obl, &twice).unwrap_err();
        assert!(err.message.contains("symbol `g`"), "{err}");
    }

    #[test]
    fn pending_package_never_verified_fails() {
        ensure_none_pending(&BTreeSet::new()).unwrap();
        let err = ensure_none_pending(&BTreeSet::from(["dep"])).unwrap_err();
        assert_eq!(err.code, "E0177");
        assert!(err.message.contains("registry package `dep`"), "{err}");
        assert!(err.message.contains("never verified"), "{err}");
    }

    #[test]
    fn unverified_functions_need_trust_and_the_record() {
        let src = "@unverified\npub fn raw() -> i64 {\n    1\n}\n";
        let files = [file(Some("dep"), src)];
        let pkgs = BTreeSet::from(["dep"]);
        let listed = BTreeMap::from([("dep", vec!["raw".to_string()])]);
        let trusted = BTreeSet::from(["dep"]);
        let none = BTreeSet::new();
        let err = registry_obligations(&files, &pkgs, &none, &listed).unwrap_err();
        assert!(err.message.contains("`@unverified`"), "{err}");
        let err = registry_obligations(&files, &pkgs, &trusted, &BTreeMap::new()).unwrap_err();
        assert!(err.message.contains("symbol `raw`"), "{err}");
        let obl = registry_obligations(&files, &pkgs, &trusted, &listed).unwrap();
        assert!(obl.owned.is_empty());
    }

    #[test]
    fn reachable_or_public_test_functions_are_refused() {
        let private_unused = "@test\nfn t() -> i64 {\n    1\n}\n";
        assert!(obligations(&[file(Some("dep"), private_unused)]).is_ok());

        let public = "@test\npub fn t() -> i64 {\n    1\n}\n";
        let err = obligations(&[file(Some("dep"), public)]).unwrap_err();
        assert!(err.message.contains("test function reachable"), "{err}");

        let called = "@test\nfn t() -> i64 {\n    1\n}\n\npub fn f() -> i64 {\n    t()\n}\n";
        let err = obligations(&[file(Some("dep"), called)]).unwrap_err();
        assert!(err.message.contains("symbol `t`"), "{err}");
    }

    #[test]
    fn failed_lock_write_restores_the_manifest() {
        let manifest = Path::new("/ws/trout.toml");
        let lock = Path::new("/ws/trout.lock");
        let mut writes: Vec<(PathBuf, Vec<u8>)> = Vec::new();
        let err = commit_two((manifest, b"new", b"orig"), (lock, b"lock"), |p, b| {
            writes.push((p.to_path_buf(), b.to_vec()));
            if p == lock {
                Err(io::Error::other("disk full"))
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert!(
            err.contains("trout.lock") && err.contains("disk full"),
            "{err}"
        );
        assert_eq!(
            writes,
            vec![
                (manifest.to_path_buf(), b"new".to_vec()),
                (lock.to_path_buf(), b"lock".to_vec()),
                (manifest.to_path_buf(), b"orig".to_vec()),
            ]
        );

        let mut writes = Vec::new();
        commit_two((manifest, b"new", b"orig"), (lock, b"lock"), |p, _| {
            writes.push(p.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert_eq!(writes, vec![manifest.to_path_buf(), lock.to_path_buf()]);
    }
}
