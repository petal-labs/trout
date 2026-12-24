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

use trout_check::VerifierPolicy;
use trout_check::pkg::RegistryBackend;
use trout_check::pkg::qualified_pkg_symbol;
use trout_check::pkg::source::compute_tree_merkle_hash;
use trout_check::{ResolveOptions, resolve_workspace};
use trout_kernel::JsonVal;
use trout_lsp::json_rpc::{json_bool, json_obj_get, json_str, parse_json};
use trout_registry::archive::{ArchiveEntry, ArchiveLimits, extract_tar, write_tar};
use trout_registry::consume::{ConsumeConfig, RegistryConsumer};
use trout_registry::model::{ProofCounts, RegistryDoc, ReleaseRecord};
use trout_registry::testkit::{BundleSpec, Fixture, sign_doc, t, workflow_identity};
use trout_registry::transport::{DirTransport, Transport};
use trout_verify::bundle::format_bundled_proof_v2;
use trout_verify::tier1::{canonical_vc, vc_key};

const ID: &str = "trout:public";
/// Far enough ahead that the fixture metadata never expires on the system clock.
const FAR: &str = "2099-01-01T00:00:00Z";
/// A local port that refuses connections: an origin that is down, without the network.
const DEAD_ORIGIN: &str = "https://127.0.0.1:9/";

const PLAIN_SRC: &str = "pub fn f() -> i64 {\n    1\n}\n";
const NET_SRC: &str = "pub fn f() -> i64 ! Net {\n    1\n}\n";
/// A contract the local verifier refutes in Tier 0 (a validated counterexample).
const REFUTED_SRC: &str = "pub fn f() -> i64\n  ens ret >= 2\n{\n    1\n}\n";
/// A contract Tier 0 proves: one obligation, proven without cvc5.
const PROVEN_SRC: &str = "pub fn f() -> i64\n  ens ret >= 1\n{\n    1\n}\n";
/// A nonlinear contract Tier 0 cannot decide: it needs Tier 1 (cvc5).
const NONLINEAR_SRC: &str = "pub fn f(x: i64, y: i64) -> i64\n  req x >= 1 && x <= 1000 && y >= 1 && y <= 1000\n  ens ret >= x\n{\n    x * y\n}\n";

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
    package_archive_with(name, version, deps, src, vec![])
}

/// [`package_archive`] with `extra` archive entries.
fn package_archive_with(
    name: &str,
    version: &str,
    deps: &[(&str, &str)],
    src: &str,
    extra: Vec<ArchiveEntry>,
) -> (Vec<u8>, String) {
    let mut toml = format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\n");
    if !deps.is_empty() {
        toml.push_str("\n[dependencies]\n");
        for (dep, req) in deps {
            toml.push_str(&format!("{dep} = \"{req}\"\n"));
        }
    }
    let root = format!("{name}-{version}");
    let mut entries = vec![
        ArchiveEntry {
            path: "trout.toml".into(),
            contents: toml.into_bytes(),
        },
        ArchiveEntry {
            path: "src/lib.tr".into(),
            contents: src.as_bytes().to_vec(),
        },
    ];
    entries.extend(extra);
    let archive = write_tar(&root, &entries).unwrap();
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
    publish_record(f, name, version, deps, src, effects, |_| {})
}

/// [`publish_with_deps`], letting `edit` change the record before it is signed.
fn publish_record(
    f: &mut Fixture,
    name: &str,
    version: &str,
    deps: &[(&str, &str)],
    src: &str,
    effects: &[&str],
    edit: impl FnOnce(&mut ReleaseRecord),
) -> (String, String) {
    let built = package_archive(name, version, deps, src);
    publish_archive(f, name, version, deps, built, effects, edit)
}

/// Publishes the archive `built` (`(archive, source tree hash)`) as a release.
fn publish_archive(
    f: &mut Fixture,
    name: &str,
    version: &str,
    deps: &[(&str, &str)],
    built: (Vec<u8>, String),
    effects: &[&str],
    edit: impl FnOnce(&mut ReleaseRecord),
) -> (String, String) {
    let (archive, tree) = built;
    let mut record = f.record(name, version, deps, &archive);
    record.source_tree_hash = tree;
    record.effects = effects.iter().map(|e| e.to_string()).collect();
    record.ffi = vec![];
    record.unverified = vec![];
    edit(&mut record);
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
    trout_env(args, origin, anchor, cache, &[])
}

/// [`trout`] with extra environment variables.
fn trout_env(
    args: &[&str],
    origin: &str,
    anchor: Option<&Path>,
    cache: &Path,
    envs: &[(&str, &Path)],
) -> Output {
    let mut cmd = Command::new(trout_bin());
    cmd.args(args)
        .envs(envs.iter().copied())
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
        ("vendor", vec!["vendor", "--manifest", m]),
        ("vendor-locked", vec!["vendor", "--locked", "--manifest", m]),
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
        assert!(
            !manifest.parent().unwrap().join("vendor").exists(),
            "{run}: vendor/ written"
        );
    }

    // `vendor --json` reports the failure in the JSON failure shape.
    let out = trout(
        &["vendor", "--json", "--manifest", m],
        &origin,
        Some(&reg.anchor),
        &cache,
    );
    assert!(!out.status.success(), "vendor --json: accepted");
    let doc = parse_json(&String::from_utf8_lossy(&out.stdout))
        .unwrap_or_else(|e| panic!("vendor --json: not JSON ({e}): {}", stderr(&out)));
    assert_eq!(json_obj_get(&doc, "ok").and_then(json_bool), Some(false));
    let error = json_obj_get(&doc, "error").unwrap();
    assert_eq!(
        json_obj_get(error, "code").and_then(json_str),
        Some("E0176")
    );
    assert_eq!(fs::read_to_string(lock_path(&manifest)).unwrap(), lock);
    assert!(!manifest.parent().unwrap().join("vendor").exists());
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

