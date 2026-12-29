//! Feed writing (`trout registry apply | refresh`): admitted releases and owner yanks are
//! listed all-or-nothing, guarded by the expected `registry.json` generation, and every
//! result is checked with the registry client over the directory feed.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use trout_registry::ErrorKind;
use trout_registry::client::RegistryClient;
use trout_registry::encoding::{FixedClock, UnixTime};
use trout_registry::feed::{
    ApplyFault, Change, apply, apply_with_fault, current_generation, feed_digest, init,
    init_with_fault, load_changes, refresh, refresh_with_digest,
};
use trout_registry::intake::{Candidate, DEFAULT_WORKFLOW, GITHUB_ISSUER, Registration};
use trout_registry::model::{Authorization, IdentityKind, IndexDoc, RegistryDoc};
use trout_registry::name::PackageName;
use trout_registry::state::StateDir;
use trout_registry::testkit::{
    BundleSpec, Fixture, REGISTRY_ID, ed_key, ed_pub, sign_doc, t, workflow_identity,
};
use trout_registry::transport::DirTransport;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

const DAY: UnixTime = 86_400;
const NEW_REPO: &str = "petal-labs/trout-new";
const HTTP_REPO: &str = "petal-labs/trout-http";

fn now() -> UnixTime {
    t("2026-12-22T00:00:00Z")
}

fn scratch(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "trout-feed-write-{}-{label}-{n}",
        std::process::id()
    ));
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A scratch directory holding the example feed at `<dir>/feed`.
struct Env {
    dir: PathBuf,
    feed: PathBuf,
    fixture: Fixture,
}

impl Env {
    fn new(label: &str) -> Self {
        let dir = scratch(label);
        let feed = dir.join("feed");
        let fixture = Fixture::example();
        fixture.write_to(&feed).unwrap();
        Self { dir, feed, fixture }
    }

    fn release(&mut self, name: &str, version: &str, repo: &str) -> Candidate {
        self.release_with(name, version, repo, b"")
    }

    /// A candidate signed by `repo`'s publish workflow on `v<version>` a day before now.
    fn release_with(&mut self, name: &str, version: &str, repo: &str, salt: &[u8]) -> Candidate {
        let archive = [format!("{name}-{version} archive").as_bytes(), salt].concat();
        let record = self.fixture.record(name, version, &[], &archive).to_bytes();
        let spec = BundleSpec::new(
            &workflow_identity(repo, &format!("v{version}")),
            now() - DAY,
        );
        let bundle = self.fixture.bundle(&record, &spec);
        Candidate {
            record,
            bundle,
            archive,
            tag: format!("v{version}"),
        }
    }

    fn client(&self, at: UnixTime) -> RegistryClient<FixedClock> {
        let state = scratch("client-state");
        self.client_with(at, &state)
    }

    fn client_with(&self, at: UnixTime, state: &Path) -> RegistryClient<FixedClock> {
        let (root, sig) = self.fixture.root_bytes(1);
        RegistryClient::new(
            REGISTRY_ID,
            &root,
            &sig,
            vec![Box::new(DirTransport::new(&self.feed))],
            StateDir::new(state),
            FixedClock(at),
        )
        .unwrap()
    }

    fn index(&self, name: &str) -> IndexDoc {
        let path = PackageName::parse(name).unwrap().index_path();
        IndexDoc::parse(&fs::read(self.feed.join(path)).unwrap()).unwrap()
    }

    fn registry(&self) -> RegistryDoc {
        RegistryDoc::parse(&fs::read(self.feed.join("registry.json")).unwrap()).unwrap()
    }

    /// Every file in the feed and its bytes.
    fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, base: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, base, out);
                } else {
                    let rel = path.strip_prefix(base).unwrap().to_path_buf();
                    out.insert(rel, fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.feed, &self.feed, &mut out);
        out
    }

    /// Names in the feed's parent directory other than the feed itself.
    fn leftovers(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != "feed")
            .collect();
        names.sort();
        names
    }
}

fn registration(name: &str, repo: &str) -> Registration {
    Registration {
        name: name.into(),
        repository: repo.into(),
        workflow: DEFAULT_WORKFLOW.into(),
        registered_at: now() - 2 * DAY,
    }
}

fn first_release(env: &mut Env, name: &str, version: &str) -> Change {
    Change::Release {
        candidate: env.release(name, version, NEW_REPO),
        registration: Some(registration(name, NEW_REPO)),
    }
}

fn http_release(env: &mut Env, version: &str) -> Change {
    Change::Release {
        candidate: env.release("trout-http", version, HTTP_REPO),
        registration: None,
    }
}

fn pair(name: &str, version: &str) -> (String, String) {
    (name.to_string(), version.to_string())
}

fn index_key() -> ed25519_dalek::SigningKey {
    Fixture::new().index_key
}

#[test]
fn apply_lists_release_and_client_resolves() {
    let mut env = Env::new("lists");
    let before_http = env.index("trout-http");
    let changes = vec![
        first_release(&mut env, "trout-new", "0.1.0"),
        http_release(&mut env, "0.4.0"),
    ];
    assert_eq!(current_generation(&env.feed).unwrap(), 1);
    let report = apply(&env.feed, &changes, &index_key(), 1, now()).unwrap();
    assert_eq!(report.generation, 2);
    assert_eq!(
        report.listed,
        vec![pair("trout-new", "0.1.0"), pair("trout-http", "0.4.0")]
    );
    assert!(report.noops.is_empty() && report.yanks.is_empty());
    assert_eq!(current_generation(&env.feed).unwrap(), 2);

    let registry = env.registry();
    assert_eq!(registry.generation, 2);
    assert_eq!(registry.expires, now() + 7 * DAY);

    // A first release takes its owner from the pending claim.
    let new = env.index("trout-new");
    assert_eq!(new.generation, 1);
    assert_eq!(new.expires, now() + 30 * DAY);
    assert_eq!(
        new.owners,
        vec![registration("trout-new", NEW_REPO).owner()]
    );
    // An existing package keeps its owners exactly and gains a generation.
    let http = env.index("trout-http");
    assert_eq!(http.owners, before_http.owners);
    assert_eq!(http.generation, before_http.generation + 1);
    assert_eq!(http.versions[..2], before_http.versions[..]);

    let mut client = env.client(now());
    let list = client.resolve("trout-new").unwrap();
    assert_eq!(list.entries.len(), 1);
    let rel = client.release("trout-new", "0.1.0").unwrap();
    let archive = client.fetch_blob(&rel.record.archive).unwrap();
    assert_eq!(archive, b"trout-new-0.1.0 archive");
    let rel = client.release("trout-http", "0.4.0").unwrap();
    client.fetch_blob(&rel.record.archive).unwrap();
    // The old releases are still there.
    client.release("trout-http", "0.3.0").unwrap();
    assert!(env.leftovers().is_empty(), "{:?}", env.leftovers());
}

