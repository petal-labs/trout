//! Package management CLI commands: `trout add`, `trout remove`, `trout update`,
//! `trout fetch`, and `trout vendor` (all supporting structured `--json` output).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use trout_check::pkg::{
    Lockfile, MvsMode, ResolveOptions, ResolvedPackage, ResolvedWorkspace, display_pkg_symbol,
    remove_dependency_from_toml, resolve_workspace, upsert_dependency_in_toml, vendor_workspace,
    write_atomic,
};
use trout_check::{
    AMBIENT_EFFECTS, CheckOptions, DependencySource, DependencySpec, ManifestError, TroutManifest,
};
use trout_db::TroutDb;
use trout_kernel::{JsonVal, ProofStatus};
use trout_syntax::ast::{ImplMemberKind, TopItemKind};
use trout_verify::smt::cvc5_available;
use trout_verify::{ObligationResult, VerificationReport};

fn default_manifest(explicit: Option<PathBuf>) -> PathBuf {
    let p = explicit.unwrap_or_else(|| PathBuf::from("trout.toml"));
    if p.is_dir() { p.join("trout.toml") } else { p }
}

/// Resolves with the `trout:public` registry backend. With `compare`, every registry
/// package is then compared with its signed release record.
fn resolve_with_registry(
    manifest_path: &Path,
    mut opts: ResolveOptions,
    compare: bool,
) -> Result<ResolvedWorkspace, String> {
    crate::registry_backend::with_registry(&mut opts);
    let ws = resolve_workspace(manifest_path, &opts).map_err(|e| e.to_string())?;
    if compare {
        crate::registry_backend::compare_registry_packages(&ws.packages, opts.registry.as_ref())
            .map_err(|e| e.to_string())?;
    }
    Ok(ws)
}

