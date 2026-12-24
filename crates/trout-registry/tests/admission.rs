//! Release admission and name registration checks (`trout-index` intake), built on the
//! fixture Sigstore of the testkit.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use trout_registry::ErrorKind;
use trout_registry::encoding::UnixTime;
use trout_registry::intake::{
    AdmitOutcome, Candidate, DEFAULT_WORKFLOW, GITHUB_ISSUER, Registration, admit_signed,
    check_release_manifest, expired_claims, load_feed_root, load_index, load_registration,
    register_check,
};
use trout_registry::model::{IdentityKind, IndexDoc, ReleaseRecord};
use trout_registry::name::PackageName;
use trout_registry::testkit::{BundleSpec, Fixture, t, workflow_identity};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn scratch(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "trout-admission-{}-{label}-{n}",
        std::process::id()
    ));
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

const REPO: &str = "petal-labs/trout-new";
const SIGNED_AT: &str = "2026-06-01T12:00:00Z";
/// The admission clock: shortly after `SIGNED_AT`, inside the fixture root's validity.
const NOW: &str = "2026-06-02T00:00:00Z";

fn registration(name: &str, repository: &str, registered_at: UnixTime) -> Registration {
    Registration {
        name: name.into(),
        repository: repository.into(),
        workflow: DEFAULT_WORKFLOW.into(),
        registered_at,
    }
}

fn archive_for(name: &str, version: &str) -> Vec<u8> {
    format!("{name}-{version} archive bytes").into_bytes()
}

/// A signed candidate for `name@version`, signed by `identity` at `SIGNED_AT`.
fn candidate_with(
    f: &mut Fixture,
    record: &ReleaseRecord,
    archive: &[u8],
    spec: &BundleSpec,
) -> Candidate {
    let bytes = record.to_bytes();
    let bundle = f.bundle(&bytes, spec);
    Candidate {
        record: bytes,
        bundle,
        archive: archive.to_vec(),
        tag: format!("v{}", record.version),
    }
}

fn candidate(f: &mut Fixture, name: &str, version: &str, repo: &str) -> Candidate {
    let archive = archive_for(name, version);
    let record = f.record(name, version, &[], &archive);
    let spec = BundleSpec::new(
        &workflow_identity(repo, &format!("v{version}")),
        t(SIGNED_AT),
    );
    candidate_with(f, &record, &archive, &spec)
}

fn index_of(f: &Fixture, name: &str) -> IndexDoc {
    let path = PackageName::parse(name).unwrap().index_path();
    IndexDoc::parse(&f.files[&path]).unwrap()
}

fn new_record(outcome: AdmitOutcome) -> ReleaseRecord {
    match outcome {
        AdmitOutcome::New { record, .. } => record,
        AdmitOutcome::AlreadyListed { .. } => panic!("expected a new release"),
    }
}

#[test]
fn admits_first_release_via_registration() {
    let mut f = Fixture::new();
    let reg = registration("trout-new", REPO, t("2026-05-15T00:00:00Z"));
    let c = candidate(&mut f, "trout-new", "0.1.0", REPO);
    let outcome = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap();
    let AdmitOutcome::New { record, evidence } = outcome else {
        panic!("expected a new release");
    };
    assert_eq!(record.name, "trout-new");
    assert_eq!(record.version, "0.1.0");
    assert_eq!(evidence.identity, workflow_identity(REPO, "v0.1.0"));
    assert_eq!(evidence.issuer, GITHUB_ISSUER);

    let owner = reg.owner();
    assert_eq!(owner.kind, IdentityKind::Uri);
    assert_eq!(
        owner.identity,
        "https://github.com/petal-labs/trout-new/.github/workflows/publish.yml@refs/tags/v*"
    );
    assert_eq!(owner.issuer, "https://token.actions.githubusercontent.com");
    assert_eq!(owner.not_before, t("2026-05-15T00:00:00Z"));
    assert_eq!(owner.not_after, None);

    // A release signed before the claim was registered is not authorized by it.
    let late = registration("trout-new", REPO, t("2026-07-01T00:00:00Z"));
    let e = admit_signed(&f.root, None, Some(&late), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unauthorized, "{e}");
}