#[test]
fn apply_identical_retry_is_noop() {
    let mut env = Env::new("retry");
    let changes = vec![first_release(&mut env, "trout-new", "0.1.0")];
    apply(&env.feed, &changes, &index_key(), 1, now()).unwrap();
    let before = env.snapshot();
    // The same files again, even from a later job, change nothing.
    let report = apply(&env.feed, &changes, &index_key(), 2, now() + DAY).unwrap();
    assert_eq!(report.generation, 2);
    assert!(report.listed.is_empty());
    assert_eq!(report.noops, vec![pair("trout-new", "0.1.0")]);
    assert_eq!(env.snapshot(), before);
    assert!(env.leftovers().is_empty());
}

#[test]
fn apply_refuses_overwrite() {
    let mut env = Env::new("overwrite");
    let before = env.snapshot();
    // A listed version with another record is refused, never re-listed.
    let other = env.release_with("trout-http", "0.3.0", HTTP_REPO, b"other");
    let changes = vec![Change::Release {
        candidate: other,
        registration: None,
    }];
    let e = apply(&env.feed, &changes, &index_key(), 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Tampered, "{e}");
    assert_eq!(env.snapshot(), before);

    // Write-once files: a release file that exists with other bytes is never replaced.
    let path = env.feed.join(
        PackageName::parse("trout-http")
            .unwrap()
            .release_path("0.5.0"),
    );
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"{}\n").unwrap();
    let before = env.snapshot();
    let changes = vec![http_release(&mut env, "0.5.0")];
    let e = apply(&env.feed, &changes, &index_key(), 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Tampered, "{e}");
    assert_eq!(env.snapshot(), before);
    assert!(env.leftovers().is_empty());
}

#[test]
fn apply_stale_generation_rejected() {
    let mut env = Env::new("stale");
    let a = vec![http_release(&mut env, "0.4.0")];
    let b = vec![first_release(&mut env, "trout-new", "0.1.0")];
    // Two applies from the same base: the first wins, the second aborts cleanly.
    apply(&env.feed, &a, &index_key(), 1, now()).unwrap();
    let before = env.snapshot();
    let e = apply(&env.feed, &b, &index_key(), 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Rollback, "{e}");
    assert_eq!(env.snapshot(), before);
    let e = refresh(&env.feed, &index_key(), 1, now() + 8 * DAY).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Rollback, "{e}");
    assert_eq!(env.snapshot(), before);
    assert!(env.leftovers().is_empty());
}

#[test]
fn interrupted_apply_leaves_nothing_selectable() {
    let mut env = Env::new("interrupted");
    let changes = vec![http_release(&mut env, "0.4.0")];
    let Change::Release { candidate, .. } = &changes[0] else {
        unreachable!()
    };
    let record = trout_registry::model::ReleaseRecord::parse(&candidate.record).unwrap();
    let blob = env.feed.join(format!(
        "blobs/{}",
        trout_registry::client::blob_rel_path(&record.archive.sha256)
    ));
    let e = apply_with_fault(
        &env.feed,
        &changes,
        &index_key(),
        1,
        now(),
        ApplyFault::AfterBlobs,
    )
    .unwrap_err();
    assert!(e.message.contains("injected"), "{e}");
    // The fault hit after the write-once files moved: the blob is there, unlisted.
    assert_eq!(fs::read(&blob).unwrap(), candidate.archive);
    assert!(env.leftovers().is_empty(), "{:?}", env.leftovers());
    // The blob and release files may be there, but no version list names them.
    assert_eq!(current_generation(&env.feed).unwrap(), 1);
    let mut client = env.client(now());
    client.refresh_registry().unwrap();
    let list = client.resolve("trout-http").unwrap();
    assert!(list.entries.iter().all(|e| e.version != "0.4.0"));
    client.release("trout-http", "0.3.0").unwrap();

    // The next apply succeeds and lists the release.
    let report = apply(&env.feed, &changes, &index_key(), 1, now()).unwrap();
    assert_eq!(report.listed, vec![pair("trout-http", "0.4.0")]);
    let mut client = env.client(now());
    let rel = client.release("trout-http", "0.4.0").unwrap();
    client.fetch_blob(&rel.record.archive).unwrap();
}

#[test]
fn yank_and_unyank_apply() {
    let mut env = Env::new("yank");
    // Two owners in a non-sorted order: apply keeps them exactly.
    let owners = vec![
        Authorization {
            kind: IdentityKind::Uri,
            identity: workflow_identity("petal-labs/zz-http", "v*"),
            issuer: GITHUB_ISSUER.into(),
            not_before: t("2026-01-01T00:00:00Z"),
            not_after: None,
        },
        Authorization {
            kind: IdentityKind::Uri,
            identity: workflow_identity(HTTP_REPO, "v*"),
            issuer: GITHUB_ISSUER.into(),
            not_before: t("2026-01-01T00:00:00Z"),
            not_after: None,
        },
    ];
    env.fixture.set_owners("trout-http", owners.clone());
    env.fixture.write_to(&env.feed).unwrap();
    let state = scratch("yank-state");
    env.client_with(now(), &state)
        .resolve("trout-http")
        .unwrap();

    let yank = |reason: &str| Change::Yank {
        name: "trout-http".into(),
        version: "0.3.0".into(),
        reason: reason.into(),
    };
    let unyank = Change::Unyank {
        name: "trout-http".into(),
        version: "0.3.0".into(),
    };
    let report = apply(&env.feed, &[yank("broken")], &index_key(), 1, now()).unwrap();
    assert_eq!(report.yanks, vec![pair("trout-http", "0.3.0")]);
    assert_eq!(report.generation, 2);
    let idx = env.index("trout-http");
    assert_eq!(idx.owners, owners);
    let mut client = env.client_with(now(), &state);
    let list = client.resolve("trout-http").unwrap();
    let entry = list.entries.iter().find(|e| e.version == "0.3.0").unwrap();
    assert!(entry.yanked);
    assert_eq!(entry.yank_reason.as_deref(), Some("broken"));
    assert!(list.selectable().is_empty());

    // The same yank again changes nothing; another reason replaces the reason.
    let before = env.snapshot();
    let report = apply(&env.feed, &[yank("broken")], &index_key(), 2, now()).unwrap();
    assert_eq!(report.noops, vec![pair("trout-http", "0.3.0")]);
    assert_eq!(report.generation, 2);
    assert_eq!(env.snapshot(), before);
    apply(&env.feed, &[yank("very broken")], &index_key(), 2, now()).unwrap();
    let entry = env.index("trout-http").versions[1].clone();
    assert_eq!(entry.yank_reason.as_deref(), Some("very broken"));

    let report = apply(
        &env.feed,
        std::slice::from_ref(&unyank),
        &index_key(),
        3,
        now(),
    )
    .unwrap();
    assert_eq!(report.yanks, vec![pair("trout-http", "0.3.0")]);
    let mut client = env.client_with(now(), &state);
    let list = client.resolve("trout-http").unwrap();
    assert_eq!(list.selectable().len(), 1);
    assert_eq!(env.index("trout-http").owners, owners);

    // Unyanking a version that is not yanked, or yanking an unlisted one, is an error.
    let before = env.snapshot();
    let e = apply(&env.feed, &[unyank], &index_key(), 4, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::NotFound, "{e}");
    let missing = Change::Yank {
        name: "trout-http".into(),
        version: "9.9.9".into(),
        reason: "nope".into(),
    };
    let e = apply(&env.feed, &[missing], &index_key(), 4, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::NotFound, "{e}");
    let bad_reason = Change::Yank {
        name: "trout-http".into(),
        version: "0.2.0".into(),
        reason: "line\nbreak".into(),
    };
    assert!(apply(&env.feed, &[bad_reason], &index_key(), 4, now()).is_err());
    assert_eq!(env.snapshot(), before);
}

