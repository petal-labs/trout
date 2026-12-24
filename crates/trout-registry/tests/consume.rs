//! The registry backend: authenticated releases, blob store, staging and source cache,
//! over fixture feeds served from directories. No test touches the network.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use trout_check::manifest::ManifestError;
use trout_check::pkg::mvs::RegistryPin;
use trout_check::pkg::registry::RegistryBackend;
use trout_check::pkg::semver::{SemVer, VersionReq};
use trout_check::pkg::source::compute_tree_merkle_hash;
use trout_registry::archive::{ArchiveEntry, ArchiveLimits, extract_tar, write_tar};
use trout_registry::client::{RegistryClient, blob_rel_path};
use trout_registry::consume::{ConsumeConfig, FeedRelease, RegistryConsumer};
use trout_registry::encoding::{FixedClock, UnixTime, hex_encode};
use trout_registry::model::{Blob, KeySet, ReleaseRecord};
use trout_registry::state::StateDir;
use trout_registry::testkit::{
    BundleSpec, Fixture, ed_key, ed_pub, fixture_now, t, workflow_identity,
};
use trout_registry::transport::{DirTransport, Fetched, Transport, Validators};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Archive manifests can only name `trout:public`, so the fixture registry uses that id.
const ID: &str = "trout:public";

fn public_fixture() -> Fixture {
    let mut f = Fixture::new();
    f.registry_id = ID.into();
    f.root.registry_id = ID.into();
    f.files.clear();
    f.write_root();
    f.write_registry(BTreeMap::new());
    f
}

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("trout-consume-it-{}-{tag}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn sha(bytes: &[u8]) -> String {
    trout_kernel::sha256_hex(bytes)
}

fn semver(v: &str) -> SemVer {
    SemVer::parse(v).unwrap()
}

/// A real package archive (`trout.toml` and `src/lib.tr`) and its source-tree hash.
fn package_archive(name: &str, version: &str, deps: &[(&str, &str)]) -> (Vec<u8>, String) {
    let mut toml = format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\n");
    if !deps.is_empty() {
        toml.push_str("\n[dependencies]\n");
        for (n, r) in deps {
            toml.push_str(&format!("{n} = \"{r}\"\n"));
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
                contents: b"pub fn f() -> i64 {\n    1\n}\n".to_vec(),
            },
        ],
    )
    .unwrap();
    let dir = temp_dir("tree");
    extract_tar(&archive, &root, &ArchiveLimits::DEFAULT, &dir).unwrap();
    let tree = compute_tree_merkle_hash(&dir).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    (archive, tree)
}

/// Publishes a real archive signed by the package's authorized workflow. `edit` may change
/// the record before signing. Returns the archive.
fn publish(
    f: &mut Fixture,
    name: &str,
    version: &str,
    deps: &[(&str, &str)],
    edit: impl FnOnce(&mut ReleaseRecord),
) -> Vec<u8> {
    let repo = format!("petal-labs/{name}");
    publish_as(f, name, version, deps, &repo, edit)
}

fn publish_as(
    f: &mut Fixture,
    name: &str,
    version: &str,
    deps: &[(&str, &str)],
    repo: &str,
    edit: impl FnOnce(&mut ReleaseRecord),
) -> Vec<u8> {
    let (archive, tree) = package_archive(name, version, deps);
    let mut record = f.record(name, version, deps, &archive);
    record.source_tree_hash = tree;
    record.effects = vec![];
    edit(&mut record);
    let spec = BundleSpec::new(
        &workflow_identity(repo, &format!("v{version}")),
        t("2026-06-01T12:00:00Z"),
    );
    f.publish_with(record, &archive, &spec);
    archive
}

/// Declares a proof bundle in the record; the caller decides what the feed serves.
fn declare_bundle(record: &mut ReleaseRecord, bundle: &[u8]) {
    record.proof_manifest = Some(Blob {
        sha256: sha(bundle),
        size: bundle.len() as u64,
    });
}

fn blob_feed_path(bytes_sha: &str) -> String {
    format!("blobs/{}", blob_rel_path(bytes_sha))
}

fn write_feed(f: &Fixture) -> PathBuf {
    let dir = temp_dir("feed");
    f.write_to(&dir).unwrap();
    dir
}

fn consumer_cfg(
    f: &Fixture,
    cfg: ConsumeConfig,
) -> Result<RegistryConsumer<FixedClock>, trout_registry::RegistryError> {
    let (root, sig) = f.root_bytes(1);
    RegistryConsumer::with_clock(&root, &sig, cfg, FixedClock(fixture_now()))
}

fn online(f: &Fixture, feed: &Path, cache: &Path) -> RegistryConsumer<FixedClock> {
    let origins: Vec<Box<dyn Transport>> = vec![Box::new(DirTransport::new(feed))];
    consumer_cfg(
        f,
        ConsumeConfig {
            cache_dir: cache.to_path_buf(),
            origins,
            offline: false,
            vendor_feed: None,
        },
    )
    .unwrap()
}

/// An origin that fails the test if it is ever used.
struct Forbidden;

