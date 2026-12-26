//! Fixture-based interoperability tests for the signed sparse registry protocol.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use trout_registry::client::{BlobLocation, RegistryClient, RegistryLockInput};
use trout_registry::encoding::FixedClock;
use trout_registry::model::{Authorization, IdentityKind, IndexDoc, RootDoc};
use trout_registry::state::StateDir;
use trout_registry::testkit::{
    BundleSpec, Fixture, ISSUER, REGISTRY_ID, ed_key, fixture_now, t, workflow_identity,
};
use trout_registry::transport::{DirTransport, Fetched, Transport, Validators};
use trout_registry::{ErrorKind, Result};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!(
        "trout-registry-it-{}-{tag}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn feed_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/feed")
}

/// Records every request so tests can assert which files were fetched.
#[derive(Clone)]
struct Recording {
    inner: DirTransport,
    log: Arc<Mutex<Vec<(String, &'static str)>>>,
}

impl Recording {
    fn new(dir: &Path) -> Self {
        Self {
            inner: DirTransport::new(dir),
            log: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl Transport for Recording {
    fn origin(&self) -> String {
        self.inner.origin()
    }
    fn get(&self, path: &str, cached: Option<&Validators>) -> Result<Fetched> {
        let r = self.inner.get(path, cached)?;
        let kind = match &r {
            Fetched::Body { .. } => "body",
            Fetched::NotModified => "304",
            Fetched::NotFound => "404",
        };
        self.log.lock().unwrap().push((path.to_string(), kind));
        Ok(r)
    }
    fn get_url(&self, url: &str) -> Result<Fetched> {
        self.inner.get_url(url)
    }
}

/// An origin that is always down.
struct Down;

impl Transport for Down {
    fn origin(&self) -> String {
        "https://down.example/".into()
    }
    fn get(&self, _: &str, _: Option<&Validators>) -> Result<Fetched> {
        Err(trout_registry::RegistryError::new(
            ErrorKind::Transport,
            "connection refused",
        ))
    }
    fn get_url(&self, _: &str) -> Result<Fetched> {
        Err(trout_registry::RegistryError::new(
            ErrorKind::Transport,
            "connection refused",
        ))
    }
}

/// A transport serving files from memory that tests can swap between requests.
#[derive(Clone)]
struct Memory(Arc<Mutex<BTreeMap<String, Vec<u8>>>>);

impl Transport for Memory {
    fn origin(&self) -> String {
        "mem://".into()
    }
    fn get(&self, path: &str, _: Option<&Validators>) -> Result<Fetched> {
        Ok(match self.0.lock().unwrap().get(path) {
            Some(b) => Fetched::Body {
                bytes: b.clone(),
                validators: Validators::default(),
            },
            None => Fetched::NotFound,
        })
    }
    fn get_url(&self, url: &str) -> Result<Fetched> {
        match url.find("sha256/") {
            Some(i) => self.get(&format!("blobs/{}", &url[i..]), None),
            None => Ok(Fetched::NotFound),
        }
    }
}

type Client = RegistryClient<FixedClock>;

fn client_with(
    f: &Fixture,
    origins: Vec<Box<dyn Transport>>,
    state: &Path,
    now: i64,
) -> Result<Client> {
    let (root, sig) = f.root_bytes(1);
    RegistryClient::new(
        REGISTRY_ID,
        &root,
        &sig,
        origins,
        StateDir::new(state),
        FixedClock(now),
    )
}

fn memory(f: &Fixture) -> Memory {
    Memory(Arc::new(Mutex::new(f.files.clone())))
}

fn mem_client(f: &Fixture) -> (Client, Memory, PathBuf) {
    let m = memory(f);
    let state = temp_dir("state");
    let c = client_with(f, vec![Box::new(m.clone())], &state, fixture_now()).unwrap();
    (c, m, state)
}

fn kind<T>(r: Result<T>) -> ErrorKind {
    match r {
        Ok(_) => panic!("expected an error, got Ok"),
        Err(e) => e.kind,
    }
}

// ---------------------------------------------------------------------------
// Example feed
// ---------------------------------------------------------------------------

#[test]
fn checked_in_feed_matches_generator() {
    let f = Fixture::example();
    let mut on_disk = BTreeMap::new();
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                let rel = p
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, std::fs::read(&p).unwrap());
            }
        }
    }
    walk(&feed_dir(), &feed_dir(), &mut on_disk);
    assert_eq!(
        on_disk.keys().collect::<Vec<_>>(),
        f.files.keys().collect::<Vec<_>>(),
        "regenerate with `cargo run -p trout-registry --features testkit --example gen_fixtures`"
    );
    for (k, v) in &f.files {
        assert!(
            &on_disk[k] == v,
            "{k} differs from the generator output; regenerate with `cargo run -p trout-registry --features testkit --example gen_fixtures`"
        );
    }
}

#[test]
fn resolves_known_package_from_metadata_alone() {
    let f = Fixture::example();
    let rec = Recording::new(&feed_dir());
    let state = temp_dir("meta");
    let mut c = client_with(&f, vec![Box::new(rec.clone())], &state, fixture_now()).unwrap();
    let list = c.resolve("trout-http").unwrap();
    assert_eq!(list.id.to_string(), "trout:fixture/trout-http");
    let selectable: Vec<_> = list
        .selectable()
        .iter()
        .map(|e| e.version.clone())
        .collect();
    assert_eq!(selectable, vec!["0.3.0"]);
    let fetched: Vec<String> = rec
        .log
        .lock()
        .unwrap()
        .iter()
        .map(|(p, _)| p.clone())
        .collect();
    assert!(
        fetched.iter().all(|p| !p.starts_with("blobs/")
            && !p.starts_with("releases/")
            && !p.contains("catalog")),
        "resolution fetched more than metadata: {fetched:?}"
    );
    assert!(fetched.contains(&"index/tr/ou/trout-http.json".to_string()));

    // Verifying the chosen release still downloads no archive.
    let rel = c.release("trout-http", "0.3.0").unwrap();
    assert_eq!(
        rel.evidence.identity,
        workflow_identity("petal-labs/trout-http", "v0.3.0")
    );
    assert_eq!(rel.evidence.signed_at, t("2026-06-01T12:00:00Z"));
    assert_eq!(rel.record.dependencies[0].name, "trout-json-extra");
    assert_eq!(rel.record.proof_counts.proved, 142);
    assert!(!rel.yanked);
    assert!(
        rec.log
            .lock()
            .unwrap()
            .iter()
            .all(|(p, _)| !p.starts_with("blobs/"))
    );

    // The dependency resolves the same way.
    let dep = c.release("trout-json-extra", "1.0.0").unwrap();
    assert_eq!(dep.lock_input().name, "trout-json-extra");

    // Conditional requests: a second client run reuses cached copies via 304s.
    let mut again = client_with(&f, vec![Box::new(rec.clone())], &state, fixture_now()).unwrap();
    rec.log.lock().unwrap().clear();
    again.resolve("trout-http").unwrap();
    assert!(rec.log.lock().unwrap().iter().any(|(_, k)| *k == "304"));
}