#[test]
fn admits_later_release_via_index_owners() {
    let mut f = Fixture::example();
    let c = candidate(&mut f, "trout-http", "0.4.0", "petal-labs/trout-http");
    let index = index_of(&f, "trout-http");
    new_record(admit_signed(&f.root, Some(&index), None, &c, t(NOW)).unwrap());

    // Once listed, the index owners govern: a pending registration naming another
    // repository does not authorize anything.
    let other = registration(
        "trout-http",
        "mallory/trout-http",
        t("2026-01-01T00:00:00Z"),
    );
    let c = candidate(&mut f, "trout-http", "0.5.0", "mallory/trout-http");
    let e = admit_signed(&f.root, Some(&index), Some(&other), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unauthorized, "{e}");
}

#[test]
fn root_override_wins_over_registration() {
    let mut f = Fixture::new();
    f.rotate_root(None, |r| {
        r.owners.insert("trout-new".into(), vec![]);
    });
    let reg = registration("trout-new", REPO, t("2026-05-15T00:00:00Z"));
    let c = candidate(&mut f, "trout-new", "0.1.0", REPO);
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unauthorized, "{e}");
}

#[test]
fn rejects_unregistered_repo() {
    let mut f = Fixture::new();
    let c = candidate(&mut f, "trout-new", "0.1.0", REPO);
    let e = admit_signed(&f.root, None, None, &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unauthorized, "{e}");

    // A registration for another repository does not authorize this one.
    let reg = registration(
        "trout-new",
        "someone-else/trout-new",
        t("2026-05-15T00:00:00Z"),
    );
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unauthorized, "{e}");

    // A registration for another name is a substitution, not an authorization.
    let reg = registration("trout-other", REPO, t("2026-05-15T00:00:00Z"));
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Substitution, "{e}");
}

#[test]
fn authorization_compares_identity_case_exactly() {
    let mut f = Fixture::new();
    // The registration spells the owner with different case than the Fulcio SAN.
    let reg = registration(
        "trout-new",
        "Petal-Labs/trout-new",
        t("2026-05-15T00:00:00Z"),
    );
    let c = candidate(&mut f, "trout-new", "0.1.0", REPO);
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unauthorized, "{e}");
}

#[test]
fn rejects_wrong_workflow() {
    let mut f = Fixture::new();
    let reg = registration("trout-new", REPO, t("2026-05-15T00:00:00Z"));
    let archive = archive_for("trout-new", "0.1.0");
    let record = f.record("trout-new", "0.1.0", &[], &archive);
    let spec = BundleSpec::new(
        &format!("https://github.com/{REPO}/.github/workflows/release.yml@refs/tags/v0.1.0"),
        t(SIGNED_AT),
    );
    let c = candidate_with(&mut f, &record, &archive, &spec);
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unauthorized, "{e}");

    // Signed from a branch rather than a tag.
    let spec = BundleSpec::new(
        &format!("https://github.com/{REPO}/.github/workflows/publish.yml@refs/heads/main"),
        t(SIGNED_AT),
    );
    let c = candidate_with(&mut f, &record, &archive, &spec);
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unauthorized, "{e}");
}

#[test]
fn rejects_wrong_issuer() {
    let mut f = Fixture::new();
    let reg = registration("trout-new", REPO, t("2026-05-15T00:00:00Z"));
    let archive = archive_for("trout-new", "0.1.0");
    let record = f.record("trout-new", "0.1.0", &[], &archive);
    let mut spec = BundleSpec::new(&workflow_identity(REPO, "v0.1.0"), t(SIGNED_AT));
    spec.issuer = "https://accounts.example.com".into();
    let c = candidate_with(&mut f, &record, &archive, &spec);
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert!(
        matches!(e.kind, ErrorKind::Certificate | ErrorKind::Unauthorized),
        "{e}"
    );

    // An issuer the root trusts, but not the one the registration names.
    f.rotate_root(None, |r| {
        r.sigstore
            .oidc_issuers
            .push("https://accounts.example.com".into())
    });
    let c = candidate_with(&mut f, &record, &archive, &spec);
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unauthorized, "{e}");
}

