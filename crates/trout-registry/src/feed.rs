//! Feed writing for `trout-index`: [`init`] writes a new feed's first `registry.json`,
//! [`apply`] lists admitted releases and yank changes, [`refresh`] re-signs documents
//! before they expire (`trout registry init | apply | refresh`).
//!
//! Every write is exclusive, conditional and all-or-nothing:
//!
//! - It holds `<feed>/../.feed-lock` (created with `create_new`, never taken over) from
//!   reading the feed until the last move.
//! - The caller names the `registry.json` generation it read; a feed at any other
//!   generation, or one whose `registry.json` names a root newer than the feed's root
//!   chain, is refused (`Rollback`) and left untouched.
//! - All changes are validated before anything is written. The new tree is built in
//!   `<feed>/../.feed-staging-<pid>` and verified with [`RegistryClient`] over
//!   [`DirTransport`] exactly as a client would read it.
//! - Write-once files (`blobs/`, `releases/`) are linked in first. Just before any signed
//!   document is replaced, the live `registry.json` and its `.sig` must still be the
//!   bytes that were verified (`Rollback` otherwise). Each existing signed document is
//!   then replaced in three renames: a transition `.sig` holding the old and the new
//!   signatures, the document, the final `.sig`. Version lists go first, `registry.json`
//!   last; every write re-signs `registry.json` with the next generation and the current
//!   root version.
//!
//! The feed verifies after every single file operation, so a crash at any point leaves a
//! valid feed. A crash can leave new version lists under the old `registry.json`
//! generation, or a transition `.sig`; both verify, and the next write (which reads the
//! generation again) completes or supersedes them. New blobs and release files are not
//! selectable until a version list names them, and the next run reuses them when their
//! bytes are identical.
//!
//! After a root that changes the index keys, the feed's documents verify only under the
//! previous root's keys. [`refresh`] accepts them from that root alone (the one the current
//! root directly succeeds in the verified chain) and re-signs every document with the new
//! key in one write, but only when the operator supplies the [`feed_digest`] of a trusted
//! copy and the documents hash to it ([`refresh_with_digest`]); [`apply`] refuses until
//! then.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};

use ed25519_dalek::{Signer as _, SigningKey};

use crate::client::{BlobLocation, REGISTRY_PATH, RegistryClient, blob_rel_path};
use crate::encoding::{FixedClock, UnixTime, format_time};
use crate::error::{ErrorKind, RegistryError, Result, err};
use crate::intake::{
    AdmitOutcome, Candidate, Registration, admit_signed, listed_names, load_feed_roots, load_index,
    load_registration, read_feed_file, require_feed_file, validate_reason, verify_index,
};
use crate::json::{Value, parse_document};
use crate::model::{
    Authorization, Blob, IndexDoc, PROTOCOL_V1, RegistryDoc, ReleaseRecord, RootDoc,
};
use crate::name::{PackageName, validate_version};
use crate::root::{check_fresh, root_path};
use crate::sig::{SigEntry, SigFile, key_id, verify_threshold};
use crate::state::StateDir;
use crate::transport::{DEFAULT_MAX_BYTES, DirTransport, validate_path};

/// `registry.json` is signed to expire this many seconds after it is written (7 days).
pub const REGISTRY_LIFETIME: UnixTime = 7 * 86_400;

/// Version lists are signed to expire this many seconds after they are written (30 days).
pub const INDEX_LIFETIME: UnixTime = 30 * 86_400;

/// The staging directory is `<feed>/../.feed-staging-<pid>`.
pub const STAGING_PREFIX: &str = ".feed-staging-";

/// One change to the feed.
///
/// Releases are re-admitted here with [`admit_signed`]: nothing an earlier job decided is
/// trusted. Yanks and unyanks are applied as given: deciding that a yank request comes
/// from the package's owner is intake's job (it reads `.trout/yanks.toml` from the
/// registered repository), so `apply` trusts its change list for yanks only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// List a release. `registration` is the pending claim, needed for a first release.
    Release {
        candidate: Candidate,
        registration: Option<Registration>,
    },
    /// Mark a listed version yanked with `reason` (or replace the reason).
    Yank {
        name: String,
        version: String,
        reason: String,
    },
    /// Clear the yank of a yanked version.
    Unyank { name: String, version: String },
}

/// What an [`apply`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyReport {
    /// The `registry.json` generation after the apply (unchanged if nothing changed).
    pub generation: u64,
    /// Releases listed by this apply, as `(name, version)`, in change order.
    pub listed: Vec<(String, String)>,
    /// Changes that were already in effect: releases listed with identical record bytes,
    /// and yanks with the same reason.
    pub noops: Vec<(String, String)>,
    /// Versions whose yank state or reason this apply changed.
    pub yanks: Vec<(String, String)>,
}

/// A failure injected into [`apply_with_fault`] to test crash safety.
#[cfg(feature = "testkit")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyFault {
    /// Fail after the write-once files are in place, before any signed document moves.
    AfterBlobs,
    /// Rewrite the live `registry.json.sig` (still valid, other bytes) just before the
    /// replace phase, as a writer that bypassed the lock would.
    RegistryChangedBeforeReplace,
    /// Fail after the transition `.sig` of the named document is installed.
    AfterTransitionSig(String),
    /// Fail after the `.sig` of the named new document is installed, before the document.
    AfterNewSig(String),
    /// Fail after the named document is renamed into place.
    AfterDoc(String),
    /// Fail after the final `.sig` of the named document is renamed into place.
    AfterFinalSig(String),
}

/// The steps of replacing one signed document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    TransitionSig,
    NewSig,
    Doc,
    FinalSig,
}

/// Test hooks; empty unless the `testkit` feature is enabled.
#[derive(Debug, Clone, Default)]
struct Hooks {
    #[cfg(feature = "testkit")]
    fault: Option<ApplyFault>,
}

impl Hooks {
    #[cfg(feature = "testkit")]
    fn hit(&self, at: ApplyFault) -> Result<()> {
        if self.fault.as_ref() == Some(&at) {
            return err(ErrorKind::Transport, format!("injected fault {at:?}"));
        }
        Ok(())
    }

    fn after_blobs(&self) -> Result<()> {
        #[cfg(feature = "testkit")]
        self.hit(ApplyFault::AfterBlobs)?;
        Ok(())
    }

    #[cfg_attr(not(feature = "testkit"), allow(unused_variables))]
    fn after_step(&self, step: Step, rel: &str) -> Result<()> {
        #[cfg(feature = "testkit")]
        self.hit(match step {
            Step::TransitionSig => ApplyFault::AfterTransitionSig(rel.into()),
            Step::NewSig => ApplyFault::AfterNewSig(rel.into()),
            Step::Doc => ApplyFault::AfterDoc(rel.into()),
            Step::FinalSig => ApplyFault::AfterFinalSig(rel.into()),
        })?;
        Ok(())
    }

