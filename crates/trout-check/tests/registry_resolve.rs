//! Registry dependencies resolve with MVS through the `RegistryBackend` seam.
//!
//! An in-memory fake backend stands in for the real registry, so no test needs the network.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use trout_check::ManifestError;
use trout_check::pkg::registry::{
    DeclaredSurface, RegistryBackend, RegistryRelease, RegistryVersion,
};
use trout_check::pkg::{
    MvsMode, RegistryPin, ResolveOptions, ResolvedWorkspace, SemVer, VersionReq,
    compute_tree_merkle_hash, resolve_workspace, vendor_workspace,
};

const REGISTRY: &str = "trout:public";

fn fresh_temp_dir(label: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("trout_reg_{label}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_pkg(dir: &Path, name: &str, version: &str, deps: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("trout.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"{version}\"\nentry = \"src/lib.tr\"\n\n[dependencies]\n{deps}"
        ),
    )
    .unwrap();
    fs::write(
        dir.join("src").join("lib.tr"),
        "pub fn one() -> i64 ens ret == 1 { 1 }\n",
    )
    .unwrap();
}

/// `[dependencies]` lines for `deps` (`(name, requirement)`).
fn dep_lines(deps: &[(String, String)]) -> String {
    deps.iter()
        .map(|(d, r)| format!("{d} = \"{r}\"\n"))
        .collect()
}

#[derive(Clone)]
struct FakeRelease {
    yanked: bool,
    deps: Vec<(String, String)>,
    record_sha256: String,
    archive_sha256: String,
}

/// In-memory registry: published releases, plus a log of `release` and `materialize` calls.
struct FakeBackend {
    src_root: PathBuf,
    releases: Mutex<BTreeMap<(String, String), FakeRelease>>,
    release_calls: Mutex<Vec<(String, String, Option<RegistryPin>)>>,
    materialize_calls: Mutex<Vec<(String, String)>>,
}

impl FakeBackend {
    fn new(src_root: PathBuf) -> Self {
        Self {
            src_root,
            releases: Mutex::new(BTreeMap::new()),
            release_calls: Mutex::new(Vec::new()),
            materialize_calls: Mutex::new(Vec::new()),
        }
    }

    fn publish(&self, name: &str, version: &str, deps: &[(&str, &str)]) {
        let mut releases = self.releases.lock().unwrap();
        let n = releases.len() as u64 + 1;
        releases.insert(
            (name.to_string(), version.to_string()),
            FakeRelease {
                yanked: false,
                deps: deps
                    .iter()
                    .map(|(d, r)| (d.to_string(), r.to_string()))
                    .collect(),
                record_sha256: format!("{:064x}", 0x1000 + n),
                archive_sha256: format!("{:064x}", 0x2000 + n),
            },
        );
    }

    fn yank(&self, name: &str, version: &str) {
        let mut releases = self.releases.lock().unwrap();
        releases
            .get_mut(&(name.to_string(), version.to_string()))
            .unwrap()
            .yanked = true;
    }

    fn set_archive(&self, name: &str, version: &str, archive_sha256: &str) {
        let mut releases = self.releases.lock().unwrap();
        releases
            .get_mut(&(name.to_string(), version.to_string()))
            .unwrap()
            .archive_sha256 = archive_sha256.to_string();
    }

    fn pin(&self, name: &str, version: &str) -> RegistryPin {
        let releases = self.releases.lock().unwrap();
        let rel = &releases[&(name.to_string(), version.to_string())];
        RegistryPin {
            registry_id: REGISTRY.to_string(),
            record_sha256: rel.record_sha256.clone(),
            archive_sha256: rel.archive_sha256.clone(),
        }
    }
}

impl RegistryBackend for FakeBackend {
    fn versions(
        &self,
        registry_id: &str,
        name: &str,
    ) -> Result<Vec<RegistryVersion>, ManifestError> {
        assert_eq!(registry_id, REGISTRY);
        let releases = self.releases.lock().unwrap();
        Ok(releases
            .iter()
            .filter(|((n, _), _)| n == name)
            .map(|((_, v), rel)| RegistryVersion {
                version: SemVer::parse(v).unwrap(),
                yanked: rel.yanked,
            })
            .collect())
    }