#[test]
fn rejects_substituted_archive() {
    let mut f = Fixture::new();
    let reg = registration("trout-new", REPO, t("2026-05-15T00:00:00Z"));
    let mut c = candidate(&mut f, "trout-new", "0.1.0", REPO);
    c.archive = b"other archive bytes of a similar length!".to_vec();
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Digest, "{e}");

    // Same bytes plus a trailing byte: the size check alone would catch it, the digest too.
    let mut c = candidate(&mut f, "trout-new", "0.1.0", REPO);
    c.archive.push(0);
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Digest, "{e}");

    // A bundle over other record bytes.
    let mut c = candidate(&mut f, "trout-new", "0.1.0", REPO);
    let other = candidate(&mut f, "trout-new", "0.1.1", REPO);
    c.bundle = other.bundle;
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Digest, "{e}");
}

#[test]
fn admit_rejects_tag_manifest_mismatch() {
    let mut f = Fixture::new();
    let reg = registration("trout-new", REPO, t("2026-05-15T00:00:00Z"));
    let good = candidate(&mut f, "trout-new", "0.1.0", REPO);
    // The structural checks run before Sigstore: a garbage bundle still yields the tag
    // error, so nothing is verified, extracted or run for a mismatched tag.
    for tag in ["v0.2.0", "0.1.0", "v0.1.0-rc.1", "V0.1.0", ""] {
        let mut c = good.clone();
        c.tag = tag.into();
        c.bundle = b"not a bundle".to_vec();
        let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Substitution, "{tag}: {e}");
    }

    // A record for another registry.
    let archive = archive_for("trout-new", "0.1.0");
    let mut record = f.record("trout-new", "0.1.0", &[], &archive);
    record.registry_id = "trout:other".into();
    let spec = BundleSpec::new(&workflow_identity(REPO, "v0.1.0"), t(SIGNED_AT));
    let c = candidate_with(&mut f, &record, &archive, &spec);
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Substitution, "{e}");

    // A release whose record names another package than the version list.
    let index = index_of(&Fixture::example(), "trout-http");
    let e = admit_signed(&f.root, Some(&index), Some(&reg), &good, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Substitution, "{e}");

    // Record bytes that are not canonical, or that carry fields the record model drops.
    let mut c = good.clone();
    c.record = String::from_utf8(c.record)
        .unwrap()
        .replacen('{', "{\"extra\":true,", 1)
        .into_bytes();
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Json, "{e}");
    // Canonical JSON with an extra (non-critical) field: the record model would ignore
    // it, so admission refuses it rather than list claims it never checked.
    let mut c = good.clone();
    let text = String::from_utf8(c.record).unwrap();
    c.record = format!("{},\"zz\":true}}\n", text.trim_end().trim_end_matches('}')).into_bytes();
    assert!(trout_registry::json::parse_document(&c.record).is_ok());
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Schema, "{e}");
}

#[test]
fn rejects_revoked_release() {
    let mut f = Fixture::new();
    let reg = registration("trout-new", REPO, t("2026-05-15T00:00:00Z"));
    let c = candidate(&mut f, "trout-new", "0.1.0", REPO);
    let sha = trout_kernel::sha256_hex(&c.record);
    f.revoke("trout-new", "0.1.0", &sha, "malware");
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Revoked, "{e}");
}

#[test]
fn already_listed_identical_is_noop() {
    let mut f = Fixture::example();
    let name = PackageName::parse("trout-http").unwrap();
    let record = f.files[&name.release_path("0.3.0")].clone();
    let bundle = f.files[&name.bundle_path("0.3.0")].clone();
    let parsed = ReleaseRecord::parse(&record).unwrap();
    let archive = f.files[&format!(
        "blobs/{}",
        trout_registry::client::blob_rel_path(&parsed.archive.sha256)
    )]
        .clone();
    let index = index_of(&f, "trout-http");
    let c = Candidate {
        record,
        bundle,
        archive,
        tag: "v0.3.0".into(),
    };
    match admit_signed(&f.root, Some(&index), None, &c, t(NOW)).unwrap() {
        AdmitOutcome::AlreadyListed { record } => assert_eq!(record, parsed),
        AdmitOutcome::New { .. } => panic!("an identical listed release must be a no-op"),
    }

    // The same version with different record bytes is a permanent failure.
    let archive = archive_for("trout-http", "0.3.0-different");
    let other = f.record("trout-http", "0.3.0", &[], &archive);
    let spec = BundleSpec::new(
        &workflow_identity("petal-labs/trout-http", "v0.3.0"),
        t(SIGNED_AT),
    );
    let c = candidate_with(&mut f, &other, &archive, &spec);
    let e = admit_signed(&f.root, Some(&index), None, &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Tampered, "{e}");
}