    #[cfg_attr(not(feature = "testkit"), allow(unused_variables))]
    fn before_replace(&self, feed: &Path) -> Result<()> {
        #[cfg(feature = "testkit")]
        if self.fault == Some(ApplyFault::RegistryChangedBeforeReplace) {
            let path = feed.join(format!("{REGISTRY_PATH}.sig"));
            let mut sigs = SigFile::parse(&fs::read(&path).map_err(|e| io_err("read", &path, e))?)?;
            let first = sigs.signatures[0].clone();
            sigs.signatures.push(first);
            fs::write(&path, sigs.to_bytes()).map_err(|e| io_err("write", &path, e))?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The current feed
// ---------------------------------------------------------------------------

/// The lock file beside the feed: `<feed>/../.feed-lock`.
pub const LOCK_NAME: &str = ".feed-lock";

/// An exclusive lock on the feed, held from reading the base until the last move and
/// released on drop. It is created with `create_new` and never taken over: a lock left by
/// a crashed run must be removed by hand.
struct FeedLock {
    path: PathBuf,
}

impl FeedLock {
    fn take(parent: &Path) -> Result<Self> {
        let path = parent.join(LOCK_NAME);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                let _ = writeln!(file, "{}", std::process::id());
                Ok(Self { path })
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => err(
                ErrorKind::Transport,
                format!(
                    "`{}` exists: another init, apply or refresh holds the feed lock; if no \
                     run is active, a crashed run left it and it must be removed by hand",
                    path.display()
                ),
            ),
            Err(e) => Err(io_err("create the feed lock", &path, e)),
        }
    }
}

impl Drop for FeedLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Which root's index keys the feed's `registry.json` verifies under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signer {
    /// The current root's: the normal state.
    Current,
    /// Only the previous root's: the current root changed the index keys and the feed has
    /// not been re-signed since. [`refresh`] re-signs everything; [`apply`] refuses.
    Previous,
}

/// The feed's verified `registry.json` with its exact bytes and `.sig`, and which root's
/// index keys signed it. The signature must verify under `root`'s index keys or, failing
/// that, under the index keys of `previous`, the root that `root` directly succeeds in the
/// verified chain; any other signer is refused (`Signature`). A document only the
/// previous keys signed must name exactly the previous root's version: that root's index
/// key wrote it while that root was current. Expiry is not checked, so an expired feed
/// can still be refreshed.
fn load_registry(
    feed: &Path,
    root: &RootDoc,
    previous: Option<&RootDoc>,
) -> Result<(RegistryDoc, Vec<u8>, Vec<u8>, Signer)> {
    let bytes = require_feed_file(feed, REGISTRY_PATH)?;
    let sig = require_feed_file(feed, &format!("{REGISTRY_PATH}.sig"))?;
    let sigs = SigFile::parse(&sig)?;
    let signer = match verify_threshold(REGISTRY_PATH, &bytes, &sigs, &root.index_keys) {
        Ok(()) => Signer::Current,
        Err(e) => match previous {
            Some(prev)
                if verify_threshold(REGISTRY_PATH, &bytes, &sigs, &prev.index_keys).is_ok() =>
            {
                Signer::Previous
            }
            _ => return Err(e),
        },
    };
    let doc = RegistryDoc::parse(&bytes)?;
    if doc.registry_id != root.registry_id {
        return err(
            ErrorKind::Substitution,
            format!(
                "registry.json is for `{}`, the feed's root is for `{}`",
                doc.registry_id, root.registry_id
            ),
        );
    }
    if let (Signer::Previous, Some(prev)) = (signer, previous)
        && doc.root_version != prev.version
    {
        return err(
            ErrorKind::Signature,
            format!(
                "registry.json is signed only by the index keys of root version {0}, so it \
                 must name root version {0}; it names {1}",
                prev.version, doc.root_version
            ),
        );
    }
    Ok((doc, bytes, sig, signer))
}

/// The generation of the feed's `registry.json`, after verifying the root chain and the
/// document's index signature (not its expiry). Right after an index key rotation the
/// signature may be the previous root's (see [`refresh`]).
pub fn current_generation(feed: &Path) -> Result<u64> {
    let (previous, root) = load_feed_roots(feed)?;
    Ok(load_registry(feed, &root, previous.as_ref())?.0.generation)
}

/// The key must be one of the current root's index keys, and one key must be enough.
fn check_key(root: &RootDoc, key: &SigningKey) -> Result<()> {
    let public = key.verifying_key().to_bytes();
    if !root.index_keys.keys.contains(&public) {
        return err(
            ErrorKind::Key,
            format!(
                "the signing key (key id {}) is not an index key of root version {}",
                key_id(&public),
                root.version
            ),
        );
    }
    if root.index_keys.threshold != 1 {
        return err(
            ErrorKind::Key,
            format!(
                "root version {} requires {} index signatures; feed writing signs with one key",
                root.version, root.index_keys.threshold
            ),
        );
    }
    Ok(())
}

/// The locked, verified state a write starts from.
struct Base {
    /// The canonical feed directory.
    feed: PathBuf,
    root: RootDoc,
    /// The root `root` directly succeeds, if any.
    previous: Option<RootDoc>,
    /// Whose index keys signed `registry`.
    signer: Signer,
    registry: RegistryDoc,
    registry_bytes: Vec<u8>,
    registry_sig: Vec<u8>,
    _lock: FeedLock,
}

/// Takes the feed lock, then loads the verified root chain and `registry.json`, and
/// refuses unless the feed is at `expected_generation` and names no root newer than its
/// own, the root is fresh at `now`, and `key` is its index key. `registry.json` may be
/// signed by the previous root's index keys (see [`load_registry`]).
fn open(feed: &Path, key: &SigningKey, expected_generation: u64, now: UnixTime) -> Result<Base> {
    let feed = fs::canonicalize(feed).map_err(|e| io_err("resolve", feed, e))?;
    let Some(parent) = feed.parent() else {
        return err(
            ErrorKind::Transport,
            format!("the feed `{}` has no parent directory", feed.display()),
        );
    };
    let lock = FeedLock::take(parent)?;
    let (previous, root) = load_feed_roots(&feed)?;
    let (registry, registry_bytes, registry_sig, signer) =
        load_registry(&feed, &root, previous.as_ref())?;
    if registry.generation != expected_generation {
        return err(
            ErrorKind::Rollback,
            format!(
                "registry.json is at generation {}, expected {expected_generation}; another \
                 apply or refresh ran since it was read",
                registry.generation
            ),
        );
    }
    if registry.root_version > root.version {
        return err(
            ErrorKind::Rollback,
            format!(
                "registry.json names root version {}, but the feed's root chain ends at {}",
                registry.root_version, root.version
            ),
        );
    }
    check_fresh(&root, now)?;
    check_key(&root, key)?;
    Ok(Base {
        feed,
        root,
        previous,
        signer,
        registry,
        registry_bytes,
        registry_sig,
        _lock: lock,
    })
}

impl Base {
    /// What [`commit`] needs: the feed, the current root, and the live `registry.json`
    /// bytes and `.sig` that were verified.
    fn target(&self) -> Target<'_> {
        Target {
            feed: &self.feed,
            root: &self.root,
            live: Some((&self.registry_bytes, &self.registry_sig)),
        }
    }
}

/// The feed a [`commit`] writes to.
struct Target<'a> {
    /// The canonical feed directory; the caller holds its lock.
    feed: &'a Path,
    root: &'a RootDoc,
    /// The verified `registry.json` bytes and `.sig` that must still be live just before
    /// the first signed document is replaced; `None` when both must still be absent
    /// ([`init`]).
    live: Option<(&'a [u8], &'a [u8])>,
}

