//! The own-code trust summary of a package: the ambient effects, FFI trust and
//! `@unverified` functions of the package's own non-test code. `trout publish` writes
//! these into the release record and the consumer side recomputes them from fetched
//! source, so both sides call the same function.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use trout_check::checker::TrustAuditEntry;
use trout_check::manifest::TroutManifest;
use trout_check::pkg::global_cache_dir;
use trout_check::pkg::mvs::RegistryPin;
use trout_check::pkg::registry::RegistryBackend;
use trout_check::pkg::semver::SemVer;
use trout_check::{CheckOptions, ResolveOptions, resolve_project_with_options};
use trout_db::TroutDb;
use trout_syntax::{
    ast::{Attr, ImplMemberKind, SourceFile, TopItemKind},
    parse_source,
};

use crate::error::{ErrorKind, RegistryError};

/// What a package's own code declares, each list sorted and without duplicates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnSurface {
    /// Ambient effects declared by non-test own code.
    pub effects: Vec<String>,
    /// `[ffi.<name>]` table names and trusted extern symbols.
    pub ffi: Vec<String>,
    /// Qualified names of `@unverified` functions.
    pub unverified: Vec<String>,
}

/// Derives the own-code surface of the package in `package_dir`, loading and checking it
/// in process (offline, no strict verification), as `trout query effects` and
/// `trout query trust-audit` do.
pub fn own_surface(package_dir: &Path) -> Result<OwnSurface, RegistryError> {
    own_surface_with(package_dir, None, BTreeMap::new(), None)
}

/// [`own_surface`], resolving the package's own registry dependencies through `registry`,
/// keeping the releases in `registry_pins` (name to version and digests) as if locked.
/// A consumer passes its root workspace's selections, so the package loads against exactly
/// the releases the root selected and needs no fresh registry metadata. Without a
/// backend, a package with registry dependencies cannot be loaded. `cache_dir` is the
/// cache to load and check with; `None` means the global cache directory.
pub fn own_surface_with(
    package_dir: &Path,
    registry: Option<Arc<dyn RegistryBackend>>,
    registry_pins: BTreeMap<String, (SemVer, RegistryPin)>,
    cache_dir: Option<&Path>,
) -> Result<OwnSurface, RegistryError> {
    derive(package_dir, registry, registry_pins, cache_dir)
        .map(|(surface, _)| surface)
        .map_err(|message| RegistryError::new(ErrorKind::Publish, message))
}

/// [`own_surface`] plus the number of trusted exemptions: `@unverified` functions and
/// trusted extern functions, whose contracts are assumed rather than proved.
pub fn own_surface_counted(package_dir: &Path) -> Result<(OwnSurface, u64), RegistryError> {
    own_surface_counted_with(package_dir, None, BTreeMap::new(), None)
}

/// [`own_surface_counted`], resolving registry dependencies and using `cache_dir` as
/// [`own_surface_with`] does.
pub fn own_surface_counted_with(
    package_dir: &Path,
    registry: Option<Arc<dyn RegistryBackend>>,
    registry_pins: BTreeMap<String, (SemVer, RegistryPin)>,
    cache_dir: Option<&Path>,
) -> Result<(OwnSurface, u64), RegistryError> {
    derive(package_dir, registry, registry_pins, cache_dir)
        .map_err(|message| RegistryError::new(ErrorKind::Publish, message))
}

fn derive(
    package_dir: &Path,
    registry: Option<Arc<dyn RegistryBackend>>,
    registry_pins: BTreeMap<String, (SemVer, RegistryPin)>,
    cache_dir: Option<&Path>,
) -> Result<(OwnSurface, u64), String> {
    let manifest_path = package_dir.join("trout.toml");
    let src = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("cannot read `{}`: {e}", manifest_path.display()))?;
    let own = TroutManifest::parse_toml(&src)
        .map_err(|e| format!("cannot read `{}`: {e}", manifest_path.display()))?
        .package_name;
    let opts = ResolveOptions {
        offline: true,
        registry,
        registry_pins,
        cache_dir: cache_dir.map(Path::to_path_buf),
        ..ResolveOptions::default()
    };
    let load = |e: String| format!("cannot load the package for the summary: {e}");
    let proj =
        resolve_project_with_options(&manifest_path, &opts).map_err(|e| load(e.to_string()))?;
    let has_deps = proj
        .package_policy
        .packages
        .values()
        .any(|p| p.is_dependency);
    let ws_root = proj.workspace_root.clone();
    let mut db = TroutDb::new();
    db.set_resolved_project(proj);
    if let Some(dir) = cache_dir {
        db.set_disk_cache(Some(dir.to_path_buf()));
    } else if has_deps {
        db.set_disk_cache(Some(global_cache_dir(Some(&ws_root))));
    }
    let checked = db.check(CheckOptions {
        strict_verify: false,
    });
    check_test_names(&parse_shipped(package_dir)?)?;
    let trust = trust_summary(&checked.trust_audit, &own)?;
    Ok((
        OwnSurface {
            effects: own_effects(&db.files(), &own),
            ffi: trust.ffi,
            unverified: trust.unverified,
        },
        trust.trusted_exemptions,
    ))
}