/// An application with no dependencies yet.
fn write_plain_app(base: &Path) -> PathBuf {
    let app = base.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(
        app.join("trout.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
    )
    .unwrap();
    fs::write(
        app.join("src").join("lib.tr"),
        "pub fn g() -> i64 {\n    7\n}\n",
    )
    .unwrap();
    app.join("trout.toml")
}

/// The contents of `path`, or `None` when it does not exist.
fn snapshot(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

/// No file other than `keep` is left in the application directory (no temp files).
fn assert_app_dir_clean(manifest: &Path, keep: &[&str]) {
    let mut names: Vec<String> = fs::read_dir(manifest.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != "src")
        .collect();
    names.sort();
    let mut want: Vec<String> = keep.iter().map(|k| k.to_string()).collect();
    want.sort();
    assert_eq!(names, want, "unexpected files in the application directory");
}

/// `trout add trout-http --version 0.3.0 --allow-effect Net` for `manifest`.
fn add_args(manifest: &str) -> Vec<&str> {
    vec![
        "add",
        "trout-http",
        "--version",
        "0.3.0",
        "--allow-effect",
        "Net",
        "--manifest",
        manifest,
    ]
}

/// The obligation failure names the package, module, symbol and obligation.
fn assert_names_refuted_obligation(err: &str) {
    assert!(err.contains("E0177"), "{err}");
    assert!(err.contains("registry package `trout-http`"), "{err}");
    assert!(err.contains("module `trout-http`"), "{err}");
    assert!(err.contains("symbol `f`"), "{err}");
    assert!(err.contains("obligation V0104"), "{err}");
    assert!(err.contains("refuted"), "{err}");
}

#[test]
fn add_refuted_obligation_changes_nothing() {
    if skip_in_release("add_refuted_obligation_changes_nothing") {
        return;
    }
    let base = fresh_dir("add-refuted");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", REFUTED_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();

    // Without a previous lock, and then with one.
    for with_lock in [false, true] {
        if with_lock {
            run_ok(&["fetch", "--manifest", m], &reg, &origin, &base.join("c0"));
        }
        let toml = snapshot(&manifest);
        let lock = snapshot(&lock_path(&manifest));
        assert_eq!(lock.is_some(), with_lock);
        let out = trout(
            &add_args(m),
            &origin,
            Some(&reg.anchor),
            &base.join("cache"),
        );
        assert!(!out.status.success(), "refuted registry package accepted");
        assert_names_refuted_obligation(&stderr(&out));
        assert_eq!(snapshot(&manifest), toml, "trout.toml changed");
        assert_eq!(snapshot(&lock_path(&manifest)), lock, "trout.lock changed");
        let keep: &[&str] = if with_lock {
            &["trout.toml", "trout.lock"]
        } else {
            &["trout.toml"]
        };
        assert_app_dir_clean(&manifest, keep);
    }
}

#[test]
fn add_verified_package_writes_manifest_and_lock() {
    if skip_in_release("add_verified_package_writes_manifest_and_lock") {
        return;
    }
    let base = fresh_dir("add-ok");
    let mut f = fixture();
    let (record_sha, _) = publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    run_ok(&add_args(m), &reg, &origin, &base.join("cache"));
    let toml = fs::read_to_string(&manifest).unwrap();
    assert!(toml.contains("trout-http"), "{toml}");
    let lock = fs::read_to_string(lock_path(&manifest)).unwrap();
    assert!(lock.contains(&record_sha), "{lock}");
    assert_app_dir_clean(&manifest, &["trout.toml", "trout.lock"]);
    // The lock matches the manifest now on disk: a locked build accepts it.
    run_ok(
        &["build", "--locked", m],
        &reg,
        &origin,
        &base.join("cache"),
    );
}

/// Whether the `trout` binary finds a cvc5 under `envs`.
fn cvc5_found(envs: &[(&str, &Path)]) -> bool {
    let out = Command::new(trout_bin())
        .args(["doctor", "--json"])
        .envs(envs.iter().copied())
        .output()
        .expect("run trout doctor");
    let doc = parse_json(&String::from_utf8_lossy(&out.stdout)).expect("doctor JSON");
    json_obj_get(&doc, "cvc5")
        .and_then(|c| json_obj_get(c, "available"))
        .and_then(json_bool)
        .expect("doctor reports cvc5.available")
}

#[test]
fn add_without_cvc5_when_needed_fails() {
    if skip_in_release("add_without_cvc5_when_needed_fails") {
        return;
    }
    let base = fresh_dir("add-nocvc5");
    let home = base.join("home");
    fs::create_dir_all(&home).unwrap();
    let envs: [(&str, &Path); 2] = [("TROUT_CVC5", Path::new("/nonexistent")), ("HOME", &home)];
    if cvc5_found(&envs) {
        eprintln!(
            "SKIPPED add_without_cvc5_when_needed_fails: a cvc5 is installed on PATH, so no obligation can be made to need a missing cvc5"
        );
        return;
    }
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", NONLINEAR_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    let toml = snapshot(&manifest);

    let out = trout_env(
        &add_args(m),
        &origin,
        Some(&reg.anchor),
        &base.join("cache"),
        &envs,
    );
    let err = stderr(&out);
    assert!(!out.status.success(), "accepted without cvc5");
    assert!(err.contains("E0178"), "{err}");
    assert!(
        err.contains("cvc5 not found (TROUT_CVC5, ~/.trout/bin, PATH); run `trout setup cvc5`"),
        "{err}"
    );
    assert!(
        err.contains("required to verify registry package `trout-http`"),
        "{err}"
    );
    assert!(!err.contains("warning"), "{err}");
    assert_eq!(snapshot(&manifest), toml, "trout.toml changed");
    assert!(!lock_path(&manifest).exists(), "trout.lock written");
}

#[test]
fn fetch_verifies_then_writes_lock() {
    if skip_in_release("fetch_verifies_then_writes_lock") {
        return;
    }
    // A refuted obligation: no lock is written.
    let base = fresh_dir("fetch-verify");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", REFUTED_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    let out = trout(
        &["fetch", "--manifest", m],
        &origin,
        Some(&reg.anchor),
        &base.join("cache"),
    );
    assert!(!out.status.success(), "refuted registry package fetched");
    assert_names_refuted_obligation(&stderr(&out));
    assert!(!lock_path(&manifest).exists(), "trout.lock written");
    assert_app_dir_clean(&manifest, &["trout.toml"]);

    // A verified package: the lock is written, and `fetch --locked` never rewrites it.
    let base = fresh_dir("fetch-verify-ok");
    let mut f = fixture();
    let (record_sha, _) = publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    run_ok(
        &["fetch", "--manifest", m],
        &reg,
        &origin,
        &base.join("cache"),
    );
    let lock = fs::read_to_string(lock_path(&manifest)).unwrap();
    assert!(lock.contains(&record_sha), "{lock}");
    assert_app_dir_clean(&manifest, &["trout.toml", "trout.lock"]);
    run_ok(
        &["fetch", "--locked", "--manifest", m],
        &reg,
        &origin,
        &base.join("cache-locked"),
    );
    assert_eq!(fs::read_to_string(lock_path(&manifest)).unwrap(), lock);
}

#[test]
fn update_failure_keeps_old_lock() {
    if skip_in_release("update_failure_keeps_old_lock") {
        return;
    }
    let base = fresh_dir("update-fail");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    run_ok(
        &["fetch", "--manifest", m],
        &reg,
        &origin,
        &base.join("cache"),
    );
    let lock = snapshot(&lock_path(&manifest));

    // A newer release whose code holds a refuted obligation.
    publish(&mut f, "trout-http", "0.3.1", REFUTED_SRC, &[]);
    let reg = write_registry(&f, &base);
    let out = trout(
        &["update", "--manifest", m],
        &origin,
        Some(&reg.anchor),
        &base.join("cache"),
    );
    assert!(!out.status.success(), "refuted update accepted");
    assert_names_refuted_obligation(&stderr(&out));
    assert_eq!(snapshot(&lock_path(&manifest)), lock, "trout.lock changed");
    assert_app_dir_clean(&manifest, &["trout.toml", "trout.lock"]);
}

#[test]
fn record_mismatch_changes_nothing_in_add_update_fetch() {
    if skip_in_release("record_mismatch_changes_nothing_in_add_update_fetch") {
        return;
    }
    let base = fresh_dir("e0176-nowrite");
    let mut f = fixture();
    // The record declares no effects; the code declares `Net`.
    publish(&mut f, "trout-http", "0.3.0", NET_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    let cache = base.join("cache");
    // A lock for the application without the dependency.
    run_ok(&["fetch", "--manifest", m], &reg, &origin, &cache);
    let lock = snapshot(&lock_path(&manifest));
    assert!(lock.is_some());

    let toml = snapshot(&manifest);
    let out = trout(&add_args(m), &origin, Some(&reg.anchor), &cache);
    assert!(!out.status.success(), "add: under-declared record accepted");
    assert!(stderr(&out).contains("E0176"), "add: {}", stderr(&out));
    assert_eq!(snapshot(&manifest), toml, "add: trout.toml changed");
    assert_eq!(
        snapshot(&lock_path(&manifest)),
        lock,
        "add: trout.lock changed"
    );

    // The manifest requires the package; the lock predates it.
    write_app(&base, "^0.3.0");
    for cmd in ["update", "fetch"] {
        let out = trout(&[cmd, "--manifest", m], &origin, Some(&reg.anchor), &cache);
        assert!(
            !out.status.success(),
            "{cmd}: under-declared record accepted"
        );
        assert!(stderr(&out).contains("E0176"), "{cmd}: {}", stderr(&out));
        assert_eq!(
            snapshot(&lock_path(&manifest)),
            lock,
            "{cmd}: trout.lock changed"
        );
    }
    assert_app_dir_clean(&manifest, &["trout.toml", "trout.lock"]);
}

#[test]
fn verify_locked_verifies_registry_obligations_locally() {
    if skip_in_release("verify_locked_verifies_registry_obligations_locally") {
        return;
    }
    let symbol = qualified_pkg_symbol("trout-http", "f");
    let claim_proved = |r: &mut ReleaseRecord| {
        r.proof_counts = ProofCounts {
            obligations: 1,
            proved: 1,
            trusted_exemptions: 0,
        };
    };

    // Every registry obligation is verified locally and reported.
    let base = fresh_dir("verify-locked");
    let mut f = fixture();
    publish_record(
        &mut f,
        "trout-http",
        "0.3.0",
        &[],
        PROVEN_SRC,
        &[],
        claim_proved,
    );
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    run_ok(&["fetch", "--manifest", m], &reg, &origin, &base.join("c"));
    let lock = fs::read_to_string(lock_path(&manifest)).unwrap();
    let out = run_ok(&["verify", "--locked", m], &reg, &origin, &base.join("c2"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&format!("{symbol} -> proven")), "{stdout}");
    assert_eq!(fs::read_to_string(lock_path(&manifest)).unwrap(), lock);

    // The record claims every obligation proved; the code holds a refuted one.
    let base = fresh_dir("verify-locked-liar");
    let mut f = fixture();
    publish_record(
        &mut f,
        "trout-http",
        "0.3.0",
        &[],
        REFUTED_SRC,
        &[],
        claim_proved,
    );
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    seed_lock(&f, &reg, &manifest, &base.join("seed-cache"));
    let lock = fs::read_to_string(lock_path(&manifest)).unwrap();
    let out = trout(
        &["verify", "--locked", m],
        &origin,
        Some(&reg.anchor),
        &base.join("c"),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !out.status.success(),
        "refuted obligation verified:\n{stdout}"
    );
    assert!(stdout.contains(&format!("{symbol} -> refuted")), "{stdout}");
    assert!(stderr(&out).contains("V0104"), "{}", stderr(&out));
    assert_eq!(fs::read_to_string(lock_path(&manifest)).unwrap(), lock);
}

/// Shipped `proofs/` files naming `f` in their headers: a v2 file holding a kernel-valid
/// certificate under the `vc_key` of the VC it proves, plus a legacy v1 file and a misnamed v2
/// file. Read as a bundle, the last two give `V0105` and `V0106` diagnostics, so a run whose
/// stderr has neither never read the directory (see [`assert_bundle_not_read`]).
fn forged_bundle() -> Vec<ArchiveEntry> {
    let vc = "(set-logic QF_LRA)\n(declare-const a Real)\n(declare-const b Real)\n\
              (assert (<= a b))\n(assert (>= a (+ b 1)))\n(check-sat)\n";
    let key = vc_key(&canonical_vc(vc).unwrap(), &VerifierPolicy::default());
    let cert = "(assume h1 (<= a b))\n(assume h2 (>= a (+ b 1)))\n\
                (step t1 (cl) :rule la_generic :premises (h1 h2) :args (1 1))";
    let v2 = format_bundled_proof_v2(&key, "trout-http", "f", cert);
    let v1 = format!(
        "; trout-proof-bundle-v1\n; package: trout-http\n; symbol: f\n\
         ; spec_closure_hash: sha256:00\n; vc_sha256: sha256:00\n{cert}\n"
    );
    vec![
        ArchiveEntry {
            path: format!("proofs/{key}.alethe"),
            contents: v2.clone().into_bytes(),
        },
        ArchiveEntry {
            path: "proofs/f.alethe".into(),
            contents: v1.into_bytes(),
        },
        ArchiveEntry {
            path: format!("proofs/{}.alethe", "0".repeat(64)),
            contents: v2.into_bytes(),
        },
    ]
}

/// The run read no `proofs/` directory: none of [`forged_bundle`]'s files was diagnosed.
fn assert_bundle_not_read(out: &Output) {
    let err = stderr(out);
    assert!(
        !err.contains("V0105") && !err.contains("V0106"),
        "a registry package's proofs/ was read:\n{err}"
    );
}

#[test]
fn add_ignores_shipped_proofs_of_registry_packages() {
    if skip_in_release("add_ignores_shipped_proofs_of_registry_packages") {
        return;
    }
    let base = fresh_dir("add-bundle");
    let mut f = fixture();
    let built = package_archive_with("trout-http", "0.3.0", &[], REFUTED_SRC, forged_bundle());
    publish_archive(&mut f, "trout-http", "0.3.0", &[], built, &[], |_| {});
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let toml = snapshot(&manifest);
    let out = trout(
        &add_args(m),
        &reg.feed.display().to_string(),
        Some(&reg.anchor),
        &base.join("cache"),
    );
    assert!(
        !out.status.success(),
        "a shipped proof stood in for local verification"
    );
    assert_names_refuted_obligation(&stderr(&out));
    assert_bundle_not_read(&out);
    assert_eq!(snapshot(&manifest), toml, "trout.toml changed");
    assert!(!lock_path(&manifest).exists(), "trout.lock written");
}

/// `verify --locked` or `build --locked` of a lock pinning a refuted registry package.
fn locked_run_over_refuted(base: &Path, reg: &Registry, manifest: &Path, cmd: &str) -> Output {
    let m = manifest.to_str().unwrap();
    trout(
        &[cmd, "--locked", m],
        &reg.feed.display().to_string(),
        Some(&reg.anchor),
        &base.join(format!("cache-{cmd}")),
    )
}

#[test]
fn verify_and_build_locked_ignore_shipped_proofs_of_registry_packages() {
    if skip_in_release("verify_and_build_locked_ignore_shipped_proofs_of_registry_packages") {
        return;
    }
    let symbol = qualified_pkg_symbol("trout-http", "f");
    let base = fresh_dir("locked-bundle");
    let mut f = fixture();
    let built = package_archive_with("trout-http", "0.3.0", &[], REFUTED_SRC, forged_bundle());
    publish_archive(&mut f, "trout-http", "0.3.0", &[], built, &[], |_| {});
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    seed_lock(&f, &reg, &manifest, &base.join("seed-cache"));

    let out = locked_run_over_refuted(&base, &reg, &manifest, "verify");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !out.status.success(),
        "a shipped proof stood in for `verify`:\n{stdout}"
    );
    assert!(stdout.contains(&format!("{symbol} -> refuted")), "{stdout}");
    assert_bundle_not_read(&out);

    let out = locked_run_over_refuted(&base, &reg, &manifest, "build");
    assert!(
        !out.status.success(),
        "a shipped proof stood in for `build`:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        stderr(&out)
    );
    assert!(
        stderr(&out).contains(&format!("`{symbol}` is `refuted`")),
        "{}",
        stderr(&out)
    );
    assert_bundle_not_read(&out);
}

#[test]
fn proofs_planted_in_the_source_cache_are_ignored() {
    if skip_in_release("proofs_planted_in_the_source_cache_are_ignored") {
        return;
    }
    let symbol = qualified_pkg_symbol("trout-http", "f");
    let base = fresh_dir("planted-bundle");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", REFUTED_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let cache = base.join("cache");
    seed_lock(&f, &reg, &manifest, &cache);
    let entries = src_entries(&cache);
    assert_eq!(entries.len(), 1, "{entries:?}");
    let proofs = cache.join("registry/src").join(&entries[0]).join("proofs");
    fs::create_dir_all(&proofs).unwrap();
    for planted in forged_bundle() {
        fs::write(
            proofs.parent().unwrap().join(&planted.path),
            planted.contents,
        )
        .unwrap();
    }

    let m = manifest.to_str().unwrap();
    let out = trout(
        &["verify", "--locked", m],
        &reg.feed.display().to_string(),
        Some(&reg.anchor),
        &cache,
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !out.status.success(),
        "a planted proof stood in for local verification:\n{stdout}"
    );
    assert!(stdout.contains(&format!("{symbol} -> refuted")), "{stdout}");
    assert_bundle_not_read(&out);
}

#[test]
fn remove_with_lying_registry_record_changes_nothing() {
    if skip_in_release("remove_with_lying_registry_record_changes_nothing") {
        return;
    }
    let base = fresh_dir("remove-liar");
    let mut f = fixture();
    // The record declares no effects; the code declares `Net`.
    publish(&mut f, "trout-http", "0.3.0", NET_SRC, &[]);
    let reg = write_registry(&f, &base);
    let other = base.join("other");
    fs::create_dir_all(other.join("src")).unwrap();
    fs::write(
        other.join("trout.toml"),
        "[package]\nname = \"other\"\nversion = \"0.1.0\"\nentry = \"src/lib.tr\"\n",
    )
    .unwrap();
    fs::write(other.join("src").join("lib.tr"), PLAIN_SRC).unwrap();
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    let cache = base.join("cache");
    let plain = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        format!("{plain}\n[dependencies]\nother = {{ path = \"../other\" }}\n"),
    )
    .unwrap();
    run_ok(&["fetch", "--manifest", m], &reg, &origin, &cache);
    // Hand-added: a registry dependency whose record under-declares its effects.
    let edited = fs::read_to_string(&manifest).unwrap().replace(
        "[dependencies]\n",
        "[dependencies]\ntrout-http = { version = \"^0.3.0\", allow_effects = [\"Net\"] }\n",
    );
    fs::write(&manifest, &edited).unwrap();
    let toml = snapshot(&manifest);
    let lock = snapshot(&lock_path(&manifest));

    let out = trout(
        &["remove", "other", "--manifest", m],
        &origin,
        Some(&reg.anchor),
        &cache,
    );
    assert!(!out.status.success(), "remove accepted a lying record");
    assert!(stderr(&out).contains("E0176"), "{}", stderr(&out));
    assert_eq!(snapshot(&manifest), toml, "trout.toml changed");
    assert_eq!(snapshot(&lock_path(&manifest)), lock, "trout.lock changed");
    assert_app_dir_clean(&manifest, &["trout.toml", "trout.lock"]);
}