/// A version list's bytes read from `path`, verified against the current root's index
/// keys or, while `registry.json` is still signed by the previous root's keys, against
/// either: a re-sign that crashed part-way leaves some lists under each.
fn verify_list(base: &Base, name: &str, path: &str, bytes: &[u8], sig: &[u8]) -> Result<IndexDoc> {
    match (
        verify_index(&base.root, name, path, bytes, sig),
        &base.previous,
    ) {
        (Err(e), Some(prev))
            if e.kind == ErrorKind::Signature && base.signer == Signer::Previous =>
        {
            verify_index(prev, name, path, bytes, sig)
        }
        (result, _) => result,
    }
}

// ---------------------------------------------------------------------------
// Feed digest
// ---------------------------------------------------------------------------

/// The digest of a set of signed documents keyed by relative path: SHA-256 over, for each
/// document in byte order of its path, `<path>\n<lowercase hex SHA-256 of its bytes>\n`,
/// written `sha256:<lowercase hex>`.
fn digest_of(docs: &BTreeMap<String, Vec<u8>>) -> String {
    let mut text = Vec::new();
    for (path, bytes) in docs {
        text.extend_from_slice(path.as_bytes());
        text.push(b'\n');
        text.extend_from_slice(trout_kernel::sha256_hex(bytes).as_bytes());
        text.push(b'\n');
    }
    format!("sha256:{}", trout_kernel::sha256_hex(&text))
}

/// The feed digest: [`digest_of`] over `registry.json` and every version list under
/// `index/` (signatures and roots are not included). It names exactly the content a
/// refresh re-signs, so an operator who takes it from a trusted working copy can bind a
/// rotation re-sign to that content (see [`refresh_with_digest`]). Read-only and unlocked:
/// [`refresh_with_digest`] recomputes it under the feed lock.
pub fn feed_digest(feed: &Path) -> Result<String> {
    let mut docs = BTreeMap::new();
    docs.insert(
        REGISTRY_PATH.to_string(),
        require_feed_file(feed, REGISTRY_PATH)?,
    );
    for name in listed_names(feed)? {
        let path = PackageName::parse(&name)?.index_path();
        let bytes = require_feed_file(feed, &path)?;
        docs.insert(path, bytes);
    }
    Ok(digest_of(&docs))
}

/// Checks the form `sha256:<64 lowercase hex>`.
fn check_digest_form(digest: &str) -> Result<()> {
    let ok = digest.strip_prefix("sha256:").is_some_and(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    if ok {
        Ok(())
    } else {
        err(
            ErrorKind::Schema,
            format!("the expected feed digest `{digest}` is not `sha256:<64 lowercase hex>`"),
        )
    }
}

fn sign(key: &SigningKey, bytes: &[u8]) -> Vec<u8> {
    SigFile {
        signatures: vec![SigEntry {
            keyid: key_id(&key.verifying_key().to_bytes()),
            sig: key.sign(bytes).to_bytes(),
        }],
    }
    .to_bytes()
}

/// Whether a document expiring at `expires` is within half of `lifetime` of expiry at
/// `now` (or already expired).
fn due(expires: UnixTime, now: UnixTime, lifetime: UnixTime) -> bool {
    expires.saturating_sub(now) <= lifetime / 2
}

fn next_generation(what: &str, generation: u64) -> Result<u64> {
    match generation.checked_add(1) {
        Some(g) => Ok(g),
        None => err(
            ErrorKind::Schema,
            format!("{what}: the generation cannot go past {generation}"),
        ),
    }
}

fn expiry(now: UnixTime, lifetime: UnixTime) -> Result<UnixTime> {
    match now.checked_add(lifetime) {
        Some(t) => Ok(t),
        None => err(ErrorKind::Schema, "the expiry time is out of range"),
    }
}

/// `registry.json` re-signed for this write: next generation, fresh expiry, and the
/// current root version. Nothing else changes.
fn next_registry(base: &Base, now: UnixTime) -> Result<RegistryDoc> {
    Ok(RegistryDoc {
        generation: next_generation(REGISTRY_PATH, base.registry.generation)?,
        expires: expiry(now, REGISTRY_LIFETIME)?,
        root_version: base.root.version,
        ..base.registry.clone()
    })
}

// ---------------------------------------------------------------------------
// Plans
// ---------------------------------------------------------------------------

/// The files to write and what the client must see afterwards.
struct Plan {
    /// New files under `blobs/` and `releases/`.
    write_once: Vec<(String, Vec<u8>)>,
    /// Signed documents `(path, .sig bytes, bytes)`; `registry.json` comes last.
    docs: Vec<(String, Vec<u8>, Vec<u8>)>,
    registry_generation: u64,
    lists: Vec<IndexDoc>,
    releases: Vec<(String, String, Blob)>,
}

impl Plan {
    fn new(registry_generation: u64) -> Self {
        Self {
            write_once: Vec::new(),
            docs: Vec::new(),
            registry_generation,
            lists: Vec::new(),
            releases: Vec::new(),
        }
    }

    fn list(&mut self, idx: IndexDoc, key: &SigningKey) -> Result<()> {
        let path = PackageName::parse(&idx.name)?.index_path();
        let bytes = idx.to_bytes();
        self.docs.push((path, sign(key, &bytes), bytes));
        self.lists.push(idx);
        Ok(())
    }

    fn registry(&mut self, doc: &RegistryDoc, key: &SigningKey) {
        let bytes = doc.to_bytes();
        self.docs
            .push((REGISTRY_PATH.to_string(), sign(key, &bytes), bytes));
    }
}

/// Reads a feed file without following a symlink at its final component.
fn existing(feed: &Path, rel: &str) -> Result<Option<Vec<u8>>> {
    let path = feed.join(rel);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => read_feed_file(feed, rel),
        Ok(_) => err(
            ErrorKind::Tampered,
            format!("`{}` is not a regular file", path.display()),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => err(
            ErrorKind::Transport,
            format!("cannot inspect `{}`: {e}", path.display()),
        ),
    }
}

/// Queues a write-once file unless the feed already holds exactly these bytes.
fn write_once(
    feed: &Path,
    rel: String,
    bytes: &[u8],
    staged: &mut BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    let tampered = |rel: &str| {
        err(
            ErrorKind::Tampered,
            format!(
                "`{rel}` already exists with other bytes; files under blobs/ and releases/ \
                 are write-once"
            ),
        )
    };
    if let Some(prev) = staged.get(&rel) {
        return if prev == bytes {
            Ok(())
        } else {
            tampered(&rel)
        };
    }
    match existing(feed, &rel)? {
        Some(have) if have == bytes => Ok(()),
        Some(_) => tampered(&rel),
        None => {
            staged.insert(rel, bytes.to_vec());
            Ok(())
        }
    }
}

/// The working copy of a package's version list, loaded (and verified) on first use.
fn slot<'a>(
    lists: &'a mut BTreeMap<String, Option<IndexDoc>>,
    feed: &Path,
    root: &RootDoc,
    name: &str,
) -> Result<&'a mut Option<IndexDoc>> {
    PackageName::parse(name)?;
    if !lists.contains_key(name) {
        let idx = load_index(feed, root, name)?;
        lists.insert(name.to_string(), idx);
    }
    Ok(lists.get_mut(name).expect("inserted above"))
}