impl Transport for Forbidden {
    fn origin(&self) -> String {
        "https://forbidden.example/".into()
    }
    fn get(&self, path: &str, _: Option<&Validators>) -> trout_registry::Result<Fetched> {
        panic!("offline consumer fetched `{path}`")
    }
    fn get_url(&self, url: &str) -> trout_registry::Result<Fetched> {
        panic!("offline consumer fetched `{url}`")
    }
}

fn src_dir(cache: &Path) -> PathBuf {
    cache.join("registry/src")
}

fn entries(dir: &Path) -> Vec<String> {
    match std::fs::read_dir(dir) {
        Ok(l) => {
            let mut v: Vec<String> = l
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        }
        Err(_) => vec![],
    }
}

fn assert_no_staging(cache: &Path) {
    assert_eq!(
        entries(&cache.join("registry/staging")),
        Vec::<String>::new(),
        "staging must be empty"
    );
    assert!(
        !cache.join("registry/.lock").exists(),
        "the cache lock must be released"
    );
}

fn expect_err<T: std::fmt::Debug>(r: Result<T, ManifestError>) -> ManifestError {
    match r {
        Ok(v) => panic!("expected an error, got {v:?}"),
        Err(e) => e,
    }
}

fn release_pin(c: &RegistryConsumer<FixedClock>, name: &str, version: &str) -> RegistryPin {
    c.release(ID, name, &semver(version), None).unwrap().pin
}

/// Publishes, resolves, then materializes; returns the materialize result.
fn materialize_fresh(
    f: &Fixture,
    name: &str,
    version: &str,
) -> (Result<PathBuf, ManifestError>, PathBuf) {
    let feed = write_feed(f);
    let cache = temp_dir("cache");
    let c = online(f, &feed, &cache);
    let pin = release_pin(&c, name, version);
    (c.materialize(name, &semver(version), &pin), cache)
}

#[test]
fn materialize_accepts_fixture_release() {
    let mut f = public_fixture();
    let bundle = b"proof bundle bytes".to_vec();
    let archive = publish(&mut f, "trout-json-extra", "1.0.0", &[], |r| {
        declare_bundle(r, &bundle)
    });
    f.files
        .insert(blob_feed_path(&sha(&bundle)), bundle.clone());
    publish(
        &mut f,
        "trout-http",
        "0.3.0",
        &[("trout-json-extra", "^1.0.0")],
        |_| {},
    );
    let feed = write_feed(&f);
    let cache = temp_dir("cache");
    let c = online(&f, &feed, &cache);

    let versions = c.versions(ID, "trout-http").unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].version, semver("0.3.0"));
    assert!(!versions[0].yanked);

    let rel = c.release(ID, "trout-http", &semver("0.3.0"), None).unwrap();
    assert_eq!(
        rel.deps,
        vec![(
            "trout-json-extra".to_string(),
            VersionReq::parse("^1.0.0").unwrap()
        )]
    );
    assert_eq!(rel.pin.registry_id, ID);

    let pin = release_pin(&c, "trout-json-extra", "1.0.0");
    assert_eq!(pin.archive_sha256, sha(&archive));
    let dir = c
        .materialize("trout-json-extra", &semver("1.0.0"), &pin)
        .unwrap();
    assert_eq!(
        dir,
        src_dir(&cache).join(format!(
            "trout-json-extra-1.0.0-{}",
            &pin.archive_sha256[..8]
        ))
    );
    assert!(dir.join("trout.toml").is_file());
    assert!(dir.join("src/lib.tr").is_file());
    let (_, tree) = package_archive("trout-json-extra", "1.0.0", &[]);
    assert_eq!(compute_tree_merkle_hash(&dir).unwrap(), tree);
    // The archive and the declared bundle are in the blob store.
    let blobs = cache.join("registry");
    assert_eq!(
        std::fs::read(blobs.join(blob_feed_path(&pin.archive_sha256))).unwrap(),
        archive
    );
    assert_eq!(
        std::fs::read(blobs.join(blob_feed_path(&sha(&bundle)))).unwrap(),
        bundle
    );
    let http = c
        .materialize("trout-http", &semver("0.3.0"), &rel.pin)
        .unwrap();
    assert!(http.join("trout.toml").is_file());
    assert_no_staging(&cache);
}

#[test]
fn changed_archive_byte_fails_and_leaves_no_staging() {
    let mut f = public_fixture();
    let archive = publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let path = blob_feed_path(&sha(&archive));
    let blob = f.files.get_mut(&path).unwrap();
    let i = blob.iter().position(|b| *b == b'1').unwrap();
    blob[i] = b'2';
    let (r, cache) = materialize_fresh(&f, "trout-json-extra", "1.0.0");
    let e = expect_err(r);
    assert_eq!(e.code, "E0510", "{e}");
    assert!(e.message.contains("trout-json-extra"), "{e}");
    assert!(e.message.contains("`archive`"), "{e}");
    assert_eq!(entries(&src_dir(&cache)), Vec::<String>::new());
    assert!(!cache.join("registry").join(&path).exists());
    assert_no_staging(&cache);
}