    fn release(
        &self,
        registry_id: &str,
        name: &str,
        version: &SemVer,
        locked: Option<&RegistryPin>,
    ) -> Result<RegistryRelease, ManifestError> {
        self.release_calls.lock().unwrap().push((
            name.to_string(),
            version.to_string(),
            locked.cloned(),
        ));
        let releases = self.releases.lock().unwrap();
        let rel = releases
            .get(&(name.to_string(), version.to_string()))
            .ok_or_else(|| ManifestError {
                code: "E0162",
                message: format!("fake registry has no `{name}` {version}"),
            })?;
        // The record's tree hash: that of the directory `materialize` writes.
        let record_tree = self
            .src_root
            .join("records")
            .join(format!("{name}-{version}"));
        write_pkg(
            &record_tree,
            name,
            &version.to_string(),
            &dep_lines(&rel.deps),
        );
        let source_tree_hash = compute_tree_merkle_hash(&record_tree).unwrap();
        Ok(RegistryRelease {
            source_tree_hash,
            pin: RegistryPin {
                registry_id: registry_id.to_string(),
                record_sha256: rel.record_sha256.clone(),
                archive_sha256: rel.archive_sha256.clone(),
            },
            deps: rel
                .deps
                .iter()
                .map(|(d, r)| (d.clone(), VersionReq::parse(r).unwrap()))
                .collect(),
            declared: DeclaredSurface {
                effects: vec!["Alloc".to_string()],
                ffi: Vec::new(),
                unverified: Vec::new(),
                proof_obligations: 3,
                proof_proved: 3,
            },
        })
    }

    fn materialize(
        &self,
        name: &str,
        version: &SemVer,
        _pin: &RegistryPin,
    ) -> Result<PathBuf, ManifestError> {
        self.materialize_calls
            .lock()
            .unwrap()
            .push((name.to_string(), version.to_string()));
        let deps: String = {
            let releases = self.releases.lock().unwrap();
            dep_lines(&releases[&(name.to_string(), version.to_string())].deps)
        };
        let dir = self.src_root.join(format!("{name}-{version}"));
        write_pkg(&dir, name, &version.to_string(), &deps);
        Ok(dir)
    }
}

/// `a` has 1.1.0, 1.3.0 and 1.4.0; `b` 1.0.0 needs `a ^1.3.0`; the root `app` needs
/// `a ^1.1.0` and `b ^1.0.0`.
fn setup(label: &str, root_deps: &str) -> (PathBuf, PathBuf, Arc<FakeBackend>) {
    let base = fresh_temp_dir(label);
    let backend = Arc::new(FakeBackend::new(base.join("registry-src")));
    backend.publish("a", "1.1.0", &[]);
    backend.publish("a", "1.3.0", &[]);
    backend.publish("a", "1.4.0", &[]);
    backend.publish("b", "1.0.0", &[("a", "^1.3.0")]);
    let ws = base.join("ws");
    write_pkg(&ws, "app", "0.1.0", root_deps);
    (base, ws, backend)
}

fn opts(base: &Path, backend: &Arc<FakeBackend>) -> ResolveOptions {
    ResolveOptions {
        cache_dir: Some(base.join("cache")),
        registry: Some(backend.clone() as Arc<dyn RegistryBackend>),
        ..ResolveOptions::default()
    }
}

fn resolve(ws: &Path, opts: &ResolveOptions) -> ResolvedWorkspace {
    resolve_workspace(ws, opts).unwrap_or_else(|e| panic!("resolve failed: {e}"))
}

const AB_DEPS: &str = "a = \"^1.1.0\"\nb = \"^1.0.0\"\n";

#[test]
fn mvs_selects_highest_minimum_not_newest() {
    let (base, ws, backend) = setup("mvs", AB_DEPS);
    let resolved = resolve(&ws, &opts(&base, &backend));

    let a = &resolved.packages["a"];
    assert_eq!(a.version.to_string(), "1.3.0");
    assert_eq!(a.source_label, "registry+trout:public");
    assert_eq!(a.registry, Some(backend.pin("a", "1.3.0")));
    let declared = a
        .declared
        .as_ref()
        .expect("registry package carries its record claims");
    assert_eq!(declared.effects, vec!["Alloc".to_string()]);
    assert_eq!(resolved.packages["b"].version.to_string(), "1.0.0");
    assert!(resolved.packages["app"].registry.is_none());
    assert!(resolved.packages["app"].declared.is_none());

    let locked = resolved.lockfile.find_package("a").unwrap();
    assert_eq!(locked.source, "registry+trout:public");
    assert_eq!(locked.registry, Some(backend.pin("a", "1.3.0")));
}