/// Resolves for a new lock and accepts the result only after every check passes, in order:
/// resolution and materialization (without writing `trout.lock`), the checker, the record
/// comparison, and local verification of every obligation of every registry package that
/// is new or changed compared with the existing `trout.lock`. The caller writes the lock
/// afterwards.
fn resolve_and_accept(
    manifest_path: &Path,
    mut opts: ResolveOptions,
) -> Result<ResolvedWorkspace, String> {
    opts.write_lock = false;
    opts.relock = true;
    crate::registry_backend::with_registry(&mut opts);
    let ws = resolve_workspace(manifest_path, &opts).map_err(|e| e.to_string())?;
    let prev_lock = match fs::read_to_string(&ws.lockfile_path) {
        Ok(text) => Some(Lockfile::parse_toml(&text).map_err(|e| e.to_string())?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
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
        return Ok(ws);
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
        .into_iter()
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
        verify_registry_packages(db, &in_db).map_err(|e| e.to_string())?;
        pending.retain(|name| !in_db.contains(name));
    }
    Ok(ws)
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

/// Runs the local verifier over `db` and fails unless every obligation of the registry
/// packages `pkgs` is proven. An obligation Tier 0 cannot decide fails with the
/// cvc5-missing diagnostic (E0178) when no cvc5 is installed; any other `unknown` or
/// `refuted` obligation fails with E0177. Both name the package, module, symbol and
/// obligation.
fn verify_registry_packages(db: &mut TroutDb, pkgs: &BTreeSet<&str>) -> Result<(), ManifestError> {
    let owners = registry_symbol_owners(db, pkgs);
    let reports = crate::verify_with_cache(db);
    let mut failures: Vec<(SymbolOwner, &VerificationReport)> = reports
        .iter()
        .filter(|r| !r.overall.is_proven())
        .filter_map(|r| Some((owner_of(&owners, pkgs, &r.symbol)?, r)))
        .collect();
    failures.sort_by(|a, b| a.0.cmp(&b.0));
    let Some((owner, report)) = failures.first() else {
        return Ok(());
    };
    let obligation = report.obligations.iter().find(|o| !o.status.is_proven());
    let (code, kind, message, status) = match obligation {
        Some(ob) => (ob.code, ob.kind, ob.message.as_str(), &ob.status),
        None => ("-", "cached verdict", "", &report.overall),
    };
    let SymbolOwner {
        package,
        module,
        symbol,
    } = owner;
    if obligation.is_some_and(needs_tier1) && !cvc5_available() {
        return Err(ManifestError {
            code: "E0178",
            message: format!(
                "{}: required to verify registry package `{package}` (module `{module}`, symbol `{symbol}`, obligation {code} ({kind}))",
                crate::publish_cmd::CVC5_MISSING
            ),
        });
    }
    let detail = if message.is_empty() {
        String::new()
    } else {
        format!(": {message}")
    };
    Err(ManifestError {
        code: "E0177",
        message: format!(
            "registry package `{package}` failed local verification: module `{module}`, symbol `{symbol}`, obligation {code} ({kind}) is {}{detail}",
            status.tag()
        ),
    })
}

/// An obligation that Tier 0 left undecided and only Tier 1 (cvc5) can decide.
fn needs_tier1(ob: &ObligationResult) -> bool {
    ob.code == "V0402" && matches!(ob.status, ProofStatus::Unknown { .. })
}

/// Where a verified symbol comes from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SymbolOwner {
    package: String,
    module: String,
    symbol: String,
}

/// The verifier's symbol names for the functions of packages `pkgs` in `db`, with the
/// package, module and readable symbol each belongs to.
fn registry_symbol_owners(db: &TroutDb, pkgs: &BTreeSet<&str>) -> BTreeMap<String, SymbolOwner> {
    let mut owners = BTreeMap::new();
    for file in db.files() {
        let Some(pkg) = file.package_id.as_deref().filter(|p| pkgs.contains(p)) else {
            continue;
        };
        for item in &file.items {
            let names: Vec<String> = match &item.kind {
                TopItemKind::Fn(decl) => vec![decl.sig.name.clone()],
                TopItemKind::Impl(imp) => imp
                    .members
                    .iter()
                    .filter_map(|m| match &m.kind {
                        ImplMemberKind::Fn(decl) => {
                            Some(format!("{}::{}", imp.path.display_str(), decl.sig.name))
                        }
                        _ => None,
                    })
                    .collect(),
                _ => continue,
            };
            for name in names {
                let shown = display_pkg_symbol(&name, Some(pkg));
                let (module, symbol) = shown
                    .rsplit_once("::")
                    .map(|(m, s)| (m.to_string(), s.to_string()))
                    .unwrap_or_else(|| (pkg.to_string(), shown.clone()));
                owners.insert(
                    name,
                    SymbolOwner {
                        package: pkg.to_string(),
                        module,
                        symbol,
                    },
                );
            }
        }
    }
    owners
}

/// The owner of the report for `symbol`: a function of one of `pkgs`, or a bundled proof
/// rejection reported as `<package>::<item>`.
fn owner_of(
    owners: &BTreeMap<String, SymbolOwner>,
    pkgs: &BTreeSet<&str>,
    symbol: &str,
) -> Option<SymbolOwner> {
    if let Some(owner) = owners.get(symbol) {
        return Some(owner.clone());
    }
    let (pkg, item) = symbol.split_once("::")?;
    pkgs.contains(pkg).then(|| SymbolOwner {
        package: pkg.to_string(),
        module: pkg.to_string(),
        symbol: item.to_string(),
    })
}

/// Writes `trout.lock` by atomic replace.
fn write_lock(ws: &ResolvedWorkspace) -> Result<(), String> {
    write_atomic(&ws.lockfile_path, ws.lockfile.to_toml().as_bytes())
        .map_err(|e| format!("failed writing `{}`: {e}", ws.lockfile_path.display()))
}

fn pkg_to_json(pkg: &ResolvedPackage) -> JsonVal {
    let mut o = BTreeMap::new();
    o.insert("name".into(), JsonVal::Str(pkg.name.clone()));
    o.insert("version".into(), JsonVal::Str(pkg.version.to_string()));
    o.insert("source".into(), JsonVal::Str(pkg.source_label.clone()));
    o.insert(
        "workspace_member".into(),
        JsonVal::Bool(pkg.is_workspace_member),
    );
    if let Some(rev) = &pkg.rev {
        o.insert("rev".into(), JsonVal::Str(rev.clone()));
    }
    if let Some(tag) = &pkg.tag {
        o.insert("tag".into(), JsonVal::Str(tag.clone()));
    }
    o.insert("source_hash".into(), JsonVal::Str(pkg.source_hash.clone()));
    o.insert(
        "spec_closure_hash".into(),
        JsonVal::Str(pkg.spec_closure_hash.clone()),
    );
    if let Some(pb) = &pkg.proof_bundle_hash {
        o.insert("proof_bundle_hash".into(), JsonVal::Str(pb.clone()));
    }
    o.insert(
        "allow_effects".into(),
        JsonVal::Array(
            pkg.allow_effects
                .iter()
                .cloned()
                .map(JsonVal::Str)
                .collect(),
        ),
    );
    o.insert("trusted".into(), JsonVal::Bool(pkg.trusted));
    o.insert(
        "dependencies".into(),
        JsonVal::Array(pkg.dependencies.iter().cloned().map(JsonVal::Str).collect()),
    );
    JsonVal::Object(o)
}

pub(crate) fn cmd_add(args: &[String]) -> ExitCode {
    let mut name_arg: Option<String> = None;
    let mut path_src: Option<String> = None;
    let mut git_src: Option<String> = None;
    let mut rev: Option<String> = None;
    let mut tag: Option<String> = None;
    let mut version: Option<String> = None;
    let mut package: Option<String> = None;
    let mut allow_effects: Vec<String> = Vec::new();
    let mut dev = false;
    let mut offline = false;
    let mut json = false;
    let mut manifest_arg: Option<PathBuf> = None;
    let mut cache_dir: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--path" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--path` requires a directory path");
                    return ExitCode::FAILURE;
                };
                path_src = Some(v.clone());
            }
            "--git" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--git` requires a repository URL");
                    return ExitCode::FAILURE;
                };
                git_src = Some(v.clone());
            }
            "--rev" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--rev` requires a commit SHA");
                    return ExitCode::FAILURE;
                };
                rev = Some(v.clone());
            }
            "--tag" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--tag` requires a git tag");
                    return ExitCode::FAILURE;
                };
                tag = Some(v.clone());
            }
            "--branch" => {
                eprintln!(
                    "error [E0160]: floating git `--branch` is forbidden in Trout; pin `--rev`, `--tag`, or `--version`"
                );
                return ExitCode::FAILURE;
            }
            "--version" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--version` requires a SemVer string");
                    return ExitCode::FAILURE;
                };
                version = Some(v.clone());
            }
            "--package" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--package` requires a package name");
                    return ExitCode::FAILURE;
                };
                package = Some(v.clone());
            }
            "--allow-effect" | "--allow-effects" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--allow-effect` requires an effect name");
                    return ExitCode::FAILURE;
                };
                for part in v.split(',') {
                    let eff = part.trim();
                    if !eff.is_empty() {
                        if eff != "Alloc" && !AMBIENT_EFFECTS.contains(&eff) {
                            eprintln!(
                                "error [E0149]: unknown effect `{eff}` (expected one of {})",
                                AMBIENT_EFFECTS.join(", ")
                            );
                            return ExitCode::FAILURE;
                        }
                        allow_effects.push(eff.to_string());
                    }
                }
            }
            "--dev" => dev = true,
            "--offline" => offline = true,
            "--json" => json = true,
            "--manifest" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--manifest` requires a path to `trout.toml`");
                    return ExitCode::FAILURE;
                };
                manifest_arg = Some(PathBuf::from(v));
            }
            "--cache-dir" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--cache-dir` requires a directory path");
                    return ExitCode::FAILURE;
                };
                cache_dir = Some(PathBuf::from(v));
            }
            other if other.starts_with('-') => {
                eprintln!("error: unknown flag `{other}` for `trout add`");
                return ExitCode::FAILURE;
            }
            other => {
                if name_arg.is_none() {
                    name_arg = Some(other.to_string());
                } else {
                    eprintln!("error: unexpected positional argument `{other}` for `trout add`");
                    return ExitCode::FAILURE;
                }
            }
        }
        i += 1;
    }

    let Some(raw_name) = name_arg else {
        eprintln!(
            "usage: trout add <name> [--path DIR | --git URL (--rev SHA | --tag TAG | --version VER)] [--allow-effect EFF] [--dev] [--manifest trout.toml] [--json]"
        );
        return ExitCode::FAILURE;
    };

    let (alias, inline_ver) = match raw_name.split_once('@') {
        Some((n, v)) => (n.to_string(), Some(v.to_string())),
        None => (raw_name, None),
    };
    if version.is_none() {
        version = inline_ver;
    }

    let source = match (path_src, git_src) {
        (Some(_), Some(_)) => {
            eprintln!("error [E0149]: cannot pass both `--path` and `--git`");
            return ExitCode::FAILURE;
        }
        (Some(p), None) => DependencySource::Path(p),
        (None, Some(url)) => {
            if rev.is_none() && tag.is_none() && version.is_none() {
                eprintln!(
                    "error [E0160]: `--git` dependency `{alias}` requires `--rev`, `--tag`, or `--version`"
                );
                return ExitCode::FAILURE;
            }
            DependencySource::Git { url, rev, tag }
        }
        (None, None) => {
            if version.is_none() {
                eprintln!(
                    "error [E0149]: `trout add {alias}` requires `--path`, pinned `--git`, or `--version`"
                );
                return ExitCode::FAILURE;
            }
            DependencySource::Registry {
                registry_id: trout_check::manifest::PUBLIC_REGISTRY_ID.to_string(),
            }
        }
    };

    allow_effects.sort();
    allow_effects.dedup();
    let spec = DependencySpec {
        alias: alias.clone(),
        package: package.clone(),
        version: version.clone(),
        source,
        allow_effects: allow_effects.clone(),
        line: 0,
    };

    let manifest_path = default_manifest(manifest_arg);
    let orig_toml = match fs::read_to_string(&manifest_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error reading `{}`: {e}", manifest_path.display());
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = TroutManifest::parse_toml(&orig_toml) {
        eprintln!("error: {e}");
        return ExitCode::FAILURE;
    }

    let section = if dev {
        "dev-dependencies"
    } else {
        "dependencies"
    };
    let updated_toml = upsert_dependency_in_toml(&orig_toml, section, &spec);
    if let Err(e) = TroutManifest::parse_toml(&updated_toml) {
        eprintln!("error: {e}");
        return ExitCode::FAILURE;
    }
    // The edit is resolved in memory; `trout.toml` and `trout.lock` are written together
    // only once every check has passed.
    let override_path = match manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()
    {
        Ok(dir) => dir.join("trout.toml"),
        Err(e) => {
            eprintln!("error locating `{}`: {e}", manifest_path.display());
            return ExitCode::FAILURE;
        }
    };
    let opts = ResolveOptions {
        offline,
        include_dev_deps: dev,
        cache_dir,
        force_fetch: !offline,
        manifest_override: Some((override_path, updated_toml.clone())),
        ..ResolveOptions::default()
    };
    let ws = match resolve_and_accept(&manifest_path, opts) {
        Ok(ws) => ws,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = write_atomic(&manifest_path, updated_toml.as_bytes()) {
        eprintln!("error writing `{}`: {e}", manifest_path.display());
        return ExitCode::FAILURE;
    }
    if let Err(e) = write_lock(&ws) {
        // Restore trout.toml so a failed `trout add` changes nothing.
        let restored = write_atomic(&manifest_path, orig_toml.as_bytes());
        eprintln!("error: {e}");
        if let Err(r) = restored {
            eprintln!("error restoring `{}`: {r}", manifest_path.display());
        }
        return ExitCode::FAILURE;
    }

    let target_pkg = spec.target_package_name();
    let resolved_pkg = ws.packages.get(target_pkg).or_else(|| {
        ws.packages
            .values()
            .find(|p| p.name == alias || p.dep_aliases.contains_key(&alias))
    });

    if json {
        let mut added = BTreeMap::new();
        added.insert("alias".into(), JsonVal::Str(alias.clone()));
        added.insert(
            "package".into(),
            JsonVal::Str(
                resolved_pkg
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| target_pkg.to_string()),
            ),
        );
        added.insert(
            "version".into(),
            JsonVal::Str(
                resolved_pkg
                    .map(|p| p.version.to_string())
                    .or(version)
                    .unwrap_or_default(),
            ),
        );
        added.insert(
            "source".into(),
            JsonVal::Str(
                resolved_pkg
                    .map(|p| p.source_label.clone())
                    .unwrap_or_default(),
            ),
        );
        added.insert("dev".into(), JsonVal::Bool(dev));
        added.insert(
            "allow_effects".into(),
            JsonVal::Array(allow_effects.into_iter().map(JsonVal::Str).collect()),
        );

        let mut root = BTreeMap::new();
        root.insert("ok".into(), JsonVal::Bool(true));
        root.insert(
            "manifest".into(),
            JsonVal::Str(manifest_path.display().to_string()),
        );
        root.insert(
            "lockfile".into(),
            JsonVal::Str(ws.lockfile_path.display().to_string()),
        );
        root.insert("lock_hash".into(), JsonVal::Str(ws.lockfile.lock_hash));
        root.insert(
            "resolved_count".into(),
            JsonVal::Int(ws.packages.len() as i128),
        );
        root.insert("added".into(), JsonVal::Object(added));
        println!("{}", JsonVal::Object(root).to_pretty_string());
    } else {
        println!(
            "added `{alias}` to [{section}] in {} and updated {} ({})",
            manifest_path.display(),
            ws.lockfile_path.display(),
            ws.lockfile.lock_hash
        );
    }
    ExitCode::SUCCESS
}

