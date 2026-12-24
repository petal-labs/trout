//! The `trout:public` registry backend the CLI resolves with: the embedded trust anchor,
//! origin selection, and the record comparison every command runs on registry packages.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use trout_check::ManifestError;
use trout_check::pkg::locate_workspace;
use trout_check::pkg::mvs::RegistryPin;
use trout_check::pkg::registry::{
    DeclaredSurface, RegistryBackend, RegistryRelease, RegistryVersion,
};
use trout_check::pkg::semver::SemVer;
use trout_check::pkg::source::global_cache_dir;
use trout_check::{ResolveOptions, ResolvedPackage};
use trout_registry::consume::{ConsumeConfig, FeedRelease, RegistryConsumer};
use trout_registry::summary::own_surface_with;
use trout_registry::transport::{CurlTransport, DirTransport, Transport};
use trout_registry::{ErrorKind, RegistryError};

/// The `trout:public` trust anchor: root version 1 and its signatures.
const ANCHOR_ROOT: &[u8] = include_bytes!("../../../registry/trout-public/1.root.json");
const ANCHOR_SIG: &[u8] = include_bytes!("../../../registry/trout-public/1.root.json.sig");

/// Where `trout:public` is served unless `TROUT_REGISTRY_ORIGIN` names another origin.
pub const DEFAULT_ORIGIN: &str = "https://petal-labs.github.io/trout-index/";

/// `TROUT_REGISTRY_ORIGIN`: an `https://` URL, or a local feed directory.
pub const ORIGIN_ENV: &str = "TROUT_REGISTRY_ORIGIN";

/// `TROUT_REGISTRY_ANCHOR_DIR`: a directory holding `1.root.json` and `1.root.json.sig`
/// to trust instead of the embedded anchor. Debug builds only, for fixture registries.
#[cfg(debug_assertions)]
const ANCHOR_DIR_ENV: &str = "TROUT_REGISTRY_ANCHOR_DIR";

/// Whether this build honors `TROUT_REGISTRY_ANCHOR_DIR`. Release builds always trust the
/// embedded anchor.
pub fn anchor_override_allowed() -> bool {
    cfg!(debug_assertions)
}

/// Where `trout vendor` puts the signed `trout:public` metadata, relative to the vendor
/// directory: a feed an offline run imports.
pub const VENDOR_FEED: &str = "registry/trout-public";

/// The registry backend for `trout:public`, keeping its state, blobs and sources under
/// `<cache_dir>/registry/`. Offline, only verified local state and the blob store are
/// used. A vendored feed is imported first.
///
/// The backend opens on its first call, so a workspace without registry dependencies
/// never reads the registry cache or the origin setting; opening errors (a refused
/// `TROUT_REGISTRY_ORIGIN`, an unreadable anchor or cache state, a vendored feed that
/// does not verify) are reported then.
pub fn registry_backend(
    cache_dir: &Path,
    offline: bool,
    vendor_feed: Option<&Path>,
) -> Arc<LazyRegistry> {
    Arc::new(LazyRegistry {
        cache_dir: cache_dir.to_path_buf(),
        offline,
        vendor_feed: vendor_feed.map(Path::to_path_buf),
        feed_origin: None,
        backend: OnceLock::new(),
    })
}

/// The registry backend for `trout:public` whose only origin is the feed directory
/// `feed` (such as the index's checked-out `feed/`), keeping its state in `cache_dir`.
/// `TROUT_REGISTRY_ORIGIN` is never read and the network is never used: a directory
/// origin cannot reach it. Opens on its first call, like [`registry_backend`].
pub fn feed_registry(cache_dir: &Path, feed: &Path) -> Arc<LazyRegistry> {
    Arc::new(LazyRegistry {
        cache_dir: cache_dir.to_path_buf(),
        offline: false,
        vendor_feed: None,
        feed_origin: Some(feed.to_path_buf()),
        backend: OnceLock::new(),
    })
}

fn open(
    cache_dir: &Path,
    offline: bool,
    vendor_feed: Option<&Path>,
    feed_origin: Option<&Path>,
) -> Result<Arc<RegistryConsumer>, RegistryError> {
    let (root, sig) = anchor()?;
    let origins: Vec<Box<dyn Transport>> = match feed_origin {
        _ if offline => Vec::new(),
        Some(feed) => vec![Box::new(DirTransport::new(feed))],
        None => vec![origin(std::env::var(ORIGIN_ENV).ok().as_deref())?],
    };
    let consumer = RegistryConsumer::new(
        &root,
        &sig,
        ConsumeConfig {
            cache_dir: cache_dir.to_path_buf(),
            origins,
            offline,
            vendor_feed: vendor_feed.map(Path::to_path_buf),
        },
    )?;
    Ok(Arc::new(consumer))
}