/// The version list entry for a yank or unyank change.
fn listed_entry<'a>(
    idx: &'a mut Option<IndexDoc>,
    name: &str,
    version: &str,
) -> Result<&'a mut crate::model::VersionEntry> {
    let found = idx
        .as_mut()
        .and_then(|i| i.versions.iter_mut().find(|e| e.version == version));
    match found {
        Some(e) => Ok(e),
        None => err(
            ErrorKind::NotFound,
            format!("`{name}` has no listed version {version}"),
        ),
    }
}

/// An owner window written to the feed must still be open at `now`.
fn check_window(name: &str, owner: &Authorization, now: UnixTime) -> Result<()> {
    match owner.not_after {
        Some(end) if end < now => err(
            ErrorKind::Unauthorized,
            format!(
                "the owner window for `{name}` closed at {}; apply writes only open windows",
                format_time(end)
            ),
        ),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// apply
// ---------------------------------------------------------------------------

/// Applies `changes` to the feed at `feed`, signing with the index `key`, if and only if
/// the feed's `registry.json` is at `expected_generation`.
///
/// Every release is re-admitted with [`admit_signed`] at `now`. A version already listed
/// with identical record bytes is a no-op; with other bytes the whole apply fails
/// (`Tampered`). A first release needs a pending, unexpired registration and gets
/// `owners = [registration.owner()]`; an existing package's owners are kept exactly, in
/// order. Yanks are trusted as given (see [`Change`]): yanking an unlisted version,
/// or unyanking one that is not yanked, is `NotFound`; yanking an already-yanked
/// version with the same reason is a no-op, with another reason it replaces the reason.
///
/// If anything changed, changed version lists get generation + 1 and expire at
/// `now` + 30 days, and `registry.json` gets `expected_generation + 1`, expires at
/// `now` + 7 days and names the current root version. If any change fails, nothing is
/// written; if nothing changed, nothing is written and the generation stays.
///
/// After an index key rotation, while the feed is still signed by the previous root's
/// index key, `apply` refuses (`Signature`) and changes nothing: run [`refresh`] with the
/// new key first, which re-signs every document, then apply from the generation it wrote.
pub fn apply(
    feed: &Path,
    changes: &[Change],
    key: &SigningKey,
    expected_generation: u64,
    now: UnixTime,
) -> Result<ApplyReport> {
    apply_hooked(
        feed,
        changes,
        key,
        expected_generation,
        now,
        Hooks::default(),
    )
}

/// [`apply`] with an injected failure, for crash-safety tests.
#[cfg(feature = "testkit")]
pub fn apply_with_fault(
    feed: &Path,
    changes: &[Change],
    key: &SigningKey,
    expected_generation: u64,
    now: UnixTime,
    fault: ApplyFault,
) -> Result<ApplyReport> {
    apply_hooked(
        feed,
        changes,
        key,
        expected_generation,
        now,
        Hooks { fault: Some(fault) },
    )
}

fn apply_hooked(
    feed: &Path,
    changes: &[Change],
    key: &SigningKey,
    expected_generation: u64,
    now: UnixTime,
    hooks: Hooks,
) -> Result<ApplyReport> {
    let base = open(feed, key, expected_generation, now)?;
    if base.signer == Signer::Previous {
        return err(
            ErrorKind::Signature,
            format!(
                "the feed is still signed by the index key of root version {}, which root \
                 version {} replaced; run `trout registry refresh` with the new index key \
                 first, then apply from the generation it writes",
                base.root.version - 1,
                base.root.version
            ),
        );
    }
    let (feed, root) = (base.feed.as_path(), &base.root);
    let mut report = ApplyReport {
        generation: expected_generation,
        ..ApplyReport::default()
    };
    let mut lists: BTreeMap<String, Option<IndexDoc>> = BTreeMap::new();
    let mut changed: BTreeSet<String> = BTreeSet::new();
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut releases: Vec<(String, String, Blob)> = Vec::new();

    for change in changes {
        match change {
            Change::Release {
                candidate,
                registration,
            } => {
                let name = ReleaseRecord::parse(&candidate.record)?.name;
                let idx = slot(&mut lists, feed, root, &name)?;
                let claim = registration.as_ref().filter(|r| !r.is_expired(now));
                if idx.is_none() && claim.is_none() {
                    return err(
                        ErrorKind::Unauthorized,
                        format!(
                            "`{name}` has no version list; its first release needs a pending, \
                             unexpired registration"
                        ),
                    );
                }
                let record = match admit_signed(root, idx.as_ref(), claim, candidate, now)? {
                    AdmitOutcome::AlreadyListed { record } => {
                        report.noops.push((record.name, record.version));
                        continue;
                    }
                    AdmitOutcome::New { record, .. } => record,
                };
                let version = record.version.clone();
                if let Some(pm) = &record.proof_manifest {
                    let rel = format!("blobs/{}", blob_rel_path(&pm.sha256));
                    if existing(feed, &rel)?.is_none() && !files.contains_key(&rel) {
                        return err(
                            ErrorKind::Publish,
                            format!(
                                "`{name}` {version} names a proof manifest blob {} that the feed \
                                 does not hold and the change does not supply",
                                pm.sha256
                            ),
                        );
                    }
                }
                let pname = PackageName::parse(&name)?;
                write_once(
                    feed,
                    format!("blobs/{}", blob_rel_path(&record.archive.sha256)),
                    &candidate.archive,
                    &mut files,
                )?;
                write_once(
                    feed,
                    pname.release_path(&version),
                    &candidate.record,
                    &mut files,
                )?;
                write_once(
                    feed,
                    pname.bundle_path(&version),
                    &candidate.bundle,
                    &mut files,
                )?;
                if idx.is_none() {
                    // A first release: the owner is the pending claim's.
                    let owner = claim.expect("checked above").owner();
                    check_window(&name, &owner, now)?;
                    *idx = Some(IndexDoc {
                        registry_id: root.registry_id.clone(),
                        name: name.clone(),
                        generation: 0,
                        expires: now,
                        owners: vec![owner],
                        versions: Vec::new(),
                    });
                }
                let idx = idx.as_mut().expect("set above");
                idx.versions.push(crate::model::VersionEntry {
                    version: version.clone(),
                    record_sha256: trout_kernel::sha256_hex(&candidate.record),
                    yanked: false,
                    yank_reason: None,
                });
                changed.insert(name.clone());
                releases.push((name.clone(), version.clone(), record.archive.clone()));
                report.listed.push((name, version));
            }
            Change::Yank {
                name,
                version,
                reason,
            } => {
                validate_version(version)?;
                validate_reason(reason)?;
                let entry = listed_entry(slot(&mut lists, feed, root, name)?, name, version)?;
                if entry.yanked && entry.yank_reason.as_deref() == Some(reason.as_str()) {
                    report.noops.push((name.clone(), version.clone()));
                    continue;
                }
                entry.yanked = true;
                entry.yank_reason = Some(reason.clone());
                changed.insert(name.clone());
                report.yanks.push((name.clone(), version.clone()));
            }
            Change::Unyank { name, version } => {
                validate_version(version)?;
                let entry = listed_entry(slot(&mut lists, feed, root, name)?, name, version)?;
                if !entry.yanked {
                    return err(
                        ErrorKind::NotFound,
                        format!("`{name}` {version} is not yanked"),
                    );
                }
                entry.yanked = false;
                entry.yank_reason = None;
                changed.insert(name.clone());
                report.yanks.push((name.clone(), version.clone()));
            }
        }
    }
    if changed.is_empty() {
        return Ok(report);
    }

    let doc = next_registry(&base, now)?;
    let mut plan = Plan::new(doc.generation);
    // `blobs/` sorts before `releases/`: blobs, then records and bundles.
    plan.write_once = files.into_iter().collect();
    for name in &changed {
        let mut idx = lists
            .remove(name)
            .flatten()
            .expect("a changed package has a version list");
        idx.generation = next_generation(&idx.name, idx.generation)?;
        idx.expires = expiry(now, INDEX_LIFETIME)?;
        plan.list(idx, key)?;
    }
    plan.releases = releases;
    plan.registry(&doc, key);
    commit(&base.target(), &plan, now, &hooks)?;
    report.generation = doc.generation;
    Ok(report)
}

// ---------------------------------------------------------------------------
// init
// ---------------------------------------------------------------------------

/// Writes the first `registry.json` of a new feed, signed with the index `key`, and
/// returns its generation (1).
///
/// The feed must already hold its root chain (`root/1.root.json` and its `.sig`, and any
/// successors), which is verified as [`apply`] verifies it; the current root must be fresh
/// at `now` and `key` must be its index key, with threshold 1. The feed must hold no
/// `registry.json`, no `registry.json.sig` and no version list: a feed that was written
/// before is refused (`Publish`) and left untouched, since `apply` and `refresh` continue
/// it. The document has generation 1, no blob routes, the current root version, and
/// expires at `now` + 7 days. It is written under the feed lock through the same staged,
/// client-verified move as [`apply`]: the `.sig` first, then the document.
pub fn init(feed: &Path, key: &SigningKey, now: UnixTime) -> Result<u64> {
    init_hooked(feed, key, now, &Hooks::default())
}

/// [`init`] with an injected failure, for crash-safety tests.
#[cfg(feature = "testkit")]
pub fn init_with_fault(
    feed: &Path,
    key: &SigningKey,
    now: UnixTime,
    fault: ApplyFault,
) -> Result<u64> {
    init_hooked(feed, key, now, &Hooks { fault: Some(fault) })
}

fn init_hooked(feed: &Path, key: &SigningKey, now: UnixTime, hooks: &Hooks) -> Result<u64> {
    let feed = fs::canonicalize(feed).map_err(|e| io_err("resolve", feed, e))?;
    let Some(parent) = feed.parent() else {
        return err(
            ErrorKind::Transport,
            format!("the feed `{}` has no parent directory", feed.display()),
        );
    };
    let _lock = FeedLock::take(parent)?;
    let (_, root) = load_feed_roots(&feed)?;
    if existing(&feed, REGISTRY_PATH)?.is_some() {
        return err(
            ErrorKind::Publish,
            format!(
                "the feed already has `{REGISTRY_PATH}`; init writes only a new feed's first \
                 registry.json, so continue this feed with `trout registry apply` or \
                 `trout registry refresh`"
            ),
        );
    }
    if let Some(name) = listed_names(&feed)?.into_iter().next() {
        return err(
            ErrorKind::Publish,
            format!(
                "the feed already has a version list (`{name}`); init writes only a new \
                 feed's first registry.json, so continue this feed with `trout registry \
                 apply` or `trout registry refresh`"
            ),
        );
    }
    // A `.sig` alone is what an init that stopped between its two renames leaves.
    if existing(&feed, &format!("{REGISTRY_PATH}.sig"))?.is_some() {
        return err(
            ErrorKind::Publish,
            format!(
                "`{REGISTRY_PATH}.sig` is left over from an interrupted `trout registry \
                 init`; remove it and run init again"
            ),
        );
    }
    check_fresh(&root, now)?;
    check_key(&root, key)?;
    let doc = RegistryDoc {
        registry_id: root.registry_id.clone(),
        generation: 1,
        expires: expiry(now, REGISTRY_LIFETIME)?,
        protocol: PROTOCOL_V1 as u64,
        root_version: root.version,
        blob_routes: BTreeMap::new(),
    };
    let mut plan = Plan::new(doc.generation);
    plan.registry(&doc, key);
    let target = Target {
        feed: &feed,
        root: &root,
        live: None,
    };
    commit(&target, &plan, now, hooks)?;
    Ok(doc.generation)
}

// ---------------------------------------------------------------------------
// refresh
// ---------------------------------------------------------------------------

/// Re-signs the feed's documents, if and only if the feed is at `expected_generation`.
///
/// A version list within half its lifetime of expiry (or expired) at `now` gets
/// generation + 1 and expires at `now` + 30 days. `registry.json` is re-signed whenever
/// anything is: and on its own when it is within half its lifetime of expiry or names an
/// older root than the feed's. It then gets `expected_generation + 1`, expires at
/// `now` + 7 days and names the current root version. Nothing else in any document
/// changes. Returns whether anything was written.
///
/// Index key rotation: when the current root names new index keys and `registry.json`
/// still verifies only under the previous root's (the root the current one directly
/// succeeds in the verified chain), every signed document is due. All version lists and
/// `registry.json` are re-signed with `key` (an index key of the current root) in this one
/// write, each with generation + 1, so clients that saw the old signatures accept the new
/// ones. Documents signed by any other key are refused.
///
/// `refresh` never re-signs a feed signed by the previous root's key: that needs the
/// operator's feed digest, through [`refresh_with_digest`].
pub fn refresh(
    feed: &Path,
    key: &SigningKey,
    expected_generation: u64,
    now: UnixTime,
) -> Result<bool> {
    refresh_with_digest(feed, key, expected_generation, None, now).map(|r| r.written)
}

/// What a [`refresh_with_digest`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshReport {
    /// Whether anything was written.
    pub written: bool,
    /// The `registry.json` generation afterwards.
    pub generation: u64,
    /// Set when this refresh re-signed a feed signed by the previous root's index key.
    pub rotation: Option<RotationSummary>,
}

/// The content a rotation re-sign put under the new index key, for the operator to review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationSummary {
    /// The root whose index key signed the documents before.
    pub previous_root: u64,
    /// The current root, whose index key signed them now.
    pub root: u64,
    /// Every version list as re-signed, by package name.
    pub lists: Vec<IndexDoc>,
    /// `registry.json`'s blob routes as re-signed.
    pub blob_routes: BTreeMap<String, String>,
}

