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

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use trout_check::manifest::{DependencySource, ManifestError, TroutManifest};
use trout_check::pkg::mvs::RegistryPin;
use trout_check::pkg::registry::{
    DeclaredSurface, RegistryBackend, RegistryRelease, RegistryVersion,
};
use trout_check::pkg::semver::{SemVer, VersionReq};
use trout_check::pkg::source::{compute_tree_merkle_hash, validate_no_build_scripts};

use crate::archive::{ArchiveLimits, extract_tar};
use crate::client::{
    REGISTRY_PATH, RegistryClient, RegistryLockInput, VerifiedRelease, blob_rel_path,
};
use crate::encoding::{Clock, SystemClock, format_time, is_sha256_hex};
use crate::error::{ErrorKind, RegistryError, Result};
use crate::lock::{LockFile, unique_name};
use crate::model::{Blob, ReleaseRecord, RootDoc};
use crate::name::PackageName;
use crate::root::root_path;
use crate::state::StateDir;
use crate::transport::{Transport, validate_path};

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
    /// Configured offline: the client never uses the network.
    offline: bool,
    /// Whether the unreachable-origin warning has been printed.
    warned_cached: bool,
    /// Whether an offline run has reported the root its revocations come from.
    reported_root: bool,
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
    /// The client's verified state, read by [`RegistryConsumer::export_feed`].
    state: StateDir,
    /// The trusted root 1 and its signatures, the start of an exported root chain.
    anchor: (Vec<u8>, Vec<u8>),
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
        // An import holds the cache lock from before the state is loaded until it is
        // stored, so it works from the newest state any other client saved.
        let lock = match cfg.vendor_feed {
            Some(_) => Some(cache_lock(&registry_dir)?),
            None => None,
        };
        let mut client = RegistryClient::new(
            &registry_id,
            anchor_root,
            anchor_sig,
            origins,
            state.clone(),
            clock,
        )?;
        if let Some(feed) = &cfg.vendor_feed {
            client.import_from_dir(feed)?;
        }
        drop(lock);
        client.set_offline(cfg.offline);
        Ok(Self {
            inner: Mutex::new(Inner {
                client,
                offline: cfg.offline,
                warned_cached: false,
                reported_root: false,
                releases: HashMap::new(),
            }),
            registry_id,
            registry_dir,
            state,
            anchor: (anchor_root.to_vec(), anchor_sig.to_vec()),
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
        let prefixed = |m: ManifestError| ManifestError {
            code: m.code,
            message: format!("registry package `{name}` {version}: {}", m.message),
        };
        // Authenticate the full pin (both digests, revocation) even when the source is
        // cached: the cache directory name carries only 8 hex digits of the archive.
        let mut inner = self.inner();
        inner.report_offline_root();
        let record = inner.verified_record(name, version, pin).map_err(ctx)?;
        let dest = self
            .registry_dir
            .join("src")
            .join(format!("{name}-{version}-{}", &pin.archive_sha256[..8]));
        if dest.is_dir() {
            // Re-check the cached tree: it may have been changed locally, or another
            // archive may share the 8-hex directory name. Fail closed; never delete.
            let tree = compute_tree_merkle_hash(&dest).map_err(prefixed)?;
            if tree != record.source_tree_hash {
                return Err(ctx(RegistryError::new(
                    ErrorKind::Digest,
                    format!(
                        "cached source does not match `source_tree_hash`: the signed record has {}, `{}` has {tree}; remove that directory and retry",
                        record.source_tree_hash,
                        dest.display()
                    ),
                )));
            }
            return Ok(dest);
        }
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
        validate_no_build_scripts(staging.path(), name).map_err(prefixed)?;
        let tree = compute_tree_merkle_hash(staging.path()).map_err(prefixed)?;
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

/// One selected release a vendored feed carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedRelease {
    pub name: String,
    pub version: String,
    pub pin: RegistryPin,
}

impl<C: Clock + Send> RegistryConsumer<C> {
    /// Writes into `dest`, in feed layout, the verified metadata and blobs `releases` need
    /// offline: the root chain up to the newest verified root (root 1 is the trust
    /// anchor), `registry.json`, the version list of each package, each release record
    /// and Sigstore bundle, and each archive and declared proof bundle at its relative
    /// `blobs/sha256/<aa>/<hex>` path. Nothing else is written and nothing is fetched:
    /// every file comes from the verified state or the blob store. Whoever imports `dest`
    /// verifies all of it again from the anchor.
    pub fn export_feed(&self, dest: &Path, releases: &[FeedRelease]) -> Result<()> {
        let _lock = cache_lock(&self.registry_dir)?;
        let state = self.state.load()?;
        let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let (anchor_root, anchor_sig) = &self.anchor;
        files.insert(root_path(1), anchor_root.clone());
        files.insert(format!("{}.sig", root_path(1)), anchor_sig.clone());
        let mut signed = vec![REGISTRY_PATH.to_string()];
        signed.extend((2..=state.root_version).map(root_path));
        for rel in releases {
            if rel.pin.registry_id != self.registry_id {
                return Err(RegistryError::new(
                    ErrorKind::Substitution,
                    format!(
                        "`{}` {} is pinned to registry `{}`, not `{}`",
                        rel.name, rel.version, rel.pin.registry_id, self.registry_id
                    ),
                ));
            }
            let name = PackageName::parse(&rel.name)?;
            crate::name::validate_version(&rel.version)?;
            signed.push(name.index_path());
            let record_path = name.release_path(&rel.version);
            let bytes = self.verified(&record_path)?;
            if trout_kernel::sha256_hex(&bytes) != rel.pin.record_sha256 {
                return Err(RegistryError::new(
                    ErrorKind::Digest,
                    format!(
                        "verified `{record_path}` does not have the pinned `record_sha256` {}",
                        rel.pin.record_sha256
                    ),
                ));
            }
            let record = ReleaseRecord::parse(&bytes)?;
            if record.archive.sha256 != rel.pin.archive_sha256 {
                return Err(RegistryError::new(
                    ErrorKind::Digest,
                    format!(
                        "`{record_path}` does not have the pinned `archive_sha256` {}",
                        rel.pin.archive_sha256
                    ),
                ));
            }
            files.insert(record_path, bytes);
            let bundle_path = name.bundle_path(&rel.version);
            files.insert(bundle_path.clone(), self.verified(&bundle_path)?);
            for blob in std::iter::once(&record.archive).chain(&record.proof_manifest) {
                let path = format!("blobs/{}", blob_rel_path(&blob.sha256));
                files.insert(path, self.stored_blob(blob)?);
            }
        }
        for path in signed {
            let sig = format!("{path}.sig");
            files.insert(path.clone(), self.verified(&path)?);
            files.insert(sig.clone(), self.verified(&sig)?);
        }
        for (path, bytes) in &files {
            validate_path(path)?;
            write_atomic(&dest.join(path), bytes)?;
        }
        Ok(())
    }

    /// A document from the verified state, which must hold it.
    fn verified(&self, path: &str) -> Result<Vec<u8>> {
        self.state.read_verified(path)?.ok_or_else(|| {
            RegistryError::new(
                ErrorKind::State,
                format!("the registry cache has no verified `{path}`"),
            )
        })
    }

    /// A blob from the blob store or the verified state, checked against its record.
    fn stored_blob(&self, blob: &Blob) -> Result<Vec<u8>> {
        let rel = blob_rel_path(&blob.sha256);
        if let Ok(bytes) = fs::read(self.registry_dir.join("blobs").join(&rel))
            && blob_matches(blob, &bytes)
        {
            return Ok(bytes);
        }
        match self.state.read_verified(&format!("blobs/{rel}"))? {
            Some(bytes) if blob_matches(blob, &bytes) => Ok(bytes),
            _ => Err(RegistryError::new(
                ErrorKind::State,
                format!("the registry cache has no verified blob {}", blob.sha256),
            )),
        }
    }
}

impl<C: Clock> Inner<C> {
    /// Offline, revocation is known only as of the newest root available locally: says
    /// which, once per run, before the first registry package is used.
    fn report_offline_root(&mut self) {
        if !self.offline || self.reported_root {
            return;
        }
        self.reported_root = true;
        let root = self.client.root();
        eprintln!(
            "revocations as of root {} ({})",
            root.version,
            format_time(root.expires)
        );
    }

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
        self.verify_locked_or_cached(&lock).map_err(|e| {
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

    /// `verify_locked`, falling back to the verified local state when every origin is
    /// unreachable, so a locked build from a warm cache survives a dead origin.
    ///
    /// Only a transport failure falls back, and the fallback still enforces expiry: the
    /// cached root, `registry.json` and version list must all be unexpired, so a network
    /// attacker cannot freeze revocation status past the metadata's lifetime. Expired
    /// cached metadata needs an explicit `--offline`. Integrity errors (digest, signature,
    /// revocation) never fall back. If nothing is cached, the transport error is reported.
    fn verify_locked_or_cached(&mut self, lock: &RegistryLockInput) -> Result<VerifiedRelease> {
        let unreachable = match self.client.verify_locked(lock) {
            Err(e) if e.kind == ErrorKind::Transport && !self.offline => e,
            other => return other,
        };
        self.client.set_cached_only(true);
        let cached = self.client.verify_locked(lock);
        self.client.set_cached_only(false);
        match cached {
            Ok(rel) => {
                if !self.warned_cached {
                    self.warned_cached = true;
                    eprintln!(
                        "warning: registry `{}` is unreachable; using cached metadata verified under root version {}; revocation status could not be refreshed",
                        self.client.registry_id(),
                        rel.root_version
                    );
                }
                Ok(rel)
            }
            Err(c) if c.kind == ErrorKind::Expired => Err(RegistryError::new(
                unreachable.kind,
                format!(
                    "{}; the cached metadata cannot be used because it has expired ({}); use --offline to build from cached metadata",
                    unreachable.message, c.message
                ),
            )),
            Err(c) if c.kind == ErrorKind::NotFound => Err(unreachable),
            Err(c) => Err(c),
        }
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
        inner.report_offline_root();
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
            source_tree_hash: record.source_tree_hash.clone(),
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
        let _lock = cache_lock(&self.registry_dir).map_err(ctx)?;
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
        let same_registry = matches!(
            &d.source,
            DependencySource::Registry { registry_id } if *registry_id == record.registry_id
        );
        if !same_registry {
            return Err(ManifestCheck::Mismatch(RegistryError::new(
                ErrorKind::Publish,
                format!(
                    "`dependencies`: archive dependency `{}` is not a dependency on registry `{}`",
                    d.alias, record.registry_id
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

    /// Renames the staging directory to `dest`, which becomes immutable cache content. If
    /// another process already promoted the same content there, staging is discarded.
    fn promote(self, dest: &Path) -> Result<()> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| io_err("create", parent, e))?;
        }
        match fs::rename(&self.path, dest) {
            Ok(()) => Ok(()),
            Err(_) if dest.is_dir() => Ok(()),
            Err(e) => Err(io_err("promote into", dest, e)),
        }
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
fn cache_lock(registry_dir: &Path) -> Result<LockFile> {
    LockFile::acquire(&registry_dir.join(".lock"))
}
