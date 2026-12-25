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
use trout_syntax::ast::{Attr, ImplMemberKind, SourceFile, SpecMemberKind, TopItemKind};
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
    opts: ResolveOptions,
) -> Result<Accepted, String> {
    accept_resolution(manifest_path, opts).map_err(|e| e.to_string())
}

/// Why [`accept_resolution`] refused: a resolver, registry or verification error with its
/// stable code, or checker diagnostics and other failures without one.
pub(crate) enum AcceptError {
    Coded(ManifestError),
    Other(String),
}

impl std::fmt::Display for AcceptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Coded(e) => e.fmt(f),
            Self::Other(message) => f.write_str(message),
        }
    }
}

/// [`resolve_and_accept`], keeping the code of a coded failure so callers can classify it.
pub(crate) fn accept_resolution(
    manifest_path: &Path,
    mut opts: ResolveOptions,
) -> Result<Accepted, AcceptError> {
    opts.write_lock = false;
    opts.relock = true;
    crate::registry_backend::with_registry(&mut opts, manifest_path);
    let ws = resolve_workspace(manifest_path, &opts).map_err(AcceptError::Coded)?;
    let prev_lock = match fs::read_to_string(&ws.lockfile_path) {
        Ok(text) => Some(Lockfile::parse_toml(&text).map_err(AcceptError::Coded)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(AcceptError::Other(format!(
                "failed reading `{}`: {e}",
                ws.lockfile_path.display()
            )));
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
        let proj = ws.project_for_member(member).map_err(AcceptError::Coded)?;
        let mut db = TroutDb::new();
        db.set_resolved_project(proj);
        let checked = db.check(CheckOptions::default());
        if !checked.diagnostics.is_empty() {
            return Err(AcceptError::Other(
                checked
                    .diagnostics
                    .iter()
                    .map(|d| format!("{} [{}] {}: {}", d.severity, d.code, d.symbol, d.message))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ));
        }
        dbs.push(db);
    }
    crate::registry_backend::compare_registry_packages(
        &ws.packages,
        opts.registry.as_ref(),
        opts.cache_dir.as_deref(),
    )
    .map_err(AcceptError::Coded)?;

    let mut pending = needs_verification(&ws.packages, &registry_pkgs, prev_lock.as_ref());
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
        verify_registry_packages(db, &in_db, &ws.packages).map_err(AcceptError::Coded)?;
        pending.retain(|name| !in_db.contains(name));
    }
    ensure_none_pending(&pending).map_err(AcceptError::Coded)?;
    Ok(Accepted { ws, prev_lock })
}

/// The registry packages to verify: every registry package that changed compared with
/// `prev_lock`, or whose resolved dependency edges differ from those the lock recorded,
/// and every registry package that transitively depends on any changed package (path and
/// git packages included). A caller's proofs rest on its callees' specs, so a dependent is
/// re-verified whenever anything below it changed.
fn needs_verification<'a>(
    packages: &'a BTreeMap<String, ResolvedPackage>,
    registry_pkgs: &BTreeSet<&'a str>,
    prev_lock: Option<&Lockfile>,
) -> BTreeSet<&'a str> {
    let mut changed: BTreeSet<&str> = packages
        .values()
        .filter(|p| package_changed(p, prev_lock))
        .map(|p| p.name.as_str())
        .collect();
    let mut dependents: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for pkg in packages.values() {
        for dep in pkg.dep_aliases.values() {
            dependents
                .entry(dep.as_str())
                .or_default()
                .insert(pkg.name.as_str());
        }
    }
    let mut stack: Vec<&str> = changed.iter().copied().collect();
    while let Some(name) = stack.pop() {
        for up in dependents.get(name).into_iter().flatten() {
            if changed.insert(up) {
                stack.push(up);
            }
        }
    }
    changed
        .into_iter()
        .filter(|name| registry_pkgs.contains(name))
        .collect()
}