#[test]
fn refresh_restores_expired_feed() {
    let mut env = Env::new("refresh");
    let changes = vec![http_release(&mut env, "0.4.0")];
    apply(&env.feed, &changes, &index_key(), 1, now()).unwrap();
    let later = now() + 8 * DAY;
    let e = env.client(later).resolve("trout-http").unwrap_err();
    assert_eq!(e.kind, ErrorKind::Expired, "{e}");

    let versions = env.index("trout-http").versions;
    assert!(refresh(&env.feed, &index_key(), 2, later).unwrap());
    assert_eq!(current_generation(&env.feed).unwrap(), 3);
    assert_eq!(env.registry().expires, later + 7 * DAY);
    let list = env.client(later).resolve("trout-http").unwrap();
    assert_eq!(list.entries, versions);
    assert!(env.leftovers().is_empty());

    // Nothing is due right after a refresh.
    let before = env.snapshot();
    assert!(!refresh(&env.feed, &index_key(), 3, later).unwrap());
    assert_eq!(env.snapshot(), before);
}

#[test]
fn refresh_changes_only_expiry_signature_and_generation() {
    let mut env = Env::new("refresh-lists");
    let changes = vec![http_release(&mut env, "0.4.0")];
    apply(&env.feed, &changes, &index_key(), 1, now()).unwrap();
    let state = scratch("refresh-lists-state");
    env.client_with(now(), &state)
        .resolve("trout-http")
        .unwrap();
    let http = env.index("trout-http");
    let json = env.index("trout-json-extra");
    // 20 days on, trout-http (30-day lifetime, 10 left) is due; trout-json-extra, which
    // expires on 2027-01-31, is not.
    let later = now() + 20 * DAY;
    assert!(refresh(&env.feed, &index_key(), 2, later).unwrap());
    let fresh = env.index("trout-http");
    assert_eq!(fresh.generation, http.generation + 1);
    assert_eq!(fresh.expires, later + 30 * DAY);
    assert_eq!(
        (fresh.owners, fresh.versions, fresh.registry_id, fresh.name),
        (http.owners, http.versions, http.registry_id, http.name)
    );
    assert_eq!(env.index("trout-json-extra"), json);
    let registry = env.registry();
    assert_eq!(registry.generation, 3);
    // A returning client accepts the re-signed list.
    env.client_with(later, &state)
        .resolve("trout-http")
        .unwrap();
}

#[test]
fn first_release_needs_a_live_registration() {
    let mut env = Env::new("unregistered");
    let before = env.snapshot();
    let candidate = env.release("trout-new", "0.1.0", NEW_REPO);
    let changes = vec![Change::Release {
        candidate: candidate.clone(),
        registration: None,
    }];
    let e = apply(&env.feed, &changes, &index_key(), 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unauthorized, "{e}");
    let mut expired = registration("trout-new", NEW_REPO);
    expired.registered_at = now() - 31 * DAY;
    let changes = vec![Change::Release {
        candidate,
        registration: Some(expired),
    }];
    let e = apply(&env.feed, &changes, &index_key(), 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unauthorized, "{e}");
    assert_eq!(env.snapshot(), before);
}

#[test]
fn apply_is_all_or_nothing() {
    let mut env = Env::new("atomic");
    let before = env.snapshot();
    let changes = vec![
        first_release(&mut env, "trout-new", "0.1.0"),
        Change::Unyank {
            name: "trout-json-extra".into(),
            version: "1.0.0".into(),
        },
    ];
    assert!(apply(&env.feed, &changes, &index_key(), 1, now()).is_err());
    assert_eq!(env.snapshot(), before);
    assert!(env.leftovers().is_empty());
}

#[test]
fn apply_refuses_a_key_the_root_does_not_name() {
    let mut env = Env::new("wrong-key");
    let before = env.snapshot();
    let changes = vec![http_release(&mut env, "0.4.0")];
    let e = apply(&env.feed, &changes, &ed_key(99), 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Key, "{e}");
    let e = refresh(&env.feed, &ed_key(99), 1, now() + 8 * DAY).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Key, "{e}");
    assert_eq!(env.snapshot(), before);
}

#[cfg(unix)]
#[test]
fn stale_staging_directories_are_removed_without_following_links() {
    let mut env = Env::new("stale-staging");
    let stale = env.dir.join(".feed-staging-99999999");
    fs::create_dir_all(stale.join("tree")).unwrap();
    fs::write(stale.join("tree/registry.json"), b"old").unwrap();
    let outside = scratch("stale-target");
    fs::write(outside.join("keep.txt"), b"keep").unwrap();
    std::os::unix::fs::symlink(&outside, env.dir.join(".feed-staging-1234")).unwrap();
    fs::create_dir(env.dir.join(".feed-staging-x1")).unwrap();
    let changes = vec![http_release(&mut env, "0.4.0")];
    apply(&env.feed, &changes, &index_key(), 1, now()).unwrap();
    assert_eq!(env.leftovers(), vec![".feed-staging-x1".to_string()]);
    assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"keep");
}