pub(crate) fn cmd_remove(args: &[String]) -> ExitCode {
    let mut name_arg: Option<String> = None;
    let mut dev = false;
    let mut offline = false;
    let mut json = false;
    let mut manifest_arg: Option<PathBuf> = None;
    let mut cache_dir: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dev" => dev = true,
            "--offline" => offline = true,
            "--json" => json = true,
            "--manifest" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--manifest` requires a path to `trout.toml`");
                    return ExitCode::FAILURE;
                };
                manifest_arg = Some(PathBuf::from(v));
            }
            "--cache-dir" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--cache-dir` requires a directory path");
                    return ExitCode::FAILURE;
                };
                cache_dir = Some(PathBuf::from(v));
            }
            other if other.starts_with('-') => {
                eprintln!("error: unknown flag `{other}` for `trout remove`");
                return ExitCode::FAILURE;
            }
            other => {
                if name_arg.is_none() {
                    name_arg = Some(other.to_string());
                } else {
                    eprintln!("error: unexpected argument `{other}` for `trout remove`");
                    return ExitCode::FAILURE;
                }
            }
        }
        i += 1;
    }

    let Some(alias) = name_arg else {
        eprintln!("usage: trout remove <name> [--dev] [--manifest trout.toml] [--json]");
        return ExitCode::FAILURE;
    };

    let manifest_path = default_manifest(manifest_arg);
    let orig_toml = match fs::read_to_string(&manifest_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error reading `{}`: {e}", manifest_path.display());
            return ExitCode::FAILURE;
        }
    };
    let (updated_toml, section) = match remove_dependency_from_toml(&orig_toml, &alias, dev) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = fs::write(&manifest_path, &updated_toml) {
        eprintln!("error writing `{}`: {e}", manifest_path.display());
        return ExitCode::FAILURE;
    }

    let opts = ResolveOptions {
        offline,
        cache_dir,
        write_lock: true,
        ..ResolveOptions::default()
    };
    let ws = match resolve_with_registry(&manifest_path, opts, false) {
        Ok(ws) => ws,
        Err(e) => {
            let _ = fs::write(&manifest_path, orig_toml);
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        let mut root = BTreeMap::new();
        root.insert("ok".into(), JsonVal::Bool(true));
        root.insert("removed".into(), JsonVal::Str(alias));
        root.insert("section".into(), JsonVal::Str(section.into()));
        root.insert(
            "manifest".into(),
            JsonVal::Str(manifest_path.display().to_string()),
        );
        root.insert(
            "lockfile".into(),
            JsonVal::Str(ws.lockfile_path.display().to_string()),
        );
        root.insert("lock_hash".into(), JsonVal::Str(ws.lockfile.lock_hash));
        root.insert(
            "resolved_count".into(),
            JsonVal::Int(ws.packages.len() as i128),
        );
        println!("{}", JsonVal::Object(root).to_pretty_string());
    } else {
        println!(
            "removed `{alias}` from [{section}] in {} and updated {} ({})",
            manifest_path.display(),
            ws.lockfile_path.display(),
            ws.lockfile.lock_hash
        );
    }
    ExitCode::SUCCESS
}

