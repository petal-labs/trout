//! The registry backend the resolver uses to consume registry packages.
//!
//! [`RegistryConsumer`] authenticates versions and release records with a
//! [`RegistryClient`] and turns a selected release into an integrity-verified source
//! directory. Under `<cache>/registry/` it keeps:
//!
//! - `<id>/state/`: the client's verified metadata (`trout:public` uses `trout-public`);
//! - `blobs/sha256/<aa>/<hex>`: archives and declared proof bundles, written only after
//!   their size and digest match the signed record;
//! - `staging/<unique>/`: where archives are extracted and checked, always removed;
//! - `src/<name>-<version>-<archive8>/`: the immutable accepted source cache, entered only
//!   by rename from staging once the tree hash, manifest name, version and dependency
//!   edges equal the record and no build script is present;
//! - `.lock`: an exclusive lock file held while the blob store and source cache change.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use trout_check::manifest::{DependencySource, ManifestError, TroutManifest};
use trout_check::pkg::mvs::RegistryPin;
use trout_check::pkg::registry::{
    DeclaredSurface, RegistryBackend, RegistryRelease, RegistryVersion,
};
use trout_check::pkg::semver::{SemVer, VersionReq};
use trout_check::pkg::source::{compute_tree_merkle_hash, validate_no_build_scripts};

use crate::archive::{ArchiveLimits, extract_tar};
use crate::client::{RegistryClient, RegistryLockInput, VerifiedRelease, blob_rel_path};
use crate::encoding::{Clock, SystemClock, is_sha256_hex};
use crate::error::{ErrorKind, RegistryError, Result};
use crate::model::{Blob, ReleaseRecord, RootDoc};
use crate::name::PackageName;
use crate::state::StateDir;
use crate::transport::Transport;

/// A lock file older than this belongs to a process that died; it is taken over.
const LOCK_STALE_AFTER: Duration = Duration::from_secs(10 * 60);
/// How long to wait for the lock. Longer than the stale timeout, so a stale lock is always
/// taken over before giving up.
const LOCK_WAIT: Duration = Duration::from_secs(11 * 60);
const LOCK_POLL: Duration = Duration::from_millis(25);

/// How a [`RegistryConsumer`] reaches its registry.
pub struct ConsumeConfig {
    /// The global cache directory; everything lives under `<cache_dir>/registry/`.
    pub cache_dir: PathBuf,
    /// Ordered origins. Never used when `offline` is set.
    pub origins: Vec<Box<dyn Transport>>,
    /// Use only verified local state and the blob store.
    pub offline: bool,
    /// A vendored feed to import into the verified state before anything else.
    pub vendor_feed: Option<PathBuf>,
}

struct Inner<C: Clock> {
    client: RegistryClient<C>,
    /// Releases authenticated by `release`, reused by `materialize` when the pin matches.
    releases: HashMap<(String, String), VerifiedRelease>,
}

/// The real [`RegistryBackend`]: authenticated metadata, a content-addressed blob store,
/// safe extraction into staging and an integrity-verified source cache.
pub struct RegistryConsumer<C: Clock = SystemClock> {
    inner: Mutex<Inner<C>>,
    registry_id: String,
    /// `<cache_dir>/registry`.
    registry_dir: PathBuf,
}

impl RegistryConsumer<SystemClock> {
    /// A consumer trusting the root `anchor_root` (signed by `anchor_sig`) on the system
    /// clock. A configured vendor feed is imported first.
    pub fn new(anchor_root: &[u8], anchor_sig: &[u8], cfg: ConsumeConfig) -> Result<Self> {
        Self::with_clock(anchor_root, anchor_sig, cfg, SystemClock)
    }
}