#[test]
fn changes_file_paths_stay_inside_its_directory() {
    let mut env = Env::new("changes-file");
    let dir = env.dir.join("work");
    let regs = env.dir.join("registrations");
    fs::create_dir_all(dir.join("rel")).unwrap();
    fs::create_dir_all(&regs).unwrap();
    let c = env.release("trout-new", "0.1.0", NEW_REPO);
    fs::write(dir.join("rel/r.json"), &c.record).unwrap();
    fs::write(dir.join("rel/b.json"), &c.bundle).unwrap();
    fs::write(dir.join("rel/a.tar"), &c.archive).unwrap();
    let reg = registration("trout-new", NEW_REPO);
    fs::write(regs.join("trout-new.json"), reg.to_bytes()).unwrap();
    let file = dir.join("changes.json");
    let release = |record: &str| {
        format!(
            "{{\"archive\":\"rel/a.tar\",\"bundle\":\"rel/b.json\",\"kind\":\"release\",\
             \"record\":\"{record}\",\"registration\":\"trout-new\",\"tag\":\"v0.1.0\"}}"
        )
    };
    let write = |body: &str| fs::write(&file, format!("[{body}]\n")).unwrap();

    write(&format!(
        "{},{{\"kind\":\"yank\",\"name\":\"trout-http\",\"reason\":\"bad\",\"version\":\"0.3.0\"}},\
         {{\"kind\":\"unyank\",\"name\":\"trout-http\",\"version\":\"0.2.0\"}}",
        release("rel/r.json")
    ));
    let changes = load_changes(&file, &regs).unwrap();
    assert_eq!(
        changes,
        vec![
            Change::Release {
                candidate: c.clone(),
                registration: Some(reg),
            },
            Change::Yank {
                name: "trout-http".into(),
                version: "0.3.0".into(),
                reason: "bad".into(),
            },
            Change::Unyank {
                name: "trout-http".into(),
                version: "0.2.0".into(),
            },
        ]
    );
    let report = apply(&env.feed, &changes, &index_key(), 1, now()).unwrap();
    assert_eq!(report.listed, vec![pair("trout-new", "0.1.0")]);

    #[cfg(unix)]
    std::os::unix::fs::symlink(dir.join("rel/r.json"), dir.join("link.json")).unwrap();
    let outside = env.dir.join("outside.json");
    fs::write(&outside, &c.record).unwrap();
    for bad in [
        release("../outside.json"),
        release(&outside.to_string_lossy().replace('\\', "/")),
        #[cfg(unix)]
        release("link.json"),
        release("./rel/r.json"),
        release("rel/missing.json"),
        // Unknown fields and missing fields are refused.
        "{\"kind\":\"unyank\",\"name\":\"trout-http\",\"version\":\"0.2.0\",\"x\":1}".into(),
        "{\"kind\":\"yank\",\"name\":\"trout-http\",\"version\":\"0.2.0\"}".into(),
        "{\"kind\":\"delete\",\"name\":\"trout-http\",\"version\":\"0.2.0\"}".into(),
    ] {
        write(&bad);
        assert!(load_changes(&file, &regs).is_err(), "accepted {bad}");
    }
    // Not canonical JSON.
    fs::write(&file, b"[ ]\n").unwrap();
    assert!(load_changes(&file, &regs).is_err());
}

// ---------------------------------------------------------------------------
// Fix round 1: current root, lock, re-read before replace, crash points
// ---------------------------------------------------------------------------

#[test]
fn writes_name_the_current_root() {
    let mut env = Env::new("root-current");
    env.fixture.rotate_root(None, |_| {});
    env.fixture.write_to(&env.feed).unwrap();
    assert_eq!(env.registry().root_version, 1);
    // Nothing has expired, but registry.json names an old root: refresh is due.
    assert!(refresh(&env.feed, &index_key(), 1, now()).unwrap());
    let registry = env.registry();
    assert_eq!((registry.root_version, registry.generation), (2, 2));
    let mut client = env.client(now());
    client.refresh_registry().unwrap();
    assert_eq!(client.root().version, 2);
    client.release("trout-http", "0.3.0").unwrap();

    // apply also names the current root.
    // Publish root 3 alone; the feed's other files are the ones refresh wrote.
    env.fixture.rotate_root(None, |_| {});
    for rel in ["root/3.root.json", "root/3.root.json.sig"] {
        fs::write(env.feed.join(rel), &env.fixture.files[rel]).unwrap();
    }
    let changes = vec![http_release(&mut env, "0.4.0")];
    apply(&env.feed, &changes, &index_key(), 2, now()).unwrap();
    assert_eq!(env.registry().root_version, 3);
    env.client(now()).release("trout-http", "0.4.0").unwrap();
}

#[test]
fn registry_naming_a_newer_root_is_refused() {
    let mut env = Env::new("root-ahead");
    env.fixture.root.version = 5;
    env.fixture.write_registry(BTreeMap::new());
    env.fixture.root.version = 1;
    env.fixture.write_to(&env.feed).unwrap();
    let before = env.snapshot();
    let changes = vec![http_release(&mut env, "0.4.0")];
    let e = apply(&env.feed, &changes, &index_key(), 2, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Rollback, "{e}");
    let e = refresh(&env.feed, &index_key(), 2, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Rollback, "{e}");
    assert_eq!(env.snapshot(), before);
}

#[test]
fn refreshing_lists_alone_bumps_the_registry() {
    let mut env = Env::new("lists-only");
    env.fixture
        .write_index("trout-json-extra", now() + 10 * DAY);
    env.fixture.write_to(&env.feed).unwrap();
    let json = env.index("trout-json-extra");
    assert!(refresh(&env.feed, &index_key(), 1, now()).unwrap());
    assert_eq!(
        env.index("trout-json-extra").generation,
        json.generation + 1
    );
    let registry = env.registry();
    assert_eq!(registry.generation, 2);
    assert_eq!(registry.expires, now() + 7 * DAY);
    env.client(now()).resolve("trout-json-extra").unwrap();
}

#[test]
fn a_held_lock_blocks_writers_and_is_never_stolen() {
    let mut env = Env::new("locked");
    let lock = env.dir.join(".feed-lock");
    fs::write(&lock, b"other run").unwrap();
    let before = env.snapshot();
    let changes = vec![http_release(&mut env, "0.4.0")];
    let e = apply(&env.feed, &changes, &index_key(), 1, now()).unwrap_err();
    assert!(e.message.contains(".feed-lock"), "{e}");
    let e = refresh(&env.feed, &index_key(), 1, now() + 8 * DAY).unwrap_err();
    assert!(e.message.contains(".feed-lock"), "{e}");
    assert_eq!(fs::read(&lock).unwrap(), b"other run");
    assert_eq!(env.snapshot(), before);
    fs::remove_file(&lock).unwrap();
    apply(&env.feed, &changes, &index_key(), 1, now()).unwrap();
    assert!(env.leftovers().is_empty(), "{:?}", env.leftovers());
}

#[test]
fn registry_change_before_replace_aborts() {
    let mut env = Env::new("changed-under");
    let changes = vec![http_release(&mut env, "0.4.0")];
    let index_before = env.index("trout-http");
    let e = apply_with_fault(
        &env.feed,
        &changes,
        &index_key(),
        1,
        now(),
        ApplyFault::RegistryChangedBeforeReplace,
    )
    .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Rollback, "{e}");
    assert_eq!(env.index("trout-http"), index_before);
    assert!(env.leftovers().is_empty(), "{:?}", env.leftovers());
    env.client(now()).release("trout-http", "0.3.0").unwrap();
}