#[test]
fn stripped_declared_bundle_fails() {
    let mut f = public_fixture();
    let bundle = b"proof bundle bytes".to_vec();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |r| {
        declare_bundle(r, &bundle)
    });
    let (r, cache) = materialize_fresh(&f, "trout-json-extra", "1.0.0");
    let e = expect_err(r);
    assert_eq!(e.code, "E0516", "{e}");
    assert!(e.message.contains("`proof_manifest`"), "{e}");
    assert_eq!(entries(&src_dir(&cache)), Vec::<String>::new());
    assert_no_staging(&cache);
}

#[test]
fn modified_declared_bundle_fails() {
    let mut f = public_fixture();
    let bundle = b"proof bundle bytes".to_vec();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |r| {
        declare_bundle(r, &bundle)
    });
    f.files.insert(
        blob_feed_path(&sha(&bundle)),
        b"proof bundle bytez".to_vec(),
    );
    let (r, cache) = materialize_fresh(&f, "trout-json-extra", "1.0.0");
    let e = expect_err(r);
    assert_eq!(e.code, "E0510", "{e}");
    assert!(e.message.contains("`proof_manifest`"), "{e}");
    assert_eq!(entries(&src_dir(&cache)), Vec::<String>::new());
    assert!(
        !cache
            .join("registry")
            .join(blob_feed_path(&sha(&bundle)))
            .exists()
    );
    assert_no_staging(&cache);
}

#[test]
fn wrong_signer_fails() {
    let mut f = public_fixture();
    publish_as(
        &mut f,
        "trout-json-extra",
        "1.0.0",
        &[],
        "mallory/trout-json-extra",
        |_| {},
    );
    let feed = write_feed(&f);
    let cache = temp_dir("cache");
    let c = online(&f, &feed, &cache);
    let e = expect_err(c.release(ID, "trout-json-extra", &semver("1.0.0"), None));
    assert_eq!(e.code, "E0512", "{e}");
    assert!(e.message.contains("trout-json-extra"), "{e}");
    assert!(e.message.contains("mallory"), "{e}");
}

#[test]
fn modified_dependency_edge_fails() {
    let mut f = public_fixture();
    publish(
        &mut f,
        "trout-http",
        "0.3.0",
        &[("trout-json-extra", "^1.0.0")],
        |r| r.dependencies[0].req = "^1.1.0".into(),
    );
    let (r, cache) = materialize_fresh(&f, "trout-http", "0.3.0");
    let e = expect_err(r);
    assert_eq!(e.code, "E0520", "{e}");
    assert!(e.message.contains("trout-http"), "{e}");
    assert!(e.message.contains("`dependencies`"), "{e}");
    assert_eq!(entries(&src_dir(&cache)), Vec::<String>::new());
    assert_no_staging(&cache);
}

#[test]
fn tree_hash_mismatch_fails() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |r| {
        r.source_tree_hash = format!("sha256:{}", "0".repeat(64))
    });
    let (r, cache) = materialize_fresh(&f, "trout-json-extra", "1.0.0");
    let e = expect_err(r);
    assert_eq!(e.code, "E0520", "{e}");
    assert!(e.message.contains("`source_tree_hash`"), "{e}");
    assert_eq!(entries(&src_dir(&cache)), Vec::<String>::new());
    assert_no_staging(&cache);
}

#[test]
fn revoked_locked_version_fails() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let pin = {
        let feed = write_feed(&f);
        release_pin(
            &online(&f, &feed, &temp_dir("cache")),
            "trout-json-extra",
            "1.0.0",
        )
    };
    f.revoke(
        "trout-json-extra",
        "1.0.0",
        &pin.record_sha256,
        "compromised",
    );
    let feed = write_feed(&f);
    let cache = temp_dir("cache");
    let c = online(&f, &feed, &cache);
    let e = expect_err(c.release(ID, "trout-json-extra", &semver("1.0.0"), Some(&pin)));
    assert_eq!(e.code, "E0514", "{e}");
    assert!(e.message.contains("compromised"), "{e}");
    let e = expect_err(c.materialize("trout-json-extra", &semver("1.0.0"), &pin));
    assert_eq!(e.code, "E0514", "{e}");
    assert_eq!(entries(&src_dir(&cache)), Vec::<String>::new());
    assert_no_staging(&cache);
}

#[test]
fn locked_digest_mismatch_names_the_field() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let feed = write_feed(&f);
    let c = online(&f, &feed, &temp_dir("cache"));
    let mut pin = release_pin(&c, "trout-json-extra", "1.0.0");
    pin.archive_sha256 = "a".repeat(64);
    let e = expect_err(c.release(ID, "trout-json-extra", &semver("1.0.0"), Some(&pin)));
    assert_eq!(e.code, "E0510", "{e}");
    assert!(e.message.contains("`archive_sha256`"), "{e}");
}