#[test]
fn update_advances_registry_pin() {
    let (base, ws, backend) = setup("update", AB_DEPS);

    let all = ResolveOptions {
        mode: MvsMode::UpgradeAll,
        ..opts(&base, &backend)
    };
    let resolved = resolve(&ws, &all);
    assert_eq!(resolved.packages["a"].version.to_string(), "1.4.0");
    assert_eq!(
        resolved.packages["a"].registry,
        Some(backend.pin("a", "1.4.0"))
    );

    let targeted = ResolveOptions {
        upgrade_targets: BTreeSet::from(["a".to_string()]),
        ..opts(&base, &backend)
    };
    let resolved = resolve(&ws, &targeted);
    assert_eq!(resolved.packages["a"].version.to_string(), "1.4.0");
}

#[test]
fn yank_excludes_new_selection_but_keeps_lock() {
    // No lock: the yanked 1.3.0 is never newly selected.
    let (base, ws, backend) = setup("yank_fresh", AB_DEPS);
    backend.yank("a", "1.3.0");
    let resolved = resolve(&ws, &opts(&base, &backend));
    assert_eq!(resolved.packages["a"].version.to_string(), "1.4.0");

    // With a lock on 1.3.0: the yanked version stays selected and authenticates against the lock.
    let (base, ws, backend) = setup("yank_locked", AB_DEPS);
    let write = ResolveOptions {
        write_lock: true,
        ..opts(&base, &backend)
    };
    resolve(&ws, &write);
    let locked_pin = backend.pin("a", "1.3.0");
    backend.yank("a", "1.3.0");
    backend.release_calls.lock().unwrap().clear();

    let resolved = resolve(&ws, &opts(&base, &backend));
    assert_eq!(resolved.packages["a"].version.to_string(), "1.3.0");
    let calls = backend.release_calls.lock().unwrap().clone();
    assert!(
        calls.contains(&("a".to_string(), "1.3.0".to_string(), Some(locked_pin))),
        "release must receive the locked pin: {calls:?}"
    );
}

#[test]
fn only_yanked_versions_match_is_explained() {
    let (base, ws, backend) = setup("only_yanked", "a = \"^1.3.0\"\n");
    backend.yank("a", "1.3.0");
    backend.yank("a", "1.4.0");
    let err = resolve_workspace(&ws, &opts(&base, &backend)).unwrap_err();
    assert_eq!(err.code, "E0173", "{}", err.message);
    assert!(
        err.message
            .contains("only yanked versions of a match ^1.3.0"),
        "{}",
        err.message
    );
}

#[test]
fn registry_and_path_same_name_conflict() {
    let (base, ws, backend) = setup("conflict", "a = \"^1.1.0\"\nb = { path = \"../b\" }\n");
    write_pkg(&base.join("b"), "b", "0.1.0", "a = { path = \"../a\" }\n");
    write_pkg(&base.join("a"), "a", "1.3.0", "");
    let err = resolve_workspace(&ws, &opts(&base, &backend)).unwrap_err();
    assert_eq!(err.code, "E0174", "{}", err.message);
    assert!(err.message.contains("`a`"), "{}", err.message);
    assert!(err.message.contains("app -> a"), "{}", err.message);
    assert!(err.message.contains("app -> b -> a"), "{}", err.message);
    assert!(err.message.contains("trout:public"), "{}", err.message);
}

#[test]
fn lock_mismatch_on_registry_digest_fails() {
    let (base, ws, backend) = setup("digest", AB_DEPS);
    let write = ResolveOptions {
        write_lock: true,
        ..opts(&base, &backend)
    };
    resolve(&ws, &write);
    backend.set_archive("a", "1.3.0", &format!("{:064x}", 0xdead_u64));

    let err = resolve_workspace(&ws, &opts(&base, &backend)).unwrap_err();
    assert_eq!(err.code, "E0175", "{}", err.message);
    assert!(err.message.contains("`a`"), "{}", err.message);
    assert!(err.message.contains("archive_sha256"), "{}", err.message);
}

#[test]
fn materialize_called_only_for_selected() {
    let (base, ws, backend) = setup("materialize", AB_DEPS);
    resolve(&ws, &opts(&base, &backend));
    let mut calls = backend.materialize_calls.lock().unwrap().clone();
    calls.sort();
    assert_eq!(
        calls,
        vec![
            ("a".to_string(), "1.3.0".to_string()),
            ("b".to_string(), "1.0.0".to_string()),
        ]
    );
}