#[test]
fn every_crash_point_leaves_a_verifying_feed() {
    let http_index = PackageName::parse("trout-http").unwrap().index_path();
    let mut faults = vec![ApplyFault::AfterBlobs];
    for doc in [http_index.as_str(), "registry.json"] {
        faults.push(ApplyFault::AfterTransitionSig(doc.into()));
        faults.push(ApplyFault::AfterDoc(doc.into()));
        faults.push(ApplyFault::AfterFinalSig(doc.into()));
    }
    for fault in faults {
        let mut env = Env::new("crash-point");
        let returning = scratch("crash-returning");
        env.client_with(now(), &returning)
            .release("trout-http", "0.3.0")
            .unwrap();
        let changes = vec![http_release(&mut env, "0.4.0")];
        let e = apply_with_fault(&env.feed, &changes, &index_key(), 1, now(), fault.clone())
            .unwrap_err();
        assert!(e.message.contains("injected"), "{fault:?}: {e}");
        assert!(
            env.leftovers().is_empty(),
            "{fault:?}: {:?}",
            env.leftovers()
        );
        // Fresh and returning clients both verify the feed as the crash left it.
        for mut client in [env.client(now()), env.client_with(now(), &returning)] {
            client
                .refresh_registry()
                .unwrap_or_else(|e| panic!("{fault:?}: {e}"));
            client
                .release("trout-http", "0.3.0")
                .unwrap_or_else(|e| panic!("{fault:?}: {e}"));
            client
                .resolve("trout-json-extra")
                .unwrap_or_else(|e| panic!("{fault:?}: {e}"));
        }
        // The next run, from the generation it reads, succeeds and lists the release.
        let generation = current_generation(&env.feed).unwrap();
        apply(&env.feed, &changes, &index_key(), generation, now())
            .unwrap_or_else(|e| panic!("{fault:?}: {e}"));
        let mut client = env.client_with(now(), &returning);
        let rel = client
            .release("trout-http", "0.4.0")
            .unwrap_or_else(|e| panic!("{fault:?}: {e}"));
        client.fetch_blob(&rel.record.archive).unwrap();
    }
}

// ---------------------------------------------------------------------------
// Ruling AG: index key rotation
// ---------------------------------------------------------------------------

/// Publishes root N+1 naming `key` as the only index key, and writes only the new root
/// files into the feed: every signed document is still the previous key's.
fn rotate_index_key(env: &mut Env, key: &ed25519_dalek::SigningKey) {
    env.fixture
        .rotate_root(None, |r| r.index_keys.keys = vec![ed_pub(key)]);
    let rel = format!("root/{}.root.json", env.fixture.root.version);
    for rel in [rel.clone(), format!("{rel}.sig")] {
        fs::write(env.feed.join(&rel), &env.fixture.files[&rel]).unwrap();
    }
}

/// Every version list in the feed, by package name.
fn all_lists(env: &Env) -> BTreeMap<String, IndexDoc> {
    ["trout-http", "trout-json-extra"]
        .into_iter()
        .map(|n| (n.to_string(), env.index(n)))
        .collect()
}

#[test]
fn index_key_rotation_resigns_the_whole_feed() {
    let mut env = Env::new("rotate-index");
    // A returning client has verified the documents signed by the old key.
    let returning = scratch("rotate-returning");
    {
        let mut client = env.client_with(now(), &returning);
        client.release("trout-http", "0.3.0").unwrap();
        client.resolve("trout-json-extra").unwrap();
    }
    let lists_before = all_lists(&env);
    // The operator takes the digest from the trusted working copy before rotating.
    let digest = feed_digest(&env.feed).unwrap();
    let new_key = ed_key(11);
    rotate_index_key(&mut env, &new_key);
    // The operator can still read the generation and the digest to refresh from.
    assert_eq!(current_generation(&env.feed).unwrap(), 1);
    assert_eq!(feed_digest(&env.feed).unwrap(), digest);

    // apply refuses until the feed is re-signed, and says what to run.
    let before = env.snapshot();
    let changes = vec![http_release(&mut env, "0.4.0")];
    let e = apply(&env.feed, &changes, &new_key, 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Signature, "{e}");
    assert!(e.message.contains("refresh"), "{e}");
    // The old key is no longer an index key.
    let e = refresh(&env.feed, &index_key(), 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Key, "{e}");
    assert_eq!(env.snapshot(), before);
    assert!(env.leftovers().is_empty(), "{:?}", env.leftovers());

    // Re-signing needs the operator's digest: without it, or with a wrong one, refused.
    let e = refresh(&env.feed, &new_key, 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Signature, "{e}");
    assert!(e.message.contains("--expected-feed-digest"), "{e}");
    assert!(e.message.contains("trusted"), "{e}");
    let wrong = format!("sha256:{}", "0".repeat(64));
    let e = refresh_with_digest(&env.feed, &new_key, 1, Some(&wrong), now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Tampered, "{e}");
    assert_eq!(env.snapshot(), before);
    assert!(env.leftovers().is_empty(), "{:?}", env.leftovers());

    // With it, refresh re-signs every document, due or not, in one write.
    let report = refresh_with_digest(&env.feed, &new_key, 1, Some(&digest), now()).unwrap();
    assert!(report.written);
    assert_eq!(report.generation, 2);
    let summary = report.rotation.expect("a rotation summary");
    assert_eq!((summary.previous_root, summary.root), (1, 2));
    let names: Vec<&str> = summary.lists.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(names, vec!["trout-http", "trout-json-extra"]);
    assert!(summary.blob_routes.is_empty());
    let registry = env.registry();
    assert_eq!((registry.generation, registry.root_version), (2, 2));
    for (name, old) in &lists_before {
        let new = env.index(name);
        assert_eq!(new.generation, old.generation + 1, "{name}");
        assert_eq!(new.expires, now() + 30 * DAY, "{name}");
        assert_eq!((&new.owners, &new.versions), (&old.owners, &old.versions));
    }
    assert!(env.leftovers().is_empty(), "{:?}", env.leftovers());

    // A fresh client and the returning client both verify the re-signed feed.
    for mut client in [env.client(now()), env.client_with(now(), &returning)] {
        client.refresh_registry().unwrap();
        assert_eq!(client.root().version, 2);
        client.release("trout-http", "0.3.0").unwrap();
        client.resolve("trout-json-extra").unwrap();
    }

    // Nothing is due afterwards, and the next apply works under the new key.
    assert!(!refresh(&env.feed, &new_key, 2, now()).unwrap());
    let report = apply(&env.feed, &changes, &new_key, 2, now()).unwrap();
    assert_eq!(report.generation, 3);
    let mut client = env.client_with(now(), &returning);
    let rel = client.release("trout-http", "0.4.0").unwrap();
    client.fetch_blob(&rel.record.archive).unwrap();
}