/// Sets `opts.registry` to [`lazy_registry`] for the workspace of `manifest`, unless a
/// backend is already set.
pub fn with_registry(opts: &mut ResolveOptions, manifest: &Path) {
    if opts.registry.is_none() {
        opts.registry = Some(lazy_registry(opts, manifest));
    }
}

/// The `trout:public` backend for resolving the workspace of `manifest` with `opts`: in
/// `opts.cache_dir` or the global cache directory. With `opts.offline`, the workspace's
/// vendored feed (`vendor/registry/trout-public/`), if any, is imported first.
pub fn lazy_registry(opts: &ResolveOptions, manifest: &Path) -> Arc<LazyRegistry> {
    let cache = opts
        .cache_dir
        .clone()
        .unwrap_or_else(|| global_cache_dir(None));
    let feed = opts.offline.then(|| vendored_feed(manifest)).flatten();
    registry_backend(&cache, opts.offline, feed.as_deref())
}

/// The vendored feed of the workspace `manifest` belongs to, if it has one.
fn vendored_feed(manifest: &Path) -> Option<PathBuf> {
    let (_, root) = locate_workspace(manifest).ok()?;
    let feed = root.join("vendor").join(VENDOR_FEED);
    feed.is_dir().then_some(feed)
}

/// A `trout:public` backend opened on the first call.
pub struct LazyRegistry {
    cache_dir: PathBuf,
    offline: bool,
    vendor_feed: Option<PathBuf>,
    /// The only origin, a feed directory; `None` for the configured origin.
    feed_origin: Option<PathBuf>,
    backend: OnceLock<Result<Arc<RegistryConsumer>, ManifestError>>,
}