#[test]
fn archive_download_checks_digest_and_size() {
    let f = Fixture::example();
    let (mut c, m, _) = mem_client(&f);
    let rel = c.release("trout-http", "0.3.0").unwrap();
    let bytes = c.fetch_blob(&rel.record.archive).unwrap();
    assert_eq!(bytes, b"trout-http-0.3.0 archive bytes");
    let path = format!(
        "blobs/sha256/{}/{}",
        &rel.record.archive.sha256[..2],
        rel.record.archive.sha256
    );
    m.0.lock()
        .unwrap()
        .insert(path, b"trout-http-0.3.0 archive bytez".to_vec());
    assert_eq!(kind(c.fetch_blob(&rel.record.archive)), ErrorKind::Digest);
}

// ---------------------------------------------------------------------------
// Portability across origins
// ---------------------------------------------------------------------------

#[test]
fn two_origins_yield_identical_identity_and_lock_inputs() {
    let f = Fixture::example();
    let (a, b) = (temp_dir("origin-a"), temp_dir("origin-b"));
    f.write_to(&a).unwrap();
    f.write_to(&b).unwrap();
    let lock = |origin: &Path| -> (Vec<RegistryLockInput>, String) {
        let mut c = client_with(
            &f,
            vec![Box::new(DirTransport::new(origin))],
            &temp_dir("s"),
            fixture_now(),
        )
        .unwrap();
        let list = c.resolve("trout-http").unwrap();
        let locks = vec![
            c.release("trout-http", "0.3.0").unwrap().lock_input(),
            c.release("trout-json-extra", "1.0.0").unwrap().lock_input(),
        ];
        (locks, list.id.to_string())
    };
    let (la, ida) = lock(&a);
    let (lb, idb) = lock(&b);
    assert_eq!(la, lb);
    assert_eq!(ida, idb);
    let debug = format!("{la:?}");
    assert!(!debug.contains(&a.display().to_string()) && !debug.contains("file://"));

    // Switch origins: disable the first, clear caches, verify the lock from the second.
    std::fs::remove_dir_all(&a).unwrap();
    let mut c = client_with(
        &f,
        vec![
            Box::new(DirTransport::new(&a)),
            Box::new(DirTransport::new(&b)),
        ],
        &temp_dir("s2"),
        fixture_now(),
    )
    .unwrap();
    for l in &la {
        assert_eq!(&c.verify_locked(l).unwrap().lock_input(), l);
    }
}

#[test]
fn fails_over_between_origins_mid_resolution() {
    let f = Fixture::example();
    let (a, b) = (temp_dir("fa"), temp_dir("fb"));
    f.write_to(&a).unwrap();
    f.write_to(&b).unwrap();
    // Origin A lacks the release files; origin 0 is down entirely.
    std::fs::remove_dir_all(a.join("releases")).unwrap();
    let mut c = client_with(
        &f,
        vec![
            Box::new(Down),
            Box::new(DirTransport::new(&a)),
            Box::new(DirTransport::new(&b)),
        ],
        &temp_dir("fs"),
        fixture_now(),
    )
    .unwrap();
    assert_eq!(
        c.release("trout-http", "0.3.0").unwrap().record.version,
        "0.3.0"
    );

    // With every origin down the failure is reported, not mistaken for absence.
    let mut down = client_with(&f, vec![Box::new(Down)], &temp_dir("fd"), fixture_now()).unwrap();
    assert_eq!(kind(down.resolve("trout-http")), ErrorKind::Transport);
    // A package no origin has is NotFound.
    let mut c2 = client_with(
        &f,
        vec![Box::new(DirTransport::new(&b))],
        &temp_dir("fn"),
        fixture_now(),
    )
    .unwrap();
    assert_eq!(kind(c2.resolve("no-such-pkg")), ErrorKind::NotFound);
    assert_eq!(kind(c2.release("trout-http", "9.9.9")), ErrorKind::NotFound);
}

#[test]
fn blob_routes_are_authenticated_and_replaceable() {
    let mut f = Fixture::example();
    let (mut c, _, _) = mem_client(&f);
    let digest = "ab".repeat(32);
    assert_eq!(
        c.blob_location(&digest).unwrap(),
        BlobLocation::Relative(format!("blobs/sha256/ab/{digest}"))
    );
    assert_eq!(kind(c.blob_location("xyz")), ErrorKind::Schema);

    let routes: BTreeMap<String, String> = [
        ("*".to_string(), "https://cdn.example/trout/".to_string()),
        ("ab".to_string(), "https://mirror.example/".to_string()),
    ]
    .into();
    f.write_registry(routes);
    let (mut c, _, _) = mem_client(&f);
    assert_eq!(
        c.blob_location(&digest).unwrap(),
        BlobLocation::Absolute(format!("https://mirror.example/sha256/ab/{digest}"))
    );
    let other = "cd".repeat(32);
    assert_eq!(
        c.blob_location(&other).unwrap(),
        BlobLocation::Absolute(format!("https://cdn.example/trout/sha256/cd/{other}"))
    );
    // Routing changes never alter release identity.
    let rel = c.release("trout-http", "0.3.0").unwrap();
    assert_eq!(
        rel.lock_input(),
        mem_client(&Fixture::example())
            .0
            .release("trout-http", "0.3.0")
            .unwrap()
            .lock_input()
    );
    assert_eq!(
        c.fetch_blob(&rel.record.archive).unwrap(),
        b"trout-http-0.3.0 archive bytes"
    );
}

// ---------------------------------------------------------------------------
// Substitution
// ---------------------------------------------------------------------------

#[test]
fn rejects_substituted_registry_package_and_version() {
    let f = Fixture::example();

    // Another registry: same index key, different registry ID.
    let mut other = Fixture::new();
    other.registry_id = "trout:other".into();
    other.publish("trout-http", "0.3.0", &[], "petal-labs/trout-http");
    let (mut c, m, _) = mem_client(&f);
    for p in [
        "index/tr/ou/trout-http.json",
        "index/tr/ou/trout-http.json.sig",
    ] {
        m.0.lock().unwrap().insert(p.into(), other.files[p].clone());
    }
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Substitution);

    // Another registry's anchor root.
    let (root, sig) = f.root_bytes(1);
    assert_eq!(
        kind(RegistryClient::new(
            "trout:other",
            &root,
            &sig,
            vec![],
            StateDir::new(temp_dir("x")),
            FixedClock(0)
        )),
        ErrorKind::Substitution
    );

    // Another package's version list at this package's path.
    let (mut c, m, _) = mem_client(&f);
    for (from, to) in [
        (
            "index/tr/ou/trout-json-extra.json",
            "index/tr/ou/trout-http.json",
        ),
        (
            "index/tr/ou/trout-json-extra.json.sig",
            "index/tr/ou/trout-http.json.sig",
        ),
    ] {
        let b = f.files[from].clone();
        m.0.lock().unwrap().insert(to.into(), b);
    }
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Substitution);

    // Another version's record and bundle at this version's path.
    let (mut c, m, _) = mem_client(&f);
    for (from, to) in [
        (
            "releases/trout-http/0.2.0.json",
            "releases/trout-http/0.3.0.json",
        ),
        (
            "releases/trout-http/0.2.0.sigstore.json",
            "releases/trout-http/0.3.0.sigstore.json",
        ),
    ] {
        let b = f.files[from].clone();
        m.0.lock().unwrap().insert(to.into(), b);
    }
    assert_eq!(kind(c.release("trout-http", "0.3.0")), ErrorKind::Digest);

    // A record whose content claims another version, listed under its own digest.
    let mut g = Fixture::example();
    let mut rec = g.record("trout-http", "0.4.0", &[], b"x");
    rec.version = "0.4.1".into();
    let spec = BundleSpec::new(
        &workflow_identity("petal-labs/trout-http", "v0.4.1"),
        t("2026-06-02T00:00:00Z"),
    );
    g.publish_with(rec.clone(), b"x", &spec);
    let bytes = g.files.remove("releases/trout-http/0.4.1.json").unwrap();
    let bundle = g
        .files
        .remove("releases/trout-http/0.4.1.sigstore.json")
        .unwrap();
    g.files
        .insert("releases/trout-http/0.4.0.json".into(), bytes);
    g.files
        .insert("releases/trout-http/0.4.0.sigstore.json".into(), bundle);
    for e in g.versions.get_mut("trout-http").unwrap() {
        if e.version == "0.4.1" {
            e.version = "0.4.0".into();
        }
    }
    g.write_index("trout-http", t("2027-01-31T00:00:00Z"));
    let (mut c, _, _) = mem_client(&g);
    assert_eq!(
        kind(c.release("trout-http", "0.4.0")),
        ErrorKind::Substitution
    );

    // Lock entries for another registry are refused.
    let (mut c, _, _) = mem_client(&f);
    let mut lock = c.release("trout-http", "0.3.0").unwrap().lock_input();
    lock.registry_id = "trout:other".into();
    assert_eq!(kind(c.verify_locked(&lock)), ErrorKind::Substitution);
    // ...and a lock pinning another archive digest.
    lock.registry_id = REGISTRY_ID.into();
    lock.archive_sha256 = "0".repeat(64);
    assert_eq!(kind(c.verify_locked(&lock)), ErrorKind::Digest);
}