#[test]
fn rotation_refuses_keys_of_neither_root() {
    let mut env = Env::new("rotate-stranger");
    let new_key = ed_key(11);
    rotate_index_key(&mut env, &new_key);
    let before = env.snapshot();
    // Signing with a key that neither root names.
    let e = refresh(&env.feed, &ed_key(12), 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Key, "{e}");
    assert_eq!(env.snapshot(), before);

    // Documents signed by a key that neither root names are refused.
    let stranger = ed_key(12);
    let bytes = fs::read(env.feed.join("registry.json")).unwrap();
    fs::write(
        env.feed.join("registry.json.sig"),
        sign_doc(&bytes, &[&stranger]),
    )
    .unwrap();
    let before = env.snapshot();
    let e = refresh(&env.feed, &new_key, 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Signature, "{e}");
    let e = current_generation(&env.feed).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Signature, "{e}");
    assert_eq!(env.snapshot(), before);

    // A version list signed by a stranger is refused too, with registry.json intact.
    let mut env = Env::new("rotate-stranger-list");
    rotate_index_key(&mut env, &new_key);
    let path = PackageName::parse("trout-json-extra").unwrap().index_path();
    let bytes = fs::read(env.feed.join(&path)).unwrap();
    fs::write(
        env.feed.join(format!("{path}.sig")),
        sign_doc(&bytes, &[&stranger]),
    )
    .unwrap();
    let before = env.snapshot();
    let e = refresh(&env.feed, &new_key, 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Signature, "{e}");
    assert_eq!(env.snapshot(), before);
    assert!(env.leftovers().is_empty(), "{:?}", env.leftovers());
}

#[test]
fn rotation_accepts_only_the_verified_predecessor() {
    let new_key = ed_key(11);

    // 1. A forged root 1 naming the documents' signer: root 2 is not its successor.
    let mut env = Env::new("forged-anchor");
    rotate_index_key(&mut env, &new_key);
    let forger = ed_key(13);
    let forged_keys = [ed_key(50), ed_key(51)];
    let mut forged = env.fixture.root.clone();
    forged.version = 1;
    forged.root_keys.keys = forged_keys.iter().map(ed_pub).collect();
    forged.index_keys.keys = vec![ed_pub(&forger)];
    let forged_bytes = forged.to_bytes();
    fs::write(env.feed.join("root/1.root.json"), &forged_bytes).unwrap();
    fs::write(
        env.feed.join("root/1.root.json.sig"),
        sign_doc(&forged_bytes, &[&forged_keys[0], &forged_keys[1]]),
    )
    .unwrap();
    for rel in [
        "registry.json".to_string(),
        PackageName::parse("trout-http").unwrap().index_path(),
        PackageName::parse("trout-json-extra").unwrap().index_path(),
    ] {
        let bytes = fs::read(env.feed.join(&rel)).unwrap();
        fs::write(
            env.feed.join(format!("{rel}.sig")),
            sign_doc(&bytes, &[&forger]),
        )
        .unwrap();
    }
    let before = env.snapshot();
    let e = refresh(&env.feed, &new_key, 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Signature, "{e}");
    assert_eq!(env.snapshot(), before);

    // 2. A "successor" root 2 that root 1's keys never signed.
    let mut env = Env::new("forged-successor");
    env.fixture
        .rotate_root(Some(vec![ed_key(60), ed_key(61)]), |r| {
            r.index_keys.keys = vec![ed_pub(&new_key)]
        });
    env.fixture.write_root(); // re-signed by the new root keys alone
    for rel in ["root/2.root.json", "root/2.root.json.sig"] {
        fs::write(env.feed.join(rel), &env.fixture.files[rel]).unwrap();
    }
    let before = env.snapshot();
    let e = refresh(&env.feed, &new_key, 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Signature, "{e}");
    assert_eq!(env.snapshot(), before);

    // 3. Documents signed by root 1's key when the chain ends at root 3: only the
    //    immediately previous root (2) may have signed them.
    let mut env = Env::new("two-back");
    rotate_index_key(&mut env, &ed_key(14));
    rotate_index_key(&mut env, &new_key);
    let before = env.snapshot();
    let e = refresh(&env.feed, &new_key, 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Signature, "{e}");
    assert_eq!(env.snapshot(), before);

    // 4. A document signed by the previous key cannot name the current root.
    let mut env = Env::new("old-key-names-new-root");
    rotate_index_key(&mut env, &new_key);
    let mut registry = env.registry();
    registry.root_version = 2;
    let bytes = registry.to_bytes();
    fs::write(env.feed.join("registry.json"), &bytes).unwrap();
    fs::write(
        env.feed.join("registry.json.sig"),
        sign_doc(&bytes, &[&index_key()]),
    )
    .unwrap();
    let before = env.snapshot();
    let e = refresh(&env.feed, &new_key, 1, now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Signature, "{e}");
    assert_eq!(env.snapshot(), before);
}

#[test]
fn rotation_resign_resumes_after_a_crash() {
    // A re-sign that crashed after one version list leaves lists under both keys and
    // registry.json under the old one; the next refresh completes it.
    let mut env = Env::new("rotate-resume");
    let new_key = ed_key(11);
    rotate_index_key(&mut env, &new_key);
    let mut http = env.index("trout-http");
    http.generation += 1;
    let path = PackageName::parse("trout-http").unwrap().index_path();
    let bytes = http.to_bytes();
    fs::write(env.feed.join(&path), &bytes).unwrap();
    fs::write(
        env.feed.join(format!("{path}.sig")),
        sign_doc(&bytes, &[&new_key]),
    )
    .unwrap();
    assert_eq!(current_generation(&env.feed).unwrap(), 1);
    // The operator's own crashed run made this state: its digest comes from the same
    // working copy, never from the feed host.
    let digest = feed_digest(&env.feed).unwrap();
    assert!(
        refresh_with_digest(&env.feed, &new_key, 1, Some(&digest), now())
            .unwrap()
            .written
    );
    assert_eq!(env.index("trout-http").generation, http.generation + 1);
    let mut client = env.client(now());
    client.release("trout-http", "0.3.0").unwrap();
    client.resolve("trout-json-extra").unwrap();
}

// ---------------------------------------------------------------------------
// Ruling AH: rotation re-signing is bound to an operator-supplied feed digest
// ---------------------------------------------------------------------------

/// Re-signs `rel` with `key` after `edit`ing its version list.
fn rewrite_list(
    env: &Env,
    name: &str,
    key: &ed25519_dalek::SigningKey,
    edit: impl FnOnce(&mut IndexDoc),
) {
    let path = PackageName::parse(name).unwrap().index_path();
    let mut idx = env.index(name);
    edit(&mut idx);
    let bytes = idx.to_bytes();
    fs::write(env.feed.join(&path), &bytes).unwrap();
    fs::write(
        env.feed.join(format!("{path}.sig")),
        sign_doc(&bytes, &[key]),
    )
    .unwrap();
}