impl<C: Clock + Send> RegistryConsumer<C> {
    /// [`RegistryConsumer::new`] with an injected clock.
    pub fn with_clock(
        anchor_root: &[u8],
        anchor_sig: &[u8],
        cfg: ConsumeConfig,
        clock: C,
    ) -> Result<Self> {
        let registry_id = RootDoc::parse(anchor_root)?.registry_id;
        let registry_dir = cfg.cache_dir.join("registry");
        let state = StateDir::new(
            registry_dir
                .join(registry_id.replace(':', "-"))
                .join("state"),
        );
        let origins = if cfg.offline { Vec::new() } else { cfg.origins };
        let mut client =
            RegistryClient::new(&registry_id, anchor_root, anchor_sig, origins, state, clock)?;
        if let Some(feed) = &cfg.vendor_feed {
            let _lock = CacheLock::acquire(&registry_dir)?;
            client.import_from_dir(feed)?;
        }
        client.set_offline(cfg.offline);
        Ok(Self {
            inner: Mutex::new(Inner {
                client,
                releases: HashMap::new(),
            }),
            registry_id,
            registry_dir,
        })
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner<C>> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn check_registry(
        &self,
        registry_id: &str,
        name: &str,
    ) -> std::result::Result<(), ManifestError> {
        if registry_id == self.registry_id {
            return Ok(());
        }
        Err(manifest_err(
            name,
            None,
            RegistryError::new(
                ErrorKind::Substitution,
                format!(
                    "`registry_id`: expected `{}`, got `{registry_id}`",
                    self.registry_id
                ),
            ),
        ))
    }

    fn materialize_locked(
        &self,
        name: &str,
        version: &str,
        pin: &RegistryPin,
    ) -> std::result::Result<PathBuf, ManifestError> {
        let ctx = |e: RegistryError| manifest_err(name, Some(version), e);
        let dest = self
            .registry_dir
            .join("src")
            .join(format!("{name}-{version}-{}", &pin.archive_sha256[..8]));
        if dest.is_dir() {
            return Ok(dest);
        }
        let mut inner = self.inner();
        let record = inner.verified_record(name, version, pin).map_err(ctx)?;
        let archive = inner
            .blob(&self.registry_dir, &record.archive)
            .map_err(|e| ctx(field_err("archive", e)))?;
        let staging = Staging::create(&self.registry_dir.join("staging")).map_err(ctx)?;
        extract_tar(
            &archive,
            &format!("{name}-{version}"),
            &ArchiveLimits::DEFAULT,
            staging.path(),
        )
        .map_err(|e| ctx(field_err("archive", e)))?;
        validate_no_build_scripts(staging.path(), name)?;
        let tree = compute_tree_merkle_hash(staging.path())?;
        if tree != record.source_tree_hash {
            return Err(ctx(mismatch(
                "source_tree_hash",
                &record.source_tree_hash,
                &tree,
            )));
        }
        check_manifest(staging.path(), &record).map_err(|e| match e {
            ManifestCheck::Invalid(m) => ManifestError {
                code: m.code,
                message: format!(
                    "registry package `{name}` {version}: archive `trout.toml` is invalid: {}",
                    m.message
                ),
            },
            ManifestCheck::Mismatch(e) => ctx(e),
        })?;
        if let Some(pm) = &record.proof_manifest {
            inner
                .blob(&self.registry_dir, pm)
                .map_err(|e| ctx(field_err("proof_manifest", e)))?;
        }
        drop(inner);
        staging.promote(&dest).map_err(ctx)?;
        Ok(dest)
    }
}

impl<C: Clock> Inner<C> {
    /// The authenticated record `pin` names: the one `release` verified if it matches,
    /// otherwise verified now against the pin.
    fn verified_record(
        &mut self,
        name: &str,
        version: &str,
        pin: &RegistryPin,
    ) -> Result<ReleaseRecord> {
        if let Some(rel) = self.releases.get(&(name.to_string(), version.to_string()))
            && rel.record_sha256 == pin.record_sha256
            && rel.record.archive.sha256 == pin.archive_sha256
        {
            return Ok(rel.record.clone());
        }
        let rel = self.verify_pin(name, version, pin)?;
        let record = rel.record.clone();
        self.releases
            .insert((name.to_string(), version.to_string()), rel);
        Ok(record)
    }

    fn verify_pin(
        &mut self,
        name: &str,
        version: &str,
        pin: &RegistryPin,
    ) -> Result<VerifiedRelease> {
        let lock = RegistryLockInput {
            registry_id: pin.registry_id.clone(),
            name: name.to_string(),
            version: version.to_string(),
            record_sha256: pin.record_sha256.clone(),
            archive_sha256: pin.archive_sha256.clone(),
        };
        self.client.verify_locked(&lock).map_err(|e| {
            if e.kind == ErrorKind::Digest {
                RegistryError::new(
                    e.kind,
                    format!(
                        "locked `record_sha256` {} / `archive_sha256` {} do not match the registry: {}",
                        pin.record_sha256, pin.archive_sha256, e.message
                    ),
                )
            } else {
                e
            }
        })
    }