#[test]
fn rejects_altered_metadata() {
    let f = Fixture::example();
    // Altering a signed byte breaks the signature even when the JSON stays canonical.
    let (mut c, m, _) = mem_client(&f);
    let p = "index/tr/ou/trout-http.json";
    let altered = String::from_utf8(f.files[p].clone())
        .unwrap()
        .replace("\"yanked\":true", "\"yanked\":false")
        .replace("\"superseded by 0.3.0\"", "null");
    m.0.lock().unwrap().insert(p.into(), altered.into_bytes());
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Signature);

    // Non-canonical whitespace is rejected before signatures are considered.
    let (mut c, m, _) = mem_client(&f);
    let pretty = String::from_utf8(f.files["registry.json"].clone())
        .unwrap()
        .replace(",", ", ");
    m.0.lock()
        .unwrap()
        .insert("registry.json".into(), pretty.into_bytes());
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Json);

    // A record altered after signing no longer matches its listed digest.
    let (mut c, m, _) = mem_client(&f);
    let rp = "releases/trout-http/0.3.0.json";
    let rec = String::from_utf8(f.files[rp].clone())
        .unwrap()
        .replace("\"Async\",\"Net\"", "\"Async\"");
    m.0.lock().unwrap().insert(rp.into(), rec.into_bytes());
    assert_eq!(kind(c.release("trout-http", "0.3.0")), ErrorKind::Digest);

    // A registry.json signed by a non-index key.
    let mut g = Fixture::example();
    g.index_key = ed_key(99);
    g.write_registry(BTreeMap::new());
    let (mut c, _, _) = mem_client(&g);
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Signature);
}

// ---------------------------------------------------------------------------
// Sigstore evidence
// ---------------------------------------------------------------------------

type SpecEdit = Box<dyn FnOnce(&mut BundleSpec)>;

fn publish_variant(edit: impl FnOnce(&mut BundleSpec)) -> Fixture {
    let mut f = Fixture::example();
    let rec = f.record("trout-http", "0.4.0", &[], b"v4");
    let mut spec = BundleSpec::new(
        &workflow_identity("petal-labs/trout-http", "v0.4.0"),
        t("2026-07-01T00:00:00Z"),
    );
    edit(&mut spec);
    f.publish_with(rec, b"v4", &spec);
    f
}

fn release_v4(f: &Fixture) -> Result<trout_registry::client::VerifiedRelease> {
    mem_client(f).0.release("trout-http", "0.4.0")
}

#[test]
fn rejects_bad_signers_and_missing_evidence() {
    assert!(release_v4(&publish_variant(|_| {})).is_ok());
    let cases: Vec<(&str, ErrorKind, SpecEdit)> = vec![
        (
            "branch ref",
            ErrorKind::Unauthorized,
            Box::new(|s| {
                s.identity = "https://github.com/petal-labs/trout-http/.github/workflows/publish.yml@refs/heads/main".into()
            }),
        ),
        (
            "other repo",
            ErrorKind::Unauthorized,
            Box::new(|s| s.identity = workflow_identity("evil/trout-http", "v0.4.0")),
        ),
        (
            "other package owner",
            ErrorKind::Unauthorized,
            Box::new(|s| s.identity = workflow_identity("petal-labs/trout-json-extra", "v0.4.0")),
        ),
        (
            "other workflow",
            ErrorKind::Unauthorized,
            Box::new(|s| {
                s.identity = "https://github.com/petal-labs/trout-http/.github/workflows/other.yml@refs/tags/v0.4.0".into()
            }),
        ),
        (
            "wrong issuer",
            ErrorKind::Certificate,
            Box::new(|s| s.issuer = "https://accounts.example.com".into()),
        ),
        (
            "untrusted CA",
            ErrorKind::Certificate,
            Box::new(|s| s.leaf_ca_seed = Some(77)),
        ),
        (
            "not code signing",
            ErrorKind::Certificate,
            Box::new(|s| s.code_signing = false),
        ),
        (
            "missing inclusion proof",
            ErrorKind::Transparency,
            Box::new(|s| s.omit_inclusion_proof = true),
        ),
        (
            "missing SET",
            ErrorKind::Transparency,
            Box::new(|s| s.omit_set = true),
        ),
        (
            "bad checkpoint signer",
            ErrorKind::Transparency,
            Box::new(|s| s.checkpoint_signer_seed = Some(78)),
        ),
        (
            "bad SET signer",
            ErrorKind::Transparency,
            Box::new(|s| s.set_signer_seed = Some(79)),
        ),
        (
            "tampered proof",
            ErrorKind::Transparency,
            Box::new(|s| s.tamper_proof = true),
        ),
        (
            "signed before owner window",
            ErrorKind::Unauthorized,
            Box::new(|s| s.signed_at = t("2025-06-01T00:00:00Z")),
        ),
    ];
    for (what, expected, edit) in cases {
        let f = publish_variant(edit);
        assert_eq!(kind(release_v4(&f)), expected, "{what}");
    }
}

#[test]
fn rejects_bundle_for_other_artifact_and_untrusted_log() {
    // Bundle from 0.2.0 attached to the 0.3.0 record.
    let f = Fixture::example();
    let (mut c, m, _) = mem_client(&f);
    let b = f.files["releases/trout-http/0.2.0.sigstore.json"].clone();
    m.0.lock()
        .unwrap()
        .insert("releases/trout-http/0.3.0.sigstore.json".into(), b);
    assert_eq!(kind(c.release("trout-http", "0.3.0")), ErrorKind::Digest);

    // A root that trusts a different log rejects every entry.
    let mut g = Fixture::example();
    g.rotate_root(None, |r| {
        r.sigstore.rekor_logs[0].public_key_der =
            trout_registry::testkit::p256_spki(&trout_registry::testkit::p256_key(90))
    });
    let (mut c, _, _) = mem_client(&g);
    assert_eq!(
        kind(c.release("trout-http", "0.3.0")),
        ErrorKind::Transparency
    );
}