#[test]
fn yanked_locked_version_materializes() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let pin = {
        let feed = write_feed(&f);
        release_pin(
            &online(&f, &feed, &temp_dir("cache")),
            "trout-json-extra",
            "1.0.0",
        )
    };
    f.yank("trout-json-extra", "1.0.0", Some("superseded"), true);
    let feed = write_feed(&f);
    let cache = temp_dir("cache");
    let c = online(&f, &feed, &cache);
    let versions = c.versions(ID, "trout-json-extra").unwrap();
    assert!(versions[0].yanked);
    let rel = c
        .release(ID, "trout-json-extra", &semver("1.0.0"), Some(&pin))
        .unwrap();
    assert_eq!(rel.pin, pin);
    let dir = c
        .materialize("trout-json-extra", &semver("1.0.0"), &pin)
        .unwrap();
    assert!(dir.join("trout.toml").is_file());
    assert_no_staging(&cache);
}

#[test]
fn concurrent_materialize_shares_cache() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let feed = write_feed(&f);
    let cache = temp_dir("cache");
    let pin = release_pin(&online(&f, &feed, &cache), "trout-json-extra", "1.0.0");
    let consumers = [online(&f, &feed, &cache), online(&f, &feed, &cache)];
    let dirs: Vec<PathBuf> = std::thread::scope(|s| {
        let handles: Vec<_> = consumers
            .iter()
            .map(|c| s.spawn(|| c.materialize("trout-json-extra", &semver("1.0.0"), &pin)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap().unwrap())
            .collect()
    });
    assert_eq!(dirs[0], dirs[1]);
    assert_eq!(entries(&src_dir(&cache)).len(), 1);
    assert!(dirs[0].join("trout.toml").is_file());
    assert_no_staging(&cache);
}

#[test]
fn import_from_dir_offline_then_materialize() {
    let mut f = public_fixture();
    let bundle = b"proof bundle bytes".to_vec();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |r| {
        declare_bundle(r, &bundle)
    });
    f.files
        .insert(blob_feed_path(&sha(&bundle)), bundle.clone());
    let vendor = write_feed(&f);
    let cache = temp_dir("cache");
    let offline = |vendor_feed: Option<PathBuf>| {
        consumer_cfg(
            &f,
            ConsumeConfig {
                cache_dir: cache.clone(),
                origins: vec![Box::new(Forbidden)],
                offline: true,
                vendor_feed,
            },
        )
        .unwrap()
    };
    let c = offline(Some(vendor.clone()));
    let versions = c.versions(ID, "trout-json-extra").unwrap();
    assert_eq!(versions[0].version, semver("1.0.0"));
    let pin = release_pin(&c, "trout-json-extra", "1.0.0");
    let dir = c
        .materialize("trout-json-extra", &semver("1.0.0"), &pin)
        .unwrap();
    assert!(dir.join("trout.toml").is_file());
    assert_no_staging(&cache);

    // A later offline run needs only the verified state, even without the vendor feed.
    std::fs::remove_dir_all(src_dir(&cache)).unwrap();
    std::fs::remove_dir_all(cache.join("registry/blobs")).unwrap();
    let c = offline(None);
    let rel = c
        .release(ID, "trout-json-extra", &semver("1.0.0"), Some(&pin))
        .unwrap();
    assert_eq!(rel.pin, pin);
    assert_eq!(
        c.materialize("trout-json-extra", &semver("1.0.0"), &pin)
            .unwrap(),
        dir
    );
}

#[test]
fn import_refuses_tampered_or_unsigned_documents() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let import = |vendor: &Path| {
        consumer_cfg(
            &f,
            ConsumeConfig {
                cache_dir: temp_dir("cache"),
                origins: vec![],
                offline: true,
                vendor_feed: Some(vendor.to_path_buf()),
            },
        )
        .map(|_| ())
    };
    let index = "index/tr/ou/trout-json-extra.json";

    let tampered = write_feed(&f);
    // Still a well-formed document, with one digest character changed.
    let mut bytes = f.files[index].clone();
    let key = b"\"record_sha256\":\"";
    let i = bytes.windows(key.len()).position(|w| w == key).unwrap() + key.len();
    bytes[i] = if bytes[i] == b'0' { b'1' } else { b'0' };
    std::fs::write(tampered.join(index), bytes).unwrap();
    let e = import(&tampered).unwrap_err();
    assert_eq!(e.code(), "E0505", "{e}");

    let unsigned = write_feed(&f);
    std::fs::remove_file(unsigned.join(format!("{index}.sig"))).unwrap();
    let e = import(&unsigned).unwrap_err();
    assert_eq!(e.code(), "E0505", "{e}");

    let record = write_feed(&f);
    let rp = "releases/trout-json-extra/1.0.0.json";
    let mut bytes = f.files[rp].clone();
    bytes.push(b' ');
    std::fs::write(record.join(rp), bytes).unwrap();
    let e = import(&record).unwrap_err();
    assert_eq!(e.code(), "E0510", "{e}");
}