pub(crate) fn cmd_update(args: &[String]) -> ExitCode {
    let mut targets: BTreeSet<String> = BTreeSet::new();
    let mut offline = false;
    let mut json = false;
    let mut manifest_arg: Option<PathBuf> = None;
    let mut cache_dir: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--offline" => offline = true,
            "--json" => json = true,
            "--manifest" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--manifest` requires a path to `trout.toml`");
                    return ExitCode::FAILURE;
                };
                manifest_arg = Some(PathBuf::from(v));
            }
            "--cache-dir" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--cache-dir` requires a directory path");
                    return ExitCode::FAILURE;
                };
                cache_dir = Some(PathBuf::from(v));
            }
            other if other.starts_with('-') => {
                eprintln!("error: unknown flag `{other}` for `trout update`");
                return ExitCode::FAILURE;
            }
            other => {
                targets.insert(other.to_string());
            }
        }
        i += 1;
    }

    let manifest_path = default_manifest(manifest_arg);
    let prev_lock = read_existing_lock_near(&manifest_path);

    let mode = if targets.is_empty() {
        MvsMode::UpgradeAll
    } else {
        MvsMode::Minimal
    };
    let opts = ResolveOptions {
        offline,
        cache_dir,
        mode,
        upgrade_targets: targets,
        force_fetch: !offline,
        ..ResolveOptions::default()
    };

    let ws = match resolve_and_accept(&manifest_path, opts) {
        Ok(ws) => ws,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = write_lock(&ws) {
        eprintln!("error: {e}");
        return ExitCode::FAILURE;
    }

    let mut changes: Vec<JsonVal> = Vec::new();
    for pkg in ws.packages.values() {
        let prev = prev_lock.as_ref().and_then(|l| l.find_package(&pkg.name));
        let changed = match prev {
            None => true,
            Some(p) => p.version != pkg.version.to_string() || p.rev != pkg.rev,
        };
        if changed {
            let mut c = BTreeMap::new();
            c.insert("name".into(), JsonVal::Str(pkg.name.clone()));
            c.insert(
                "from_version".into(),
                prev.map(|p| JsonVal::Str(p.version.clone()))
                    .unwrap_or(JsonVal::Null),
            );
            c.insert("to_version".into(), JsonVal::Str(pkg.version.to_string()));
            c.insert(
                "from_rev".into(),
                prev.and_then(|p| p.rev.clone())
                    .map(JsonVal::Str)
                    .unwrap_or(JsonVal::Null),
            );
            c.insert(
                "to_rev".into(),
                pkg.rev.clone().map(JsonVal::Str).unwrap_or(JsonVal::Null),
            );
            changes.push(JsonVal::Object(c));
        }
    }

    if json {
        let mut root = BTreeMap::new();
        root.insert("ok".into(), JsonVal::Bool(true));
        root.insert(
            "manifest".into(),
            JsonVal::Str(manifest_path.display().to_string()),
        );
        root.insert(
            "lockfile".into(),
            JsonVal::Str(ws.lockfile_path.display().to_string()),
        );
        root.insert("lock_hash".into(), JsonVal::Str(ws.lockfile.lock_hash));
        root.insert("updated".into(), JsonVal::Array(changes));
        root.insert(
            "packages".into(),
            JsonVal::Array(ws.packages.values().map(pkg_to_json).collect()),
        );
        println!("{}", JsonVal::Object(root).to_pretty_string());
    } else {
        println!(
            "updated {} ({} package(s), {} changed, {})",
            ws.lockfile_path.display(),
            ws.packages.len(),
            changes.len(),
            ws.lockfile.lock_hash
        );
    }
    ExitCode::SUCCESS
}