// ---------------------------------------------------------------------------
// Names, reservations and ownership
// ---------------------------------------------------------------------------

#[test]
fn reserved_and_unowned_names_cannot_publish() {
    let signer_auth = || Authorization {
        kind: IdentityKind::Uri,
        identity: workflow_identity("petal-labs/trout-http", "v*"),
        issuer: ISSUER.into(),
        not_before: t("2026-01-01T00:00:00Z"),
        not_after: None,
    };
    // Reserved names refuse even an index-signed claim; an index-signed claim by someone
    // else does not authorize the signer.
    for (name, claim, expected) in [
        ("trout-internal", signer_auth(), ErrorKind::Name),
        ("std", signer_auth(), ErrorKind::Name),
        ("unowned-pkg", other_owner(), ErrorKind::Unauthorized),
    ] {
        let mut f = Fixture::example();
        f.set_owners(name, vec![claim]);
        let rec = f.record(name, "1.0.0", &[], b"z");
        f.publish_with(
            rec,
            b"z",
            &BundleSpec::new(
                &workflow_identity("petal-labs/trout-http", "v1.0.0"),
                t("2026-06-01T00:00:00Z"),
            ),
        );
        let (mut c, _, _) = mem_client(&f);
        assert_eq!(kind(c.release(name, "1.0.0")), expected, "{name}");
    }
    // A version list with releases but no owners is malformed.
    let mut f = Fixture::example();
    let rec = f.record("unowned-pkg", "1.0.0", &[], b"z");
    f.publish_with(
        rec,
        b"z",
        &BundleSpec::new(
            &workflow_identity("petal-labs/trout-http", "v1.0.0"),
            t("2026-06-01T00:00:00Z"),
        ),
    );
    assert_eq!(
        kind(mem_client(&f).0.resolve("unowned-pkg")),
        ErrorKind::Schema
    );
    // An owners-only claim with no versions is well formed.
    let mut f = Fixture::example();
    f.set_owners("claimed-pkg", vec![signer_auth()]);
    assert!(
        mem_client(&f)
            .0
            .resolve("claimed-pkg")
            .unwrap()
            .entries
            .is_empty()
    );
    let (mut c, _, _) = mem_client(&Fixture::example());
    assert_eq!(kind(c.resolve("Trout-HTTP")), ErrorKind::Name);
    assert_eq!(kind(c.resolve("trout_http")), ErrorKind::Name);
}

fn other_owner() -> Authorization {
    Authorization {
        kind: IdentityKind::Uri,
        identity: workflow_identity("new-owner/trout-http", "v*"),
        issuer: ISSUER.into(),
        not_before: t("2026-09-01T00:00:00Z"),
        not_after: None,
    }
}

/// Copies every fixture file into the served memory origin.
fn sync(f: &Fixture, m: &Memory) {
    for (p, b) in &f.files {
        m.0.lock().unwrap().insert(p.clone(), b.clone());
    }
}

#[test]
fn ownership_transfer_keeps_earlier_releases_valid() {
    // The root performs a transfer through an override: the old owner's window closes at
    // the cutover and the new owner's opens.
    let mut f = Fixture::example();
    let cutover = t("2026-09-01T00:00:00Z");
    let mut closed = f.owners["trout-http"].clone();
    closed[0].not_after = Some(cutover);
    let transferred = [closed.clone(), vec![other_owner()]].concat();
    f.rotate_root(None, |r| {
        r.owners.insert("trout-http".into(), transferred);
    });
    // Released by the old owner before the cutover: still valid.
    let (mut c, _, _) = mem_client(&f);
    assert!(c.release("trout-http", "0.3.0").is_ok());
    assert_eq!(c.root().version, 2);

    // Old owner after the cutover: refused. New owner after the cutover: accepted.
    let mut late_old = Fixture::example();
    late_old.rotate_root(None, |r| {
        r.owners.insert("trout-http".into(), closed);
    });
    let rec = late_old.record("trout-http", "0.5.0", &[], b"5");
    late_old.publish_with(
        rec,
        b"5",
        &BundleSpec::new(
            &workflow_identity("petal-labs/trout-http", "v0.5.0"),
            t("2026-10-01T00:00:00Z"),
        ),
    );
    assert_eq!(
        kind(mem_client(&late_old).0.release("trout-http", "0.5.0")),
        ErrorKind::Unauthorized
    );

    let rec = f.record("trout-http", "0.5.0", &[], b"5");
    f.publish_with(
        rec,
        b"5",
        &BundleSpec::new(
            &workflow_identity("new-owner/trout-http", "v0.5.0"),
            t("2026-10-01T00:00:00Z"),
        ),
    );
    assert!(mem_client(&f).0.release("trout-http", "0.5.0").is_ok());
}

#[test]
fn owners_come_from_index_doc() {
    let f = Fixture::example();
    assert!(f.root.owners.is_empty());
    let idx =
        IndexDoc::parse(&std::fs::read(feed_dir().join("index/tr/ou/trout-http.json")).unwrap())
            .unwrap();
    assert_eq!(idx.owners, f.owners["trout-http"]);
    let mut c = client_with(
        &f,
        vec![Box::new(DirTransport::new(feed_dir()))],
        &temp_dir("idx-owners"),
        fixture_now(),
    )
    .unwrap();
    assert!(c.root().owners.is_empty());
    assert!(c.release("trout-http", "0.3.0").is_ok());
    assert!(c.release("trout-json-extra", "1.0.0").is_ok());
}

#[test]
fn root_override_wins() {
    let mut f = Fixture::example();
    f.rotate_root(None, |r| {
        r.owners.insert("trout-http".into(), vec![other_owner()]);
    });
    let (mut c, _, _) = mem_client(&f);
    assert_eq!(
        kind(c.release("trout-http", "0.3.0")),
        ErrorKind::Unauthorized
    );
    // An empty override is a takedown: nobody is authorized.
    let mut g = Fixture::example();
    g.rotate_root(None, |r| {
        r.owners.insert("trout-http".into(), vec![]);
    });
    assert_eq!(
        kind(mem_client(&g).0.release("trout-http", "0.3.0")),
        ErrorKind::Unauthorized
    );
}

#[test]
fn owner_change_without_override_rejected() {
    let mut f = Fixture::example();
    let (mut c, m, _) = mem_client(&f);
    c.resolve("trout-http").unwrap();
    f.set_owners("trout-http", vec![other_owner()]);
    sync(&f, &m);
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Tampered);

    // Adding an owner is a change too.
    let mut g = Fixture::example();
    let (mut c, m, _) = mem_client(&g);
    c.resolve("trout-http").unwrap();
    let added = [g.owners["trout-http"].clone(), vec![other_owner()]].concat();
    g.set_owners("trout-http", added);
    sync(&g, &m);
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Tampered);

    // With a root override for the name, the index owners may change.
    let mut h = Fixture::example();
    let (mut c, m, _) = mem_client(&h);
    c.resolve("trout-http").unwrap();
    let keep = h.owners["trout-http"].clone();
    h.rotate_root(None, |r| {
        r.owners.insert("trout-http".into(), keep);
    });
    h.set_owners("trout-http", vec![other_owner()]);
    h.write_registry(BTreeMap::new());
    sync(&h, &m);
    c.update_root().unwrap();
    assert!(c.resolve("trout-http").is_ok());

    // A name seen with no owners has nothing to continue: the first claim is accepted.
    let mut k = Fixture::example();
    k.set_owners("claimed-pkg", vec![]);
    let (mut c, m, _) = mem_client(&k);
    assert!(c.resolve("claimed-pkg").is_ok());
    k.set_owners("claimed-pkg", vec![other_owner()]);
    sync(&k, &m);
    assert!(c.resolve("claimed-pkg").is_ok());
}