#[test]
fn rotation_refuses_lists_added_with_the_old_key_after_the_digest() {
    let mut env = Env::new("rotate-squat");
    let digest = feed_digest(&env.feed).unwrap();
    let new_key = ed_key(11);
    rotate_index_key(&mut env, &new_key);
    // The leaked old key squats a name in the working copy before the refresh.
    let squat = IndexDoc {
        name: "trout-squat".into(),
        generation: 1,
        ..env.index("trout-json-extra")
    };
    let path = PackageName::parse("trout-squat").unwrap().index_path();
    let bytes = squat.to_bytes();
    fs::create_dir_all(env.feed.join(&path).parent().unwrap()).unwrap();
    fs::write(env.feed.join(&path), &bytes).unwrap();
    fs::write(
        env.feed.join(format!("{path}.sig")),
        sign_doc(&bytes, &[&index_key()]),
    )
    .unwrap();
    let before = env.snapshot();
    let e = refresh_with_digest(&env.feed, &new_key, 1, Some(&digest), now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Tampered, "{e}");
    assert_eq!(env.snapshot(), before);
    assert!(env.leftovers().is_empty(), "{:?}", env.leftovers());
}

#[test]
fn rotation_refuses_owners_rewritten_with_the_old_key() {
    let mut env = Env::new("rotate-owners");
    let digest = feed_digest(&env.feed).unwrap();
    let new_key = ed_key(11);
    rotate_index_key(&mut env, &new_key);
    rewrite_list(&env, "trout-http", &index_key(), |idx| {
        idx.owners[0].identity = workflow_identity("mallory/trout-http", "v*");
    });
    let before = env.snapshot();
    let e = refresh_with_digest(&env.feed, &new_key, 1, Some(&digest), now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Tampered, "{e}");
    assert_eq!(env.snapshot(), before);
}

#[test]
fn rotation_resigns_an_expired_old_key_list() {
    let mut env = Env::new("rotate-expired");
    env.fixture.write_index("trout-json-extra", now() - DAY);
    env.fixture.write_to(&env.feed).unwrap();
    let digest = feed_digest(&env.feed).unwrap();
    let new_key = ed_key(11);
    rotate_index_key(&mut env, &new_key);
    let old = env.index("trout-json-extra");
    assert!(old.expires < now());
    assert!(
        refresh_with_digest(&env.feed, &new_key, 1, Some(&digest), now())
            .unwrap()
            .written
    );
    let new = env.index("trout-json-extra");
    assert_eq!(new.generation, old.generation + 1);
    assert_eq!(new.expires, now() + 30 * DAY);
    env.client(now()).resolve("trout-json-extra").unwrap();
}

#[test]
fn rotation_needs_registry_to_name_the_previous_root_exactly() {
    // Root 2 keeps the index key, root 3 changes it; registry.json (old key) still names
    // root 1, not root 2, so it is not the predecessor's document.
    let mut env = Env::new("rotate-stale-root");
    env.fixture.rotate_root(None, |_| {});
    for rel in ["root/2.root.json", "root/2.root.json.sig"] {
        fs::write(env.feed.join(rel), &env.fixture.files[rel]).unwrap();
    }
    let new_key = ed_key(11);
    rotate_index_key(&mut env, &new_key);
    let digest = feed_digest(&env.feed).unwrap();
    let before = env.snapshot();
    let e = refresh_with_digest(&env.feed, &new_key, 1, Some(&digest), now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Signature, "{e}");
    assert!(e.message.contains("root version 2"), "{e}");
    assert_eq!(env.snapshot(), before);
}

#[test]
fn a_normal_refresh_checks_a_given_digest() {
    let env = Env::new("refresh-digest");
    // The fixture's registry.json expires on 2027-01-31: due from 2027-01-28.
    let later = now() + 38 * DAY;
    let before = env.snapshot();
    let wrong = format!("sha256:{}", "1".repeat(64));
    let e = refresh_with_digest(&env.feed, &index_key(), 1, Some(&wrong), later).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Tampered, "{e}");
    let e = refresh_with_digest(&env.feed, &index_key(), 1, Some("sha256:zz"), later).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Schema, "{e}");
    assert_eq!(env.snapshot(), before);
    let digest = feed_digest(&env.feed).unwrap();
    let report = refresh_with_digest(&env.feed, &index_key(), 1, Some(&digest), later).unwrap();
    assert!(report.written && report.rotation.is_none());
    assert_eq!(report.generation, 2);
    // Optional on a normal refresh.
    assert!(refresh(&env.feed, &index_key(), 2, later + 8 * DAY).unwrap());
}

#[test]
fn feed_digest_encoding_is_documented() {
    // sha256 over "<path>\n<hex sha256 of bytes>\n" per document, sorted by path.
    let env = Env::new("digest-encoding");
    let mut text = String::new();
    let mut paths = vec![
        "registry.json".to_string(),
        PackageName::parse("trout-http").unwrap().index_path(),
        PackageName::parse("trout-json-extra").unwrap().index_path(),
    ];
    paths.sort();
    for p in paths {
        let bytes = fs::read(env.feed.join(&p)).unwrap();
        text.push_str(&format!("{p}\n{}\n", trout_core::sha256_hex(&bytes)));
    }
    assert_eq!(
        feed_digest(&env.feed).unwrap(),
        format!("sha256:{}", trout_core::sha256_hex(text.as_bytes()))
    );
}

// ---------------------------------------------------------------------------
// init: the feed's first registry.json
// ---------------------------------------------------------------------------

/// A scratch feed holding only `fixture`'s root chain: no `registry.json`, no lists.
fn bare_feed(label: &str, fixture: Fixture) -> Env {
    let dir = scratch(label);
    let feed = dir.join("feed");
    for (path, bytes) in fixture.files.iter().filter(|(p, _)| p.starts_with("root/")) {
        let p = feed.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, bytes).unwrap();
    }
    Env { dir, feed, fixture }
}

#[test]
fn init_writes_generation_one_and_apply_continues() {
    let mut env = bare_feed("init", Fixture::new());
    assert!(!env.feed.join("registry.json").exists());
    // Nothing reads a feed without registry.json.
    let e = current_generation(&env.feed).unwrap_err();
    assert_eq!(e.kind, ErrorKind::NotFound, "{e}");

    assert_eq!(init(&env.feed, &index_key(), now()).unwrap(), 1);
    assert_eq!(current_generation(&env.feed).unwrap(), 1);
    let registry = env.registry();
    assert_eq!(
        registry,
        RegistryDoc {
            registry_id: REGISTRY_ID.into(),
            generation: 1,
            expires: now() + 7 * DAY,
            protocol: 1,
            root_version: 1,
            blob_routes: BTreeMap::new(),
        }
    );
    // The signature file is the one apply writes: one index-key signature.
    let bytes = fs::read(env.feed.join("registry.json")).unwrap();
    assert_eq!(bytes, registry.to_bytes());
    assert_eq!(
        fs::read(env.feed.join("registry.json.sig")).unwrap(),
        sign_doc(&bytes, &[&index_key()])
    );
    assert!(env.leftovers().is_empty(), "{:?}", env.leftovers());

    // A client reading the feed over the directory transport accepts it.
    let mut client = env.client(now());
    let doc = client.refresh_registry().unwrap();
    assert_eq!((doc.generation, doc.root_version), (1, 1));
    assert_eq!(
        client.resolve("trout-new").unwrap_err().kind,
        ErrorKind::NotFound
    );

    // A real change applies from generation 1.
    let changes = vec![first_release(&mut env, "trout-new", "0.1.0")];
    let report = apply(&env.feed, &changes, &index_key(), 1, now()).unwrap();
    assert_eq!(report.generation, 2);
    assert_eq!(report.listed, vec![pair("trout-new", "0.1.0")]);
    assert_eq!(current_generation(&env.feed).unwrap(), 2);
    let mut client = env.client(now());
    let rel = client.release("trout-new", "0.1.0").unwrap();
    assert_eq!(
        client.fetch_blob(&rel.record.archive).unwrap(),
        b"trout-new-0.1.0 archive"
    );
    assert!(env.leftovers().is_empty(), "{:?}", env.leftovers());
}