#[test]
fn add_verifies_only_new_registry_packages() {
    if skip_in_release("add_verifies_only_new_registry_packages") {
        return;
    }
    let base = fresh_dir("add-second");
    let mut f = fixture();
    // The locked package holds an obligation that cannot be proved; its pin stays.
    publish(&mut f, "trout-http", "0.3.0", REFUTED_SRC, &[]);
    publish(&mut f, "trout-json-extra", "1.0.0", PLAIN_SRC, &[]);
    let mut owners = f.owners["trout-http"].clone();
    owners[0].identity = workflow_identity("petal-labs/trout-bad", "v*");
    f.owners.insert("trout-bad".into(), owners);
    publish(&mut f, "trout-bad", "1.0.0", REFUTED_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    seed_lock(&f, &reg, &manifest, &base.join("seed-cache"));
    let cache = base.join("cache");

    // A new, unprovable package is still verified and refused.
    let lock = snapshot(&lock_path(&manifest));
    let out = trout(
        &["add", "trout-bad", "--version", "1.0.0", "--manifest", m],
        &origin,
        Some(&reg.anchor),
        &cache,
    );
    assert!(!out.status.success(), "unprovable new package accepted");
    assert!(
        stderr(&out).contains("registry package `trout-bad`"),
        "{}",
        stderr(&out)
    );
    assert_eq!(snapshot(&lock_path(&manifest)), lock);

    // A new, provable package is accepted: the unchanged `trout-http` is not re-verified.
    run_ok(
        &[
            "add",
            "trout-json-extra",
            "--version",
            "1.0.0",
            "--manifest",
            m,
        ],
        &reg,
        &origin,
        &cache,
    );
    let lock = fs::read_to_string(lock_path(&manifest)).unwrap();
    assert!(lock.contains("name = \"trout-json-extra\""), "{lock}");
    assert!(lock.contains("name = \"trout-http\""), "{lock}");
}

#[test]
fn dependents_of_a_changed_package_are_reverified() {
    if skip_in_release("dependents_of_a_changed_package_are_reverified") {
        return;
    }
    let base = fresh_dir("dependents");
    let mut f = fixture();
    let mut owners = f.owners["trout-http"].clone();
    owners[0].identity = workflow_identity("petal-labs/jsonx", "v*");
    f.owners.insert("jsonx".into(), owners);
    // `trout-http` calls `jsonx::g(1)`, which meets `g`'s precondition in 1.0.0 only.
    publish(
        &mut f,
        "jsonx",
        "1.0.0",
        "pub fn g(x: i64) -> i64\n  req x >= 0\n{\n    x\n}\n",
        &[],
    );
    publish_with_deps(
        &mut f,
        "trout-http",
        "0.3.0",
        &[("jsonx", "^1.0.0")],
        "use jsonx\npub fn f() -> i64 {\n    jsonx::g(1)\n}\n",
        &[],
    );
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    let cache = base.join("cache");
    run_ok(&["fetch", "--manifest", m], &reg, &origin, &cache);
    let lock = snapshot(&lock_path(&manifest));

    publish(
        &mut f,
        "jsonx",
        "1.1.0",
        "pub fn g(x: i64) -> i64\n  req x >= 5\n{\n    x\n}\n",
        &[],
    );
    let reg = write_registry(&f, &base);
    // Only `jsonx` is selected anew; `trout-http`'s own pin is unchanged.
    let out = trout(
        &["update", "jsonx", "--manifest", m],
        &origin,
        Some(&reg.anchor),
        &cache,
    );
    let err = stderr(&out);
    assert!(!out.status.success(), "stale dependent accepted");
    assert!(err.contains("E0177"), "{err}");
    assert!(err.contains("registry package `trout-http`"), "{err}");
    assert!(err.contains("symbol `f`"), "{err}");
    assert!(err.contains("V0101"), "{err}");
    assert_eq!(snapshot(&lock_path(&manifest)), lock, "trout.lock changed");
}

/// A package shaped like the live `trout-hello`: public code plus private `@test` functions.
const WITH_TESTS_SRC: &str = "pub fn greet() -> i64 {\n    1\n}\n\n\
@test\nfn test_greet() {\n    assert_eq(greet(), 1)\n}\n\n\
@test\nfn test_greet_twice() {\n    assert_eq(greet() + greet(), 2)\n}\n";

#[test]
fn add_accepts_a_package_with_private_tests() {
    if skip_in_release("add_accepts_a_package_with_private_tests") {
        return;
    }
    let base = fresh_dir("add-tests");
    let mut f = fixture();
    let (record_sha, _) = publish(&mut f, "trout-http", "0.3.0", WITH_TESTS_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    run_ok(
        &add_args(m),
        &reg,
        &reg.feed.display().to_string(),
        &base.join("cache"),
    );
    let lock = fs::read_to_string(lock_path(&manifest)).unwrap();
    assert!(lock.contains(&record_sha), "{lock}");
}

/// An `unknown` obligation (here deterministic: a solver budget of 0, with or without
/// cvc5) refuses acceptance with E0177, as a refuted one does.
#[test]
fn add_refuses_an_unknown_obligation() {
    if skip_in_release("add_refuses_an_unknown_obligation") {
        return;
    }
    let base = fresh_dir("add-unknown");
    let mut f = fixture();
    let src = "@rlimit(0)\npub fn f() -> i64 {\n    1\n}\n";
    publish(&mut f, "trout-http", "0.3.0", src, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let toml = snapshot(&manifest);
    let out = trout(
        &add_args(m),
        &reg.feed.display().to_string(),
        Some(&reg.anchor),
        &base.join("cache"),
    );
    let err = stderr(&out);
    assert!(!out.status.success(), "an unknown obligation was accepted");
    assert!(err.contains("E0177"), "{err}");
    assert!(err.contains("is unknown"), "{err}");
    assert!(err.contains("symbol `f`"), "{err}");
    assert_eq!(snapshot(&manifest), toml, "trout.toml changed");
    assert!(!lock_path(&manifest).exists(), "trout.lock written");
}

/// A test member named like the spec function it should implement never hides the gap:
/// the spec's contract stays an obligation of the package being accepted.
#[test]
fn add_refuses_a_spec_function_implemented_only_by_test_code() {
    if skip_in_release("add_refuses_a_spec_function_implemented_only_by_test_code") {
        return;
    }
    let base = fresh_dir("add-spec-gap");
    let mut f = fixture();
    let src = "pub fn g() -> i64 {\n    1\n}\n\n\
               spec pol {\n    pub fn f(x: i64) -> i64\n      ens ret >= 1\n}\n\n\
               impl pol {\n    @test\n    fn f(x: i64) -> i64 {\n        1\n    }\n}\n";
    publish(&mut f, "trout-http", "0.3.0", src, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let toml = snapshot(&manifest);
    let out = trout(
        &add_args(m),
        &reg.feed.display().to_string(),
        Some(&reg.anchor),
        &base.join("cache"),
    );
    let err = stderr(&out);
    assert!(!out.status.success(), "spec gap hidden by a test member");
    assert!(err.contains("E0177"), "{err}");
    assert!(err.contains("spec_member_missing"), "{err}");
    assert_eq!(snapshot(&manifest), toml, "trout.toml changed");
    assert!(!lock_path(&manifest).exists(), "trout.lock written");
}

#[test]
fn add_refuses_a_package_whose_code_calls_its_tests() {
    if skip_in_release("add_refuses_a_package_whose_code_calls_its_tests") {
        return;
    }
    let base = fresh_dir("add-calls-tests");
    let mut f = fixture();
    let src = "pub fn f() -> i64 {\n    t()\n}\n\n@test\nfn t() -> i64 {\n    1\n}\n";
    publish(&mut f, "trout-http", "0.3.0", src, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let toml = snapshot(&manifest);
    let out = trout(
        &add_args(m),
        &reg.feed.display().to_string(),
        Some(&reg.anchor),
        &base.join("cache"),
    );
    let err = stderr(&out);
    assert!(
        !out.status.success(),
        "non-test code calling test code accepted"
    );
    assert!(err.contains("E0318"), "{err}");
    assert!(err.contains("references test item"), "{err}");
    assert_eq!(snapshot(&manifest), toml, "trout.toml changed");
    assert!(!lock_path(&manifest).exists(), "trout.lock written");
}

// ---- Grant review and grant flags (Option B) ----

/// The number of files in the registry blob store under `cache`.
fn blob_count(cache: &Path) -> usize {
    fn walk(dir: &Path) -> usize {
        match fs::read_dir(dir) {
            Ok(entries) => entries
                .map(|e| e.unwrap().path())
                .map(|p| if p.is_dir() { walk(&p) } else { 1 })
                .sum(),
            Err(_) => 0,
        }
    }
    walk(&cache.join("registry/blobs"))
}

/// The `re-run with:` line of a refusal, which must be the last line of `err`.
fn rerun_line(err: &str) -> &str {
    let last = err.trim_end().lines().last().unwrap_or_default();
    assert!(last.starts_with("re-run with: "), "{err}");
    last
}

/// Runs `args` and asserts it is refused with the review, and that the review fetched no
/// archive and changed neither `trout.toml` nor `trout.lock`. Returns stderr.
fn assert_refused_with_review(args: &[&str], reg: &Registry, manifest: &Path) -> String {
    let toml = snapshot(manifest);
    let lock = snapshot(&lock_path(manifest));
    let cache = fresh_dir("review-cache");
    let out = trout(
        args,
        &reg.feed.display().to_string(),
        Some(&reg.anchor),
        &cache,
    );
    let err = stderr(&out);
    assert!(!out.status.success(), "missing grant accepted: {err}");
    assert!(err.contains("E0179"), "{err}");
    assert_eq!(snapshot(manifest), toml, "trout.toml changed");
    assert_eq!(snapshot(&lock_path(manifest)), lock, "trout.lock changed");
    assert_eq!(blob_count(&cache), 0, "the review downloaded an archive");
    assert!(
        src_entries(&cache).is_empty(),
        "the review extracted a source"
    );
    err
}

#[test]
fn add_needing_net_prints_review_and_changes_nothing() {
    if skip_in_release("add_needing_net_prints_review_and_changes_nothing") {
        return;
    }
    let base = fresh_dir("review-net");
    let mut f = fixture();
    publish_record(&mut f, "trout-http", "0.3.0", &[], NET_SRC, &["Net"], |r| {
        r.proof_counts.obligations = 4;
        r.proof_counts.proved = 3;
    });
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let args = ["add", "trout-http", "--version", "0.3.0", "--manifest", m];
    let err = assert_refused_with_review(&args, &reg, &manifest);
    assert!(err.contains("trout-http 0.3.0"), "{err}");
    assert!(err.contains("effects: Net"), "{err}");
    assert!(
        err.contains("proofs (publisher claim, not used for decisions): 3 of 4 obligations proved"),
        "{err}"
    );
    assert!(err.contains("app → trout-http"), "{err}");
    assert_eq!(
        rerun_line(&err),
        format!(
            "re-run with: trout add trout-http --version 0.3.0 --manifest {m} --allow trout-http:Net"
        )
    );
    assert_app_dir_clean(&manifest, &["trout.toml"]);
}

#[test]
fn add_with_allow_flag_writes_grant_and_succeeds() {
    if skip_in_release("add_with_allow_flag_writes_grant_and_succeeds") {
        return;
    }
    let base = fresh_dir("grant-net");
    let mut f = fixture();
    let (record_sha, _) = publish(&mut f, "trout-http", "0.3.0", NET_SRC, &["Net"]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    let cache = base.join("cache");
    run_ok(
        &[
            "add",
            "trout-http",
            "--version",
            "0.3.0",
            "--manifest",
            m,
            "--allow",
            "trout-http:Net",
        ],
        &reg,
        &origin,
        &cache,
    );
    let toml = fs::read_to_string(&manifest).unwrap();
    assert!(
        toml.contains("trout-http = { version = \"0.3.0\", allow_effects = [\"Net\"] }"),
        "{toml}"
    );
    assert!(!toml.contains("[capabilities]"), "{toml}");
    let lock = fs::read_to_string(lock_path(&manifest)).unwrap();
    assert!(lock.contains(&record_sha), "{lock}");
    run_ok(&["build", "--locked", m], &reg, &origin, &cache);
}

/// `a` 1.0.0 → `b` 1.0.0 → `c` 1.0.0, where only `c` uses `Net`.
fn chain_fixture() -> Fixture {
    let mut f = fixture();
    for name in ["a", "b", "c"] {
        let mut owner = f.owners["trout-http"].clone();
        owner[0].identity = workflow_identity(&format!("petal-labs/{name}"), "v*");
        f.owners.insert(name.into(), owner);
    }
    publish(&mut f, "c", "1.0.0", NET_SRC, &["Net"]);
    publish_with_deps(&mut f, "b", "1.0.0", &[("c", "^1.0.0")], PLAIN_SRC, &[]);
    publish_with_deps(&mut f, "a", "1.0.0", &[("b", "^1.0.0")], PLAIN_SRC, &[]);
    f
}

#[test]
fn transitive_net_escalation_refused_with_path() {
    if skip_in_release("transitive_net_escalation_refused_with_path") {
        return;
    }
    let base = fresh_dir("review-chain");
    let reg = write_registry(&chain_fixture(), &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let args = ["add", "a", "--version", "1.0.0", "--manifest", m];
    let err = assert_refused_with_review(&args, &reg, &manifest);
    for pkg in ["a 1.0.0", "b 1.0.0", "c 1.0.0"] {
        assert!(err.contains(pkg), "the review lists `{pkg}`: {err}");
    }
    assert!(err.contains("app → a → b → c"), "{err}");
    assert_eq!(
        rerun_line(&err),
        format!("re-run with: trout add a --version 1.0.0 --manifest {m} --allow c:Net")
    );

    let mut granted = args.to_vec();
    granted.extend(["--allow", "c:Net"]);
    run_ok(
        &granted,
        &reg,
        &reg.feed.display().to_string(),
        &base.join("cache"),
    );
    let toml = fs::read_to_string(&manifest).unwrap();
    assert!(toml.contains("a = { version = \"1.0.0\" }"), "{toml}");
    assert!(toml.contains("[capabilities]\nc = [\"Net\"]\n"), "{toml}");
    assert!(!toml.contains("allow_effects"), "{toml}");
}

#[test]
fn partial_grant_refused() {
    if skip_in_release("partial_grant_refused") {
        return;
    }
    let base = fresh_dir("review-partial");
    // `trout-http` and its dependency `trout-json-extra` both use `Net`.
    let reg = write_registry(&non_leaf_fixture(None, &[]), &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let args = [
        "add",
        "trout-http",
        "--version",
        "0.3.0",
        "--manifest",
        m,
        "--allow",
        "trout-http:Net",
    ];
    let err = assert_refused_with_review(&args, &reg, &manifest);
    assert!(err.contains("app → trout-http → trout-json-extra"), "{err}");
    assert_eq!(
        rerun_line(&err),
        format!(
            "re-run with: trout add trout-http --version 0.3.0 --manifest {m} --allow trout-http:Net --allow trout-json-extra:Net"
        )
    );

    // A flag for a package outside the graph, or an unknown effect, is refused too.
    for (flag, value, want) in [
        (
            "--allow",
            "nope:Net",
            "`nope` is not in the resolved dependency graph",
        ),
        (
            "--trust-ffi",
            "nope",
            "`nope` is not in the resolved dependency graph",
        ),
        (
            "--allow",
            "trout-json-extra:Teleport",
            "unknown effect `Teleport`",
        ),
        ("--allow", "trout-json-extra", "expects `<pkg>:<Effect>`"),
    ] {
        let mut bad = args.to_vec();
        bad.extend(["--allow", "trout-json-extra:Net", flag, value]);
        let toml = snapshot(&manifest);
        let out = trout(
            &bad,
            &reg.feed.display().to_string(),
            Some(&reg.anchor),
            &base.join("cache-bad"),
        );
        let err = stderr(&out);
        assert!(!out.status.success(), "{flag} {value}: accepted");
        assert!(err.contains(want), "{flag} {value}: {err}");
        assert_eq!(
            snapshot(&manifest),
            toml,
            "{flag} {value}: trout.toml changed"
        );
        assert!(
            !lock_path(&manifest).exists(),
            "{flag} {value}: trout.lock written"
        );
    }
}

#[test]
fn unapproved_ffi_refused() {
    if skip_in_release("unapproved_ffi_refused") {
        return;
    }
    let base = fresh_dir("review-ffi");
    let mut f = fixture();
    publish_record(
        &mut f,
        "trout-http",
        "0.3.0",
        &[],
        PLAIN_SRC,
        &["FFI"],
        |r| {
            r.ffi = vec!["sqlite3_open".into()];
        },
    );
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let args = ["add", "trout-http", "--version", "0.3.0", "--manifest", m];
    let err = assert_refused_with_review(&args, &reg, &manifest);
    assert!(err.contains("ffi: sqlite3_open"), "{err}");
    assert!(err.contains("FFI trust"), "{err}");
    assert_eq!(
        rerun_line(&err),
        format!(
            "re-run with: trout add trout-http --version 0.3.0 --manifest {m} --allow trout-http:FFI --trust-ffi trout-http"
        )
    );
}

#[test]
fn unapproved_unverified_refused() {
    if skip_in_release("unapproved_unverified_refused") {
        return;
    }
    let base = fresh_dir("review-unverified");
    let mut f = fixture();
    let src = "@unverified\npub fn raw() -> i64 {\n    1\n}\n";
    publish_record(&mut f, "trout-http", "0.3.0", &[], src, &[], |r| {
        r.unverified = vec!["raw".into()];
    });
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let args = ["add", "trout-http", "--version", "0.3.0", "--manifest", m];
    let err = assert_refused_with_review(&args, &reg, &manifest);
    assert!(err.contains("unverified: raw"), "{err}");
    assert!(err.contains("`@unverified` trust"), "{err}");
    assert_eq!(
        rerun_line(&err),
        format!(
            "re-run with: trout add trout-http --version 0.3.0 --manifest {m} --trust-unverified trout-http"
        )
    );

    // The flag writes exactly `[trust].unverified`, and the package is accepted.
    let mut granted = args.to_vec();
    granted.extend(["--trust-unverified", "trout-http"]);
    run_ok(
        &granted,
        &reg,
        &reg.feed.display().to_string(),
        &base.join("cache"),
    );
    let toml = fs::read_to_string(&manifest).unwrap();
    assert!(
        toml.contains("[trust]\nunverified = [\"trout-http\"]\n"),
        "{toml}"
    );
    assert!(!toml.contains("ffi ="), "{toml}");
}

#[test]
fn update_needing_new_grant_keeps_lock_and_suggests_update_flags() {
    if skip_in_release("update_needing_new_grant_keeps_lock_and_suggests_update_flags") {
        return;
    }
    let base = fresh_dir("review-update");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    run_ok(
        &["add", "trout-http", "--version", "^0.3.0", "--manifest", m],
        &reg,
        &origin,
        &base.join("cache"),
    );
    assert!(snapshot(&lock_path(&manifest)).is_some());

    // 0.3.1 starts using `Net`.
    publish(&mut f, "trout-http", "0.3.1", NET_SRC, &["Net"]);
    let reg = write_registry(&f, &base);
    let args = ["update", "trout-http", "--manifest", m];
    let err = assert_refused_with_review(&args, &reg, &manifest);
    assert!(err.contains("trout-http 0.3.1"), "{err}");
    assert!(err.contains("app → trout-http"), "{err}");
    assert_eq!(
        rerun_line(&err),
        format!("re-run with: trout update trout-http --manifest {m} --allow trout-http:Net")
    );

    // Re-running with the flag writes the grant on the dependency and the new lock.
    let mut granted = args.to_vec();
    granted.extend(["--allow", "trout-http:Net"]);
    run_ok(&granted, &reg, &origin, &base.join("cache"));
    let toml = fs::read_to_string(&manifest).unwrap();
    assert!(
        toml.contains("trout-http = { version = \"^0.3.0\", allow_effects = [\"Net\"] }"),
        "{toml}"
    );
    let lock = fs::read_to_string(lock_path(&manifest)).unwrap();
    assert!(lock.contains("version = \"0.3.1\""), "{lock}");

    // No other command takes grant flags.
    for cmd in ["fetch", "remove"] {
        let out = trout(
            &[cmd, "--allow", "trout-http:Net", "--manifest", m],
            &origin,
            Some(&reg.anchor),
            &base.join("cache"),
        );
        assert!(!out.status.success(), "{cmd} took a grant flag");
        assert!(
            stderr(&out).contains("`--allow`"),
            "{cmd}: {}",
            stderr(&out)
        );
    }
}

#[test]
fn review_json_matches_text() {
    if skip_in_release("review_json_matches_text") {
        return;
    }
    let base = fresh_dir("review-json");
    let reg = write_registry(&chain_fixture(), &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let args = ["add", "a", "--version", "1.0.0", "--manifest", m];
    let text = assert_refused_with_review(&args, &reg, &manifest);

    let mut json_args = args.to_vec();
    json_args.push("--json");
    let out = trout(
        &json_args,
        &reg.feed.display().to_string(),
        Some(&reg.anchor),
        &fresh_dir("review-json-cache"),
    );
    assert!(!out.status.success());
    let doc = parse_json(&String::from_utf8_lossy(&out.stdout)).expect("review JSON");
    assert_eq!(json_obj_get(&doc, "ok").and_then(json_bool), Some(false));
    let error = json_obj_get(&doc, "error").unwrap();
    assert_eq!(
        json_obj_get(error, "code").and_then(json_str),
        Some("E0179")
    );
    let review = json_obj_get(&doc, "review").unwrap();
    let JsonVal::Array(packages) = json_obj_get(review, "packages").unwrap() else {
        panic!("packages is not an array");
    };
    let names: Vec<&str> = packages
        .iter()
        .map(|p| json_obj_get(p, "name").and_then(json_str).unwrap())
        .collect();
    assert_eq!(names, ["a", "b", "c"]);
    for p in packages {
        let name = json_obj_get(p, "name").and_then(json_str).unwrap();
        let version = json_obj_get(p, "version").and_then(json_str).unwrap();
        assert!(text.contains(&format!("{name} {version}")), "{text}");
    }
    let JsonVal::Array(missing) = json_obj_get(review, "missing").unwrap() else {
        panic!("missing is not an array");
    };
    assert_eq!(missing.len(), 1);
    let grant = &missing[0];
    assert_eq!(json_obj_get(grant, "package").and_then(json_str), Some("c"));
    assert_eq!(
        json_obj_get(grant, "kind").and_then(json_str),
        Some("effect")
    );
    assert_eq!(
        json_obj_get(grant, "effect").and_then(json_str),
        Some("Net")
    );
    let JsonVal::Array(path) = json_obj_get(grant, "path").unwrap() else {
        panic!("path is not an array");
    };
    let path: Vec<&str> = path.iter().map(|s| json_str(s).unwrap()).collect();
    assert_eq!(path, ["app", "a", "b", "c"]);
    assert!(text.contains(&path.join(" → ")), "{text}");
    let rerun = json_obj_get(&doc, "rerun").and_then(json_str).unwrap();
    assert_eq!(
        format!("re-run with: {}", rerun.replacen(" --json", "", 1)),
        rerun_line(&text)
    );
}

#[test]
fn signing_never_adds_a_grant() {
    if skip_in_release("signing_never_adds_a_grant") {
        return;
    }
    // The record declares no effects while the code uses `Net`: the early review finds no
    // missing grant, so nothing is reviewed or granted from the record. Without a grant the
    // checker refuses the code (E0317); with one, the record comparison (E0176) does.
    let base = fresh_dir("review-liar");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", NET_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let toml = snapshot(&manifest);
    for (extra, code) in [
        (&[][..], "E0317"),
        (&["--allow", "trout-http:Net"][..], "E0176"),
    ] {
        let mut args = vec!["add", "trout-http", "--version", "0.3.0", "--manifest", m];
        args.extend(extra);
        let out = trout(
            &args,
            &reg.feed.display().to_string(),
            Some(&reg.anchor),
            &fresh_dir("review-liar-cache"),
        );
        let err = stderr(&out);
        assert!(
            !out.status.success(),
            "{extra:?}: under-declared record accepted"
        );
        assert!(err.contains(code), "{extra:?}: {err}");
        assert!(!err.contains("E0179"), "{extra:?}: {err}");
        assert!(!err.contains("re-run with:"), "{extra:?}: {err}");
        assert_eq!(snapshot(&manifest), toml, "{extra:?}: trout.toml changed");
        assert!(
            !lock_path(&manifest).exists(),
            "{extra:?}: trout.lock written"
        );
    }
}

/// A package calling a `trusted extern "C"` function: its record declares `FFI` and the
/// extern symbol.
const FFI_SRC: &str = "trusted extern \"C\" {\n    fn native_hook(x: i64) -> i64 ! FFI\n}\n\n\
pub fn hook(x: i64) -> i64 ! FFI {\n    native_hook(x)\n}\n";

#[test]
fn trust_ffi_flag_writes_trust_ffi_and_succeeds() {
    if skip_in_release("trust_ffi_flag_writes_trust_ffi_and_succeeds") {
        return;
    }
    let base = fresh_dir("grant-ffi");
    let mut f = fixture();
    publish_record(&mut f, "trout-http", "0.3.0", &[], FFI_SRC, &["FFI"], |r| {
        r.ffi = vec!["native_hook".into()];
    });
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let args = ["add", "trout-http", "--version", "0.3.0", "--manifest", m];
    let err = assert_refused_with_review(&args, &reg, &manifest);
    let rerun = rerun_line(&err)
        .trim_start_matches("re-run with: ")
        .to_string();
    let rerun: Vec<&str> = rerun.split(' ').skip(1).collect();
    run_ok(
        &rerun,
        &reg,
        &reg.feed.display().to_string(),
        &base.join("cache"),
    );
    let toml = fs::read_to_string(&manifest).unwrap();
    assert!(
        toml.contains("trout-http = { version = \"0.3.0\", allow_effects = [\"FFI\"] }"),
        "{toml}"
    );
    assert!(toml.contains("[trust]\nffi = [\"trout-http\"]\n"), "{toml}");
    assert!(!toml.contains("unverified ="), "{toml}");
}

#[test]
fn grant_flags_exceeding_the_gap_are_accepted() {
    if skip_in_release("grant_flags_exceeding_the_gap_are_accepted") {
        return;
    }
    let base = fresh_dir("grant-extra");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", NET_SRC, &["Net"]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    run_ok(
        &[
            "add",
            "trout-http",
            "--version",
            "0.3.0",
            "--manifest",
            m,
            "--allow",
            "trout-http:Net",
            "--allow",
            "trout-http:FS",
            "--trust-unverified",
            "trout-http",
        ],
        &reg,
        &reg.feed.display().to_string(),
        &base.join("cache"),
    );
    let toml = fs::read_to_string(&manifest).unwrap();
    assert!(
        toml.contains("trout-http = { version = \"0.3.0\", allow_effects = [\"FS\", \"Net\"] }"),
        "{toml}"
    );
    assert!(
        toml.contains("[trust]\nunverified = [\"trout-http\"]\n"),
        "{toml}"
    );
}

#[test]
fn dev_dependency_grant_goes_into_its_entry() {
    if skip_in_release("dev_dependency_grant_goes_into_its_entry") {
        return;
    }
    let base = fresh_dir("grant-dev");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", NET_SRC, &["Net"]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let args = [
        "add",
        "trout-http",
        "--version",
        "0.3.0",
        "--dev",
        "--manifest",
        m,
    ];
    let err = assert_refused_with_review(&args, &reg, &manifest);
    assert_eq!(
        rerun_line(&err),
        format!(
            "re-run with: trout add trout-http --version 0.3.0 --dev --manifest {m} --allow trout-http:Net"
        )
    );
    let mut granted = args.to_vec();
    granted.extend(["--allow", "trout-http:Net"]);
    run_ok(
        &granted,
        &reg,
        &reg.feed.display().to_string(),
        &base.join("cache"),
    );
    let toml = fs::read_to_string(&manifest).unwrap();
    assert!(
        toml.contains(
            "[dev-dependencies]\ntrout-http = { version = \"0.3.0\", allow_effects = [\"Net\"] }"
        ),
        "{toml}"
    );
    assert!(!toml.contains("[capabilities]"), "{toml}");
    assert!(!toml.contains("\n[dependencies]"), "{toml}");
}

#[test]
fn build_and_verify_reject_grant_flags() {
    let base = fresh_dir("grant-flags-elsewhere");
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let toml = snapshot(&manifest);
    for cmd in ["build", "verify"] {
        for (flag, value) in [
            ("--allow", "app:Net"),
            ("--trust-ffi", "app"),
            ("--trust-unverified", "app"),
        ] {
            let out = trout(
                &[cmd, flag, value, m],
                DEAD_ORIGIN,
                None,
                &base.join("cache"),
            );
            let err = stderr(&out);
            assert!(!out.status.success(), "{cmd} {flag}: accepted");
            assert!(
                err.contains(&format!("unknown flag `{flag}` for `trout {cmd}`")),
                "{cmd} {flag}: {err}"
            );
            assert_eq!(snapshot(&manifest), toml);
            assert!(!lock_path(&manifest).exists());
        }
    }
}

#[test]
fn member_manifest_review_points_to_the_root_instead_of_a_rerun() {
    if skip_in_release("member_manifest_review_points_to_the_root_instead_of_a_rerun") {
        return;
    }
    let base = fresh_dir("review-member");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", NET_SRC, &["Net"]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let root = base.join("trout.toml");
    fs::write(&root, "[workspace]\nmembers = [\"app\"]\n").unwrap();
    let m = manifest.to_str().unwrap();
    let root_toml = snapshot(&root);
    for extra in [&[][..], &["--allow", "trout-http:Net"][..]] {
        let mut args = vec!["add", "trout-http", "--version", "0.3.0", "--manifest", m];
        args.extend(extra);
        let toml = snapshot(&manifest);
        let out = trout(
            &args,
            &reg.feed.display().to_string(),
            Some(&reg.anchor),
            &fresh_dir("review-member-cache"),
        );
        let err = stderr(&out);
        assert!(!out.status.success(), "{extra:?}: accepted");
        assert!(err.contains("E0179"), "{extra:?}: {err}");
        assert!(!err.contains("re-run with:"), "{extra:?}: {err}");
        let canon_root = base.canonicalize().unwrap().join("trout.toml");
        let last = err.trim_end().lines().last().unwrap();
        assert!(
            last.contains(&format!(
                "grants are held only by the root manifest `{}`",
                canon_root.display()
            )),
            "{extra:?}: {err}"
        );
        assert_eq!(
            snapshot(&manifest),
            toml,
            "{extra:?}: member trout.toml changed"
        );
        assert_eq!(
            snapshot(&root),
            root_toml,
            "{extra:?}: root trout.toml changed"
        );
    }
}

#[test]
fn json_reports_grant_flag_errors_in_the_failure_shape() {
    if skip_in_release("json_reports_grant_flag_errors_in_the_failure_shape") {
        return;
    }
    let base = fresh_dir("grant-json-errors");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", NET_SRC, &["Net"]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    for (flag, value, code, want) in [
        (
            "--allow",
            "trout-http:Teleport",
            "E0149",
            "unknown effect `Teleport`",
        ),
        ("--allow", "trout-http", "E0149", "expects `<pkg>:<Effect>`"),
        (
            "--trust-ffi",
            "nope",
            "E0179",
            "`nope` is not in the resolved dependency graph",
        ),
    ] {
        let out = trout(
            &[
                "add",
                "trout-http",
                "--version",
                "0.3.0",
                flag,
                value,
                "--manifest",
                m,
                "--json",
            ],
            &reg.feed.display().to_string(),
            Some(&reg.anchor),
            &base.join("cache"),
        );
        assert!(!out.status.success(), "{flag} {value}: accepted");
        let doc = parse_json(&String::from_utf8_lossy(&out.stdout))
            .unwrap_or_else(|e| panic!("{flag} {value}: not JSON ({e}): {}", stderr(&out)));
        assert_eq!(json_obj_get(&doc, "ok").and_then(json_bool), Some(false));
        let error = json_obj_get(&doc, "error").unwrap();
        assert_eq!(json_obj_get(error, "code").and_then(json_str), Some(code));
        let message = json_obj_get(error, "message").and_then(json_str).unwrap();
        assert!(message.contains(want), "{flag} {value}: {message}");
        assert!(!lock_path(&manifest).exists());
    }
}

#[test]
fn quoted_capability_key_is_in_force_for_the_review_and_the_checker() {
    if skip_in_release("quoted_capability_key_is_in_force_for_the_review_and_the_checker") {
        return;
    }
    let base = fresh_dir("review-quoted");
    let reg = write_registry(&non_leaf_fixture(None, &[]), &base);
    let manifest = write_plain_app(&base);
    let mut toml = fs::read_to_string(&manifest).unwrap();
    toml.push_str("\n[capabilities]\n\"trout-json-extra\" = [\"Net\"]\n");
    fs::write(&manifest, &toml).unwrap();
    let m = manifest.to_str().unwrap();
    // Only the direct dependency's grant is missing: the quoted entry is in force.
    let args = ["add", "trout-http", "--version", "0.3.0", "--manifest", m];
    let err = assert_refused_with_review(&args, &reg, &manifest);
    assert!(!err.contains("for `trout-json-extra`"), "{err}");
    assert_eq!(
        rerun_line(&err),
        format!(
            "re-run with: trout add trout-http --version 0.3.0 --manifest {m} --allow trout-http:Net"
        )
    );
    let mut granted = args.to_vec();
    granted.extend(["--allow", "trout-http:Net"]);
    run_ok(
        &granted,
        &reg,
        &reg.feed.display().to_string(),
        &base.join("cache"),
    );
    let after = fs::read_to_string(&manifest).unwrap();
    assert!(
        after.contains("\"trout-json-extra\" = [\"Net\"]"),
        "{after}"
    );
    assert!(
        after.contains("trout-http = { version = \"0.3.0\", allow_effects = [\"Net\"] }"),
        "{after}"
    );
}

/// Copies the directory `src` to `dst`, recursively.
fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let to = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), &to).unwrap();
        }
    }
}

/// Every file under `dir` (relative path, contents), or empty when `dir` does not exist.
fn tree_files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path.strip_prefix(root).unwrap().to_string_lossy();
                out.insert(rel.replace('\\', "/"), fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    if dir.is_dir() {
        walk(dir, dir, &mut out);
    }
    out
}

/// Publishes the next root (applying `mutate`) and a `registry.json` naming it, both
/// unexpiring.
fn next_root(f: &mut Fixture, mutate: impl FnOnce(&mut trout_registry::model::RootDoc)) {
    f.rotate_root(None, mutate);
    publish_registry_doc(f);
}

/// Publishes the next unexpiring `registry.json`, naming the current root.
fn publish_registry_doc(f: &mut Fixture) {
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
}

/// A vendored project: `trout vendor` run online for the app at `base/app`, then the
/// project copied to a clean machine (`base/clean/app`, nothing else shared). Returns the
/// clean copy's manifest.
fn vendor_then_copy(base: &Path, reg: &Registry, manifest: &Path) -> PathBuf {
    let m = manifest.to_str().unwrap();
    let out = run_ok(
        &["vendor", "--manifest", m],
        reg,
        &reg.feed.display().to_string(),
        &base.join("cache"),
    );
    assert!(
        !stderr(&out).contains("revocations as of"),
        "an online run reported offline revocations: {}",
        stderr(&out)
    );
    let clean = base.join("clean").join("app");
    copy_tree(manifest.parent().unwrap(), &clean);
    clean.join("trout.toml")
}

/// Runs `trout` offline on a clean machine: every origin refuses connections.
fn offline_run(args: &[&str], reg: &Registry, cache: &Path) -> Output {
    trout(args, DEAD_ORIGIN, Some(&reg.anchor), cache)
}

fn feed_dir(manifest: &Path) -> PathBuf {
    manifest
        .parent()
        .unwrap()
        .join("vendor")
        .join("registry")
        .join("trout-public")
}

fn blob_rel(sha: &str) -> String {
    format!("blobs/sha256/{}/{sha}", &sha[..2])
}

#[test]
fn vendored_offline_clean_machine() {
    if skip_in_release("vendored_offline_clean_machine") {
        return;
    }
    let base = fresh_dir("vendor-clean");
    // `trout-json-extra` 1.1.0 is published but not selected, so it is not vendored.
    let f = non_leaf_fixture(None, &["1.1.0"]);
    let reg = write_registry(&f, &base);
    let manifest = non_leaf_app(&base);
    let clean = vendor_then_copy(&base, &reg, &manifest);
    let lock = fs::read_to_string(lock_path(&clean)).unwrap();

    // The vendored feed holds exactly what the selected graph needs, in feed layout.
    let feed = tree_files(&feed_dir(&clean));
    let mut want: Vec<String> = [
        "root/1.root.json",
        "root/1.root.json.sig",
        "registry.json",
        "registry.json.sig",
    ]
    .map(String::from)
    .to_vec();
    for (name, version) in [("trout-http", "0.3.0"), ("trout-json-extra", "1.0.0")] {
        let index = trout_registry::name::PackageName::parse(name)
            .unwrap()
            .index_path();
        want.push(format!("{index}.sig"));
        want.push(index);
        want.push(format!("releases/{name}/{version}.json"));
        want.push(format!("releases/{name}/{version}.sigstore.json"));
        let record =
            ReleaseRecord::parse(&feed[&format!("releases/{name}/{version}.json")]).unwrap();
        want.push(blob_rel(&record.archive.sha256));
        let entry = format!(
            "name = \"{name}\"\nversion = \"{version}\"\n\
             source = \"registry+trout:public\"\n"
        );
        let vendor = clean.parent().unwrap().join("vendor");
        let index_toml = fs::read_to_string(vendor.join("vendor.toml")).unwrap();
        assert!(index_toml.contains(&entry), "{index_toml}");
        assert!(!index_toml.contains("dir = "), "{index_toml}");
        assert!(
            !vendor.join(format!("{name}-{version}")).exists(),
            "a registry release is vendored as its archive only"
        );
        for field in [
            "registry_id = \"trout:public\"".to_string(),
            format!("archive_sha256 = \"{}\"", record.archive.sha256),
        ] {
            assert!(index_toml.contains(&field), "{field}: {index_toml}");
        }
        assert!(
            lock.contains(&format!("archive_sha256 = \"{}\"", record.archive.sha256)),
            "{lock}"
        );
    }
    want.sort();
    let have: Vec<String> = feed.keys().cloned().collect();
    assert_eq!(have, want);

    let cache = base.join("clean").join("cache");
    fs::create_dir_all(&cache).unwrap();
    let m = clean.to_str().unwrap();
    for args in [
        ["fetch", "--locked", "--offline", "--manifest", m],
        ["verify", "--locked", "--offline", "--manifest", m],
        ["build", "--locked", "--offline", "--manifest", m],
    ] {
        let out = offline_run(&args, &reg, &cache);
        assert!(
            out.status.success(),
            "{args:?} failed offline on a clean machine:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            stderr(&out)
        );
        assert!(
            stderr(&out).contains("revocations as of root 1 (expires "),
            "{args:?}: {}",
            stderr(&out)
        );
    }
    assert_eq!(fs::read_to_string(lock_path(&clean)).unwrap(), lock);
}

#[test]
fn vendored_tampered_archive_fails_offline() {
    if skip_in_release("vendored_tampered_archive_fails_offline") {
        return;
    }
    let base = fresh_dir("vendor-tamper");
    let mut f = fixture();
    let (_, archive_sha) = publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let clean = vendor_then_copy(&base, &reg, &manifest);
    let blob = feed_dir(&clean).join(blob_rel(&archive_sha));
    let mut bytes = fs::read(&blob).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    fs::write(&blob, bytes).unwrap();

    let cache = base.join("clean").join("cache");
    let m = clean.to_str().unwrap();
    let out = offline_run(
        &["fetch", "--locked", "--offline", "--manifest", m],
        &reg,
        &cache,
    );
    let err = stderr(&out);
    assert!(!out.status.success(), "tampered vendored archive accepted");
    assert!(err.contains(&archive_sha), "{err}");
    assert!(err.contains("does not match its signed digest"), "{err}");
    assert!(src_entries(&cache).is_empty());
}

#[test]
fn vendored_stripped_bundle_fails_offline() {
    if skip_in_release("vendored_stripped_bundle_fails_offline") {
        return;
    }
    let base = fresh_dir("vendor-strip");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let clean = vendor_then_copy(&base, &reg, &manifest);
    fs::remove_file(feed_dir(&clean).join("releases/trout-http/0.3.0.sigstore.json")).unwrap();

    let cache = base.join("clean").join("cache");
    let m = clean.to_str().unwrap();
    let out = offline_run(
        &["build", "--locked", "--offline", "--manifest", m],
        &reg,
        &cache,
    );
    let err = stderr(&out);
    assert!(
        !out.status.success(),
        "vendored release without a bundle accepted"
    );
    assert!(
        err.contains("releases/trout-http/0.3.0.sigstore.json"),
        "{err}"
    );
}

#[test]
fn offline_reports_root_age() {
    if skip_in_release("offline_reports_root_age") {
        return;
    }
    let base = fresh_dir("vendor-root-age");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    next_root(&mut f, |_| {});
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let clean = vendor_then_copy(&base, &reg, &manifest);
    let feed = tree_files(&feed_dir(&clean));
    for root in [
        "root/1.root.json",
        "root/1.root.json.sig",
        "root/2.root.json",
        "root/2.root.json.sig",
    ] {
        assert!(feed.contains_key(root), "{root} not vendored");
    }

    let cache = base.join("clean").join("cache");
    let m = clean.to_str().unwrap();
    let out = offline_run(
        &["build", "--locked", "--offline", "--manifest", m],
        &reg,
        &cache,
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert_eq!(
        err.matches("revocations as of root 2 (expires 2099-01-01T00:00:00Z)")
            .count(),
        1,
        "{err}"
    );
}

#[test]
fn newer_cached_root_wins_over_vendored() {
    if skip_in_release("newer_cached_root_wins_over_vendored") {
        return;
    }
    let base = fresh_dir("vendor-newer-root");
    let mut f = fixture();
    let (record_sha, _) = publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let clean = vendor_then_copy(&base, &reg, &manifest);
    let m = clean.to_str().unwrap();
    let args = ["build", "--locked", "--offline", "--manifest", m];

    // The vendored snapshot (root 1) alone builds.
    let out = offline_run(&args, &reg, &base.join("cache-vendored-only"));
    assert!(out.status.success(), "{}", stderr(&out));

    // Root 2, published after the snapshot, revokes the locked release. An earlier online
    // run left it in this machine's cache.
    f.revoke("trout-http", "0.3.0", &record_sha, "compromised");
    publish_registry_doc(&mut f);
    let newer = write_registry(&f, &base.join("newer"));
    let cache = base.join("cache-newer-root");
    let (root, sig) = f.root_bytes(1);
    let online = RegistryConsumer::new(
        &root,
        &sig,
        ConsumeConfig {
            cache_dir: cache.clone(),
            origins: vec![Box::new(DirTransport::new(&newer.feed))],
            offline: false,
            vendor_feed: None,
        },
    )
    .unwrap();
    online.versions(ID, "trout-http").unwrap();
    drop(online);

    let out = offline_run(&args, &reg, &cache);
    let err = stderr(&out);
    assert!(
        !out.status.success(),
        "revoked locked release built offline"
    );
    assert!(err.contains("was revoked: compromised"), "{err}");
    assert!(err.contains("revocations as of root 2 ("), "{err}");
}

#[test]
fn vendored_registry_pins_are_never_downgraded() {
    if skip_in_release("vendored_registry_pins_are_never_downgraded") {
        return;
    }
    let base = fresh_dir("vendor-pins");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let clean = vendor_then_copy(&base, &reg, &manifest);
    let m = clean.to_str().unwrap();
    let app = clean.parent().unwrap();
    let index_path = app.join("vendor/vendor.toml");
    let index = fs::read_to_string(&index_path).unwrap();
    let lock = fs::read_to_string(lock_path(&clean)).unwrap();
    let cache = base.join("clean").join("cache");
    let locked = ["fetch", "--locked", "--offline", "--manifest", m];
    // A run that writes the lock, with the version unchanged.
    let relock = ["fetch", "--offline", "--manifest", m];

    // The vendored pin matches the lock entry.
    for args in [&locked[..], &relock[..]] {
        let out = offline_run(args, &reg, &cache);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        assert_eq!(fs::read_to_string(lock_path(&clean)).unwrap(), lock);
    }
    assert!(
        !app.join("vendor/trout-http-0.3.0").exists(),
        "no source tree is vendored for a registry release"
    );

    // A vendored pin that disagrees with the lock is refused.
    let archive_sha = index
        .lines()
        .find_map(|l| l.strip_prefix("archive_sha256 = \""))
        .map(|h| h.trim_end_matches('"').to_string())
        .unwrap();
    let forged = "0".repeat(64);
    fs::write(&index_path, index.replace(&archive_sha, &forged)).unwrap();
    for args in [&locked[..], &relock[..]] {
        let out = offline_run(args, &reg, &cache);
        let err = stderr(&out);
        assert!(
            !out.status.success(),
            "{args:?}: forged vendored pin accepted"
        );
        assert!(err.contains("L0201"), "{args:?}: {err}");
        assert!(err.contains("`trout-http` 0.3.0"), "{args:?}: {err}");
        assert!(err.contains(&forged), "{args:?}: {err}");
        assert_eq!(fs::read_to_string(lock_path(&clean)).unwrap(), lock);
    }

    // A registry entry without its pin is refused, never taken as a path package.
    for field in ["registry_id", "record_sha256", "archive_sha256"] {
        let stripped: String = index
            .lines()
            .filter(|l| !l.starts_with(field))
            .map(|l| format!("{l}\n"))
            .collect();
        fs::write(&index_path, stripped).unwrap();
        for args in [&locked[..], &relock[..]] {
            let out = offline_run(args, &reg, &cache);
            let err = stderr(&out);
            assert!(
                !out.status.success(),
                "{field} {args:?}: unpinned vendored entry accepted"
            );
            assert!(err.contains("E0149"), "{field} {args:?}: {err}");
            assert!(
                err.contains(&format!("`{field}`")),
                "{field} {args:?}: {err}"
            );
            assert_eq!(fs::read_to_string(lock_path(&clean)).unwrap(), lock);
        }
    }
    fs::write(&index_path, &index).unwrap();
    let out = offline_run(&locked, &reg, &cache);
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn failed_vendor_leaves_lock_and_vendor_unchanged() {
    if skip_in_release("failed_vendor_leaves_lock_and_vendor_unchanged") {
        return;
    }
    let base = fresh_dir("vendor-atomic");
    let mut f = fixture();
    let (_, archive_sha) = publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let clean = vendor_then_copy(&base, &reg, &manifest);
    let m = clean.to_str().unwrap();
    let app = clean.parent().unwrap();
    let blob = feed_dir(&clean).join(blob_rel(&archive_sha));
    let mut bytes = fs::read(&blob).unwrap();
    bytes[0] ^= 1;
    fs::write(&blob, bytes).unwrap();
    let vendor = tree_files(&app.join("vendor"));
    let lock = fs::read_to_string(lock_path(&clean)).unwrap();

    for args in [
        &["vendor", "--offline", "--manifest", m][..],
        &["vendor", "--locked", "--offline", "--manifest", m][..],
    ] {
        let out = offline_run(args, &reg, &base.join("clean").join("cache"));
        assert!(!out.status.success(), "vendor accepted a tampered feed");
        assert_eq!(tree_files(&app.join("vendor")), vendor, "vendor/ changed");
        assert_eq!(fs::read_to_string(lock_path(&clean)).unwrap(), lock);
        for dir in [
            app.to_path_buf(),
            app.join("target"),
            app.parent().unwrap().to_path_buf(),
        ] {
            let leftovers: Vec<String> = fs::read_dir(&dir)
                .map(|l| {
                    l.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                        .filter(|n| n.starts_with('.'))
                        .collect()
                })
                .unwrap_or_default();
            assert!(leftovers.is_empty(), "{}: {leftovers:?}", dir.display());
        }
    }
}

/// A signed record whose `dependencies` disagree with its archive, vendored with pins that
/// name it (as a hostile checkout could): the offline build extracts the archive from the
/// vendored feed and runs every materialize check, so it fails naming the field.
#[test]
fn vendored_lying_record_fails_offline() {
    if skip_in_release("vendored_lying_record_fails_offline") {
        return;
    }
    let base = fresh_dir("vendor-liar");
    let mut f = fixture();
    let (honest_record, archive_sha) = publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let clean = vendor_then_copy(&base, &reg, &manifest);

    // The same keys sign a record claiming no dependencies for an archive that has one.
    let mut liar = fixture();
    let (lying_record, lying_archive) = publish_record(
        &mut liar,
        "trout-http",
        "0.3.0",
        &[("trout-json-extra", "^1.0.0")],
        PLAIN_SRC,
        &[],
        |r| r.dependencies.clear(),
    );
    assert_ne!(lying_record, honest_record);
    let feed = feed_dir(&clean);
    let index = trout_registry::name::PackageName::parse("trout-http")
        .unwrap()
        .index_path();
    for file in [
        index.clone(),
        format!("{index}.sig"),
        "releases/trout-http/0.3.0.json".to_string(),
        "releases/trout-http/0.3.0.sigstore.json".to_string(),
        blob_rel(&lying_archive),
    ] {
        fs::create_dir_all(feed.join(&file).parent().unwrap()).unwrap();
        fs::write(feed.join(&file), &liar.files[&file]).unwrap();
    }
    let vendor_toml = clean.parent().unwrap().join("vendor/vendor.toml");
    let text = fs::read_to_string(&vendor_toml).unwrap();
    let text = text
        .replace(&honest_record, &lying_record)
        .replace(&archive_sha, &lying_archive);
    fs::write(&vendor_toml, text).unwrap();
    // Re-pin and re-seal the lock, as a hostile checkout would.
    let mut lock =
        trout_check::pkg::Lockfile::parse_toml(&fs::read_to_string(lock_path(&clean)).unwrap())
            .unwrap();
    for p in &mut lock.packages {
        if let Some(pin) = &mut p.registry {
            pin.record_sha256 = lying_record.clone();
            pin.archive_sha256 = lying_archive.clone();
        }
    }
    fs::write(
        lock_path(&clean),
        trout_check::pkg::Lockfile::from_packages(lock.packages).to_toml(),
    )
    .unwrap();

    let cache = base.join("clean").join("cache");
    let m = clean.to_str().unwrap();
    let out = offline_run(
        &["build", "--locked", "--offline", "--manifest", m],
        &reg,
        &cache,
    );
    let err = stderr(&out);
    assert!(!out.status.success(), "lying vendored record accepted");
    assert!(err.contains("`dependencies`"), "{err}");
    assert!(src_entries(&cache).is_empty(), "nothing extracted");
}

/// A release that declares a `proof_manifest` is vendored with that blob and builds
/// offline; without the blob the offline build fails naming the field.
#[test]
fn vendored_proof_manifest_works_offline_and_stripped_fails() {
    if skip_in_release("vendored_proof_manifest_works_offline_and_stripped_fails") {
        return;
    }
    let base = fresh_dir("vendor-proofs");
    let mut f = fixture();
    let proofs = b"fixture proof manifest\n".to_vec();
    let proofs_sha = trout_kernel::sha256_hex(&proofs);
    publish_record(&mut f, "trout-http", "0.3.0", &[], PLAIN_SRC, &[], |r| {
        r.proof_manifest = Some(trout_registry::model::Blob {
            sha256: proofs_sha.clone(),
            size: proofs.len() as u64,
        });
    });
    f.files.insert(blob_rel(&proofs_sha), proofs.clone());
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let clean = vendor_then_copy(&base, &reg, &manifest);
    let blob = feed_dir(&clean).join(blob_rel(&proofs_sha));
    assert_eq!(fs::read(&blob).unwrap(), proofs);

    let m = clean.to_str().unwrap();
    let build = ["build", "--locked", "--offline", "--manifest", m];
    let out = offline_run(&build, &reg, &base.join("clean").join("cache"));
    assert!(out.status.success(), "{}", stderr(&out));

    fs::remove_file(&blob).unwrap();
    let out = offline_run(&build, &reg, &base.join("clean").join("cache2"));
    let err = stderr(&out);
    assert!(!out.status.success(), "stripped proof manifest accepted");
    assert!(err.contains("`proof_manifest`"), "{err}");
}

/// The vendored version list and `registry.json` are imported only under their signatures.
#[test]
fn vendored_metadata_with_a_tampered_signature_fails_the_import() {
    if skip_in_release("vendored_metadata_with_a_tampered_signature_fails_the_import") {
        return;
    }
    let base = fresh_dir("vendor-sigs");
    let mut f = fixture();
    publish(&mut f, "trout-http", "0.3.0", PLAIN_SRC, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_app(&base, "^0.3.0");
    let clean = vendor_then_copy(&base, &reg, &manifest);
    let feed = feed_dir(&clean);
    let index = trout_registry::name::PackageName::parse("trout-http")
        .unwrap()
        .index_path();
    let m = clean.to_str().unwrap();
    for (n, file) in [format!("{index}.sig"), "registry.json.sig".to_string()]
        .iter()
        .enumerate()
    {
        let path = feed.join(file);
        let original = fs::read(&path).unwrap();
        let mut sig = original.clone();
        // Change one character inside the signature value, keeping the file well formed.
        let key = original
            .windows(5)
            .position(|w| w == b"\"sig\"")
            .expect("a `sig` field");
        let open = key + 5 + original[key + 5..].iter().position(|b| *b == b'"').unwrap();
        let at = open + 8;
        sig[at] = if sig[at] == b'0' { b'1' } else { b'0' };
        fs::write(&path, &sig).unwrap();
        let cache = base.join("clean").join(format!("cache{n}"));
        let out = offline_run(
            &["fetch", "--locked", "--offline", "--manifest", m],
            &reg,
            &cache,
        );
        let err = stderr(&out);
        assert!(!out.status.success(), "{file}: tampered signature accepted");
        assert!(err.contains("signature"), "{file}: {err}");
        assert!(src_entries(&cache).is_empty(), "{file}: extracted anyway");
        fs::write(&path, original).unwrap();
    }
}

/// `trout add` and `trout remove` accept `--offline`, and their usage says so.
#[test]
fn add_and_remove_usage_lists_offline() {
    for cmd in ["add", "remove"] {
        let out = Command::new(trout_bin()).arg(cmd).output().unwrap();
        assert!(!out.status.success());
        let usage = stderr(&out);
        assert!(
            usage.contains(&format!("usage: trout {cmd} <name>")),
            "{usage}"
        );
        assert!(usage.contains("[--offline]"), "{usage}");
    }
}

/// A registry package `name` defining `impl X { pub fn new() }` that returns `value`.
fn static_new_src(value: i64) -> String {
    format!(
        "pub struct X {{\n    v: i64,\n}}\n\n\
         impl X {{\n    pub fn new() -> i64\n      ens ret == {value}\n    {{\n        {value}\n    }}\n}}\n"
    )
}

#[test]
fn two_registry_deps_each_with_static_new_can_be_combined() {
    if skip_in_release("two_registry_deps_each_with_static_new_can_be_combined") {
        return;
    }
    let base = fresh_dir("two-news");
    let mut f = fixture();
    for (name, value) in [("a", 1), ("b", 2)] {
        let mut owner = f.owners["trout-http"].clone();
        owner[0].identity = workflow_identity(&format!("petal-labs/{name}"), "v*");
        f.owners.insert(name.into(), owner);
        publish(&mut f, name, "1.0.0", &static_new_src(value), &[]);
    }
    let reg = write_registry(&f, &base);
    let app = base.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(
        app.join("trout.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n\n\
         [dependencies]\na = \"1.0.0\"\nb = \"1.0.0\"\n",
    )
    .unwrap();
    fs::write(
        app.join("src").join("main.tr"),
        "use a\nuse b\n\npub fn both() -> i64\n  ens ret == 21\n{\n    a::X::new() + b::X::new() * 10\n}\n\n\
         fn main() -> i64 ! IO {\n    println(a::X::new())\n    println(b::X::new())\n    println(both())\n    0\n}\n",
    )
    .unwrap();
    let manifest = app.join("trout.toml");
    let m = manifest.to_str().unwrap();
    let origin = reg.feed.display().to_string();
    let cache = base.join("cache");
    run_ok(&["fetch", "--manifest", m], &reg, &origin, &cache);
    let verify = run_ok(&["verify", "--locked", m], &reg, &origin, &cache);
    let verify = String::from_utf8_lossy(&verify.stdout);
    assert!(verify.contains("both -> proven"), "{verify}");
    run_ok(&["build", "--locked", m], &reg, &origin, &cache);
    let run = run_ok(&["run", "--locked", m], &reg, &origin, &cache);
    assert_eq!(String::from_utf8_lossy(&run.stdout), "1\n2\n21\n");
}

/// A registry package whose `impl Scorer for A` has an `@unverified` member, listed in the
/// release record under the member's symbol.
const UNVERIFIED_SPEC_MEMBER_SRC: &str = "spec Scorer {\n    fn score(self, x: i64) -> i64\n      ens ret >= 0\n}\n\n\
    pub struct A {\n    v: i64,\n}\n\npub struct B {\n    v: i64,\n}\n\n\
    impl Scorer for A {\n    @unverified\n    pub fn score(self, x: i64) -> i64 {\n        1\n    }\n}\n\n\
    impl Scorer for B {\n    pub fn score(self, x: i64) -> i64 {\n        2\n    }\n}\n";

#[test]
fn unverified_spec_impl_member_accepted_with_trust_flag() {
    if skip_in_release("unverified_spec_impl_member_accepted_with_trust_flag") {
        return;
    }
    let base = fresh_dir("unverified-spec-member");
    let mut f = fixture();
    let (record_sha, _) = publish_record(
        &mut f,
        "trout-http",
        "0.3.0",
        &[],
        UNVERIFIED_SPEC_MEMBER_SRC,
        &[],
        |r| r.unverified = vec!["A::Scorer::score".into()],
    );
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let args = ["add", "trout-http", "--version", "0.3.0", "--manifest", m];
    let err = assert_refused_with_review(&args, &reg, &manifest);
    assert!(err.contains("unverified: A::Scorer::score"), "{err}");
    assert_eq!(
        rerun_line(&err),
        format!(
            "re-run with: trout add trout-http --version 0.3.0 --manifest {m} --trust-unverified trout-http"
        )
    );

    let mut granted = args.to_vec();
    granted.extend(["--trust-unverified", "trout-http"]);
    run_ok(
        &granted,
        &reg,
        &reg.feed.display().to_string(),
        &base.join("cache"),
    );
    let toml = fs::read_to_string(&manifest).unwrap();
    assert!(
        toml.contains("[trust]\nunverified = [\"trout-http\"]\n"),
        "{toml}"
    );
    let lock = fs::read_to_string(lock_path(&manifest)).unwrap();
    assert!(lock.contains(&record_sha), "{lock}");
}

/// A spec whose path has `::` in it, implemented only by test code: its gap's symbol is
/// also the test member's symbol, and acceptance must still refuse it.
#[test]
fn spec_gap_of_a_qualified_spec_implemented_only_by_test_code_is_refused() {
    if skip_in_release("spec_gap_of_a_qualified_spec_implemented_only_by_test_code_is_refused") {
        return;
    }
    let base = fresh_dir("qualified-spec-gap");
    let mut f = fixture();
    let src = "pub fn f() -> i64\n  ens ret >= 1\n{\n    1\n}\n\n\
               spec x::Scorer {\n    fn score(x: i64) -> i64\n      ens ret >= 0\n}\n\n\
               @test\nimpl x::Scorer {\n    fn score(x: i64) -> i64 {\n        0 - 1\n    }\n}\n";
    publish(&mut f, "trout-http", "0.3.0", src, &[]);
    let reg = write_registry(&f, &base);
    let manifest = write_plain_app(&base);
    let m = manifest.to_str().unwrap();
    let toml = snapshot(&manifest);
    let out = trout(
        &["add", "trout-http", "--version", "0.3.0", "--manifest", m],
        &reg.feed.display().to_string(),
        Some(&reg.anchor),
        &base.join("cache"),
    );
    let err = stderr(&out);
    assert!(!out.status.success(), "spec gap accepted: {err}");
    assert!(err.contains("E0177"), "{err}");
    assert!(err.contains("score"), "{err}");
    assert_eq!(snapshot(&manifest), toml);
}