/// Every `.tr` file under `dir`, relative and sorted.
fn tr_files(dir: &Path, rel: &str, out: &mut Vec<String>) -> Result<(), String> {
    let listing = fs::read_dir(dir).map_err(|e| format!("cannot read `{}`: {e}", dir.display()))?;
    let mut names = Vec::new();
    for entry in listing {
        let entry = entry.map_err(|e| format!("cannot read `{}`: {e}", dir.display()))?;
        names.push(entry.path());
    }
    names.sort();
    for path in names {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return Err(format!("`{}` is not a UTF-8 file name", path.display()));
        };
        let child = if rel.is_empty() {
            name.to_string()
        } else {
            format!("{rel}/{name}")
        };
        if path.is_dir() {
            tr_files(&path, &child, out)?;
        } else if name.ends_with(".tr") {
            out.push(child);
        }
    }
    Ok(())
}

fn is_test_fn(attrs: &[Attr]) -> bool {
    attrs
        .iter()
        .any(|a| a.name == "test" || a.name == "sim_test")
}

/// Whether `file` is one of `own`'s modules: not the standard library, not a dependency.
fn is_own_module(file: &SourceFile, own: &str) -> bool {
    file.std_module.is_none() && file.package_id.as_deref().is_none_or(|p| p == own)
}

/// The effects the package declares: the union of the declared effects of every non-test
/// function, impl method and trusted extern function in `own`'s loaded modules (`files` is
/// what the checker loaded, so unreachable shipped files do not count). Each declaration
/// is read on its own, so functions sharing a name cannot hide each other. `@test` and
/// `@sim_test` functions ship as source but are not part of what consumers call; standard
/// library and dependency modules are not this package's code. Only ambient effects are
/// kept: `Alloc(pool)` and effect variables of polymorphic signatures are not capabilities
/// a consumer grants, and the registry rejects any other name in `effects`.
fn own_effects(files: &[SourceFile], own: &str) -> Vec<String> {
    let mut names = BTreeSet::new();
    for file in files.iter().filter(|f| is_own_module(f, own)) {
        for item in &file.items {
            match &item.kind {
                TopItemKind::Fn(f) if !is_test_fn(&item.attrs) => {
                    names.extend(f.sig.effects.iter().map(|e| e.name.clone()));
                }
                TopItemKind::Impl(imp) => {
                    for m in &imp.members {
                        if let ImplMemberKind::Fn(f) = &m.kind {
                            names.extend(f.sig.effects.iter().map(|e| e.name.clone()));
                        }
                    }
                }
                TopItemKind::ExternBlock(ex) => {
                    for sig in &ex.fns {
                        names.extend(sig.effects.iter().map(|e| e.name.clone()));
                    }
                }
                _ => {}
            }
        }
    }
    names
        .into_iter()
        .filter(|n| TroutManifest::is_ambient_effect(n))
        .collect()
}

/// Refuses test-function names that could hide a shipped function: a test name declared by
/// any other top-level function in the shipped sources, or declared by two tests.
fn check_test_names(sources: &[(String, SourceFile)]) -> Result<(), String> {
    let mut declared: BTreeMap<&str, Vec<(&str, bool)>> = BTreeMap::new();
    for (rel, file) in sources {
        for item in &file.items {
            if let TopItemKind::Fn(f) = &item.kind {
                declared
                    .entry(f.sig.name.as_str())
                    .or_default()
                    .push((rel.as_str(), is_test_fn(&item.attrs)));
            }
        }
    }
    let mut problems = Vec::new();
    for (name, decls) in &declared {
        if decls.len() > 1 && decls.iter().any(|(_, test)| *test) {
            let mut places: Vec<String> = decls
                .iter()
                .map(|(rel, test)| format!("{rel}{}", if *test { " (@test)" } else { "" }))
                .collect();
            places.sort();
            problems.push(format!("`{name}` in {}", places.join(", ")));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "a test function shares its name with another function, so its effects cannot be told apart; rename it: {}",
            problems.join("; ")
        ))
    }
}