fn write_registration(dir: &Path, reg: &Registration) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join(format!("{}.json", reg.name)), reg.to_bytes()).unwrap();
}

#[test]
fn registration_round_trips_and_rejects_unknown_fields() {
    let reg = registration("trout-new", REPO, t("2026-05-15T00:00:00Z"));
    let bytes = reg.to_bytes();
    assert_eq!(
        String::from_utf8(bytes.clone()).unwrap(),
        "{\"format\":1,\"name\":\"trout-new\",\"registered_at\":\"2026-05-15T00:00:00Z\",\
         \"repository\":\"petal-labs/trout-new\",\"type\":\"trout.registration.v1\",\
         \"workflow\":\".github/workflows/publish.yml\"}\n"
    );
    assert_eq!(Registration::parse(&bytes).unwrap(), reg);

    let text = String::from_utf8(bytes).unwrap();
    for bad in [
        text.replacen("{", "{\"extra\":1,", 1),
        text.replacen("\"format\":1,", "", 1),
        text.replacen("\"format\":1", "\"format\":2", 1),
        text.replacen("trout.registration.v1", "trout.index.v1", 1),
        text.replacen("\"name\":\"trout-new\"", "\"name\":\"Trout-New\"", 1),
        text.replacen("petal-labs/trout-new", "petal-labs/trout new", 1),
        text.replacen("petal-labs/trout-new", "petal-labs", 1),
        text.replacen("petal-labs/trout-new", "petal-labs/..", 1),
        text.replacen(".github/workflows/publish.yml", "publish.yml", 1),
        text.replacen(
            ".github/workflows/publish.yml",
            ".github/workflows/x@refs.yml",
            1,
        ),
        text.replacen(
            ".github/workflows/publish.yml",
            ".github/workflows/*.yml",
            1,
        ),
        text.replacen("2026-05-15T00:00:00Z", "yesterday", 1),
        text.replacen(",", ", ", 1),
    ] {
        assert!(
            Registration::parse(bad.as_bytes()).is_err(),
            "accepted {bad}"
        );
    }

    // The file name must match the name inside.
    let dir = scratch("reg-file");
    fs::write(dir.join("trout-other.json"), reg.to_bytes()).unwrap();
    let e = load_registration(&dir, "trout-other").unwrap_err();
    assert_eq!(e.kind, ErrorKind::Schema, "{e}");
    assert_eq!(load_registration(&dir, "trout-absent").unwrap(), None);
    write_registration(&dir, &reg);
    assert_eq!(load_registration(&dir, "trout-new").unwrap(), Some(reg));
    fs::remove_dir_all(&dir).unwrap();
}

/// The example feed (`trout-http`, `trout-json-extra` listed) on disk, plus a
/// registrations directory with a pending claim for `trout-json`.
fn feed_and_registrations(label: &str) -> (Fixture, PathBuf, PathBuf) {
    let f = Fixture::example();
    let base = scratch(label);
    let feed = base.join("feed");
    f.write_to(&feed).unwrap();
    let regs = base.join("registrations");
    write_registration(
        &regs,
        &registration(
            "trout-json",
            "someone/trout-json",
            t("2026-12-01T00:00:00Z"),
        ),
    );
    (f, feed, regs)
}