pub(crate) fn cmd_fetch(args: &[String]) -> ExitCode {
    let mut locked = false;
    let mut offline = false;
    let mut json = false;
    let mut manifest_arg: Option<PathBuf> = None;
    let mut cache_dir: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--locked" => locked = true,
            "--offline" => offline = true,
            "--json" => json = true,
            "--manifest" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--manifest` requires a path to `trout.toml`");
                    return ExitCode::FAILURE;
                };
                manifest_arg = Some(PathBuf::from(v));
            }
            "--cache-dir" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--cache-dir` requires a directory path");
                    return ExitCode::FAILURE;
                };
                cache_dir = Some(PathBuf::from(v));
            }
            other => {
                eprintln!("error: unknown argument `{other}` for `trout fetch`");
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    let manifest_path = default_manifest(manifest_arg);
    let opts = ResolveOptions {
        offline,
        locked,
        cache_dir,
        force_fetch: !offline && !locked,
        ..ResolveOptions::default()
    };
    // `--locked` authenticates and materializes exactly the lock and never writes it.
    let resolved = if locked {
        resolve_with_registry(&manifest_path, opts, true)
    } else {
        resolve_and_accept(&manifest_path, opts).and_then(|ws| write_lock(&ws).map(|()| ws))
    };
    let ws = match resolved {
        Ok(ws) => ws,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        let mut root = BTreeMap::new();
        root.insert("ok".into(), JsonVal::Bool(true));
        root.insert(
            "manifest".into(),
            JsonVal::Str(manifest_path.display().to_string()),
        );
        root.insert(
            "lockfile".into(),
            JsonVal::Str(ws.lockfile_path.display().to_string()),
        );
        root.insert(
            "cache_dir".into(),
            JsonVal::Str(ws.cache_dir.display().to_string()),
        );
        root.insert("offline".into(), JsonVal::Bool(offline));
        root.insert("locked".into(), JsonVal::Bool(locked));
        root.insert("lock_hash".into(), JsonVal::Str(ws.lockfile.lock_hash));
        root.insert(
            "packages".into(),
            JsonVal::Array(ws.packages.values().map(pkg_to_json).collect()),
        );
        println!("{}", JsonVal::Object(root).to_pretty_string());
    } else {
        println!(
            "fetched {} package(s) -> {} ({})",
            ws.packages.len(),
            ws.lockfile_path.display(),
            ws.lockfile.lock_hash
        );
    }
    ExitCode::SUCCESS
}

