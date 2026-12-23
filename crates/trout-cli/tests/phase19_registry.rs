//! Phase 19 (Issue #33): the CLI resolves `trout:public` registry dependencies through the
//! verified registry backend, compares every registry package with its signed record and
//! builds from `trout.lock` pins, also from a warm cache when the origin is dead.
//!
//! Fixture feeds come from the `trout-registry` testkit and are served from a temp
//! directory through `TROUT_REGISTRY_ORIGIN`. Their root is trusted through the debug-only
//! `TROUT_REGISTRY_ANCHOR_DIR`. No test touches the network: the dead origin is a local port
//! that refuses connections.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use trout_check::pkg::source::compute_tree_merkle_hash;
use trout_check::{ResolveOptions, resolve_workspace};
use trout_registry::archive::{ArchiveEntry, ArchiveLimits, extract_tar, write_tar};
use trout_registry::consume::{ConsumeConfig, RegistryConsumer};
use trout_registry::model::RegistryDoc;
use trout_registry::testkit::{BundleSpec, Fixture, sign_doc, t, workflow_identity};
use trout_registry::transport::{DirTransport, Transport};

const ID: &str = "trout:public";
/// Far enough ahead that the fixture metadata never expires on the system clock.
const FAR: &str = "2099-01-01T00:00:00Z";
/// A local port that refuses connections: an origin that is down, without the network.
const DEAD_ORIGIN: &str = "https://127.0.0.1:9/";

const PLAIN_SRC: &str = "pub fn f() -> i64 {\n    1\n}\n";
const NET_SRC: &str = "pub fn f() -> i64 ! Net {\n    1\n}\n";

fn trout_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trout")
}