#[test]
fn import_skips_older_vendored_root() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let vendor = write_feed(&f);
    f.rotate_root(None, |_| {});
    f.write_registry(BTreeMap::new());
    let feed = write_feed(&f);
    let cache = temp_dir("cache");
    // An online run moves the verified state to root 2.
    online(&f, &feed, &cache)
        .versions(ID, "trout-json-extra")
        .unwrap();
    let state = StateDir::new(cache.join("registry/trout-public/state"));
    assert_eq!(state.load().unwrap().root_version, 2);

    let (root, sig) = f.root_bytes(1);
    let mut client = RegistryClient::new(
        ID,
        &root,
        &sig,
        vec![],
        state.clone(),
        FixedClock(fixture_now()),
    )
    .unwrap();
    let report = client.import_from_dir(&vendor).unwrap();
    assert!(report.skipped.contains(&"root/1.root.json".to_string()));
    assert!(report.skipped.contains(&"registry.json".to_string()));
    assert_eq!(client.root().version, 2);
    assert_eq!(state.load().unwrap().root_version, 2);

    // The consumer's import of the same vendored copy succeeds and works offline.
    let c = consumer_cfg(
        &f,
        ConsumeConfig {
            cache_dir: cache.clone(),
            origins: vec![],
            offline: true,
            vendor_feed: Some(vendor),
        },
    )
    .unwrap();
    let pin = release_pin(&c, "trout-json-extra", "1.0.0");
    c.materialize("trout-json-extra", &semver("1.0.0"), &pin)
        .unwrap();
    assert_eq!(state.load().unwrap().root_version, 2);
}

#[test]
fn cold_and_cached_give_same_result() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let feed = write_feed(&f);
    let v = semver("1.0.0");

    let cold = temp_dir("cache");
    let c = online(&f, &feed, &cold);
    let pin = release_pin(&c, "trout-json-extra", "1.0.0");
    let first = c.materialize("trout-json-extra", &v, &pin).unwrap();
    let cached = online(&f, &feed, &cold)
        .materialize("trout-json-extra", &v, &pin)
        .unwrap();
    assert_eq!(first, cached);

    let other = temp_dir("cache");
    let again = online(&f, &feed, &other)
        .materialize("trout-json-extra", &v, &pin)
        .unwrap();
    assert_eq!(first.file_name(), again.file_name());
    assert_eq!(
        compute_tree_merkle_hash(&first).unwrap(),
        compute_tree_merkle_hash(&again).unwrap()
    );
    assert_eq!(
        hex_encode(&std::fs::read(first.join("trout.toml")).unwrap()),
        hex_encode(&std::fs::read(again.join("trout.toml")).unwrap())
    );
    assert_no_staging(&cold);
    assert_no_staging(&other);
}

#[test]
fn cached_src_with_wrong_pin_fails() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let feed = write_feed(&f);
    let cache = temp_dir("cache");
    let c = online(&f, &feed, &cache);
    let pin = release_pin(&c, "trout-json-extra", "1.0.0");
    let v = semver("1.0.0");
    c.materialize("trout-json-extra", &v, &pin).unwrap();

    // Same cache directory name (first 8 hex digits), different full archive digest.
    let mut forged = pin.clone();
    forged.archive_sha256 = format!("{}{}", &pin.archive_sha256[..8], "0".repeat(56));
    let e = expect_err(c.materialize("trout-json-extra", &v, &forged));
    assert_eq!(e.code, "E0510", "{e}");
    assert!(e.message.contains("`archive_sha256`"), "{e}");

    let mut stale = pin.clone();
    stale.record_sha256 = "b".repeat(64);
    let e = expect_err(online(&f, &feed, &cache).materialize("trout-json-extra", &v, &stale));
    assert_eq!(e.code, "E0510", "{e}");
    assert!(e.message.contains("`record_sha256`"), "{e}");
    assert_no_staging(&cache);
}

#[test]
fn revoked_after_cache_fails() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let cache = temp_dir("cache");
    let v = semver("1.0.0");
    let pin = {
        let feed = write_feed(&f);
        let c = online(&f, &feed, &cache);
        let pin = release_pin(&c, "trout-json-extra", "1.0.0");
        c.materialize("trout-json-extra", &v, &pin).unwrap();
        pin
    };
    f.revoke(
        "trout-json-extra",
        "1.0.0",
        &pin.record_sha256,
        "compromised",
    );
    let feed = write_feed(&f);
    let e = expect_err(online(&f, &feed, &cache).materialize("trout-json-extra", &v, &pin));
    assert_eq!(e.code, "E0514", "{e}");
    assert!(e.message.contains("trout-json-extra"), "{e}");
    // Offline, the cached newer root still revokes it.
    let offline = consumer_cfg(
        &f,
        ConsumeConfig {
            cache_dir: cache.clone(),
            origins: vec![Box::new(Forbidden)],
            offline: true,
            vendor_feed: None,
        },
    )
    .unwrap();
    let e = expect_err(offline.materialize("trout-json-extra", &v, &pin));
    assert_eq!(e.code, "E0514", "{e}");
    assert_no_staging(&cache);
}