#[test]
fn closing_owner_window_allowed() {
    let mut f = Fixture::example();
    let (mut c, m, state) = mem_client(&f);
    c.resolve("trout-http").unwrap();
    let original = f.owners["trout-http"].clone();
    let mut closed = original.clone();
    closed[0].not_after = Some(t("2026-09-01T00:00:00Z"));
    f.set_owners("trout-http", closed.clone());
    sync(&f, &m);
    assert!(c.resolve("trout-http").is_ok());
    assert!(c.release("trout-http", "0.3.0").is_ok());
    // The remembered owners now include the closed window; reopening it is a change.
    let reloaded = StateDir::new(&state).load().unwrap();
    assert_eq!(reloaded.packages["trout-http"].owners, closed);
    f.set_owners("trout-http", original);
    sync(&f, &m);
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Tampered);
}

#[test]
fn override_keeps_remembered_owners() {
    // While an override is active, index owners do not replace the remembered owners.
    let mut f = Fixture::example();
    let original = f.owners["trout-http"].clone();
    let m = memory(&f);
    let state = temp_dir("override-keep");
    let mut c = client_with(&f, vec![Box::new(m.clone())], &state, fixture_now()).unwrap();
    c.resolve("trout-http").unwrap();
    let keep = original.clone();
    f.rotate_root(None, |r| {
        r.owners.insert("trout-http".into(), keep);
    });
    f.set_owners("trout-http", vec![other_owner()]);
    f.write_registry(BTreeMap::new());
    sync(&f, &m);
    let mut c = client_with(&f, vec![Box::new(m.clone())], &state, fixture_now()).unwrap();
    c.resolve("trout-http").unwrap();
    let st = StateDir::new(&state).load().unwrap();
    assert_eq!(st.packages["trout-http"].owners, original);

    // The override cannot later disappear and expose the planted owners.
    f.rotate_root(None, |r| {
        r.owners.remove("trout-http");
    });
    f.set_owners("trout-http", vec![other_owner()]);
    f.write_registry(BTreeMap::new());
    sync(&f, &m);
    // A root that drops the override is itself refused (overrides are permanent), so the
    // planted owners are never consulted.
    let mut c = client_with(&f, vec![Box::new(m.clone())], &state, fixture_now()).unwrap();
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Root);
}

#[test]
fn takedown_seen_blocks_later_first_claim() {
    // A client that first sees a package under an empty override (a takedown) remembers
    // that, so index owners after the override disappears are not a first claim.
    let mut f = Fixture::example();
    f.rotate_root(None, |r| {
        r.owners.insert("trout-http".into(), vec![]);
    });
    f.write_registry(BTreeMap::new());
    let m = memory(&f);
    let state = temp_dir("takedown");
    let mut c = client_with(&f, vec![Box::new(m.clone())], &state, fixture_now()).unwrap();
    c.resolve("trout-http").unwrap();
    let st = StateDir::new(&state).load().unwrap();
    assert!(st.packages["trout-http"].owners.is_empty());
    assert!(st.packages["trout-http"].override_seen);

    f.rotate_root(None, |r| {
        r.owners.remove("trout-http");
    });
    f.set_owners("trout-http", vec![other_owner()]);
    f.write_registry(BTreeMap::new());
    sync(&f, &m);
    // A root that drops the override is itself refused (overrides are permanent), so the
    // planted owners are never consulted.
    let mut c = client_with(&f, vec![Box::new(m.clone())], &state, fixture_now()).unwrap();
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Root);
}

#[test]
fn backdated_window_close_rejected() {
    // 0.3.0 is signed at 2026-06-01T12:00:00Z.
    let signed = t("2026-06-01T12:00:00Z");
    let close = |f: &mut Fixture, at: i64| {
        let mut closed = f.owners["trout-http"].clone();
        closed[0].not_after = Some(at);
        f.set_owners("trout-http", closed);
    };

    // Closing before an accepted release's signing time is a backdated revocation.
    let mut f = Fixture::example();
    let (mut c, m, state) = mem_client(&f);
    c.release("trout-http", "0.3.0").unwrap();
    let st = StateDir::new(&state).load().unwrap();
    assert_eq!(st.packages["trout-http"].last_signed_at, Some(signed));
    close(&mut f, signed - 86_400);
    sync(&f, &m);
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Tampered);

    // Closing at exactly the signing time would also invalidate it.
    let mut f = Fixture::example();
    let (mut c, m, _) = mem_client(&f);
    c.release("trout-http", "0.3.0").unwrap();
    close(&mut f, signed);
    sync(&f, &m);
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Tampered);

    // Closing after it is allowed, and the release keeps verifying.
    let mut f = Fixture::example();
    let (mut c, m, _) = mem_client(&f);
    c.release("trout-http", "0.3.0").unwrap();
    close(&mut f, signed + 86_400);
    sync(&f, &m);
    assert!(c.resolve("trout-http").is_ok());
    assert!(c.release("trout-http", "0.3.0").is_ok());

    // verify_locked records the signing time too.
    let mut f = Fixture::example();
    let (mut c, m, _) = mem_client(&f);
    let lock = c.release("trout-http", "0.3.0").unwrap().lock_input();
    let (mut c2, _, state2) = mem_client(&f);
    c2.verify_locked(&lock).unwrap();
    let st = StateDir::new(&state2).load().unwrap();
    assert_eq!(st.packages["trout-http"].last_signed_at, Some(signed));
    close(&mut f, signed - 86_400);
    sync(&f, &m);
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Tampered);
}

#[test]
fn root_dropping_override_is_rejected() {
    // A client that walked a root with an override, without resolving the package,
    // still refuses a later root that drops it.
    let mut f = Fixture::example();
    f.rotate_root(None, |r| {
        r.owners.insert("trout-http".into(), vec![other_owner()]);
    });
    let (mut c, m, state) = mem_client(&f);
    c.update_root().unwrap();
    assert_eq!(c.root().version, 2);
    f.rotate_root(None, |r| {
        r.owners.remove("trout-http");
    });
    f.write_registry(BTreeMap::new());
    sync(&f, &m);
    assert_eq!(kind(c.update_root()), ErrorKind::Root);
    assert_eq!(c.root().version, 2);
    let mut fresh = client_with(&f, vec![Box::new(m.clone())], &state, fixture_now()).unwrap();
    assert_eq!(kind(fresh.resolve("trout-http")), ErrorKind::Root);
    // A transfer that keeps the name (changing its list) is accepted.
    let mut g = Fixture::example();
    g.rotate_root(None, |r| {
        r.owners.insert("trout-http".into(), vec![]);
    });
    g.rotate_root(None, |r| {
        r.owners.insert("trout-http".into(), vec![other_owner()]);
    });
    let (mut c, _, _) = mem_client(&g);
    c.update_root().unwrap();
    assert_eq!(c.root().version, 3);
}

#[test]
fn fresh_client_accepts_changed_owners() {
    // Documented limitation: a client that never saw the package cannot detect an
    // owner change made with the index key alone.
    let mut f = Fixture::example();
    f.set_owners("trout-http", vec![other_owner()]);
    let (mut c, _, _) = mem_client(&f);
    assert!(c.resolve("trout-http").is_ok());
}