/// [`refresh`], bound to the operator's feed digest (see [`feed_digest`]).
///
/// When `registry.json` is signed by the previous root's index key (an index key
/// rotation), `expected_digest` is required: anyone holding the retired key could have
/// added or rewritten documents, and this re-sign would carry them under the new key. The
/// digest must come from a trusted copy of the feed. Without it, the refresh is refused
/// (`Signature`); if the documents read under the feed lock do not hash to it, the refresh
/// is refused (`Tampered`) and nothing is written. On any other refresh `expected_digest`
/// is optional and, when given, checked the same way.
pub fn refresh_with_digest(
    feed: &Path,
    key: &SigningKey,
    expected_generation: u64,
    expected_digest: Option<&str>,
    now: UnixTime,
) -> Result<RefreshReport> {
    if let Some(d) = expected_digest {
        check_digest_form(d)?;
    }
    let base = open(feed, key, expected_generation, now)?;
    let rotated = base.signer == Signer::Previous;
    // The exact bytes verified here are the ones digested and re-signed.
    let mut docs = BTreeMap::new();
    docs.insert(REGISTRY_PATH.to_string(), base.registry_bytes.clone());
    let mut all = Vec::new();
    for name in listed_names(&base.feed)? {
        let path = PackageName::parse(&name)?.index_path();
        let bytes = require_feed_file(&base.feed, &path)?;
        let sig = require_feed_file(&base.feed, &format!("{path}.sig"))?;
        all.push(verify_list(&base, &name, &path, &bytes, &sig)?);
        docs.insert(path, bytes);
    }
    let digest = digest_of(&docs);
    match expected_digest {
        None if rotated => {
            return err(
                ErrorKind::Signature,
                format!(
                    "the feed is signed by the index key of root version {}, which root \
                     version {} replaced; re-signing it needs `--expected-feed-digest D`, \
                     where D is what `trout registry generation` printed for a trusted copy \
                     of the feed: a working copy held before the old key could have been \
                     exposed, or one checked against a known-good snapshot (never a fresh \
                     copy from the feed host)",
                    base.root.version - 1,
                    base.root.version
                ),
            );
        }
        Some(d) if d != digest => {
            return err(
                ErrorKind::Tampered,
                format!(
                    "the feed's documents hash to {digest}, not the expected {d}; nothing was \
                     re-signed"
                ),
            );
        }
        _ => {}
    }
    let mut lists = Vec::new();
    for mut idx in all {
        if rotated || due(idx.expires, now, INDEX_LIFETIME) {
            idx.generation = next_generation(&idx.name, idx.generation)?;
            idx.expires = expiry(now, INDEX_LIFETIME)?;
            lists.push(idx);
        }
    }
    let registry_due = rotated
        || due(base.registry.expires, now, REGISTRY_LIFETIME)
        || base.registry.root_version < base.root.version;
    if lists.is_empty() && !registry_due {
        return Ok(RefreshReport {
            written: false,
            generation: expected_generation,
            rotation: None,
        });
    }
    let doc = next_registry(&base, now)?;
    let mut plan = Plan::new(doc.generation);
    for idx in lists {
        plan.list(idx, key)?;
    }
    plan.registry(&doc, key);
    commit(&base.target(), &plan, now, &Hooks::default())?;
    let rotation = rotated.then(|| RotationSummary {
        previous_root: base.root.version - 1,
        root: base.root.version,
        lists: plan.lists.clone(),
        blob_routes: doc.blob_routes.clone(),
    });
    Ok(RefreshReport {
        written: true,
        generation: doc.generation,
        rotation,
    })
}