#[test]
fn no_backend_keeps_e0161() {
    let (base, ws, _backend) = setup("no_backend", AB_DEPS);
    let no_registry = ResolveOptions {
        cache_dir: Some(base.join("cache")),
        ..ResolveOptions::default()
    };
    let err = resolve_workspace(&ws, &no_registry).unwrap_err();
    assert_eq!(err.code, "E0161");
    assert_eq!(
        err.message,
        "dependency `a` has no `path` or `git` source (sparse/OCI registries arrive in v0.3)"
    );
}

#[test]
fn conflict_path_starts_at_root_member_sorting_after_dep() {
    let base = fresh_temp_dir("conflict_zapp");
    let backend = Arc::new(FakeBackend::new(base.join("registry-src")));
    backend.publish("a", "1.3.0", &[]);
    let ws = base.join("ws");
    write_pkg(
        &ws,
        "zapp",
        "0.1.0",
        "a = \"^1.1.0\"\nb = { path = \"../b\" }\n",
    );
    write_pkg(&base.join("b"), "b", "0.1.0", "a = { path = \"../a\" }\n");
    write_pkg(&base.join("a"), "a", "1.3.0", "");
    let err = resolve_workspace(&ws, &opts(&base, &backend)).unwrap_err();
    assert_eq!(err.code, "E0174", "{}", err.message);
    assert!(err.message.contains("`zapp -> a`"), "{}", err.message);
    assert!(err.message.contains("`zapp -> b -> a`"), "{}", err.message);
}

#[test]
fn non_registry_lock_entry_does_not_keep_yanked_registry_version() {
    // Lock `a` 1.3.0 as a path dependency first.
    let (base, ws, backend) = setup("path_lock", "a = { path = \"../a\" }\n");
    write_pkg(&base.join("a"), "a", "1.3.0", "");
    let write = ResolveOptions {
        write_lock: true,
        ..opts(&base, &backend)
    };
    resolve(&ws, &write);
    assert!(
        resolve(&ws, &opts(&base, &backend)).packages["a"]
            .registry
            .is_none()
    );

    // Switch `a` to the registry, where 1.3.0 is yanked: the path lock must not keep it.
    write_pkg(&ws, "app", "0.1.0", "a = \"^1.3.0\"\n");
    backend.yank("a", "1.3.0");
    let resolved = resolve(&ws, &write);
    assert_eq!(resolved.packages["a"].version.to_string(), "1.4.0");
}

/// `registry_pins` keeps a selection without a lock file: the pinned version is chosen
/// even where minimal selection would pick another, and its digests reach the backend.
#[test]
fn registry_pins_select_like_a_lock_without_a_lock_file() {
    let (base, ws, backend) = setup("pins", "a = \"^1.1.0\"\n");
    let pin = backend.pin("a", "1.4.0");
    let mut o = opts(&base, &backend);
    o.registry_pins.insert(
        "a".to_string(),
        (SemVer::parse("1.4.0").unwrap(), pin.clone()),
    );
    let resolved = resolve_workspace(&ws, &o).unwrap();
    assert_eq!(resolved.packages["a"].version.to_string(), "1.4.0");
    assert_eq!(resolved.packages["a"].registry.as_ref(), Some(&pin));
    let calls = backend.release_calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![("a".to_string(), "1.4.0".to_string(), Some(pin))]
    );
    assert!(!ws.join("trout.lock").exists());
}

/// `setup` with `a ^1.1.0` alone, resolved and vendored through the backend (which writes
/// `trout.lock`). Returns the vendor directory too.
fn vendored(label: &str) -> (PathBuf, PathBuf, Arc<FakeBackend>, PathBuf) {
    let (base, ws, backend) = setup(label, "a = \"^1.1.0\"\n");
    let res = vendor_workspace(&ws, None, &opts(&base, &backend)).unwrap();
    assert_eq!(res.packages.len(), 1);
    let vendor = ws.join("vendor");
    let index = fs::read_to_string(vendor.join("vendor.toml")).unwrap();
    let pin = backend.pin("a", "1.1.0");
    for line in [
        "source = \"registry+trout:public\"".to_string(),
        "registry_id = \"trout:public\"".to_string(),
        format!("record_sha256 = \"{}\"", pin.record_sha256),
        format!("archive_sha256 = \"{}\"", pin.archive_sha256),
    ] {
        assert!(index.contains(&line), "{line}: {index}");
    }
    (base, ws, backend, vendor)
}