#[test]
fn feed_root_and_index_load_verified() {
    let (f, feed, _) = feed_and_registrations("load");
    let root = load_feed_root(&feed).unwrap();
    assert_eq!(root, f.root);
    let index = load_index(&feed, &root, "trout-http").unwrap().unwrap();
    assert_eq!(index, index_of(&f, "trout-http"));
    assert_eq!(load_index(&feed, &root, "trout-absent").unwrap(), None);

    // A version list whose signature does not verify is refused.
    let path = feed.join(PackageName::parse("trout-http").unwrap().index_path());
    let mut bytes = fs::read(&path).unwrap();
    let pos = bytes.iter().position(|b| *b == b'0').unwrap();
    bytes[pos] = b'1';
    fs::write(&path, bytes).unwrap();
    assert!(load_index(&feed, &root, "trout-http").is_err());

    // Root rotation is followed.
    let mut f2 = Fixture::new();
    f2.rotate_root(None, |r| r.reserved.push("trout-later".into()));
    let feed2 = scratch("load-rotated");
    f2.write_to(&feed2).unwrap();
    assert_eq!(load_feed_root(&feed2).unwrap().version, 2);
    fs::remove_dir_all(feed.parent().unwrap()).unwrap();
    fs::remove_dir_all(&feed2).unwrap();
}

#[test]
fn register_check_rules() {
    let (f, feed, regs) = feed_and_registrations("register");
    let check = |name: &str, repo: &str| {
        register_check(
            &feed,
            &regs,
            &f.root,
            &registration(name, repo, t("2026-12-20T00:00:00Z")),
            t("2026-12-22T00:00:00Z"),
        )
    };

    check("trout-fresh", "petal-labs/trout-fresh").unwrap();
    // Reserved: built in and named by the root.
    for name in ["std", "core", "trout", "trout-internal"] {
        let e = check(name, "petal-labs/x").unwrap_err();
        assert_eq!(e.kind, ErrorKind::Name, "{name}: {e}");
        assert!(e.message.contains("reserved"), "{name}: {e}");
    }
    // Taken: listed in the feed.
    let e = check("trout-http", "petal-labs/trout-http").unwrap_err();
    assert_eq!(e.kind, ErrorKind::Name, "{e}");
    assert!(e.message.contains("taken"), "{e}");
    // Pending: another claim exists.
    let e = check("trout-json", "petal-labs/trout-json").unwrap_err();
    assert_eq!(e.kind, ErrorKind::Name, "{e}");
    assert!(e.message.contains("pending"), "{e}");
    // Confusables: `trout-jsom` differs from `trout-json` after folding; `tr0ut-json`
    // does not.
    check("trout-jsom", "petal-labs/trout-jsom").unwrap();
    for (name, like) in [
        ("tr0ut-json", "trout-json"),
        ("troutjson", "trout-json"),
        ("trout-j5on", "trout-json"),
        ("tr0ut-http", "trout-http"),
        ("trout-h-t-t-p", "trout-http"),
        ("trout-js0n-extra", "trout-json-extra"),
    ] {
        let e = check(name, "petal-labs/x").unwrap_err();
        assert_eq!(e.kind, ErrorKind::Name, "{name}: {e}");
        assert!(e.message.contains(like), "{name}: {e}");
    }
    let e = check("tr0ut-http", "petal-labs/x").unwrap_err();
    assert!(e.message.contains("confusable"), "{e}");
    // Syntax.
    let e = check("Trout-Fresh", "petal-labs/x").unwrap_err();
    assert_eq!(e.kind, ErrorKind::Name, "{e}");
    // Repository shape.
    for repo in [
        "petal-labs",
        "petal labs/x",
        "petal-labs/x/y",
        "petal_labs/x",
        "petal-labs/",
        "/x",
        "petal-labs/..",
        "https://github.com/petal-labs/x",
    ] {
        let e = check("trout-fresh", repo).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Schema, "{repo}: {e}");
    }
    check("trout-fresh", "Petal-Labs/trout.fresh_2").unwrap();

    // A claim dated in the future is refused.
    let e = register_check(
        &feed,
        &regs,
        &f.root,
        &registration("trout-fresh", "petal-labs/x", t("2026-12-23T00:00:00Z")),
        t("2026-12-22T00:00:00Z"),
    )
    .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Schema, "{e}");

    // A root owner override also makes a name taken.
    let mut f2 = Fixture::example();
    f2.rotate_root(None, |r| {
        r.owners.insert("trout-held".into(), vec![]);
    });
    let e = register_check(
        &feed,
        &regs,
        &f2.root,
        &registration("trout-held", "petal-labs/x", t("2026-12-20T00:00:00Z")),
        t("2026-12-22T00:00:00Z"),
    )
    .unwrap_err();
    assert!(e.message.contains("taken"), "{e}");
    fs::remove_dir_all(feed.parent().unwrap()).unwrap();
}