// ---------------------------------------------------------------------------
// Staging, verification and the move into place
// ---------------------------------------------------------------------------

fn io_err(what: &str, path: &Path, e: std::io::Error) -> RegistryError {
    RegistryError::new(
        ErrorKind::Transport,
        format!("cannot {what} `{}`: {e}", path.display()),
    )
}

/// Removes the staging directory on drop, on success and on failure alike.
struct Staging {
    path: PathBuf,
}

impl Drop for Staging {
    fn drop(&mut self) {
        // `remove_dir_all` does not follow symlinks inside the tree.
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Whether `name` is exactly `.feed-staging-<decimal digits>`.
fn is_staging_name(name: &str) -> bool {
    name.strip_prefix(STAGING_PREFIX)
        .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
}

/// Removes staging directories left by crashed runs from `parent`. Called only while the
/// feed lock is held. A symlink with a staging name is removed itself; its target is
/// never touched.
fn remove_stale_staging(parent: &Path) -> Result<()> {
    let listing = fs::read_dir(parent).map_err(|e| io_err("read", parent, e))?;
    for entry in listing {
        let entry = entry.map_err(|e| io_err("read", parent, e))?;
        let file_name = entry.file_name();
        if !file_name.to_str().is_some_and(is_staging_name) {
            continue;
        }
        let path = parent.join(&file_name);
        let meta = fs::symlink_metadata(&path).map_err(|e| io_err("inspect", &path, e))?;
        let removed = if meta.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        removed.map_err(|e| io_err("remove stale staging directory", &path, e))?;
    }
    Ok(())
}

/// Mirrors the feed into `dst` with hard links, skipping `.git`. The feed must hold only
/// directories and regular files.
fn mirror(src: &Path, dst: &Path) -> Result<()> {
    let listing = fs::read_dir(src).map_err(|e| io_err("read", src, e))?;
    for entry in listing {
        let entry = entry.map_err(|e| io_err("read", src, e))?;
        if entry.file_name() == ".git" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&from).map_err(|e| io_err("inspect", &from, e))?;
        if meta.is_dir() {
            fs::create_dir(&to).map_err(|e| io_err("create", &to, e))?;
            mirror(&from, &to)?;
        } else if meta.file_type().is_file() {
            fs::hard_link(&from, &to).map_err(|e| io_err("hard-link", &from, e))?;
        } else {
            return err(
                ErrorKind::Tampered,
                format!(
                    "`{}` is not a regular file or directory; the feed holds only those",
                    from.display()
                ),
            );
        }
    }
    Ok(())
}

/// Writes `bytes` to `path` as a new, synced file. An existing entry (a hard link to the
/// live feed) is unlinked first, so the live file is never written through.
fn stage_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| io_err("create", parent, e))?;
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_err("replace", path, e)),
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| io_err("create", path, e))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| io_err("write", path, e))
}