fn fresh_dir(label: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("trout_p19_{label}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// The anchor override exists only in debug builds of `trout`, which is what `cargo test`
/// builds by default. A release test run skips these tests.
fn skip_in_release(test: &str) -> bool {
    if cfg!(debug_assertions) {
        return false;
    }
    eprintln!("SKIPPED {test}: fixture roots need the debug-only TROUT_REGISTRY_ANCHOR_DIR");
    true
}

/// A fixture registry with the `trout:public` id whose metadata never expires.
fn fixture() -> Fixture {
    let mut f = Fixture::new();
    f.registry_id = ID.into();
    f.root.registry_id = ID.into();
    f.root.expires = t(FAR);
    f.files.clear();
    f.write_root();
    f.registry_generation += 1;
    let doc = RegistryDoc {
        registry_id: ID.into(),
        generation: f.registry_generation,
        expires: t(FAR),
        protocol: 1,
        root_version: f.root.version,
        blob_routes: BTreeMap::new(),
    };
    let bytes = doc.to_bytes();
    f.files.insert(
        "registry.json.sig".into(),
        sign_doc(&bytes, &[&f.index_key]),
    );
    f.files.insert("registry.json".into(), bytes);
    f
}

/// A real package archive (`trout.toml` and `src/lib.tr`) and its source-tree hash.
fn package_archive(
    name: &str,
    version: &str,
    deps: &[(&str, &str)],
    src: &str,
) -> (Vec<u8>, String) {
    let mut toml = format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\n");
    if !deps.is_empty() {
        toml.push_str("\n[dependencies]\n");
        for (dep, req) in deps {
            toml.push_str(&format!("{dep} = \"{req}\"\n"));
        }
    }
    let root = format!("{name}-{version}");
    let archive = write_tar(
        &root,
        &[
            ArchiveEntry {
                path: "trout.toml".into(),
                contents: toml.into_bytes(),
            },
            ArchiveEntry {
                path: "src/lib.tr".into(),
                contents: src.as_bytes().to_vec(),
            },
        ],
    )
    .unwrap();
    let dir = fresh_dir("tree");
    extract_tar(&archive, &root, &ArchiveLimits::DEFAULT, &dir).unwrap();
    let tree = compute_tree_merkle_hash(&dir).unwrap();
    fs::remove_dir_all(&dir).unwrap();
    (archive, tree)
}

/// Publishes a leaf package whose record declares `effects`, and returns
/// `(record_sha256, archive_sha256)`.
fn publish(
    f: &mut Fixture,
    name: &str,
    version: &str,
    src: &str,
    effects: &[&str],
) -> (String, String) {
    publish_with_deps(f, name, version, &[], src, effects)
}

/// [`publish`] for a package with registry dependencies `deps` (`(name, requirement)`).
fn publish_with_deps(
    f: &mut Fixture,
    name: &str,
    version: &str,
    deps: &[(&str, &str)],
    src: &str,
    effects: &[&str],
) -> (String, String) {
    let (archive, tree) = package_archive(name, version, deps, src);
    let mut record = f.record(name, version, deps, &archive);
    record.source_tree_hash = tree;
    record.effects = effects.iter().map(|e| e.to_string()).collect();
    record.ffi = vec![];
    record.unverified = vec![];
    let archive_sha = record.archive.sha256.clone();
    let spec = BundleSpec::new(
        &workflow_identity(&format!("petal-labs/{name}"), &format!("v{version}")),
        t("2026-06-01T12:00:00Z"),
    );
    let record_sha = f.publish_with(record, &archive, &spec);
    f.write_index(name, t(FAR));
    (record_sha, archive_sha)
}

/// The served feed and the directory holding the fixture's trust anchor.
struct Registry {
    feed: PathBuf,
    anchor: PathBuf,
}

fn write_registry(f: &Fixture, base: &Path) -> Registry {
    let feed = base.join("feed");
    let _ = fs::remove_dir_all(&feed);
    f.write_to(&feed).unwrap();
    let anchor = base.join("anchor");
    fs::create_dir_all(&anchor).unwrap();
    let (root, sig) = f.root_bytes(1);
    fs::write(anchor.join("1.root.json"), root).unwrap();
    fs::write(anchor.join("1.root.json.sig"), sig).unwrap();
    Registry { feed, anchor }
}

/// An application depending on `trout-http` from the registry, granted `Net`.
fn write_app(base: &Path, req: &str) -> PathBuf {
    let app = base.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(
        app.join("trout.toml"),
        format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n\n\
             [dependencies]\ntrout-http = {{ version = \"{req}\", allow_effects = [\"Net\"] }}\n"
        ),
    )
    .unwrap();
    fs::write(
        app.join("src").join("lib.tr"),
        "pub fn g() -> i64 {\n    7\n}\n",
    )
    .unwrap();
    app.join("trout.toml")
}

fn trout(args: &[&str], origin: &str, anchor: Option<&Path>, cache: &Path) -> Output {
    let mut cmd = Command::new(trout_bin());
    cmd.args(args)
        .env("TROUT_REGISTRY_ORIGIN", origin)
        .env("TROUT_CACHE_DIR", cache)
        .env_remove("TROUT_REGISTRY_ANCHOR_DIR");
    if let Some(a) = anchor {
        cmd.env("TROUT_REGISTRY_ANCHOR_DIR", a);
    }
    cmd.output().expect("trout binary failed to start")
}

fn run_ok(args: &[&str], reg: &Registry, origin: &str, cache: &Path) -> Output {
    let out = trout(args, origin, Some(&reg.anchor), cache);
    assert!(
        out.status.success(),
        "trout {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn src_entries(cache: &Path) -> Vec<String> {
    let mut v: Vec<String> = match fs::read_dir(cache.join("registry/src")) {
        Ok(l) => l
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => vec![],
    };
    v.sort();
    v
}

fn lock_path(manifest: &Path) -> PathBuf {
    manifest.parent().unwrap().join("trout.lock")
}

#[test]
fn fetch_resolves_fixture_registry_dep_and_writes_lock_v2() {
    if skip_in_release("fetch_resolves_fixture_registry_dep_and_writes_lock_v2") {
        return;
    }
    let base = fresh_dir("fetch");
    let mut f = fixture();
    let (record_sha, archive_sha) = publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let cache = base.join("cache");
    let origin = reg.feed.display().to_string();

    run_ok(
        &["fetch", "--manifest", manifest.to_str().unwrap()],
        &reg,
        &origin,
        &cache,
    );

    let lock = fs::read_to_string(lock_path(&manifest)).unwrap();
    assert!(lock.contains("version = 2"), "{lock}");
    assert!(lock.contains("name = \"trout-http\""), "{lock}");
    assert!(
        lock.contains("source = \"registry+trout:public\""),
        "{lock}"
    );
    assert!(
        lock.contains(&format!("record_sha256 = \"{record_sha}\"")),
        "{lock}"
    );
    assert!(
        lock.contains(&format!("archive_sha256 = \"{archive_sha}\"")),
        "{lock}"
    );
    assert_eq!(
        src_entries(&cache),
        vec![format!("trout-http-0.3.0-{}", &archive_sha[..8])]
    );
}

#[test]
fn anchor_dir_override_is_honored_in_debug() {
    if skip_in_release("anchor_dir_override_is_honored_in_debug") {
        return;
    }
    let base = fresh_dir("anchor");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let origin = reg.feed.display().to_string();
    let args = ["fetch", "--manifest", manifest.to_str().unwrap()];

    // The embedded `trout:public` anchor does not trust the fixture root.
    let embedded = trout(&args, &origin, None, &base.join("cache-embedded"));
    assert!(
        !embedded.status.success(),
        "fixture feed accepted under the embedded anchor"
    );
    assert!(!lock_path(&manifest).exists());

    run_ok(&args, &reg, &origin, &base.join("cache-fixture"));
    assert!(lock_path(&manifest).exists());
}

#[test]
fn build_locked_uses_lock_pins() {
    if skip_in_release("build_locked_uses_lock_pins") {
        return;
    }
    let base = fresh_dir("locked");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    let (_, newer_archive) = publish(&mut f, "trout-http", "0.3.1", PLAIN_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let origin = reg.feed.display().to_string();
    let m = manifest.to_str().unwrap();

    // `update` selects the newest release; minimal selection alone would pick 0.3.0.
    run_ok(
        &["update", "--manifest", m],
        &reg,
        &origin,
        &base.join("cache-update"),
    );
    let lock = fs::read_to_string(lock_path(&manifest)).unwrap();
    assert!(lock.contains("version = \"0.3.1\""), "{lock}");

    let cache = base.join("cache-build");
    run_ok(&["build", "--locked", m], &reg, &origin, &cache);
    assert_eq!(
        src_entries(&cache),
        vec![format!("trout-http-0.3.1-{}", &newer_archive[..8])],
        "the locked build must materialize exactly the pinned release"
    );
    assert_eq!(fs::read_to_string(lock_path(&manifest)).unwrap(), lock);
}

#[test]
fn locked_build_with_dead_origin_and_warm_cache() {
    if skip_in_release("locked_build_with_dead_origin_and_warm_cache") {
        return;
    }
    let base = fresh_dir("dead");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let m = manifest.to_str().unwrap();
    let cache = base.join("cache");
    run_ok(
        &["fetch", "--manifest", m],
        &reg,
        &reg.feed.display().to_string(),
        &cache,
    );
    let lock = fs::read_to_string(lock_path(&manifest)).unwrap();

    // A cold cache cannot build without the origin: the origin really is unreachable.
    let cold = trout(
        &["build", "--locked", m],
        DEAD_ORIGIN,
        Some(&reg.anchor),
        &base.join("cold"),
    );
    assert!(
        !cold.status.success(),
        "cold build succeeded with a dead origin"
    );
    assert!(stderr(&cold).contains("E0517"), "{}", stderr(&cold));

    let warm = run_ok(&["build", "--locked", m], &reg, DEAD_ORIGIN, &cache);
    let warning = stderr(&warm);
    assert!(
        warning.contains("warning: registry `trout:public` is unreachable"),
        "{warning}"
    );
    assert!(warning.contains("root version 1"), "{warning}");
    assert!(
        warning.contains("revocation status could not be refreshed"),
        "{warning}"
    );
    assert_eq!(fs::read_to_string(lock_path(&manifest)).unwrap(), lock);
}

/// Writes `trout.lock` for `manifest` through the library resolver, which does not compare
/// records, so a lock can pin a release whose record under-declares its effects.
fn seed_lock(f: &Fixture, reg: &Registry, manifest: &Path, cache: &Path) {
    let (root, sig) = f.root_bytes(1);
    let origins: Vec<Box<dyn Transport>> = vec![Box::new(DirTransport::new(&reg.feed))];
    let backend = RegistryConsumer::new(
        &root,
        &sig,
        ConsumeConfig {
            cache_dir: cache.to_path_buf(),
            origins,
            offline: false,
            vendor_feed: None,
        },
    )
    .unwrap();
    let opts = ResolveOptions {
        cache_dir: Some(cache.to_path_buf()),
        write_lock: true,
        registry: Some(Arc::new(backend)),
        ..ResolveOptions::default()
    };
    resolve_workspace(manifest, &opts).unwrap();
}

#[test]
fn inconsistent_effect_summary_fails_on_cold_and_cached() {
    if skip_in_release("inconsistent_effect_summary_fails_on_cold_and_cached") {
        return;
    }
    let base = fresh_dir("liar");
    let mut f = fixture();
    // The record declares no effects; the code declares `Net`.
    publish(&mut f, "trout-http", "0.3.0", NET_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    seed_lock(&f, &reg, &manifest, &base.join("seed-cache"));
    let lock = fs::read_to_string(lock_path(&manifest)).unwrap();

    let cache = base.join("cache");
    for (run, args) in [
        ("cold", vec!["build", "--locked", m]),
        ("cached", vec!["build", "--locked", m]),
        ("check", vec!["check", m]),
        ("fetch", vec!["fetch", "--manifest", m]),
    ] {
        let out = trout(&args, &origin, Some(&reg.anchor), &cache);
        let err = stderr(&out);
        assert!(
            !out.status.success(),
            "{run}: under-declared record accepted"
        );
        assert!(err.contains("E0176"), "{run}: {err}");
        assert!(err.contains("`trout-http`"), "{run}: {err}");
        assert!(err.contains("`effects`"), "{run}: {err}");
        assert!(err.contains("Net"), "{run}: {err}");
        assert_eq!(
            fs::read_to_string(lock_path(&manifest)).unwrap(),
            lock,
            "{run}: trout.lock changed"
        );
        if run == "cold" {
            assert_eq!(
                src_entries(&cache).len(),
                1,
                "the source is cached after the cold run"
            );
        }
    }
}

/// `trout-http` (non-leaf) depends on registry package `trout-json-extra`. `lie` names the
/// package whose record under-declares `Net`, if any.
fn non_leaf_registry(base: &Path, lie: Option<&str>) -> (Registry, PathBuf) {
    let f = non_leaf_fixture(lie, &[]);
    (write_registry(&f, base), non_leaf_app(base))
}

/// `trout-json-extra` 1.0.0 (plus `extra` versions) and `trout-http` 0.3.0 depending on
/// `trout-json-extra ^1.0.0`, all declaring `Net` except the `lie` package.
fn non_leaf_fixture(lie: Option<&str>, extra: &[&str]) -> Fixture {
    let mut f = fixture();
    let effects = |name: &str| {
        if lie == Some(name) {
            vec![]
        } else {
            vec!["Net"]
        }
    };
    for version in ["1.0.0"].iter().chain(extra) {
        publish(
            &mut f,
            "trout-json-extra",
            version,
            NET_SRC,
            &effects("trout-json-extra"),
        );
    }
    publish_with_deps(
        &mut f,
        "trout-http",
        "0.3.0",
        &[("trout-json-extra", "^1.0.0")],
        NET_SRC,
        &effects("trout-http"),
    );
    f
}

/// The application for [`non_leaf_fixture`], granting `Net` to both packages.
fn non_leaf_app(base: &Path) -> PathBuf {
    let app = base.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(
        app.join("trout.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n\n\
         [dependencies]\ntrout-http = { version = \"^0.3.0\", allow_effects = [\"Net\"] }\n\n\
         [capabilities]\ntrout-json-extra = [\"Net\"]\n",
    )
    .unwrap();
    fs::write(
        app.join("src").join("lib.tr"),
        "pub fn g() -> i64 {\n    7\n}\n",
    )
    .unwrap();
    app.join("trout.toml")
}

#[test]
fn non_leaf_registry_package_fetches_builds_and_compares_both() {
    if skip_in_release("non_leaf_registry_package_fetches_builds_and_compares_both") {
        return;
    }
    let base = fresh_dir("nonleaf");
    let (reg, manifest) = non_leaf_registry(&base, None);
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    let cache = base.join("cache");
    run_ok(&["fetch", "--manifest", m], &reg, &origin, &cache);
    let lock = fs::read_to_string(lock_path(&manifest)).unwrap();
    assert!(lock.contains("name = \"trout-json-extra\""), "{lock}");
    run_ok(&["build", "--locked", m], &reg, &origin, &cache);

    // The comparison runs for the non-leaf package and for its registry dependency.
    for liar in ["trout-http", "trout-json-extra"] {
        let base = fresh_dir("nonleaf-liar");
        let (reg, manifest) = non_leaf_registry(&base, Some(liar));
        let m = manifest.to_str().unwrap();
        let out = trout(
            &["fetch", "--manifest", m],
            &reg.feed.display().to_string(),
            Some(&reg.anchor),
            &base.join("cache"),
        );
        let err = stderr(&out);
        assert!(
            !out.status.success(),
            "{liar}: under-declared record accepted"
        );
        assert!(err.contains("E0176"), "{liar}: {err}");
        assert!(err.contains(&format!("`{liar}`")), "{liar}: {err}");
        assert!(err.contains("`effects`"), "{liar}: {err}");
    }
}

#[test]
fn path_only_project_never_opens_the_registry() {
    let base = fresh_dir("pathonly");
    let dep = base.join("dep");
    fs::create_dir_all(dep.join("src")).unwrap();
    fs::write(
        dep.join("trout.toml"),
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
    )
    .unwrap();
    fs::write(dep.join("src").join("lib.tr"), PLAIN_SRC).unwrap();
    let app = base.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(
        app.join("trout.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n\n\
         [dependencies]\ndep = { path = \"../dep\" }\n",
    )
    .unwrap();
    fs::write(
        app.join("src").join("lib.tr"),
        "use dep\npub fn g() -> i64 {\n    dep::f()\n}\n",
    )
    .unwrap();
    let cache = base.join("cache");
    fs::create_dir_all(&cache).unwrap();
    let manifest = app.join("trout.toml");
    let out = trout(
        &["check", manifest.to_str().unwrap()],
        "http://x",
        None,
        &cache,
    );
    assert!(
        out.status.success(),
        "check failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        stderr(&out)
    );
    assert!(
        !cache.join("registry").exists(),
        "the registry cache was opened"
    );
}

#[test]
fn non_leaf_locked_build_with_dead_origin_and_warm_cache() {
    if skip_in_release("non_leaf_locked_build_with_dead_origin_and_warm_cache") {
        return;
    }
    let base = fresh_dir("nonleaf-dead");
    let (reg, manifest) = non_leaf_registry(&base, None);
    let m = manifest.to_str().unwrap();
    let cache = base.join("cache");
    run_ok(
        &["fetch", "--manifest", m],
        &reg,
        &reg.feed.display().to_string(),
        &cache,
    );
    let warm = run_ok(&["build", "--locked", m], &reg, DEAD_ORIGIN, &cache);
    assert!(
        stderr(&warm).contains("revocation status could not be refreshed"),
        "{}",
        stderr(&warm)
    );
}

#[test]
fn non_leaf_locked_build_keeps_yanked_dependency() {
    if skip_in_release("non_leaf_locked_build_keeps_yanked_dependency") {
        return;
    }
    let base = fresh_dir("nonleaf-yank");
    let mut f = non_leaf_fixture(None, &[]);
    let reg = write_registry(&f, &base);
    let manifest = non_leaf_app(&base);
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    run_ok(
        &["fetch", "--manifest", m],
        &reg,
        &origin,
        &base.join("cache-fetch"),
    );

    // Only the locked, now yanked, version matches `^1.0.0`: a fresh selection fails E0173.
    f.yank("trout-json-extra", "1.0.0", Some("superseded"), true);
    f.write_index("trout-json-extra", t(FAR));
    let reg = write_registry(&f, &base);
    run_ok(
        &["build", "--locked", m],
        &reg,
        &origin,
        &base.join("cache-build"),
    );
}

#[test]
fn nested_surface_resolve_materializes_only_root_selections() {
    if skip_in_release("nested_surface_resolve_materializes_only_root_selections") {
        return;
    }
    let base = fresh_dir("nonleaf-pins");
    let f = non_leaf_fixture(None, &["1.1.0"]);
    let reg = write_registry(&f, &base);
    let manifest = non_leaf_app(&base);
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    // `update` selects `trout-json-extra` 1.1.0; a fresh minimal selection inside
    // `trout-http` alone would pick 1.0.0.
    run_ok(
        &["update", "--manifest", m],
        &reg,
        &origin,
        &base.join("cache-update"),
    );
    let lock = fs::read_to_string(lock_path(&manifest)).unwrap();
    assert!(lock.contains("version = \"1.1.0\""), "{lock}");

    let cache = base.join("cache-build");
    run_ok(&["build", "--locked", m], &reg, &origin, &cache);
    let entries = src_entries(&cache);
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert!(entries[0].starts_with("trout-http-0.3.0-"), "{entries:?}");
    assert!(
        entries[1].starts_with("trout-json-extra-1.1.0-"),
        "{entries:?}"
    );
}