impl LazyRegistry {
    fn get(&self) -> Result<&Arc<RegistryConsumer>, ManifestError> {
        self.backend
            .get_or_init(|| {
                open(
                    &self.cache_dir,
                    self.offline,
                    self.vendor_feed.as_deref(),
                    self.feed_origin.as_deref(),
                )
                .map_err(|e| ManifestError {
                    code: e.code(),
                    message: format!("cannot open registry `trout:public`: {}", e.message),
                })
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Writes the signed metadata and blobs `releases` need offline into `dest`, in feed
    /// layout (see [`RegistryConsumer::export_feed`]).
    pub fn export_feed(&self, dest: &Path, releases: &[FeedRelease]) -> Result<(), String> {
        self.get()
            .map_err(|e| e.to_string())?
            .export_feed(dest, releases)
            .map_err(|e| {
                format!(
                    "[{}] cannot vendor registry metadata: {}",
                    e.code(),
                    e.message
                )
            })
    }
}

impl RegistryBackend for LazyRegistry {
    fn versions(
        &self,
        registry_id: &str,
        name: &str,
    ) -> Result<Vec<RegistryVersion>, ManifestError> {
        self.get()?.versions(registry_id, name)
    }

    fn release(
        &self,
        registry_id: &str,
        name: &str,
        version: &SemVer,
        locked: Option<&RegistryPin>,
    ) -> Result<RegistryRelease, ManifestError> {
        self.get()?.release(registry_id, name, version, locked)
    }

    fn materialize(
        &self,
        name: &str,
        version: &SemVer,
        pin: &RegistryPin,
    ) -> Result<PathBuf, ManifestError> {
        self.get()?.materialize(name, version, pin)
    }
}

/// Compares every resolved registry package with its signed release record. Each
/// package's own registry dependencies are loaded through `registry`, pinned to exactly
/// the releases this resolution selected. A registry package with no record surface
/// fails (E0176): the comparison is never skipped. The packages load with `cache_dir` as
/// their cache (the global cache directory when `None`).
pub fn compare_registry_packages(
    packages: &BTreeMap<String, ResolvedPackage>,
    registry: Option<&Arc<dyn RegistryBackend>>,
    cache_dir: Option<&Path>,
) -> Result<(), ManifestError> {
    let pins: BTreeMap<String, (SemVer, RegistryPin)> = packages
        .values()
        .filter_map(|p| Some((p.name.clone(), (p.version.clone(), p.registry.clone()?))))
        .collect();
    for pkg in packages.values() {
        if pkg.registry.is_none() {
            continue;
        }
        let Some(declared) = &pkg.declared else {
            return Err(ManifestError {
                code: "E0176",
                message: format!(
                    "registry package `{}` has no signed record surface to compare its `effects`, `ffi` and `unverified` with",
                    pkg.name
                ),
            });
        };
        compare_with_record(
            &pkg.name,
            &pkg.root_dir,
            declared,
            registry.cloned(),
            &pins,
            cache_dir,
        )?;
    }
    Ok(())
}

/// E0176 unless the `effects`, `ffi` and `unverified` the package's own code declares
/// (recomputed from the source in `dir`, its registry dependencies served by `registry`
/// at the releases in `pins`, with `cache_dir` as its cache) equal what its release record
/// declares.
pub fn compare_with_record(
    pkg: &str,
    dir: &Path,
    declared: &DeclaredSurface,
    registry: Option<Arc<dyn RegistryBackend>>,
    pins: &BTreeMap<String, (SemVer, RegistryPin)>,
    cache_dir: Option<&Path>,
) -> Result<(), ManifestError> {
    let local =
        own_surface_with(dir, registry, pins.clone(), cache_dir).map_err(|e| ManifestError {
            code: e.code(),
            message: format!(
                "registry package `{pkg}`: cannot derive its effect summary from `{}`: {}",
                dir.display(),
                e.message
            ),
        })?;
    for (field, record, source) in [
        ("effects", &declared.effects, &local.effects),
        ("ffi", &declared.ffi, &local.ffi),
        ("unverified", &declared.unverified, &local.unverified),
    ] {
        if sorted(record) != sorted(source) {
            return Err(ManifestError {
                code: "E0176",
                message: format!(
                    "registry package `{pkg}`: `{field}` in the signed record is {}, but the package source declares {}",
                    list(record),
                    list(source)
                ),
            });
        }
    }
    Ok(())
}

fn sorted(v: &[String]) -> Vec<&str> {
    let mut out: Vec<&str> = v.iter().map(String::as_str).collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn list(v: &[String]) -> String {
    format!("[{}]", sorted(v).join(", "))
}

/// The origin named by `TROUT_REGISTRY_ORIGIN`, or the default origin when unset or empty.
/// URL schemes are matched case-insensitively.
fn origin(value: Option<&str>) -> Result<Box<dyn Transport>, RegistryError> {
    let value = value.filter(|v| !v.is_empty()).unwrap_or(DEFAULT_ORIGIN);
    if let Some(rest) = strip_scheme(value, "https://") {
        let t = CurlTransport::new(&format!("https://{rest}"))
            .map_err(|e| RegistryError::new(e.kind, format!("{ORIGIN_ENV}: {}", e.message)))?;
        return Ok(Box::new(t));
    }
    if strip_scheme(value, "http://").is_some() {
        return Err(RegistryError::new(
            ErrorKind::Transport,
            format!(
                "{ORIGIN_ENV}: `{value}` is not allowed: a registry origin must use https:// or be a local directory"
            ),
        ));
    }
    Ok(Box::new(DirTransport::new(value)))
}

fn strip_scheme<'a>(value: &'a str, scheme: &str) -> Option<&'a str> {
    let head = value.get(..scheme.len())?;
    head.eq_ignore_ascii_case(scheme)
        .then(|| &value[scheme.len()..])
}

/// A root document and its signatures.
type Anchor = (Vec<u8>, Vec<u8>);

/// The root and signature to trust: the embedded anchor, or in a debug build the files in
/// `TROUT_REGISTRY_ANCHOR_DIR` when it is set.
fn anchor() -> Result<Anchor, RegistryError> {
    if anchor_override_allowed()
        && let Some(overridden) = anchor_override()
    {
        return overridden;
    }
    Ok((ANCHOR_ROOT.to_vec(), ANCHOR_SIG.to_vec()))
}

#[cfg(debug_assertions)]
fn anchor_override() -> Option<Result<Anchor, RegistryError>> {
    let dir = std::env::var_os(ANCHOR_DIR_ENV).filter(|d| !d.is_empty())?;
    let dir = Path::new(&dir);
    let read = |name: &str| {
        let path = dir.join(name);
        std::fs::read(&path).map_err(|e| {
            RegistryError::new(
                ErrorKind::State,
                format!("{ANCHOR_DIR_ENV}: cannot read `{}`: {e}", path.display()),
            )
        })
    };
    Some(read("1.root.json").and_then(|root| Ok((root, read("1.root.json.sig")?))))
}

#[cfg(not(debug_assertions))]
fn anchor_override() -> Option<Result<Anchor, RegistryError>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Set in the child process that checks `anchor()` under a real environment variable.
    const CHILD_ENV: &str = "TROUT_CLI_ANCHOR_TEST_CHILD";
    const TEST_NAME: &str = "registry_backend::tests::anchor_dir_env_is_honored_only_in_debug";

    /// Runs itself in a child process with `TROUT_REGISTRY_ANCHOR_DIR` set (the environment
    /// cannot be changed in process without `unsafe`). The child asserts that `anchor()`
    /// returns the override in a debug build and the embedded anchor in a release build.
    #[test]
    fn anchor_dir_env_is_honored_only_in_debug() {
        if std::env::var_os(CHILD_ENV).is_some() {
            let (root, sig) = anchor().expect("anchor");
            if cfg!(debug_assertions) {
                assert_eq!(root, b"fixture root");
                assert_eq!(sig, b"fixture sig");
                eprintln!("anchor(): override bytes from TROUT_REGISTRY_ANCHOR_DIR (debug)");
            } else {
                assert_eq!(root, ANCHOR_ROOT);
                assert_eq!(sig, ANCHOR_SIG);
                eprintln!("anchor(): embedded trout:public bytes (release)");
            }
            assert_eq!(anchor_override_allowed(), cfg!(debug_assertions));
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("trout-cli-anchor-override-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("1.root.json"), b"fixture root").unwrap();
        std::fs::write(dir.join("1.root.json.sig"), b"fixture sig").unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([TEST_NAME, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD_ENV, "1")
            .env("TROUT_REGISTRY_ANCHOR_DIR", &dir)
            .output()
            .expect("re-run the test binary");
        let _ = std::fs::remove_dir_all(&dir);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        eprintln!("{stderr}");
        assert!(out.status.success(), "child failed:\n{stdout}\n{stderr}");
        assert!(
            stdout.contains("1 passed"),
            "child did not run the test:\n{stdout}"
        );
    }

    #[test]
    fn embedded_anchor_opens_offline() {
        let cache =
            std::env::temp_dir().join(format!("trout-cli-registry-backend-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache);
        let (root, sig) = (ANCHOR_ROOT.to_vec(), ANCHOR_SIG.to_vec());
        RegistryConsumer::new(
            &root,
            &sig,
            ConsumeConfig {
                cache_dir: cache.clone(),
                origins: Vec::new(),
                offline: true,
                vendor_feed: None,
            },
        )
        .expect("the embedded trout:public anchor verifies");
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn registry_package_without_record_surface_fails_closed() {
        let pkg = ResolvedPackage {
            name: "trout-http".into(),
            version: SemVer::parse("0.3.0").unwrap(),
            root_dir: PathBuf::from("/nonexistent"),
            manifest: trout_check::TroutManifest::default(),
            is_workspace_member: false,
            source_label: "registry+trout:public".into(),
            rel_path: None,
            rev: None,
            tag: None,
            source_hash: String::new(),
            spec_closure_hash: String::new(),
            proof_bundle_hash: None,
            allow_effects: vec![],
            trusted: false,
            dep_aliases: BTreeMap::new(),
            dependencies: vec![],
            registry: Some(RegistryPin {
                registry_id: "trout:public".into(),
                record_sha256: "a".repeat(64),
                archive_sha256: "b".repeat(64),
            }),
            declared: None,
        };
        let packages = BTreeMap::from([(pkg.name.clone(), pkg)]);
        let err = compare_registry_packages(&packages, None, None).unwrap_err();
        assert_eq!(err.code, "E0176", "{err}");
        assert!(err.message.contains("`trout-http`"), "{err}");
        assert!(
            err.message.contains("has no signed record surface"),
            "{err}"
        );
    }

    #[test]
    fn origin_selection() {
        assert_eq!(origin(None).unwrap().origin(), DEFAULT_ORIGIN);
        assert_eq!(origin(Some("")).unwrap().origin(), DEFAULT_ORIGIN);
        assert_eq!(
            origin(Some("https://mirror.example/feed"))
                .unwrap()
                .origin(),
            "https://mirror.example/feed/"
        );
        assert!(
            origin(Some("/srv/feed"))
                .unwrap()
                .origin()
                .starts_with("file://")
        );
        assert_eq!(
            origin(Some("HTTPS://Mirror.example/feed"))
                .unwrap()
                .origin(),
            "https://Mirror.example/feed/"
        );
        for refused in [
            "http://mirror.example/",
            "HTTP://mirror.example/",
            "Http://x",
        ] {
            let err = origin(Some(refused)).err().unwrap();
            assert_eq!(err.code(), "E0517", "{refused}");
            assert!(err.message.contains("https://"), "{err}");
        }
    }
}
