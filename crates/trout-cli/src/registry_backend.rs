//! The `trout:public` registry backend the CLI resolves with: the embedded trust anchor,
//! origin selection, and the record comparison every command runs on registry packages.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use trout_check::ManifestError;
use trout_check::pkg::registry::{DeclaredSurface, RegistryBackend};
use trout_check::pkg::source::global_cache_dir;
use trout_check::{ResolveOptions, ResolvedPackage};
use trout_registry::consume::{ConsumeConfig, RegistryConsumer};
use trout_registry::summary::own_surface;
use trout_registry::transport::{CurlTransport, DirTransport, Transport};

/// The `trout:public` trust anchor: root version 1 and its signatures.
const ANCHOR_ROOT: &[u8] = include_bytes!("../../../registry/trout-public/1.root.json");
const ANCHOR_SIG: &[u8] = include_bytes!("../../../registry/trout-public/1.root.json.sig");

/// Where `trout:public` is served unless `TROUT_REGISTRY_ORIGIN` names another origin.
pub const DEFAULT_ORIGIN: &str = "https://petal-labs.github.io/trout-index/";

/// `TROUT_REGISTRY_ORIGIN`: an `https://` URL, or a local feed directory.
const ORIGIN_ENV: &str = "TROUT_REGISTRY_ORIGIN";

/// `TROUT_REGISTRY_ANCHOR_DIR`: a directory holding `1.root.json` and `1.root.json.sig`
/// to trust instead of the embedded anchor. Debug builds only, for fixture registries.
#[cfg(debug_assertions)]
const ANCHOR_DIR_ENV: &str = "TROUT_REGISTRY_ANCHOR_DIR";

/// Whether this build honors `TROUT_REGISTRY_ANCHOR_DIR`. Release builds always trust the
/// embedded anchor.
pub fn anchor_override_allowed() -> bool {
    cfg!(debug_assertions)
}

/// The registry backend for `trout:public`, keeping its state, blobs and sources under
/// `<cache_dir>/registry/`. Offline, only verified local state and the blob store are
/// used. A vendored feed is imported first.
pub fn registry_backend(
    cache_dir: &Path,
    offline: bool,
    vendor_feed: Option<&Path>,
) -> Result<Arc<dyn RegistryBackend>, String> {
    let (root, sig) = anchor()?;
    let origins = if offline {
        Vec::new()
    } else {
        vec![origin(std::env::var(ORIGIN_ENV).ok().as_deref())?]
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
    )
    .map_err(|e| format!("cannot open registry `trout:public`: {e}"))?;
    Ok(Arc::new(consumer))
}

/// Sets `opts.registry` to the `trout:public` backend, in `opts.cache_dir` or the global
/// cache directory, unless a backend is already set.
pub fn with_registry(opts: &mut ResolveOptions) -> Result<(), String> {
    if opts.registry.is_none() {
        let cache: PathBuf = opts
            .cache_dir
            .clone()
            .unwrap_or_else(|| global_cache_dir(None));
        opts.registry = Some(registry_backend(&cache, opts.offline, None)?);
    }
    Ok(())
}

/// Compares every resolved registry package with its signed release record.
pub fn compare_registry_packages(
    packages: &BTreeMap<String, ResolvedPackage>,
) -> Result<(), ManifestError> {
    for pkg in packages.values() {
        if let (Some(_), Some(declared)) = (&pkg.registry, &pkg.declared) {
            compare_with_record(&pkg.name, &pkg.root_dir, declared)?;
        }
    }
    Ok(())
}

/// E0176 unless the `effects`, `ffi` and `unverified` the package's own code declares
/// (recomputed from the source in `dir`) equal what its release record declares.
pub fn compare_with_record(
    pkg: &str,
    dir: &Path,
    declared: &DeclaredSurface,
) -> Result<(), ManifestError> {
    let local = own_surface(dir).map_err(|e| ManifestError {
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
fn origin(value: Option<&str>) -> Result<Box<dyn Transport>, String> {
    let value = value.filter(|v| !v.is_empty()).unwrap_or(DEFAULT_ORIGIN);
    if value.starts_with("https://") {
        let t = CurlTransport::new(value).map_err(|e| format!("{ORIGIN_ENV}: {e}"))?;
        return Ok(Box::new(t));
    }
    if value.starts_with("http://") {
        return Err(format!(
            "{ORIGIN_ENV}: `{value}` is not allowed: a registry origin must use https:// or be a local directory"
        ));
    }
    Ok(Box::new(DirTransport::new(value)))
}

/// A root document and its signatures.
type Anchor = (Vec<u8>, Vec<u8>);

/// The root and signature to trust: the embedded anchor, or in a debug build the files in
/// `TROUT_REGISTRY_ANCHOR_DIR` when it is set.
fn anchor() -> Result<Anchor, String> {
    if anchor_override_allowed()
        && let Some(overridden) = anchor_override()
    {
        return overridden;
    }
    Ok((ANCHOR_ROOT.to_vec(), ANCHOR_SIG.to_vec()))
}

#[cfg(debug_assertions)]
fn anchor_override() -> Option<Result<Anchor, String>> {
    let dir = std::env::var_os(ANCHOR_DIR_ENV).filter(|d| !d.is_empty())?;
    let dir = Path::new(&dir);
    let read = |name: &str| {
        let path = dir.join(name);
        std::fs::read(&path)
            .map_err(|e| format!("{ANCHOR_DIR_ENV}: cannot read `{}`: {e}", path.display()))
    };
    Some(read("1.root.json").and_then(|root| Ok((root, read("1.root.json.sig")?))))
}

#[cfg(not(debug_assertions))]
fn anchor_override() -> Option<Result<Anchor, String>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_override_only_in_debug() {
        assert_eq!(anchor_override_allowed(), cfg!(debug_assertions));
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
        let err = origin(Some("http://mirror.example/")).err().unwrap();
        assert!(err.contains("https://"), "{err}");
    }
}