#[test]
fn verify_locked_uses_index_owners() {
    let mut f = Fixture::example();
    let m = memory(&f);
    let state = temp_dir("locked-owners");
    let mut c = client_with(&f, vec![Box::new(m.clone())], &state, fixture_now()).unwrap();
    let lock = c.release("trout-http", "0.3.0").unwrap().lock_input();
    let mut fresh = client_with(
        &f,
        vec![Box::new(m.clone())],
        &temp_dir("locked-fresh"),
        fixture_now(),
    )
    .unwrap();
    assert!(fresh.verify_locked(&lock).is_ok());

    // The root overrides the owners and removes the publisher of the locked release.
    f.rotate_root(None, |r| {
        r.owners.insert("trout-http".into(), vec![other_owner()]);
    });
    f.write_registry(BTreeMap::new());
    sync(&f, &m);
    let mut c = client_with(&f, vec![Box::new(m.clone())], &state, fixture_now()).unwrap();
    assert_eq!(kind(c.verify_locked(&lock)), ErrorKind::Unauthorized);
    let mut off = client_with(&f, vec![], &state, fixture_now()).unwrap();
    off.set_offline(true);
    assert_eq!(kind(off.verify_locked(&lock)), ErrorKind::Unauthorized);
}

// ---------------------------------------------------------------------------
// Freshness, rollback, yanks and revocation
// ---------------------------------------------------------------------------

#[test]
fn expired_metadata_is_rejected_online_but_usable_offline() {
    let f = Fixture::example();
    let m = memory(&f);
    let state = temp_dir("exp");
    let mut fresh = client_with(&f, vec![Box::new(m.clone())], &state, fixture_now()).unwrap();
    let lock = fresh.release("trout-http", "0.3.0").unwrap().lock_input();

    let late = t("2027-02-15T00:00:00Z");
    let mut c = client_with(&f, vec![Box::new(m.clone())], &temp_dir("exp2"), late).unwrap();
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Expired);

    // Offline: cached, verified metadata still serves locked builds.
    let mut off = client_with(&f, vec![], &state, late).unwrap();
    off.set_offline(true);
    let rel = off.verify_locked(&lock).unwrap();
    assert_eq!(rel.lock_input(), lock);
    assert!(!rel.stale_root);
    assert!(off.resolve("trout-http").is_ok());

    // Past root expiry: online refuses, offline reports a stale root.
    let very_late = t("2028-02-01T00:00:00Z");
    let mut c = client_with(&f, vec![Box::new(m)], &temp_dir("exp3"), very_late).unwrap();
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Expired);
    let mut off = client_with(&f, vec![], &state, very_late).unwrap();
    off.set_offline(true);
    assert!(off.verify_locked(&lock).unwrap().stale_root);

    // Cold start offline has nothing to verify against.
    let mut cold = client_with(&f, vec![], &temp_dir("cold"), fixture_now()).unwrap();
    cold.set_offline(true);
    assert_eq!(kind(cold.resolve("trout-http")), ErrorKind::NotFound);
}

#[test]
fn rejects_replayed_and_equivocating_metadata() {
    let mut f = Fixture::example();
    let old = f.files.clone();
    f.publish("trout-http", "0.4.0", &[], "petal-labs/trout-http");
    let (mut c, m, _) = mem_client(&f);
    c.resolve("trout-http").unwrap();

    // Replay of an older, still-valid version list.
    for p in [
        "index/tr/ou/trout-http.json",
        "index/tr/ou/trout-http.json.sig",
    ] {
        m.0.lock().unwrap().insert(p.into(), old[p].clone());
    }
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Rollback);

    // Same generation, different content (equivocation).
    let mut g = Fixture::example();
    let (mut c, m, _) = mem_client(&g);
    c.resolve("trout-http").unwrap();
    *g.index_generations.get_mut("trout-http").unwrap() -= 1;
    g.yank("trout-http", "0.2.0", None, false);
    for p in [
        "index/tr/ou/trout-http.json",
        "index/tr/ou/trout-http.json.sig",
    ] {
        m.0.lock().unwrap().insert(p.into(), g.files[p].clone());
    }
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Rollback);

    // Replay of an older registry.json.
    let mut h = Fixture::example();
    let old_reg = (
        h.files["registry.json"].clone(),
        h.files["registry.json.sig"].clone(),
    );
    h.write_registry(BTreeMap::new());
    let (mut c, m, _) = mem_client(&h);
    c.refresh_registry().unwrap();
    m.0.lock()
        .unwrap()
        .insert("registry.json".into(), old_reg.0);
    m.0.lock()
        .unwrap()
        .insert("registry.json.sig".into(), old_reg.1);
    assert_eq!(kind(c.refresh_registry()), ErrorKind::Rollback);
}

#[test]
fn version_lists_cannot_drop_or_rewrite_releases() {
    let mut f = Fixture::example();
    let (mut c, m, _) = mem_client(&f);
    c.resolve("trout-http").unwrap();

    // Drop 0.2.0 at a higher generation.
    f.versions
        .get_mut("trout-http")
        .unwrap()
        .retain(|e| e.version != "0.2.0");
    f.write_index("trout-http", t("2027-01-31T00:00:00Z"));
    for p in [
        "index/tr/ou/trout-http.json",
        "index/tr/ou/trout-http.json.sig",
    ] {
        m.0.lock().unwrap().insert(p.into(), f.files[p].clone());
    }
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Tampered);

    // Rewrite 0.3.0's record digest at a higher generation.
    let mut g = Fixture::example();
    let (mut c, m, _) = mem_client(&g);
    c.resolve("trout-http").unwrap();
    g.versions.get_mut("trout-http").unwrap()[1].record_sha256 = "0".repeat(64);
    g.write_index("trout-http", t("2027-01-31T00:00:00Z"));
    for p in [
        "index/tr/ou/trout-http.json",
        "index/tr/ou/trout-http.json.sig",
    ] {
        m.0.lock().unwrap().insert(p.into(), g.files[p].clone());
    }
    assert_eq!(kind(c.resolve("trout-http")), ErrorKind::Tampered);
}

#[test]
fn yanked_releases_are_hidden_but_locked_builds_work() {
    let mut f = Fixture::example();
    let (mut c, m, _) = mem_client(&f);
    let list = c.resolve("trout-http").unwrap();
    let e = list.entries.iter().find(|e| e.version == "0.2.0").unwrap();
    assert!(e.yanked);
    assert_eq!(e.yank_reason.as_deref(), Some("superseded by 0.3.0"));
    assert!(list.selectable().iter().all(|e| e.version != "0.2.0"));
    let rel = c.release("trout-http", "0.2.0").unwrap();
    assert!(rel.yanked);
    let lock = rel.lock_input();
    assert!(!c.verify_locked(&lock).unwrap().yanked);

    // The index key may un-yank (yank state is the only mutable field).
    f.yank("trout-http", "0.2.0", None, false);
    for p in [
        "index/tr/ou/trout-http.json",
        "index/tr/ou/trout-http.json.sig",
    ] {
        m.0.lock().unwrap().insert(p.into(), f.files[p].clone());
    }
    let list = c.resolve("trout-http").unwrap();
    assert_eq!(list.selectable().len(), 2);
}