#[test]
fn dependency_on_other_registry_fails() {
    // The fixture registry is `trout:fixture`, but an archive manifest's version-only
    // dependency means `trout:public`.
    let mut f = Fixture::new();
    publish(
        &mut f,
        "trout-http",
        "0.3.0",
        &[("trout-json-extra", "^1.0.0")],
        |_| {},
    );
    let feed = write_feed(&f);
    let cache = temp_dir("cache");
    let c = online(&f, &feed, &cache);
    let pin = c
        .release("trout:fixture", "trout-http", &semver("0.3.0"), None)
        .unwrap()
        .pin;
    let e = expect_err(c.materialize("trout-http", &semver("0.3.0"), &pin));
    assert_eq!(e.code, "E0520", "{e}");
    assert!(e.message.contains("`dependencies`"), "{e}");
    assert!(e.message.contains("trout:fixture"), "{e}");
    assert_eq!(entries(&src_dir(&cache)), Vec::<String>::new());
    assert_no_staging(&cache);
}

#[test]
fn older_client_refuses_documents_older_than_saved_state() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let old_feed = write_feed(&f);
    let state_root = temp_dir("state");
    let state = StateDir::new(&state_root);
    let client = |origins: Vec<Box<dyn Transport>>| {
        let (root, sig) = f.root_bytes(1);
        RegistryClient::new(
            ID,
            &root,
            &sig,
            origins,
            state.clone(),
            FixedClock(fixture_now()),
        )
        .unwrap()
    };
    // Seed the state, then load it into two clients; the older one still reads the old feed
    // and already holds its `registry.json`.
    client(vec![]).import_from_dir(&old_feed).unwrap();
    let mut old = client(vec![Box::new(DirTransport::new(&old_feed))]);
    old.refresh_registry().unwrap();
    let mut new = client(vec![]);

    publish(&mut f, "trout-json-extra", "1.1.0", &[], |_| {});
    f.rotate_root(None, |_| {});
    f.write_registry(BTreeMap::new());
    let new_feed = write_feed(&f);
    new.import_from_dir(&new_feed).unwrap();
    let advanced = state.load().unwrap();
    assert_eq!(advanced.root_version, 2);

    // The older client compares with what the newer one saved, not only its own view.
    let e = old.resolve("trout-json-extra").unwrap_err();
    assert_eq!(e.kind, trout_registry::ErrorKind::Rollback, "{e}");
    assert!(e.message.contains("version list"), "{e}");
    // Its origin answers "not modified" for `registry.json`, so it reads the verified copy,
    // which is now the newer one: never the generation it held before.
    let generation = old.refresh_registry().unwrap().generation;
    assert_eq!(
        Some(generation),
        advanced.registry.as_ref().map(|d| d.generation)
    );
    // Without cache validators the origin serves its older `registry.json`, refused.
    std::fs::remove_dir_all(state_root.join("validators")).unwrap();
    let e = old.refresh_registry().unwrap_err();
    assert_eq!(e.kind, trout_registry::ErrorKind::Rollback, "{e}");
    assert!(e.message.contains("registry.json"), "{e}");
    assert_eq!(old.root().version, 2);
    assert_eq!(state.load().unwrap(), advanced);
}

#[test]
fn cached_src_tampered_fails_and_is_kept() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let feed = write_feed(&f);
    let cache = temp_dir("cache");
    let c = online(&f, &feed, &cache);
    let pin = release_pin(&c, "trout-json-extra", "1.0.0");
    let v = semver("1.0.0");
    let dir = c.materialize("trout-json-extra", &v, &pin).unwrap();
    std::fs::write(dir.join("src/lib.tr"), "pub fn f() -> i64 {\n    2\n}\n").unwrap();

    let e = expect_err(online(&f, &feed, &cache).materialize("trout-json-extra", &v, &pin));
    assert_eq!(e.code, "E0510", "{e}");
    assert!(
        e.message
            .contains("registry package `trout-json-extra` 1.0.0"),
        "{e}"
    );
    assert!(e.message.contains("`source_tree_hash`"), "{e}");
    assert!(e.message.contains(&dir.display().to_string()), "{e}");
    assert!(
        dir.join("src/lib.tr").is_file(),
        "the cached directory is not deleted"
    );
    assert_no_staging(&cache);
}

#[test]
fn import_skips_older_document_signed_by_rotated_key() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let vendor = write_feed(&f);
    // Root 2 replaces the index key; the feed re-signs everything with the new key.
    let new_key = ed_key(11);
    f.rotate_root(None, |r| {
        r.index_keys = KeySet {
            threshold: 1,
            keys: vec![ed_pub(&new_key)],
        }
    });
    f.index_key = new_key;
    f.write_registry(BTreeMap::new());
    f.write_index("trout-json-extra", t("2027-01-31T00:00:00Z"));
    let feed = write_feed(&f);
    let cache = temp_dir("cache");
    online(&f, &feed, &cache)
        .versions(ID, "trout-json-extra")
        .unwrap();

    let state = StateDir::new(cache.join("registry/trout-public/state"));
    let (root, sig) = f.root_bytes(1);
    let mut client =
        RegistryClient::new(ID, &root, &sig, vec![], state, FixedClock(fixture_now())).unwrap();
    let report = client.import_from_dir(&vendor).unwrap();
    assert!(report.skipped.contains(&"registry.json".to_string()));
    assert!(
        report
            .skipped
            .contains(&"index/tr/ou/trout-json-extra.json".to_string())
    );
    assert!(
        report
            .imported
            .contains(&"releases/trout-json-extra/1.0.0.json".to_string())
    );
}