/// Whether `pkg` differs from its `prev_lock` entry: no entry, another version, revision,
/// registry pin, source or spec closure, or (for a registry package) other dependency edges.
fn package_changed(pkg: &ResolvedPackage, prev_lock: Option<&Lockfile>) -> bool {
    let Some(locked) = prev_lock.and_then(|l| l.find_package(&pkg.name)) else {
        return true;
    };
    let mut locked_deps = locked.dependencies.clone();
    locked_deps.sort();
    let mut deps = pkg.dependencies.clone();
    deps.sort();
    locked.version != pkg.version.to_string()
        || locked.rev != pkg.rev
        || locked.registry != pkg.registry
        || locked.source_hash != pkg.source_hash
        || locked.spec_closure_hash != pkg.spec_closure_hash
        || (pkg.registry.is_some() && locked_deps != deps)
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
/// (`proofs/*.alethe`) are never used: `TroutDb` leaves their roots out of bundle checking
/// (`trout_db::bundle_package_roots`).
fn verify_registry_packages(
    db: &mut TroutDb,
    pkgs: &BTreeSet<&str>,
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
    /// Specs defined or implemented by the packages, with the package: a spec-gap report
    /// (`spec_member_missing`, `spec_signature_missing`) for one of them always refuses.
    spec_scopes: BTreeMap<String, String>,
    /// Specs defined or implemented only outside the registry packages.
    non_registry_specs: BTreeSet<String>,
}

/// Obligation kinds of the verifier's spec-gap reports.
const SPEC_GAP_KINDS: &[&str] = &["spec_member_missing", "spec_signature_missing"];

/// The obligation-bearing functions of packages `pkgs` in `files`, named as the verifier
/// names them. Functions the verifier skips must be accounted for:
/// - an `@unverified` function needs the root's `[trust].unverified` for its package and
///   must be listed in the record's `unverified`;
/// - an `@test` or `@sim_test` function, or a member of a test impl or a test member, needs
///   no proven report: non-test builds strip it (`trout_check::strip_test_items`) and the
///   checker (E0318) refuses any reference to it from non-test code.
///   It must not be `pub`, since that would expose it to dependents' test code.
fn registry_obligations(
    files: &[SourceFile],
    pkgs: &BTreeSet<&str>,
    trusted_unverified: &BTreeSet<&str>,
    declared_unverified: &BTreeMap<&str, Vec<String>>,
) -> Result<Obligations, ManifestError> {
    let mut obligations = Obligations::default();
    // Every spec's function names, and the specs the packages define.
    let mut spec_fns: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in files {
        let pkg = file.package_id.as_deref().filter(|p| pkgs.contains(p));
        for item in &file.items {
            if let TopItemKind::Spec(sp) = &item.kind {
                let name = sp.path.display_str();
                for m in &sp.members {
                    if let SpecMemberKind::FnSig(sig) = &m.kind {
                        spec_fns
                            .entry(name.clone())
                            .or_default()
                            .push(sig.name.clone());
                    }
                }
                match pkg {
                    Some(pkg) => {
                        obligations.spec_scopes.insert(name, pkg.to_string());
                    }
                    None => {
                        obligations.non_registry_specs.insert(name);
                    }
                }
            }
        }
    }
    // Spec functions a package's impls must implement, and the members exempted as
    // trusted `@unverified` code.
    // (member symbol of each spec function in a package's non-test impl, package)
    let mut implemented_specs: Vec<(String, String)> = Vec::new();
    let mut exempt: BTreeSet<String> = BTreeSet::new();
    for file in files {
        let pkg = file.package_id.as_deref().filter(|p| pkgs.contains(p));
        for item in &file.items {
            if let (Some(pkg), TopItemKind::Impl(imp)) = (pkg, &item.kind) {
                let sp = imp.path.display_str();
                if let Some(fns) = spec_fns.get(&sp) {
                    if !trout_check::is_test_attrs(&item.attrs) {
                        for f in fns {
                            let symbol = trout_check::callable_keys::member_symbol(imp, f);
                            implemented_specs.push((symbol, pkg.to_string()));
                        }
                    }
                    obligations.spec_scopes.insert(sp, pkg.to_string());
                }
            }
            let skipped = skip_kind(&item.attrs);
            // (verifier symbol, why the verifier skips it, whether it is `pub`)
            let mut names: Vec<(String, Option<&'static str>, bool)> = Vec::new();
            match &item.kind {
                TopItemKind::Fn(decl) => names.push((decl.sig.name.clone(), skipped, item.is_pub)),
                TopItemKind::Impl(imp) => {
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(decl) = &m.kind {
                            let member_skip = skipped.or_else(|| skip_kind(&m.attrs));
                            names.push((
                                trout_check::callable_keys::member_symbol(imp, &decl.sig.name),
                                member_skip,
                                m.is_pub,
                            ));
                        }
                    }
                }
                _ => continue,
            }
            for (name, skip, is_pub) in names {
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
                        exempt.insert(name);
                    }
                    Some(_) => {
                        if is_pub {
                            return Err(not_verified(
                                &owner,
                                "is a public `@test` / `@sim_test` item, which exposes unverified test code to dependents",
                            ));
                        }
                        obligations.others.insert(name);
                    }
                }
            }
        }
    }
    let scoped = obligations.spec_scopes.clone();
    obligations
        .non_registry_specs
        .retain(|s| !scoped.contains_key(s));
    // Every function of a spec a package implements is that package's obligation, whatever
    // test code is named like it: an omitted one gets a spec-gap report, never a pass.
    for (name, pkg) in implemented_specs {
        if !exempt.contains(&name) {
            let owner = owner(&pkg, &name);
            obligations.owned.insert(name, owner);
        }
    }
    Ok(obligations)
}