/// Every shipped `.tr` file of the extracted package, parsed, keyed by relative path.
fn parse_shipped(extracted: &Path) -> Result<Vec<(String, SourceFile)>, String> {
    let mut files = Vec::new();
    tr_files(extracted, "", &mut files)?;
    files
        .into_iter()
        .map(|rel| {
            let src = fs::read_to_string(extracted.join(&rel))
                .map_err(|e| format!("cannot read `{rel}`: {e}"))?;
            let ast = parse_source(&src)
                .map_err(|e| format!("parse error in `{rel}` ({}): {}", e.code, e.message))?;
            Ok((rel, ast))
        })
        .collect()
}

/// What the trust audit says a release trusts rather than proves.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TrustSummary {
    /// `[ffi.<name>]` table names and trusted extern symbols.
    ffi: Vec<String>,
    /// Qualified names of `@unverified` functions.
    unverified: Vec<String>,
    /// `@unverified` functions plus trusted extern functions: contracts assumed, not proved.
    trusted_exemptions: u64,
}

/// Summarises the checker's trust audit for `own`'s code. Entries about dependencies are
/// left out: the record describes this package only. An entry of a kind this toolchain does
/// not know is an error, so the record cannot understate what is trusted.
fn trust_summary(entries: &[TrustAuditEntry], own: &str) -> Result<TrustSummary, String> {
    let mut ffi = BTreeSet::new();
    let mut trusted_externs = BTreeSet::new();
    let mut unverified = BTreeSet::new();
    for entry in entries {
        let symbol = entry.symbol.as_str();
        let known = matches!(
            entry.kind.as_str(),
            "ffi_lib" | "trusted_ffi" | "unverified" | "transitively_tainted" | "reverse_caller"
        );
        if !known {
            return Err(format!(
                "trust audit has an entry of unknown kind `{}` (`{symbol}`)",
                entry.kind
            ));
        }
        // The checker marks entries about dependency code with their package.
        if entry.package.as_deref().is_some_and(|p| p != own) {
            continue;
        }
        match entry.kind.as_str() {
            "ffi_lib" => {
                let name = symbol.rsplit_once("::ffi::").map_or(symbol, |(_, n)| n);
                ffi.insert(name.to_string());
            }
            "trusted_ffi" => {
                ffi.insert(symbol.to_string());
                trusted_externs.insert(symbol.to_string());
            }
            "unverified" => {
                unverified.insert(symbol.to_string());
            }
            // A verified caller of an `@unverified` function: the callee is already listed.
            _ => {}
        }
    }
    Ok(TrustSummary {
        trusted_exemptions: (trusted_externs.len() + unverified.len()) as u64,
        ffi: ffi.into_iter().collect(),
        unverified: unverified.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audit(symbol: &str, kind: &str, package: Option<&str>) -> TrustAuditEntry {
        TrustAuditEntry {
            symbol: symbol.to_string(),
            kind: kind.to_string(),
            detail: String::new(),
            package: package.map(str::to_string),
        }
    }

    fn module(src: &str, package: Option<&str>, std: bool) -> SourceFile {
        let mut f = parse_source(src).unwrap();
        f.package_id = package.map(str::to_string);
        if std {
            f.std_module = Some("std::x".into());
        }
        f
    }

    fn parsed(rel: &str, src: &str) -> (String, SourceFile) {
        (rel.to_string(), parse_source(src).unwrap())
    }

    #[test]
    fn own_effects_union_every_ambient_declaration() {
        let own = module(
            "struct A {}\n\nstruct B {}\n\nimpl A {\n    fn run() -> i64 ! Net {\n        1\n    }\n}\n\nimpl B {\n    fn run() -> i64 {\n        2\n    }\n}\n\nfn alloc(mut p: @stack) -> i64 ! Alloc(p) {\n    0\n}\n\nfn apply[!E](f: fn() -> i64 ! E) -> i64 ! E {\n    f()\n}\n\n@test\nfn t() ! IO {\n    assert(1 == 1)\n}\n",
            Some("app"),
            false,
        );
        let dep = module("fn d() -> i64 ! FS {\n    0\n}\n", Some("dep"), false);
        let std = module("fn s() -> i64 ! Mem {\n    0\n}\n", None, true);
        assert_eq!(own_effects(&[own, dep, std], "app"), vec!["Net"]);
    }

    #[test]
    fn test_name_collisions_are_refused() {
        let ok = [
            parsed("src/lib.tr", "fn add() -> i64 {\n    1\n}\n"),
            parsed("src/extra.tr", "@test\nfn t() {\n    assert(1 == 1)\n}\n"),
        ];
        assert!(check_test_names(&ok).is_ok());
        let clash = [
            parsed("src/lib.tr", "fn t() -> i64 {\n    1\n}\n"),
            parsed("src/extra.tr", "@test\nfn t() {\n    assert(1 == 1)\n}\n"),
        ];
        let err = check_test_names(&clash).unwrap_err();
        assert!(
            err.contains("`t` in src/extra.tr (@test), src/lib.tr"),
            "{err}"
        );
        let twice = [
            parsed("src/a.tr", "@test\nfn t() {\n    assert(1 == 1)\n}\n"),
            parsed("src/b.tr", "@test\nfn t() {\n    assert(1 == 1)\n}\n"),
        ];
        assert!(check_test_names(&twice).is_err());
    }

    #[test]
    fn trust_summary_lists_ffi_and_unverified_and_counts_exemptions() {
        let entries = [
            audit("app::ffi::zlib", "ffi_lib", None),
            audit("native_hook", "trusted_ffi", None),
            audit("raw", "unverified", None),
            audit("Counter::bump", "unverified", None),
            audit("caller", "transitively_tainted", None),
        ];
        assert_eq!(
            trust_summary(&entries, "app").unwrap(),
            TrustSummary {
                ffi: vec!["native_hook".to_string(), "zlib".to_string()],
                unverified: vec!["Counter::bump".to_string(), "raw".to_string()],
                trusted_exemptions: 3,
            }
        );
    }

    #[test]
    fn trust_summary_uses_entry_ownership_not_symbol_names() {
        let entries = [
            // Own entries whose names look like dependency symbols still count.
            audit("pkg__x__y", "trusted_ffi", None),
            audit("dep::raw", "unverified", None),
            // Entries the checker attributes to a dependency do not.
            audit("dep::ffi::zlib", "ffi_lib", Some("dep")),
            audit("dep::hook", "trusted_ffi", Some("dep")),
            audit("dep::other", "unverified", Some("dep")),
            audit("dep::caller", "transitively_tainted", Some("dep")),
        ];
        assert_eq!(
            trust_summary(&entries, "app").unwrap(),
            TrustSummary {
                ffi: vec!["pkg__x__y".to_string()],
                unverified: vec!["dep::raw".to_string()],
                trusted_exemptions: 2,
            }
        );
    }

    #[test]
    fn trust_summary_rejects_unknown_kinds() {
        let err = trust_summary(&[audit("x", "something_new", None)], "app").unwrap_err();
        assert!(err.contains("unknown kind `something_new`"), "{err}");
    }
    fn scratch(label: &str) -> std::path::PathBuf {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("trout-summary-{}-{label}-{n}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn own_surface_excludes_dependency_entries() {
        let root = scratch("deps");
        write(
            &root.join("dep/trout.toml"),
            "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
        );
        write(
            &root.join("dep/src/lib.tr"),
            "@unverified\npub fn raw(x: i64) -> i64 {\n    x\n}\n\npub fn ping(x: i64) -> i64 ! Net {\n    x\n}\n",
        );
        write(
            &root.join("app/trout.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n\n[dependencies]\ndep = { path = \"../dep\" }\n",
        );
        write(
            &root.join("app/src/lib.tr"),
            "use dep\n\npub fn add(a: i64, b: i64) -> i64 {\n    dep::raw(a) + b\n}\n",
        );
        let surface = own_surface(&root.join("app")).expect("own surface");
        assert_eq!(
            surface,
            OwnSurface {
                effects: Vec::new(),
                ffi: Vec::new(),
                unverified: Vec::new(),
            }
        );
        let dep = own_surface(&root.join("dep")).expect("dep surface");
        assert_eq!(dep.effects, vec!["Net".to_string()]);
        assert_eq!(dep.unverified, vec!["raw".to_string()]);
    }
}