#[test]
fn revoked_releases_fail_everywhere() {
    let mut f = Fixture::example();
    let m = memory(&f);
    let state = temp_dir("rev");
    let mut c = client_with(&f, vec![Box::new(m.clone())], &state, fixture_now()).unwrap();
    let lock = c.release("trout-http", "0.3.0").unwrap().lock_input();

    f.revoke(
        "trout-http",
        "0.3.0",
        &lock.record_sha256,
        "compromised publisher token",
    );
    for (p, b) in &f.files {
        m.0.lock().unwrap().insert(p.clone(), b.clone());
    }
    let mut c = client_with(&f, vec![Box::new(m.clone())], &state, fixture_now()).unwrap();
    let list = c.resolve("trout-http").unwrap();
    assert_eq!(list.revoked, vec!["0.3.0"]);
    assert!(list.selectable().is_empty());
    let e = c.release("trout-http", "0.3.0").unwrap_err();
    assert_eq!(e.kind, ErrorKind::Revoked);
    assert!(e.message.contains("compromised publisher token"));
    assert_eq!(kind(c.verify_locked(&lock)), ErrorKind::Revoked);

    // A mirror that withholds the revoking root cannot keep the release verifying:
    // the signed registry.json names root version 2, so the client refuses to proceed.
    let withheld = memory(&f);
    withheld.0.lock().unwrap().remove("root/2.root.json");
    withheld.0.lock().unwrap().remove("root/2.root.json.sig");
    f.write_registry(BTreeMap::new());
    for p in ["registry.json", "registry.json.sig"] {
        withheld
            .0
            .lock()
            .unwrap()
            .insert(p.into(), f.files[p].clone());
    }
    let mut fresh = client_with(
        &f,
        vec![Box::new(withheld)],
        &temp_dir("withheld"),
        fixture_now(),
    )
    .unwrap();
    assert_eq!(fresh.root().version, 1);
    assert_eq!(kind(fresh.verify_locked(&lock)), ErrorKind::Root);

    // Offline, after the client has seen the revoking root, locked builds also fail.
    let mut off = client_with(&f, vec![], &state, fixture_now()).unwrap();
    off.set_offline(true);
    assert_eq!(off.root().version, 2);
    assert_eq!(kind(off.verify_locked(&lock)), ErrorKind::Revoked);
}

// ---------------------------------------------------------------------------
// Root rotation
// ---------------------------------------------------------------------------

#[test]
fn root_rotation_good_and_bad() {
    // Good: new root keys, double-signed; persisted for later clients.
    let mut f = Fixture::example();
    f.rotate_root(Some(vec![ed_key(5), ed_key(6), ed_key(7)]), |_| {});
    let m = memory(&f);
    let state = temp_dir("rot");
    let mut c = client_with(&f, vec![Box::new(m.clone())], &state, fixture_now()).unwrap();
    c.release("trout-http", "0.3.0").unwrap();
    assert_eq!(c.root().version, 2);
    let reloaded = client_with(&f, vec![], &state, fixture_now()).unwrap();
    assert_eq!(reloaded.root().version, 2);
    assert_eq!(reloaded.registry_id(), REGISTRY_ID);

    // Bad: v2 signed only by the new keys.
    let mut g = Fixture::example();
    g.root.version = 2;
    g.root_keys = vec![ed_key(5)];
    g.root.root_keys = trout_registry::model::KeySet {
        threshold: 1,
        keys: vec![trout_registry::testkit::ed_pub(&ed_key(5))],
    };
    g.write_root();
    assert_eq!(
        kind(mem_client(&g).0.resolve("trout-http")),
        ErrorKind::Signature
    );

    // Bad: v2 that claims to be v3 (skip), or a different registry.
    for edit in [
        Box::new(|r: &mut RootDoc| r.version = 3) as Box<dyn Fn(&mut RootDoc)>,
        Box::new(|r: &mut RootDoc| r.registry_id = "trout:other".into()),
    ] {
        let mut h = Fixture::example();
        let old = h.root_keys.clone();
        h.root.version = 2;
        edit(&mut h.root);
        let bytes = h.root.to_bytes();
        let signers: Vec<_> = old.iter().collect();
        h.files.insert("root/2.root.json".into(), bytes.clone());
        h.files.insert(
            "root/2.root.json.sig".into(),
            trout_registry::testkit::sign_doc(&bytes, &signers),
        );
        let e = kind(mem_client(&h).0.resolve("trout-http"));
        assert!(
            matches!(e, ErrorKind::Root | ErrorKind::Substitution),
            "{e:?}"
        );
    }

    // Bad: registry.json requires a root the client cannot verify.
    let mut r = Fixture::example();
    r.root.version = 5;
    r.write_registry(BTreeMap::new());
    assert_eq!(
        kind(mem_client(&r).0.resolve("trout-http")),
        ErrorKind::Root
    );

    // Bad: state claims a newer root but its cached copy is gone (no silent rollback).
    std::fs::remove_dir_all(state.join("verified/root")).unwrap();
    assert_eq!(
        kind(client_with(&f, vec![], &state, fixture_now())),
        ErrorKind::State
    );
}

// ---------------------------------------------------------------------------
// Forward compatibility and schema
// ---------------------------------------------------------------------------

fn resign_index(f: &mut Fixture, edit: impl FnOnce(&mut String)) {
    let p = "index/tr/ou/trout-http.json";
    let mut text = String::from_utf8(f.files[p].clone()).unwrap();
    edit(&mut text);
    let v = trout_registry::json::parse(text.as_bytes()).unwrap();
    let bytes = v.to_document_bytes();
    f.files.insert(
        format!("{p}.sig"),
        trout_registry::testkit::sign_doc(&bytes, &[&f.index_key]),
    );
    f.files.insert(p.into(), bytes);
}

#[test]
fn unknown_fields_and_formats() {
    // Unknown non-critical field: ignored.
    let mut f = Fixture::example();
    resign_index(&mut f, |t| *t = t.replacen("{", "{\"x_future\":1,", 1));
    assert!(mem_client(&f).0.resolve("trout-http").is_ok());

    // Unknown critical field: refused.
    let mut f = Fixture::example();
    resign_index(&mut f, |t| {
        *t = t.replacen("{", "{\"critical\":[\"x_future\"],\"x_future\":1,", 1)
    });
    assert_eq!(
        kind(mem_client(&f).0.resolve("trout-http")),
        ErrorKind::Unsupported
    );

    // A known field marked critical is fine.
    let mut f = Fixture::example();
    resign_index(&mut f, |t| {
        *t = t.replacen("{", "{\"critical\":[\"versions\"],", 1)
    });
    assert!(mem_client(&f).0.resolve("trout-http").is_ok());

    // Newer format version: refused.
    let mut f = Fixture::example();
    resign_index(&mut f, |t| *t = t.replace("\"format\":1", "\"format\":2"));
    assert_eq!(
        kind(mem_client(&f).0.resolve("trout-http")),
        ErrorKind::Unsupported
    );

    // Missing required field.
    let mut f = Fixture::example();
    resign_index(&mut f, |t| {
        *t = t.replace("\"expires\":\"2027-01-31T00:00:00Z\",", "")
    });
    assert_eq!(
        kind(mem_client(&f).0.resolve("trout-http")),
        ErrorKind::Schema
    );

    // Wrong document type at the index path.
    let mut f = Fixture::example();
    resign_index(&mut f, |t| {
        *t = t.replace("trout.index.v1", "trout.registry.v1")
    });
    assert_eq!(
        kind(mem_client(&f).0.resolve("trout-http")),
        ErrorKind::Substitution
    );
}