#[test]
fn expired_claims_listed() {
    let (_, feed, regs) = feed_and_registrations("expired");
    let now = t("2026-12-22T00:00:00Z");
    let day = 86_400;
    write_registration(&regs, &registration("trout-old", "a/old", now - 31 * day));
    write_registration(&regs, &registration("trout-edge", "a/edge", now - 30 * day));
    write_registration(
        &regs,
        &registration("trout-young", "a/young", now - 10 * day),
    );
    // Old, but listed in the feed: no longer pending, so never expired.
    write_registration(&regs, &registration("trout-http", "a/http", now - 90 * day));
    assert_eq!(
        expired_claims(&feed, &regs, now).unwrap(),
        vec!["trout-edge".to_string(), "trout-old".to_string()]
    );
    assert!(
        expired_claims(&feed, &regs, now - 365 * day)
            .unwrap()
            .is_empty()
    );
    // A malformed claim file fails loudly rather than being skipped.
    fs::write(regs.join("trout-bad.json"), b"{}\n").unwrap();
    assert!(expired_claims(&feed, &regs, now).is_err());
    fs::remove_dir_all(feed.parent().unwrap()).unwrap();
}

#[test]
fn rejects_expired_root() {
    let mut f = Fixture::new();
    let reg = registration("trout-new", REPO, t("2026-05-15T00:00:00Z"));
    let c = candidate(&mut f, "trout-new", "0.1.0", REPO);
    // Checked first: even a mismatched tag reports the stale root.
    let mut bad_tag = c.clone();
    bad_tag.tag = "v9.9.9".into();
    for c in [&c, &bad_tag] {
        let e = admit_signed(&f.root, None, Some(&reg), c, f.root.expires).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Expired, "{e}");
    }
    new_record(admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap());
}

#[test]
fn expired_claim_is_ignored_by_admission() {
    let mut f = Fixture::new();
    // Registered 2026-04-01; at NOW (2026-06-02) the claim is 62 days old.
    let reg = registration("trout-new", REPO, t("2026-04-01T00:00:00Z"));
    let c = candidate(&mut f, "trout-new", "0.1.0", REPO);
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unauthorized, "{e}");
    // While still pending, the same claim authorizes the release.
    new_record(admit_signed(&f.root, None, Some(&reg), &c, t("2026-04-30T00:00:00Z")).unwrap());
}

#[test]
fn signed_tag_must_match_record_version() {
    let mut f = Fixture::new();
    let reg = registration("trout-new", REPO, t("2026-05-15T00:00:00Z"));
    // A certificate from the v0.1.0 run cannot authorize a record claiming 0.2.0, even
    // though the owner pattern `@refs/tags/v*` matches it and the intake tag says v0.2.0.
    let archive = archive_for("trout-new", "0.2.0");
    let record = f.record("trout-new", "0.2.0", &[], &archive);
    let spec = BundleSpec::new(&workflow_identity(REPO, "v0.1.0"), t(SIGNED_AT));
    let c = candidate_with(&mut f, &record, &archive, &spec);
    assert_eq!(c.tag, "v0.2.0");
    let e = admit_signed(&f.root, None, Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Substitution, "{e}");
    assert!(e.message.contains("refs/tags/v0.1.0"), "{e}");

    // The same holds for later releases authorized by index owners.
    let mut f = Fixture::example();
    let archive = archive_for("trout-http", "0.4.0");
    let record = f.record("trout-http", "0.4.0", &[], &archive);
    let spec = BundleSpec::new(
        &workflow_identity("petal-labs/trout-http", "v0.3.0"),
        t(SIGNED_AT),
    );
    let c = candidate_with(&mut f, &record, &archive, &spec);
    let index = index_of(&f, "trout-http");
    let e = admit_signed(&f.root, Some(&index), None, &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Substitution, "{e}");
}