/// Why the verifier skips an item with these attributes, if it does. Both cases come from
/// trout-check's single definition: test code (`is_test_attrs`) is also stripped from
/// non-test builds, so it is exempt; `@unverified` code is compiled and needs trust.
fn skip_kind(attrs: &[Attr]) -> Option<&'static str> {
    if !trout_check::verifier_skips(attrs) {
        None
    } else if trout_check::is_test_attrs(attrs) {
        Some("test")
    } else {
        Some("unverified")
    }
}

/// `name` (a verifier symbol of package `pkg`) as `pkg`'s own build names it: each
/// `::`-separated part decoded, and `pkg`'s own prefix dropped from each. A spec impl's
/// member `pkg__…__A::pkg__…__Scorer::score` is `A::Scorer::score`, as the trust audit and
/// so the release record name it.
fn local_symbol(pkg: &str, name: &str) -> String {
    let own = format!("{pkg}::");
    name.split("::")
        .map(|part| {
            let shown = display_pkg_symbol(part, None);
            shown
                .strip_prefix(&own)
                .map_or_else(|| shown.clone(), str::to_string)
        })
        .collect::<Vec<_>>()
        .join("::")
}

/// The package, module and readable symbol of the verifier symbol `name` in `pkg`.
fn owner(pkg: &str, name: &str) -> SymbolOwner {
    let shown = format!("{pkg}::{}", local_symbol(pkg, name));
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

/// Whether the record's `unverified` entry `declared` names `owner`'s function exactly.
/// Records name functions as the package's own build does: module-qualified relative to
/// the package (`raw` in its root module, `Counter::bump` for an impl member,
/// `A::Scorer::score` for a member of `impl Scorer for A`).
fn unverified_name_matches(declared: &str, owner: &SymbolOwner) -> bool {
    let full = format!("{}::{}", owner.module, owner.symbol);
    let local = full
        .strip_prefix(&format!("{}::", owner.package))
        .unwrap_or(&full);
    declared == local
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
    // A spec gap always refuses, even when its symbol is also the name of some test code,
    // unless its spec (carried on the report, never parsed from the symbol) is known to
    // belong to code outside the registry packages only.
    for report in reports {
        let gap = !report.overall.is_proven()
            && report
                .obligations
                .iter()
                .any(|o| SPEC_GAP_KINDS.contains(&o.kind));
        if !gap {
            continue;
        }
        let spec = report.spec_gap.as_deref();
        if let Some(pkg) = spec.and_then(|s| obligations.spec_scopes.get(s)) {
            return Err(obligation_failure(&owner(pkg, &report.symbol), report));
        }
        if !spec.is_some_and(|s| obligations.non_registry_specs.contains(s)) {
            return Err(ManifestError {
                code: "E0177",
                message: format!(
                    "registry packages failed local verification: the spec-gap report for `{}` names no spec outside the registry packages, so it cannot be shown not to belong to one",
                    report.symbol
                ),
            });
        }
    }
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
    use trout_check::pkg::qualified_pkg_symbol;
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
            spec_gap: None,
            package: String::new(),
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

    /// The exemption for test code is exactly what lowering strips and the verifier skips:
    /// every exempt symbol is absent from the verifier's reports and from a non-test build,
    /// and every symbol the verifier reports on (other than `@unverified`) is an obligation.
    #[test]
    fn test_exemption_matches_what_lowering_strips_and_the_verifier_skips() {
        let src = "struct S {\n    v: i64,\n}\n\n\
                   impl S {\n    fn get(self) -> i64 {\n        self.v\n    }\n\n    \
                   @test\n    fn peek(self) -> i64 {\n        self.v\n    }\n\n    \
                   @sim_test\n    fn poke(self) -> i64 {\n        self.v\n    }\n}\n\n\
                   @test\nimpl S {\n    fn probe(self) -> i64 {\n        self.v\n    }\n}\n\n\
                   @test\nfn tst() -> i64 {\n    let s = S { v: 1 }\n    s.peek() + s.poke() + s.probe()\n}\n\n\
                   @unverified\nfn raw() -> i64 {\n    2\n}\n\n\
                   pub fn f() -> i64 {\n    let s = S { v: 3 }\n    s.get() + raw()\n}\n";
        let files = [file(Some("dep"), src)];
        let obl = registry_obligations(
            &files,
            &BTreeSet::from(["dep"]),
            &BTreeSet::from(["dep"]),
            &BTreeMap::from([("dep", vec!["raw".to_string()])]),
        )
        .unwrap();
        let owned: BTreeSet<&str> = obl.owned.keys().map(String::as_str).collect();
        assert_eq!(owned, BTreeSet::from(["S::get", "f"]));
        let exempt: BTreeSet<&str> = obl.others.iter().map(String::as_str).collect();
        assert_eq!(
            exempt,
            BTreeSet::from(["S::peek", "S::poke", "S::probe", "tst"])
        );

        let reported: BTreeSet<String> =
            trout_verify::verify_workspace(&files, &[], &trout_check::VerifierPolicy::default())
                .into_iter()
                .map(|r| r.symbol)
                .collect();
        let reported: BTreeSet<&str> = reported.iter().map(String::as_str).collect();
        assert_eq!(reported, BTreeSet::from(["S::get", "f"]));

        let compiled = trout_mir::lower_to_mir("m", &files, &BTreeMap::new()).unwrap();
        let with_tests = trout_mir::lower_to_mir_with_tests("m", &files, &BTreeMap::new()).unwrap();
        for sym in &exempt {
            let member = sym.rsplit("::").next().unwrap();
            assert!(
                compiled
                    .functions
                    .iter()
                    .all(|f| !f.export_name.ends_with(member)),
                "exempt `{sym}` is compiled into a non-test build"
            );
            assert!(
                with_tests
                    .functions
                    .iter()
                    .any(|f| f.export_name.ends_with(member)),
                "`{sym}` is missing from the test build"
            );
        }
        for sym in ["get", "trout_f", "raw"] {
            assert!(
                compiled
                    .functions
                    .iter()
                    .any(|f| f.export_name.ends_with(sym)),
                "`{sym}` is missing from the non-test build"
            );
        }
    }

    #[test]
    fn private_test_code_needs_no_report_and_public_test_code_is_refused() {
        // A private test function, a mangled one, and the members of a test impl.
        let mangled = format!(
            "@sim_test\nfn {}() -> i64 {{\n    1\n}}\n",
            qualified_pkg_symbol("dep", "s")
        );
        let private = "@test\nfn t() -> i64 {\n    1\n}\n\nstruct S {\n    v: i64,\n}\n\n\
                       @test\nimpl S {\n    fn get(self) -> i64 {\n        self.v\n    }\n}\n\n\
                       impl S {\n    @test\n    fn probe(self) -> i64 {\n        self.v\n    }\n}\n";
        let files = [file(Some("dep"), private), file(Some("dep"), &mangled)];
        let obl = obligations(&files).unwrap();
        assert!(obl.owned.is_empty(), "{:?}", obl.owned);
        check_coverage(&obl, &[]).unwrap();
        // A failing report for test code is not the package's obligation.
        check_coverage(&obl, &[report("S::probe", refuted())]).unwrap();

        for public in [
            "@test\npub fn t() -> i64 {\n    1\n}\n".to_string(),
            format!(
                "@sim_test\npub fn {}() -> i64 {{\n    1\n}}\n",
                qualified_pkg_symbol("dep", "s")
            ),
            "struct S {\n    v: i64,\n}\n\n@test\nimpl S {\n    pub fn get(self) -> i64 {\n        self.v\n    }\n}\n".to_string(),
        ] {
            let err = obligations(&[file(Some("dep"), &public)]).unwrap_err();
            assert_eq!(err.code, "E0177");
            assert!(err.message.contains("public `@test` / `@sim_test` item"), "{err}");
            assert!(err.message.contains("registry package `dep`"), "{err}");
        }
    }

    #[test]
    fn unverified_names_must_match_the_record_exactly() {
        let owner = owner("dep", &qualified_pkg_symbol("dep::net", "raw"));
        assert!(unverified_name_matches("net::raw", &owner));
        assert!(!unverified_name_matches("raw", &owner));
        assert!(!unverified_name_matches("dep::net::raw", &owner));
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