pub(crate) fn cmd_vendor(args: &[String]) -> ExitCode {
    let mut locked = false;
    let mut offline = false;
    let mut json = false;
    let mut manifest_arg: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut cache_dir: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--locked" => locked = true,
            "--offline" => offline = true,
            "--json" => json = true,
            "-o" | "--out" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--out` requires a directory path");
                    return ExitCode::FAILURE;
                };
                out_dir = Some(PathBuf::from(v));
            }
            "--manifest" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--manifest` requires a path to `trout.toml`");
                    return ExitCode::FAILURE;
                };
                manifest_arg = Some(PathBuf::from(v));
            }
            "--cache-dir" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("error: `--cache-dir` requires a directory path");
                    return ExitCode::FAILURE;
                };
                cache_dir = Some(PathBuf::from(v));
            }
            other => {
                eprintln!("error: unknown argument `{other}` for `trout vendor`");
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    let manifest_path = default_manifest(manifest_arg);
    let mut opts = ResolveOptions {
        offline,
        locked,
        cache_dir,
        force_fetch: !offline && !locked,
        write_lock: !locked,
        ..ResolveOptions::default()
    };
    crate::registry_backend::with_registry(&mut opts);
    let res = match vendor_workspace(&manifest_path, out_dir.as_deref(), &opts) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let ws = res.workspace;
    let vendor_dir = res.vendor_dir;
    let vendored = res.packages;

    if json {
        let mut root = BTreeMap::new();
        root.insert("ok".into(), JsonVal::Bool(true));
        root.insert(
            "manifest".into(),
            JsonVal::Str(manifest_path.display().to_string()),
        );
        root.insert(
            "lockfile".into(),
            JsonVal::Str(ws.lockfile_path.display().to_string()),
        );
        root.insert(
            "vendor_dir".into(),
            JsonVal::Str(vendor_dir.display().to_string()),
        );
        root.insert("lock_hash".into(), JsonVal::Str(ws.lockfile.lock_hash));
        root.insert(
            "packages".into(),
            JsonVal::Array(
                vendored
                    .iter()
                    .map(|p| {
                        let mut o = BTreeMap::new();
                        o.insert("name".into(), JsonVal::Str(p.name.clone()));
                        o.insert("version".into(), JsonVal::Str(p.version.clone()));
                        o.insert("path".into(), JsonVal::Str(p.dir.display().to_string()));
                        o.insert("source_hash".into(), JsonVal::Str(p.source_hash.clone()));
                        JsonVal::Object(o)
                    })
                    .collect(),
            ),
        );
        println!("{}", JsonVal::Object(root).to_pretty_string());
    } else {
        println!(
            "vendored {} external dependency package(s) into {} ({})",
            vendored.len(),
            vendor_dir.display(),
            ws.lockfile.lock_hash
        );
    }
    ExitCode::SUCCESS
}

fn read_existing_lock_near(manifest_path: &Path) -> Option<Lockfile> {
    let dir = manifest_path.parent().unwrap_or_else(|| Path::new("."));
    let lock_path = dir.join("trout.lock");
    let text = fs::read_to_string(lock_path).ok()?;
    Lockfile::parse_toml(&text).ok()
}