#[test]
fn listed_package_without_owners_ignores_registration() {
    let mut f = Fixture::new();
    // A version list exists for the name but names no owners (and no root override).
    f.set_owners("trout-new", vec![]);
    let index = index_of(&f, "trout-new");
    assert!(index.owners.is_empty());
    let reg = registration("trout-new", REPO, t("2026-05-15T00:00:00Z"));
    let c = candidate(&mut f, "trout-new", "0.1.0", REPO);
    let e = admit_signed(&f.root, Some(&index), Some(&reg), &c, t(NOW)).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unauthorized, "{e}");
}

#[cfg(unix)]
#[test]
fn registrations_refuse_symlinks() {
    let (_, feed, regs) = feed_and_registrations("symlink");
    let target = regs.parent().unwrap().join("elsewhere.json");
    fs::write(
        &target,
        registration("trout-link", REPO, t("2026-12-01T00:00:00Z")).to_bytes(),
    )
    .unwrap();
    std::os::unix::fs::symlink(&target, regs.join("trout-link.json")).unwrap();
    let e = load_registration(&regs, "trout-link").unwrap_err();
    assert_eq!(e.kind, ErrorKind::Schema, "{e}");
    let e = expired_claims(&feed, &regs, t("2026-12-22T00:00:00Z")).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Schema, "{e}");
    fs::remove_dir_all(feed.parent().unwrap()).unwrap();
}

/// Admission compares the candidate record's `dependencies` with the archive's
/// `trout.toml` as a consumer does: the same `(name, req)` set, every edge a registry
/// dependency of the record's registry.
#[test]
fn admission_compares_record_dependencies_with_archive() {
    let mut f = Fixture::new();
    f.registry_id = "trout:public".into();
    let dir = scratch("record-deps");
    let manifest = |deps: &str| {
        fs::write(
            dir.join("trout.toml"),
            format!("[package]\nname = \"trout-new\"\nversion = \"0.1.0\"\n{deps}"),
        )
        .unwrap();
    };
    let record = |deps: &[(&str, &str)]| f.record("trout-new", "0.1.0", deps, b"archive");

    manifest("\n[dependencies]\ntrout-json-extra = \"^1.0.0\"\n");
    check_release_manifest(&dir, &record(&[("trout-json-extra", "^1.0.0")])).unwrap();

    for (deps, why) in [
        (&[][..], "edge missing from the record"),
        (&[("trout-json-extra", "^1.1.0")][..], "another requirement"),
        (
            &[("trout-json-extra", "^1.0.0"), ("trout-http", "^0.3.0")][..],
            "an extra edge",
        ),
    ] {
        let e = check_release_manifest(&dir, &record(deps)).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Publish, "{why}: {e}");
        assert!(e.message.contains("`dependencies`"), "{why}: {e}");
    }

    manifest("\n[dependencies]\ntrout-json-extra = { path = \"../x\" }\n");
    let e = check_release_manifest(&dir, &record(&[("trout-json-extra", "^1.0.0")])).unwrap_err();
    assert!(e.message.contains("not a dependency on registry"), "{e}");

    // Admission resolves nothing outside its feed: a git or path dev-dependency and a
    // `[workspace]` table are refused. A registry dev-dependency is fine.
    let leaf = "\n[dependencies]\ntrout-json-extra = \"^1.0.0\"\n";
    let edges = record(&[("trout-json-extra", "^1.0.0")]);
    manifest(&format!(
        "{leaf}\n[dev-dependencies]\ntrout-http = \"^0.3.0\"\n"
    ));
    check_release_manifest(&dir, &edges).unwrap();
    for (tail, named) in [
        (
            "\n[dev-dependencies]\nremote = { git = \"https://127.0.0.1:9/r.git\", tag = \"v1.0.0\" }\n",
            "`remote`",
        ),
        (
            "\n[dev-dependencies]\nlocal = { path = \"../local\" }\n",
            "`local`",
        ),
        ("\n[workspace]\nmembers = []\n", "[workspace]"),
    ] {
        manifest(&format!("{leaf}{tail}"));
        let e = check_release_manifest(&dir, &edges).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Publish, "{named}: {e}");
        assert!(e.message.contains(named), "{named}: {e}");
    }
    fs::remove_dir_all(&dir).unwrap();
}