/// An origin that is down: every request fails with a transport error.
struct Down;

impl Transport for Down {
    fn origin(&self) -> String {
        "https://down.example/".into()
    }
    fn get(&self, path: &str, _: Option<&Validators>) -> trout_registry::Result<Fetched> {
        Err(trout_registry::RegistryError::new(
            trout_registry::ErrorKind::Transport,
            format!("GET {path}: connection refused"),
        ))
    }
    fn get_url(&self, url: &str) -> trout_registry::Result<Fetched> {
        self.get(url, None)
    }
}

fn down(f: &Fixture, cache: &Path) -> RegistryConsumer<FixedClock> {
    down_at(f, cache, fixture_now())
}

fn down_at(f: &Fixture, cache: &Path, now: UnixTime) -> RegistryConsumer<FixedClock> {
    let (root, sig) = f.root_bytes(1);
    RegistryConsumer::with_clock(
        &root,
        &sig,
        ConsumeConfig {
            cache_dir: cache.to_path_buf(),
            origins: vec![Box::new(Down)],
            offline: false,
            vendor_feed: None,
        },
        FixedClock(now),
    )
    .unwrap()
}

#[test]
fn locked_release_with_dead_origin_uses_verified_state() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let v = semver("1.0.0");
    let cache = temp_dir("cache");
    let pin = {
        let feed = write_feed(&f);
        let c = online(&f, &feed, &cache);
        let pin = release_pin(&c, "trout-json-extra", "1.0.0");
        c.materialize("trout-json-extra", &v, &pin).unwrap();
        pin
    };

    // Warm cache: the pin verifies from verified state and the source is reused.
    let c = down(&f, &cache);
    let rel = c.release(ID, "trout-json-extra", &v, Some(&pin)).unwrap();
    assert_eq!(rel.pin, pin);
    let dir = c.materialize("trout-json-extra", &v, &pin).unwrap();
    assert!(dir.join("trout.toml").is_file());

    // Integrity errors never fall back to an unreachable-origin answer.
    let mut wrong = pin.clone();
    wrong.archive_sha256 = "a".repeat(64);
    let e = expect_err(c.release(ID, "trout-json-extra", &v, Some(&wrong)));
    assert_eq!(e.code, "E0510", "{e}");

    // Cold cache: nothing verified to fall back to, so the transport error is reported.
    let e =
        expect_err(down(&f, &temp_dir("cache")).release(ID, "trout-json-extra", &v, Some(&pin)));
    assert_eq!(e.code, "E0517", "{e}");
    assert!(e.message.contains("connection refused"), "{e}");
}

#[test]
fn dead_origin_with_expired_cached_metadata_fails_with_hint() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let v = semver("1.0.0");
    let cache = temp_dir("cache");
    let pin = {
        let feed = write_feed(&f);
        let c = online(&f, &feed, &cache);
        let pin = release_pin(&c, "trout-json-extra", "1.0.0");
        c.materialize("trout-json-extra", &v, &pin).unwrap();
        pin
    };
    // `registry.json` and the version list expire on 2027-01-31.
    let later = t("2027-03-01T00:00:00Z");
    let e = expect_err(down_at(&f, &cache, later).release(ID, "trout-json-extra", &v, Some(&pin)));
    assert_eq!(e.code, "E0517", "{e}");
    assert!(e.message.contains("connection refused"), "{e}");
    assert!(e.message.contains("expired"), "{e}");
    assert!(
        e.message
            .contains("use --offline to build from cached metadata"),
        "{e}"
    );
    let e = expect_err(down_at(&f, &cache, later).materialize("trout-json-extra", &v, &pin));
    assert_eq!(e.code, "E0517", "{e}");

    // An explicit offline consumer accepts the expired cached metadata.
    let (root, sig) = f.root_bytes(1);
    let offline = RegistryConsumer::with_clock(
        &root,
        &sig,
        ConsumeConfig {
            cache_dir: cache.clone(),
            origins: vec![Box::new(Forbidden)],
            offline: true,
            vendor_feed: None,
        },
        FixedClock(later),
    )
    .unwrap();
    offline
        .release(ID, "trout-json-extra", &v, Some(&pin))
        .unwrap();
}