/// Reads the staged tree as a client would and checks that it shows what `plan` meant.
fn verify_staged(
    tree: &Path,
    state: &Path,
    root: &RootDoc,
    plan: &Plan,
    now: UnixTime,
) -> Result<()> {
    let anchor = root_path(1);
    let anchor_bytes = require_feed_file(tree, &anchor)?;
    let anchor_sig = require_feed_file(tree, &format!("{anchor}.sig"))?;
    let mut client = RegistryClient::new(
        &root.registry_id,
        &anchor_bytes,
        &anchor_sig,
        vec![Box::new(DirTransport::new(tree))],
        StateDir::new(state),
        FixedClock(now),
    )?;
    let staged_check = |what: String| {
        err(
            ErrorKind::Tampered,
            format!("the staged feed does not verify: {what}"),
        )
    };
    let registry = client.refresh_registry()?;
    let (generation, root_version) = (registry.generation, registry.root_version);
    if generation != plan.registry_generation {
        return staged_check(format!(
            "registry.json is at generation {generation}, expected {}",
            plan.registry_generation
        ));
    }
    if root_version != root.version || client.root().version != root.version {
        return staged_check(format!(
            "registry.json names root version {root_version}, the current root is {}",
            root.version
        ));
    }
    for idx in &plan.lists {
        let list = client.resolve(&idx.name)?;
        if list.generation != idx.generation || list.entries != idx.versions {
            return staged_check(format!("the version list of `{}` differs", idx.name));
        }
    }
    for (name, version, archive) in &plan.releases {
        let rel = client.release(name, version)?;
        if &rel.record.archive != archive {
            return staged_check(format!("`{name}` {version} names another archive"));
        }
        match client.blob_location(&archive.sha256)? {
            BlobLocation::Relative(_) => {
                client.fetch_blob(archive)?;
            }
            BlobLocation::Absolute(url) => {
                // Routed blobs are served by another host; check the copy written here.
                let rel = format!("blobs/{}", blob_rel_path(&archive.sha256));
                let bytes = require_feed_file(tree, &rel)?;
                if bytes.len() as u64 != archive.size
                    || trout_kernel::sha256_hex(&bytes) != archive.sha256
                {
                    return staged_check(format!("`{rel}` (routed to `{url}`) does not match"));
                }
            }
        }
    }
    Ok(())
}

/// Creates a write-once file in the live feed from its staged copy. A hard link is
/// created only if the name is free, so a file that appeared meanwhile is never replaced.
fn link_write_once(tree: &Path, feed: &Path, rel: &str) -> Result<()> {
    let from = tree.join(rel);
    let to = feed.join(rel);
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|e| io_err("create", parent, e))?;
    }
    match fs::hard_link(&from, &to) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let staged = fs::read(&from).map_err(|e| io_err("read", &from, e))?;
            match existing(feed, rel)? {
                Some(have) if have == staged => Ok(()),
                _ => err(
                    ErrorKind::Tampered,
                    format!("`{rel}` appeared with other bytes while applying"),
                ),
            }
        }
        Err(e) => Err(io_err("create", &to, e)),
    }
}

/// Atomically replaces `feed/rel` with the file at `from`.
fn rename_into(from: &Path, feed: &Path, rel: &str) -> Result<()> {
    let to = feed.join(rel);
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|e| io_err("create", parent, e))?;
    }
    fs::rename(from, &to).map_err(|e| io_err("replace", &to, e))
}

/// A `.sig` holding the old signatures and the new one: valid for both the old and the
/// new document bytes, since a key's signature counts if any entry with its key id
/// verifies.
fn transition_sig(old_sig: &[u8], new_sig: &[u8]) -> Result<Vec<u8>> {
    let mut sigs = SigFile::parse(old_sig)?;
    sigs.signatures.extend(SigFile::parse(new_sig)?.signatures);
    Ok(sigs.to_bytes())
}

/// Builds the new tree in the staging directory, verifies it, and moves it into the feed.
///
/// Write-once files are linked in first. Then, after checking that the live
/// `registry.json` and its `.sig` are still the bytes `open` verified (or, for [`init`],
/// still absent), each signed
/// document (version lists, then `registry.json`) is replaced in three steps: a
/// transition `.sig` valid for the old and the new bytes, the document, then the final
/// `.sig`. A new document gets its `.sig` first, then the document. The feed verifies
/// after every single step.
fn commit(target: &Target<'_>, plan: &Plan, now: UnixTime, hooks: &Hooks) -> Result<()> {
    let feed = target.feed;
    for rel in plan
        .write_once
        .iter()
        .map(|(r, _)| r)
        .chain(plan.docs.iter().map(|(r, _, _)| r))
    {
        validate_path(rel)?;
    }
    let Some(parent) = feed.parent() else {
        return err(
            ErrorKind::Transport,
            format!("the feed `{}` has no parent directory", feed.display()),
        );
    };
    remove_stale_staging(parent)?;
    let path = parent.join(format!("{STAGING_PREFIX}{}", std::process::id()));
    fs::create_dir(&path).map_err(|e| io_err("create", &path, e))?;
    let staging = Staging { path };
    // Moves rely on hard links between the feed and the staging directory; refuse before
    // staging anything if this file system has none. The anchor root is in every feed.
    let probe = staging.path.join("link-probe");
    fs::hard_link(feed.join(root_path(1)), &probe).map_err(|e| {
        RegistryError::new(
            ErrorKind::Transport,
            format!(
                "feed writing needs hard links between `{}` and `{}`: {e}",
                feed.display(),
                parent.display()
            ),
        )
    })?;
    fs::remove_file(&probe).map_err(|e| io_err("remove", &probe, e))?;

    let tree = staging.path.join("tree");
    let state = staging.path.join("state");
    let transitions = staging.path.join("transition");
    fs::create_dir(&tree).map_err(|e| io_err("create", &tree, e))?;
    fs::create_dir(&transitions).map_err(|e| io_err("create", &transitions, e))?;
    mirror(feed, &tree)?;
    for (rel, bytes) in &plan.write_once {
        stage_file(&tree.join(rel), bytes)?;
    }
    let mut steps = Vec::new();
    for (i, (rel, sig, bytes)) in plan.docs.iter().enumerate() {
        let sig_rel = format!("{rel}.sig");
        stage_file(&tree.join(rel), bytes)?;
        stage_file(&tree.join(&sig_rel), sig)?;
        let transition = match existing(feed, rel)? {
            None => None,
            Some(_) => {
                let Some(old_sig) = existing(feed, &sig_rel)? else {
                    return err(
                        ErrorKind::NotFound,
                        format!("`{sig_rel}` is missing from the live feed"),
                    );
                };
                let t = transitions.join(i.to_string());
                stage_file(&t, &transition_sig(&old_sig, sig)?)?;
                Some(t)
            }
        };
        steps.push((rel.as_str(), sig_rel, transition));
    }
    verify_staged(&tree, &state, target.root, plan, now)?;

    for (rel, _) in &plan.write_once {
        link_write_once(&tree, feed, rel)?;
    }
    hooks.after_blobs()?;
    hooks.before_replace(feed)?;
    let now_bytes = existing(feed, REGISTRY_PATH)?;
    let now_sig = existing(feed, &format!("{REGISTRY_PATH}.sig"))?;
    if now_bytes.as_deref() != target.live.map(|(bytes, _)| bytes)
        || now_sig.as_deref() != target.live.map(|(_, sig)| sig)
    {
        return err(
            ErrorKind::Rollback,
            "registry.json changed while this run held the feed lock; nothing was replaced",
        );
    }
    for (rel, sig_rel, transition) in steps {
        match transition {
            Some(t) => {
                rename_into(&t, feed, &sig_rel)?;
                hooks.after_step(Step::TransitionSig, rel)?;
                rename_into(&tree.join(rel), feed, rel)?;
                hooks.after_step(Step::Doc, rel)?;
                rename_into(&tree.join(&sig_rel), feed, &sig_rel)?;
                hooks.after_step(Step::FinalSig, rel)?;
            }
            None => {
                rename_into(&tree.join(&sig_rel), feed, &sig_rel)?;
                hooks.after_step(Step::NewSig, rel)?;
                rename_into(&tree.join(rel), feed, rel)?;
                hooks.after_step(Step::Doc, rel)?;
            }
        }
    }
    drop(staging);
    Ok(())
}