#[test]
fn init_names_the_current_root() {
    let mut fixture = Fixture::new();
    fixture.rotate_root(None, |_| {});
    let env = bare_feed("init-root-2", fixture);
    assert_eq!(init(&env.feed, &index_key(), now()).unwrap(), 1);
    assert_eq!(env.registry().root_version, 2);
    let mut client = env.client(now());
    client.refresh_registry().unwrap();
    assert_eq!(client.root().version, 2);
}

#[test]
fn init_refuses_a_feed_that_has_a_registry() {
    // registry.json (and its .sig) already there.
    let env = Env::new("init-exists");
    let before = env.snapshot();
    let e = init(&env.feed, &index_key(), now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Publish, "{e}");
    assert!(e.to_string().contains("apply"), "{e}");
    assert_eq!(env.snapshot(), before);

    // Either file alone is refused (a lone .sig as an interrupted init).
    for (label, present) in [
        ("init-only-doc", "registry.json"),
        ("init-only-sig", "registry.json.sig"),
    ] {
        let env = bare_feed(label, Fixture::new());
        fs::write(env.feed.join(present), &env.fixture.files[present]).unwrap();
        let before = env.snapshot();
        let e = init(&env.feed, &index_key(), now()).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Publish, "{label}: {e}");
        assert_eq!(env.snapshot(), before);
    }

    // Version lists without registry.json: the feed was written before.
    let env = Env::new("init-lists");
    fs::remove_file(env.feed.join("registry.json")).unwrap();
    fs::remove_file(env.feed.join("registry.json.sig")).unwrap();
    let before = env.snapshot();
    let e = init(&env.feed, &index_key(), now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Publish, "{e}");
    assert!(e.to_string().contains("refresh"), "{e}");
    assert_eq!(env.snapshot(), before);
    assert!(env.leftovers().is_empty(), "{:?}", env.leftovers());
}

#[test]
fn init_refuses_a_key_the_root_does_not_name() {
    let env = bare_feed("init-wrong-key", Fixture::new());
    let before = env.snapshot();
    let e = init(&env.feed, &ed_key(99), now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Key, "{e}");
    // A root key is not an index key either.
    let e = init(&env.feed, &ed_key(1), now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Key, "{e}");
    assert_eq!(env.snapshot(), before);
    assert!(env.leftovers().is_empty(), "{:?}", env.leftovers());
}

#[test]
fn init_refuses_an_expired_root() {
    let env = bare_feed("init-expired", Fixture::new());
    let before = env.snapshot();
    let e = init(&env.feed, &index_key(), t("2028-01-01T00:00:00Z")).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Expired, "{e}");
    assert_eq!(env.snapshot(), before);
}

#[test]
fn init_refuses_a_feed_without_a_verified_root() {
    let env = bare_feed("init-no-root", Fixture::new());
    fs::remove_file(env.feed.join("root/1.root.json.sig")).unwrap();
    assert!(init(&env.feed, &index_key(), now()).is_err());
    assert!(!env.feed.join("registry.json").exists());
    assert!(!env.feed.join("registry.json.sig").exists());
}

#[test]
fn init_takes_the_feed_lock() {
    let env = bare_feed("init-lock", Fixture::new());
    fs::write(env.dir.join(".feed-lock"), "1\n").unwrap();
    let e = init(&env.feed, &index_key(), now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Transport, "{e}");
    assert!(!env.feed.join("registry.json").exists());
    assert!(env.dir.join(".feed-lock").exists(), "never taken over");
}

#[cfg(unix)]
#[test]
fn init_key_file_must_be_private() {
    use std::os::unix::fs::PermissionsExt as _;
    use trout_registry::admin;
    let env = bare_feed("init-key-mode", Fixture::new());
    let path = env.dir.join("index.key");
    admin::generate_key_file(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let e = admin::load_signing_key(&path).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Key, "{e}");
    assert!(e.to_string().contains("chmod 600"), "{e}");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let key = admin::load_signing_key(&path).unwrap();
    // A freshly generated key is not the root's index key.
    assert_eq!(
        init(&env.feed, &key, now()).unwrap_err().kind,
        ErrorKind::Key
    );
    assert!(!env.feed.join("registry.json").exists());
}

#[test]
fn an_interrupted_init_is_explained_and_recoverable() {
    let env = bare_feed("init-interrupted", Fixture::new());
    let e = init_with_fault(
        &env.feed,
        &index_key(),
        now(),
        ApplyFault::AfterNewSig("registry.json".into()),
    )
    .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Transport, "{e}");
    assert!(env.feed.join("registry.json.sig").exists());
    assert!(!env.feed.join("registry.json").exists());
    assert!(env.leftovers().is_empty(), "{:?}", env.leftovers());
    // Nothing reads the half-written feed.
    assert!(current_generation(&env.feed).is_err());

    let before = env.snapshot();
    let e = init(&env.feed, &index_key(), now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Publish, "{e}");
    assert!(
        e.to_string().contains(
            "`registry.json.sig` is left over from an interrupted `trout registry init`; \
             remove it and run init again"
        ),
        "{e}"
    );
    assert!(!e.to_string().contains("apply"), "{e}");
    assert_eq!(env.snapshot(), before);

    fs::remove_file(env.feed.join("registry.json.sig")).unwrap();
    assert_eq!(init(&env.feed, &index_key(), now()).unwrap(), 1);
    assert_eq!(current_generation(&env.feed).unwrap(), 1);
    env.client(now()).refresh_registry().unwrap();
}

#[test]
fn init_refuses_an_index_threshold_above_one() {
    let mut fixture = Fixture::new();
    fixture.root.index_keys.threshold = 2;
    fixture.root.index_keys.keys.push(ed_pub(&ed_key(11)));
    fixture.write_root();
    let env = bare_feed("init-threshold", fixture);
    let before = env.snapshot();
    let e = init(&env.feed, &index_key(), now()).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Key, "{e}");
    assert!(e.to_string().contains("requires 2 index signatures"), "{e}");
    assert_eq!(env.snapshot(), before);
}