/// Every file under `dir`, as sorted relative paths.
fn feed_files(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.push(
                    path.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

#[test]
fn export_feed_carries_only_what_the_releases_need_and_imports_offline() {
    let mut f = public_fixture();
    let bundle = b"proof bundle bytes".to_vec();
    let archive = publish(&mut f, "trout-json-extra", "1.0.0", &[], |r| {
        declare_bundle(r, &bundle)
    });
    f.files
        .insert(blob_feed_path(&sha(&bundle)), bundle.clone());
    publish(&mut f, "trout-json-extra", "1.1.0", &[], |_| {});
    publish(&mut f, "trout-http", "0.3.0", &[], |_| {});
    f.rotate_root(None, |_| {});
    f.write_registry(BTreeMap::new());
    let feed = write_feed(&f);
    let cache = temp_dir("cache");
    let c = online(&f, &feed, &cache);
    let pin = release_pin(&c, "trout-json-extra", "1.0.0");
    c.materialize("trout-json-extra", &semver("1.0.0"), &pin)
        .unwrap();

    let dest = temp_dir("vendored");
    c.export_feed(
        &dest,
        &[FeedRelease {
            name: "trout-json-extra".into(),
            version: "1.0.0".into(),
            pin: pin.clone(),
        }],
    )
    .unwrap();
    let index = "index/tr/ou/trout-json-extra.json";
    let mut want = vec![
        "root/1.root.json".to_string(),
        "root/1.root.json.sig".into(),
        "root/2.root.json".into(),
        "root/2.root.json.sig".into(),
        "registry.json".into(),
        "registry.json.sig".into(),
        index.into(),
        format!("{index}.sig"),
        "releases/trout-json-extra/1.0.0.json".into(),
        "releases/trout-json-extra/1.0.0.sigstore.json".into(),
        blob_feed_path(&sha(&archive)),
        blob_feed_path(&sha(&bundle)),
    ];
    want.sort();
    assert_eq!(feed_files(&dest), want);
    for path in &want {
        assert_eq!(
            std::fs::read(dest.join(path)).unwrap(),
            f.files[path],
            "{path}"
        );
    }

    // A clean machine imports the exported feed and works offline from it alone.
    let clean = temp_dir("clean-cache");
    let offline = consumer_cfg(
        &f,
        ConsumeConfig {
            cache_dir: clean.clone(),
            origins: vec![Box::new(Forbidden)],
            offline: true,
            vendor_feed: Some(dest),
        },
    )
    .unwrap();
    let rel = offline
        .release(ID, "trout-json-extra", &semver("1.0.0"), Some(&pin))
        .unwrap();
    assert_eq!(rel.pin, pin);
    offline
        .materialize("trout-json-extra", &semver("1.0.0"), &pin)
        .unwrap();
    assert_no_staging(&clean);
}

#[test]
fn export_feed_refuses_a_pin_the_cache_does_not_hold() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let feed = write_feed(&f);
    let c = online(&f, &feed, &temp_dir("cache"));
    let mut pin = release_pin(&c, "trout-json-extra", "1.0.0");
    pin.record_sha256 = "0".repeat(64);
    let e = c
        .export_feed(
            &temp_dir("vendored"),
            &[FeedRelease {
                name: "trout-json-extra".into(),
                version: "1.0.0".into(),
                pin,
            }],
        )
        .unwrap_err();
    assert!(e.message.contains("pinned `record_sha256`"), "{e}");
}

#[test]
fn offline_blobs_use_relative_paths_whatever_the_routes() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    f.write_registry(BTreeMap::from([(
        "*".to_string(),
        "https://blobs.example/".to_string(),
    )]));
    let vendor = write_feed(&f);
    let cache = temp_dir("cache");
    let c = consumer_cfg(
        &f,
        ConsumeConfig {
            cache_dir: cache.clone(),
            origins: vec![Box::new(Forbidden)],
            offline: true,
            vendor_feed: Some(vendor),
        },
    )
    .unwrap();
    let pin = release_pin(&c, "trout-json-extra", "1.0.0");
    c.materialize("trout-json-extra", &semver("1.0.0"), &pin)
        .unwrap();
    assert_no_staging(&cache);
}

#[test]
fn revoked_record_missing_from_the_state_reports_its_revocation() {
    let mut f = public_fixture();
    publish(&mut f, "trout-json-extra", "1.0.0", &[], |_| {});
    let record_sha = sha(&f.files["releases/trout-json-extra/1.0.0.json"]);
    f.revoke("trout-json-extra", "1.0.0", &record_sha, "compromised");
    f.write_registry(BTreeMap::new());
    let feed = write_feed(&f);
    let cache = temp_dir("cache");
    // The state learns root 2 and the version list, never the record.
    online(&f, &feed, &cache)
        .versions(ID, "trout-json-extra")
        .unwrap();
    let c = consumer_cfg(
        &f,
        ConsumeConfig {
            cache_dir: cache,
            origins: vec![],
            offline: true,
            vendor_feed: None,
        },
    )
    .unwrap();
    let pin = RegistryPin {
        registry_id: ID.into(),
        record_sha256: record_sha,
        archive_sha256: "a".repeat(64),
    };
    let e = expect_err(c.release(ID, "trout-json-extra", &semver("1.0.0"), Some(&pin)));
    assert!(e.message.contains("was revoked: compromised"), "{e}");
}