    /// A blob from the store, or downloaded, checked and stored.
    fn blob(&mut self, registry_dir: &Path, blob: &Blob) -> Result<Vec<u8>> {
        let path = registry_dir.join("blobs").join(blob_rel_path(&blob.sha256));
        if let Ok(bytes) = fs::read(&path)
            && blob_matches(blob, &bytes)
        {
            return Ok(bytes);
        }
        let bytes = self.client.fetch_blob(blob)?;
        write_atomic(&path, &bytes)?;
        Ok(bytes)
    }
}

impl<C: Clock + Send> RegistryBackend for RegistryConsumer<C> {
    /// Every listed version, revoked ones included: `release` refuses a revoked version
    /// with an error, so a lock on one fails instead of silently moving elsewhere.
    fn versions(
        &self,
        registry_id: &str,
        name: &str,
    ) -> std::result::Result<Vec<RegistryVersion>, ManifestError> {
        self.check_registry(registry_id, name)?;
        let list = self
            .inner()
            .client
            .resolve(name)
            .map_err(|e| manifest_err(name, None, e))?;
        list.entries
            .iter()
            .map(|e| {
                Ok(RegistryVersion {
                    version: parse_version(name, &e.version)?,
                    yanked: e.yanked,
                })
            })
            .collect()
    }

    fn release(
        &self,
        registry_id: &str,
        name: &str,
        version: &SemVer,
        locked: Option<&RegistryPin>,
    ) -> std::result::Result<RegistryRelease, ManifestError> {
        self.check_registry(registry_id, name)?;
        let v = version.to_string();
        let ctx = |e: RegistryError| manifest_err(name, Some(&v), e);
        let mut inner = self.inner();
        let rel = match locked {
            Some(pin) => {
                self.check_registry(&pin.registry_id, name)?;
                inner.verify_pin(name, &v, pin)
            }
            None => inner.client.release(name, &v),
        }
        .map_err(ctx)?;
        let record = &rel.record;
        let deps = record
            .dependencies
            .iter()
            .map(|d| {
                VersionReq::parse(&d.req)
                    .map(|req| (d.name.clone(), req))
                    .map_err(|e| {
                        ctx(RegistryError::new(
                            ErrorKind::Schema,
                            format!("`dependencies`: `{}` requirement `{}`: {e}", d.name, d.req),
                        ))
                    })
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let out = RegistryRelease {
            pin: RegistryPin {
                registry_id: record.registry_id.clone(),
                record_sha256: rel.record_sha256.clone(),
                archive_sha256: record.archive.sha256.clone(),
            },
            deps,
            declared: DeclaredSurface {
                effects: record.effects.clone(),
                ffi: record.ffi.clone(),
                unverified: record.unverified.clone(),
                proof_obligations: record.proof_counts.obligations,
                proof_proved: record.proof_counts.proved,
            },
        };
        inner.releases.insert((name.to_string(), v.clone()), rel);
        Ok(out)
    }

    fn materialize(
        &self,
        name: &str,
        version: &SemVer,
        pin: &RegistryPin,
    ) -> std::result::Result<PathBuf, ManifestError> {
        let v = version.to_string();
        let ctx = |e: RegistryError| manifest_err(name, Some(&v), e);
        self.check_registry(&pin.registry_id, name)?;
        PackageName::parse(name).map_err(ctx)?;
        crate::name::validate_version(&v).map_err(ctx)?;
        if !is_sha256_hex(&pin.archive_sha256) {
            return Err(ctx(RegistryError::new(
                ErrorKind::Schema,
                format!(
                    "`archive_sha256` `{}` is not a SHA-256 digest",
                    pin.archive_sha256
                ),
            )));
        }
        let _lock = CacheLock::acquire(&self.registry_dir).map_err(ctx)?;
        self.materialize_locked(name, &v, pin)
    }
}

/// Maps a registry error to the resolver's error type, keeping its `E05xx` code.
fn manifest_err(name: &str, version: Option<&str>, e: RegistryError) -> ManifestError {
    let what = match version {
        Some(v) => format!("registry package `{name}` {v}"),
        None => format!("registry package `{name}`"),
    };
    ManifestError {
        code: e.code(),
        message: format!("{what}: {}", e.message),
    }
}

fn field_err(field: &str, e: RegistryError) -> RegistryError {
    RegistryError::new(e.kind, format!("`{field}`: {}", e.message))
}

fn mismatch(field: &str, record: &str, archive: &str) -> RegistryError {
    RegistryError::new(
        ErrorKind::Publish,
        format!("`{field}`: the signed record has {record}, the archive has {archive}"),
    )
}

fn parse_version(name: &str, text: &str) -> std::result::Result<SemVer, ManifestError> {
    SemVer::parse(text).map_err(|e| {
        manifest_err(
            name,
            None,
            RegistryError::new(ErrorKind::Schema, format!("`version` `{text}`: {e}")),
        )
    })
}

fn blob_matches(blob: &Blob, bytes: &[u8]) -> bool {
    bytes.len() as u64 == blob.size && trout_kernel::sha256_hex(bytes) == blob.sha256
}

enum ManifestCheck {
    /// The archive's `trout.toml` does not parse.
    Invalid(ManifestError),
    /// It parses but disagrees with the record.
    Mismatch(RegistryError),
}

/// Checks that the extracted manifest's name, version and dependency edges (as a set of
/// `(name, req)`) equal the record. Every dependency must be a registry dependency.
fn check_manifest(dir: &Path, record: &ReleaseRecord) -> std::result::Result<(), ManifestCheck> {
    let path = dir.join("trout.toml");
    let text = fs::read_to_string(&path).map_err(|e| {
        ManifestCheck::Mismatch(RegistryError::new(
            ErrorKind::Archive,
            format!("archive has no readable `trout.toml`: {e}"),
        ))
    })?;
    let m = TroutManifest::parse_toml(&text).map_err(ManifestCheck::Invalid)?;
    if !m.has_package {
        return Err(ManifestCheck::Mismatch(RegistryError::new(
            ErrorKind::Publish,
            "`name`: archive `trout.toml` has no `[package]` table",
        )));
    }
    if m.package_name != record.name {
        return Err(ManifestCheck::Mismatch(mismatch(
            "name",
            &record.name,
            &m.package_name,
        )));
    }
    if m.version != record.version {
        return Err(ManifestCheck::Mismatch(mismatch(
            "version",
            &record.version,
            &m.version,
        )));
    }
    let mut archive_edges = BTreeSet::new();
    for d in m.dependencies.values() {
        if !matches!(d.source, DependencySource::Registry { .. }) {
            return Err(ManifestCheck::Mismatch(RegistryError::new(
                ErrorKind::Publish,
                format!(
                    "`dependencies`: archive dependency `{}` is not a registry dependency",
                    d.alias
                ),
            )));
        }
        archive_edges.insert((
            d.target_package_name().to_string(),
            d.version.clone().unwrap_or_default(),
        ));
    }
    let record_edges: BTreeSet<(String, String)> = record
        .dependencies
        .iter()
        .map(|d| (d.name.clone(), d.req.clone()))
        .collect();
    if archive_edges != record_edges {
        return Err(ManifestCheck::Mismatch(mismatch(
            "dependencies",
            &format!("{record_edges:?}"),
            &format!("{archive_edges:?}"),
        )));
    }
    Ok(())
}

static UNIQUE: AtomicU64 = AtomicU64::new(0);

/// A name no other process or thread uses: pid, time and a counter.
fn unique_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = UNIQUE.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos}-{n}", std::process::id())
}

fn io_err(what: &str, path: &Path, e: std::io::Error) -> RegistryError {
    RegistryError::new(
        ErrorKind::State,
        format!("cannot {what} `{}`: {e}", path.display()),
    )
}

/// Writes through a temporary name in the same directory, then renames into place.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let Some(parent) = path.parent() else {
        return Err(io_err(
            "write",
            path,
            std::io::Error::other("no parent directory"),
        ));
    };
    fs::create_dir_all(parent).map_err(|e| io_err("create", parent, e))?;
    let tmp = parent.join(format!(".tmp-{}", unique_name()));
    let written = fs::write(&tmp, bytes)
        .map_err(|e| io_err("write", &tmp, e))
        .and_then(|()| fs::rename(&tmp, path).map_err(|e| io_err("rename into", path, e)));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// A uniquely named staging directory, removed when dropped unless promoted.