// ---------------------------------------------------------------------------
// The --changes file
// ---------------------------------------------------------------------------

const RELEASE_FIELDS: &[&str] = &["archive", "bundle", "kind", "record", "registration", "tag"];
const YANK_FIELDS: &[&str] = &["kind", "name", "reason", "version"];
const UNYANK_FIELDS: &[&str] = &["kind", "name", "version"];

fn changes_err<T>(message: impl Into<String>) -> Result<T> {
    err(
        ErrorKind::Schema,
        format!("changes file: {}", message.into()),
    )
}

/// Resolves `rel` inside `base`: a non-empty relative path of plain segments (no `.`,
/// `..` or root), with no symlink anywhere below `base`, naming a regular file.
fn resolve_inside(base: &Path, rel: &str) -> Result<PathBuf> {
    let path = Path::new(rel);
    if rel.is_empty() || path.is_absolute() {
        return changes_err(format!("`{rel}` must be a relative path"));
    }
    let mut cur = base.to_path_buf();
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(seg) = part else {
            return changes_err(format!(
                "`{rel}` must stay inside the changes file's directory (no `.` or `..`)"
            ));
        };
        cur.push(seg);
        let meta = fs::symlink_metadata(&cur)
            .or_else(|e| changes_err(format!("cannot inspect `{}`: {e}", cur.display())))?;
        if meta.file_type().is_symlink() {
            return changes_err(format!("`{}` is a symlink", cur.display()));
        }
        let last = parts.peek().is_none();
        if last && !meta.file_type().is_file() {
            return changes_err(format!("`{}` is not a regular file", cur.display()));
        }
    }
    Ok(cur)
}

/// Reads at most [`DEFAULT_MAX_BYTES`] from a regular file.
fn read_bounded(path: &Path) -> Result<Vec<u8>> {
    let file = fs::File::open(path).map_err(|e| io_err("read", path, e))?;
    let mut bytes = Vec::new();
    file.take(DEFAULT_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io_err("read", path, e))?;
    if bytes.len() as u64 > DEFAULT_MAX_BYTES {
        return changes_err(format!(
            "`{}` is larger than {DEFAULT_MAX_BYTES} bytes",
            path.display()
        ));
    }
    Ok(bytes)
}

/// Loads a `--changes` file: a canonical JSON array (sorted keys, no whitespace, one
/// trailing newline) of change objects, each with exactly these fields:
///
/// - `{"kind":"release","record":R,"bundle":B,"archive":A,"tag":T}`, plus an optional
///   `"registration":NAME` naming `<registrations>/<NAME>.json` (a missing file means no
///   claim). `R`, `B` and `A` are
///   paths relative to the changes file's directory; `.`, `..`, absolute paths and
///   symlinks are refused.
/// - `{"kind":"yank","name":N,"version":V,"reason":TEXT}`
/// - `{"kind":"unyank","name":N,"version":V}`
///
/// Unknown or missing fields are refused.
pub fn load_changes(path: &Path, registrations: &Path) -> Result<Vec<Change>> {
    let base = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let meta = fs::symlink_metadata(path).map_err(|e| io_err("inspect", path, e))?;
    if !meta.file_type().is_file() {
        return changes_err(format!("`{}` is not a regular file", path.display()));
    }
    let doc = parse_document(&read_bounded(path)?)?;
    let Some(items) = doc.as_array() else {
        return changes_err("expected a JSON array of changes");
    };
    let mut out = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let Some(map) = item.as_object() else {
            return changes_err(format!("change {i} is not an object"));
        };
        let text = |key: &str| -> Result<String> {
            match map.get(key).and_then(Value::as_str) {
                Some(v) => Ok(v.to_string()),
                None => changes_err(format!(
                    "change {i}: missing or invalid field `{key}` (expected string)"
                )),
            }
        };
        let kind = text("kind")?;
        let allowed = match kind.as_str() {
            "release" => RELEASE_FIELDS,
            "yank" => YANK_FIELDS,
            "unyank" => UNYANK_FIELDS,
            other => return changes_err(format!("change {i}: unknown kind `{other}`")),
        };
        if let Some(unknown) = map.keys().find(|k| !allowed.contains(&k.as_str())) {
            return changes_err(format!("change {i}: unknown field `{unknown}`"));
        }
        let file =
            |key: &str| -> Result<Vec<u8>> { read_bounded(&resolve_inside(&base, &text(key)?)?) };
        out.push(match kind.as_str() {
            "release" => {
                // A claim file that is gone (removed after the first listing) is no claim:
                // a retry of a listed release stays a no-op, and a first release without
                // one is refused by `apply`.
                let registration = match map.get("registration") {
                    None => None,
                    Some(_) => load_registration(registrations, &text("registration")?)?,
                };
                Change::Release {
                    candidate: Candidate {
                        record: file("record")?,
                        bundle: file("bundle")?,
                        archive: file("archive")?,
                        tag: text("tag")?,
                    },
                    registration,
                }
            }
            "yank" => Change::Yank {
                name: text("name")?,
                version: text("version")?,
                reason: text("reason")?,
            },
            _ => Change::Unyank {
                name: text("name")?,
                version: text("version")?,
            },
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_names_match_exactly() {
        assert!(is_staging_name(".feed-staging-1"));
        assert!(is_staging_name(".feed-staging-4242"));
        for name in [
            ".feed-staging-",
            ".feed-staging-12a",
            ".feed-staging-1/",
            "feed-staging-1",
            ".feed-staging--1",
            "x.feed-staging-1",
        ] {
            assert!(!is_staging_name(name), "{name}");
        }
    }

    #[test]
    fn half_lifetime_rule() {
        let day = 86_400;
        assert!(!due(100 * day, 100 * day - 4 * day, REGISTRY_LIFETIME));
        assert!(due(100 * day, 100 * day - 3 * day, REGISTRY_LIFETIME));
        assert!(due(100 * day, 101 * day, REGISTRY_LIFETIME));
        assert!(!due(100 * day, 84 * day, INDEX_LIFETIME));
        assert!(due(100 * day, 85 * day, INDEX_LIFETIME));
    }

    #[test]
    fn closed_owner_windows_are_not_written() {
        let owner = Authorization {
            kind: crate::model::IdentityKind::Uri,
            identity: "https://github.com/a/b/.github/workflows/publish.yml@refs/tags/v*".into(),
            issuer: crate::intake::GITHUB_ISSUER.into(),
            not_before: 0,
            not_after: Some(100),
        };
        assert!(check_window("p", &owner, 100).is_ok());
        assert_eq!(
            check_window("p", &owner, 101).unwrap_err().kind,
            ErrorKind::Unauthorized
        );
    }
}