fn no_backend(base: &Path) -> ResolveOptions {
    ResolveOptions {
        cache_dir: Some(base.join("cache")),
        ..ResolveOptions::default()
    }
}

#[test]
fn vendored_registry_release_keeps_its_pin_and_record() {
    let (base, ws, backend, vendor) = vendored("vend_pin");
    let materialized = backend.materialize_calls.lock().unwrap().len();
    let pin = backend.pin("a", "1.1.0");
    let locked = ResolveOptions {
        locked: true,
        ..opts(&base, &backend)
    };
    for (run, opts) in [("backend", locked), ("no backend", no_backend(&base))] {
        let resolved = resolve(&ws, &opts);
        let a = &resolved.packages["a"];
        assert_eq!(a.source_label, "registry+trout:public", "{run}");
        assert_eq!(a.registry, Some(pin.clone()), "{run}");
        assert!(
            a.root_dir.starts_with(vendor.canonicalize().unwrap()),
            "{run}"
        );
        assert_eq!(a.declared.is_some(), run == "backend", "{run}");
    }
    assert_eq!(
        backend.materialize_calls.lock().unwrap().len(),
        materialized,
        "the vendored copy stands in for the archive"
    );
}

#[test]
fn vendored_registry_tree_is_checked_against_vendor_toml_record_and_lock() {
    let (base, ws, backend, vendor) = vendored("vend_tree");
    let index_path = vendor.join("vendor.toml");
    let index = fs::read_to_string(&index_path).unwrap();
    let copy = vendor.join("a-1.1.0");
    let old = compute_tree_merkle_hash(&copy).unwrap();
    fs::write(
        copy.join("src/lib.tr"),
        "pub fn one() -> i64 ens ret == 1 { 1 }\n\n",
    )
    .unwrap();
    let new = compute_tree_merkle_hash(&copy).unwrap();
    let relock = |opts: ResolveOptions| ResolveOptions {
        write_lock: true,
        ..opts
    };
    let cases = [
        (
            "vendor.toml",
            index.clone(),
            relock(opts(&base, &backend)),
            "vendor.toml `source_hash`",
        ),
        (
            "record",
            index.replace(&old, &new),
            relock(opts(&base, &backend)),
            "the signed record's `source_tree_hash`",
        ),
        (
            "lock",
            index.replace(&old, &new),
            relock(no_backend(&base)),
            "`trout.lock` source_hash",
        ),
    ];
    for (case, toml, opts, want) in cases {
        fs::write(&index_path, toml).unwrap();
        let err = resolve_workspace(&ws, &opts).unwrap_err();
        assert_eq!(err.code, "L0201", "{case}: {}", err.message);
        assert!(err.message.contains("`a` 1.1.0"), "{case}: {}", err.message);
        assert!(err.message.contains(want), "{case}: {}", err.message);
    }
}

#[test]
fn vendored_registry_entry_without_its_pin_is_refused() {
    let (base, ws, backend, vendor) = vendored("vend_unpinned");
    let index_path = vendor.join("vendor.toml");
    let index = fs::read_to_string(&index_path).unwrap();
    for field in [
        "registry_id",
        "record_sha256",
        "archive_sha256",
        "source_hash",
    ] {
        let stripped: String = index
            .lines()
            .filter(|l| !l.starts_with(field))
            .map(|l| format!("{l}\n"))
            .collect();
        fs::write(&index_path, stripped).unwrap();
        for opts in [opts(&base, &backend), no_backend(&base)] {
            let err = resolve_workspace(&ws, &opts).unwrap_err();
            assert_eq!(err.code, "E0149", "{field}: {}", err.message);
            assert!(
                err.message.contains(&format!("`{field}`")),
                "{field}: {}",
                err.message
            );
        }
    }
    // A registry dependency vendored as another kind of source is refused too.
    fs::write(&index_path, index.replace("registry+trout:public", "path")).unwrap();
    for opts in [opts(&base, &backend), no_backend(&base)] {
        let err = resolve_workspace(&ws, &opts).unwrap_err();
        assert_eq!(err.code, "E0149", "{}", err.message);
    }
}