#[test]
fn release_record_requires_explicit_proof_manifest() {
    let f = Fixture::example();
    let text = String::from_utf8(f.files["releases/trout-http/0.3.0.json"].clone()).unwrap();
    assert!(text.contains("\"proof_manifest\":null"));
    let missing = text.replace("\"proof_manifest\":null,", "");
    let e = trout_registry::model::ReleaseRecord::parse(missing.as_bytes()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Schema);
    let rec = trout_registry::model::ReleaseRecord::parse(text.as_bytes()).unwrap();
    assert_eq!(rec.to_bytes(), text.as_bytes());
}

/// Proof bundles are gone: a record may only declare `proof_manifest` as `null`.
#[test]
fn record_with_proof_manifest_object_is_rejected() {
    let f = Fixture::example();
    let text = String::from_utf8(f.files["releases/trout-http/0.3.0.json"].clone()).unwrap();
    let blob = format!(
        "\"proof_manifest\":{{\"sha256\":\"{}\",\"size\":1}},",
        "e".repeat(64)
    );
    let declared = text.replace("\"proof_manifest\":null,", &blob);
    assert_ne!(declared, text);
    let e = trout_registry::model::ReleaseRecord::parse(declared.as_bytes()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Schema);
    assert!(e.message.contains("`proof_manifest`"), "{e}");
    assert!(e.message.contains("null"), "{e}");
    for other in ["true", "\"\"", "[]", "0"] {
        let bad = text.replace(
            "\"proof_manifest\":null,",
            &format!("\"proof_manifest\":{other},"),
        );
        let e = trout_registry::model::ReleaseRecord::parse(bad.as_bytes()).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Schema, "{other}");
        assert!(e.message.contains("`proof_manifest`"), "{other}: {e}");
    }
}

#[test]
fn release_record_refuses_surface_names_that_are_not_identifiers() {
    let f = Fixture::example();
    let text = String::from_utf8(f.files["releases/trout-http/0.3.0.json"].clone()).unwrap();
    assert!(text.contains("\"unverified\":[]"));
    let parse = |t: &str| trout_registry::model::ReleaseRecord::parse(t.as_bytes());
    let with =
        |entry: &str| text.replace("\"unverified\":[]", &format!("\"unverified\":[{entry}]"));
    // An ANSI erase-line sequence and a newline, as JSON escapes.
    for entry in [
        "\"raw\\u001b[2K\\nok\"",
        "\"\"",
        "\"raw\\u202e\"",
        "\"raw fn\"",
        &format!("\"{}\"", "a".repeat(257)),
    ] {
        let e = parse(&with(entry)).unwrap_err();
        // Canonical JSON already refuses some characters; the record schema refuses the rest.
        assert!(
            matches!(e.kind, ErrorKind::Schema | ErrorKind::Json),
            "{entry}: {e:?}"
        );
        if e.kind == ErrorKind::Schema {
            assert!(e.message.contains("`unverified` entry"), "{}", e.message);
        }
        assert!(
            !e.message.contains('\u{1b}') && !e.message.contains('\n'),
            "{}",
            e.message
        );
    }
    let e = parse(&with("\"raw\\u001b[2K\\nok\"")).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Schema, "{e:?}");
    let rec = parse(&with("\"Counter::bump\",\"net::raw\"")).unwrap();
    assert_eq!(rec.unverified, ["Counter::bump", "net::raw"]);
    parse(&with(&format!("\"{}\"", "a".repeat(256)))).unwrap();
}

#[test]
fn release_record_validation() {
    let f = Fixture::example();
    let text = String::from_utf8(f.files["releases/trout-http/0.3.0.json"].clone()).unwrap();
    let parse = |t: &str| trout_registry::model::ReleaseRecord::parse(t.as_bytes()).map(|_| ());
    let cases = [
        (
            text.replace(
                "\"registry_id\":\"trout:fixture\",\"req\"",
                "\"registry_id\":\"trout:other\",\"req\"",
            ),
            ErrorKind::Unsupported,
        ),
        (
            text.replace("\"Async\",\"Net\"", "\"Net\",\"Async\""),
            ErrorKind::Schema,
        ),
        (
            text.replace("\"Async\",\"Net\"", "\"Async\",\"Teleport\""),
            ErrorKind::Schema,
        ),
        (
            text.replace("\"ffi\":[]", "\"ffi\":[\"sqlite3\"]"),
            ErrorKind::Schema,
        ),
        (
            text.replace("\"trusted_exemptions\":0", "\"trusted_exemptions\":1"),
            ErrorKind::Schema,
        ),
        (
            text.replace("\"req\":\"^1.0.0\"", "\"req\":\"banana\""),
            ErrorKind::Schema,
        ),
        (
            text.replace(
                "\"source_tree_hash\":\"sha256:",
                "\"source_tree_hash\":\"md5:",
            ),
            ErrorKind::Schema,
        ),
        (
            text.replace("\"version\":\"0.3.0\"", "\"version\":\"v0.3.0\""),
            ErrorKind::Schema,
        ),
    ];
    for (doc, expected) in cases {
        assert_ne!(doc, text, "case did not change the document");
        assert_eq!(kind(parse(&doc)), expected, "{doc}");
    }
}

#[test]
fn authorization_binds_issuer_and_identity_kind() {
    let other_issuer = "https://issuer.other.example";
    let email = "maintainer@example.com";
    let base = || {
        let mut f = Fixture::example();
        f.rotate_root(None, |r| {
            r.sigstore.oidc_issuers.push(other_issuer.into());
        });
        let mut owners = f.owners["trout-http"].clone();
        owners.push(Authorization {
            kind: IdentityKind::Email,
            identity: email.into(),
            issuer: other_issuer.into(),
            not_before: t("2026-01-01T00:00:00Z"),
            not_after: None,
        });
        f.set_owners("trout-http", owners);
        f
    };
    let publish = |f: &mut Fixture, edit: &dyn Fn(&mut BundleSpec)| {
        let rec = f.record("trout-http", "0.4.0", &[], b"v4");
        let mut spec = BundleSpec::new(
            &workflow_identity("petal-labs/trout-http", "v0.4.0"),
            t("2026-07-01T00:00:00Z"),
        );
        edit(&mut spec);
        f.publish_with(rec, b"v4", &spec);
    };

    // The workflow identity from a trusted but different issuer is not authorized.
    let mut f = base();
    publish(&mut f, &|s| s.issuer = other_issuer.into());
    assert_eq!(kind(release_v4(&f)), ErrorKind::Unauthorized);

    // The email identity with its bound issuer is authorized.
    let mut f = base();
    publish(&mut f, &|s| {
        s.identity = email.into();
        s.email_identity = true;
        s.issuer = other_issuer.into();
    });
    let rel = release_v4(&f).unwrap();
    assert_eq!(rel.evidence.identity_kind, IdentityKind::Email);

    // The same email with the GitHub issuer is not.
    let mut f = base();
    publish(&mut f, &|s| {
        s.identity = email.into();
        s.email_identity = true;
    });
    assert_eq!(kind(release_v4(&f)), ErrorKind::Unauthorized);

    // A URI SAN spelled like the email never matches the email authorization.
    let mut f = base();
    publish(&mut f, &|s| {
        s.identity = email.into();
        s.issuer = other_issuer.into();
    });
    assert_eq!(kind(release_v4(&f)), ErrorKind::Unauthorized);
}