struct Staging {
    path: PathBuf,
}

impl Staging {
    fn create(staging_root: &Path) -> Result<Self> {
        fs::create_dir_all(staging_root).map_err(|e| io_err("create", staging_root, e))?;
        let path = staging_root.join(unique_name());
        fs::create_dir(&path).map_err(|e| io_err("create", &path, e))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// Renames the staging directory to `dest`, which becomes immutable cache content.
    fn promote(self, dest: &Path) -> Result<()> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| io_err("create", parent, e))?;
        }
        fs::rename(&self.path, dest).map_err(|e| io_err("promote into", dest, e))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// The exclusive `registry/.lock`, released when dropped.
struct CacheLock {
    path: PathBuf,
}

impl CacheLock {
    fn acquire(registry_dir: &Path) -> Result<Self> {
        fs::create_dir_all(registry_dir).map_err(|e| io_err("create", registry_dir, e))?;
        let path = registry_dir.join(".lock");
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => {
                    let _ = writeln!(f, "{}", std::process::id());
                    return Ok(Self { path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if is_stale(&path) {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    if Instant::now() >= deadline {
                        return Err(RegistryError::new(
                            ErrorKind::State,
                            format!(
                                "timed out waiting for the registry cache lock `{}`",
                                path.display()
                            ),
                        ));
                    }
                    std::thread::sleep(LOCK_POLL);
                }
                Err(e) => return Err(io_err("create lock", &path, e)),
            }
        }
    }
}

fn is_stale(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > LOCK_STALE_AFTER)
}

impl Drop for CacheLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
