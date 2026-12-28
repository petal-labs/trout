use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use trout_check::TargetProfile;
use trout_llvm::{
    CrossLinkConfig, LinkInputs, LlvmError, LtoMode, NativeEntry, compile_entry_object_for_target,
    discover_lld_for_target, link_native, link_native_for_target,
};
use trout_mir::{MirModule, MirType};

const ENTRY_C: &str = include_str!("../../trout-rt-abi/entry.c");

#[derive(Debug, Clone, Default)]
pub struct CrossBuildOptions {
    pub sysroot: Option<PathBuf>,
    pub runtime_archive: Option<PathBuf>,
    pub linker: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ResolvedTargetLink {
    pub runtime_archive: Option<PathBuf>,
    pub link_libs: String,
    pub cross: CrossLinkConfig,
}

#[derive(Debug, Clone)]
pub struct InstalledSysrootInfo {
    pub triple: String,
    pub root: PathBuf,
    pub has_runtime: bool,
    pub has_sysroot: bool,
}

fn triple_env_suffix(triple: &str) -> String {
    triple
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

pub fn trout_home_dir() -> Option<PathBuf> {
    if let Some(h) = env::var_os("TROUT_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(h));
    }
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(|h| PathBuf::from(h).join(".trout"))
}

pub fn default_sysroot_dir(triple: &str) -> Option<PathBuf> {
    Some(trout_home_dir()?.join("sysroots").join(triple))
}

pub fn list_installed_sysroots() -> Vec<InstalledSysrootInfo> {
    let Some(base) = trout_home_dir().map(|h| h.join("sysroots")) else {
        return Vec::new();
    };
    let Ok(rd) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let root = entry.path();
        if !root.is_dir() {
            continue;
        }
        let Some(triple) = root.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let has_runtime =
            root.join("lib/libtrout_rt.a").is_file() || root.join("libtrout_rt.a").is_file();
        let has_sysroot = root.join("sysroot").is_dir()
            || root.join("usr").is_dir()
            || (triple != TargetProfile::WASM32_UNKNOWN.triple && root.join("lib").is_dir());
        out.push(InstalledSysrootInfo {
            triple: triple.to_string(),
            root,
            has_runtime,
            has_sysroot,
        });
    }
    out.sort_by(|a, b| a.triple.cmp(&b.triple));
    out
}

fn default_link_libs(target: TargetProfile) -> &'static str {
    if target.is_freestanding_wasm() {
        ""
    } else if target.is_wasi() {
        "-lc"
    } else if target == TargetProfile::MACOS_ARM64 {
        "-liconv -lSystem -lc -lm"
    } else {
        "-lgcc_s -lutil -lrt -lpthread -lm -ldl -lc"
    }
}

pub fn wasm_backend(
    target: TargetProfile,
    explicit_backend: Option<&str>,
) -> Result<Option<&'static str>, String> {
    if !target.is_wasm() {
        return Ok(None);
    }
    match explicit_backend {
        None | Some("llvm") => Ok(Some("llvm")),
        Some("cranelift") => Err(
            "Cranelift does not support WebAssembly targets; use --backend llvm or omit --backend"
                .into(),
        ),
        Some(other) => Err(format!(
            "unknown backend `{other}` (expected `llvm` for WebAssembly)"
        )),
    }
}

pub fn requires_target_runtime(target: TargetProfile, mir: &MirModule) -> bool {
    !target.is_freestanding_wasm()
        || mir
            .extern_fns
            .iter()
            .any(|f| f.name.starts_with("trout_rt_"))
}

fn rust_wasi_sysroot() -> Option<PathBuf> {
    let output = std::process::Command::new("rustc")
        .args([
            "--target",
            TargetProfile::WASM32_WASIP1.triple,
            "--print",
            "target-libdir",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let root = Path::new(std::str::from_utf8(&output.stdout).ok()?.trim()).join("self-contained");
    root.join("libc.a").is_file().then_some(root)
}

/// Resolve the target linker and only the libraries needed by this module.
pub fn resolve_cross_target_link(
    target: TargetProfile,
    opts: &CrossBuildOptions,
    runtime_required: bool,
) -> Result<ResolvedTargetLink, String> {
    let suffix = triple_env_suffix(target.triple);
    let setting = |name: &str| {
        env::var_os(format!("{name}_{suffix}"))
            .filter(|v| !v.is_empty())
            .or_else(|| {
                if target.is_wasm() {
                    None
                } else {
                    env::var_os(name).filter(|v| !v.is_empty())
                }
            })
            .map(PathBuf::from)
    };
    let installed = default_sysroot_dir(target.triple).filter(|p| p.is_dir());
    let base = opts
        .sysroot
        .clone()
        .or_else(|| setting("TROUT_SYSROOT"))
        .or_else(|| installed.clone());
    let sysroot = if target.is_freestanding_wasm() {
        None
    } else {
        let root = base.clone()
            .or_else(|| target.is_wasi().then(rust_wasi_sysroot).flatten())
            .ok_or_else(|| format!("binary linking for {} requires a target sysroot (pass `--sysroot DIR`, set `TROUT_SYSROOT_{suffix}`, or run `trout setup sysroot {} ...`)", target.triple, target.triple))?;
        if !root.is_dir() {
            return Err(format!(
                "binary link sysroot `{}` does not exist or is not a directory",
                root.display()
            ));
        }
        let bundled = root.join("sysroot");
        Some(if bundled.is_dir() { bundled } else { root })
    };

    let runtime_archive = if runtime_required {
        let path = opts.runtime_archive.clone().or_else(|| setting("TROUT_RUNTIME_ARCHIVE"))
            .or_else(|| {
                base.iter().chain(installed.iter()).chain(sysroot.iter())
                    .flat_map(|dir| [dir.join("lib/libtrout_rt.a"), dir.join("libtrout_rt.a")])
                    .find(|path| path.is_file())
            })
            .ok_or_else(|| format!("binary linking for {} requires its libtrout_rt.a (pass `--runtime-archive PATH`, set `TROUT_RUNTIME_ARCHIVE_{suffix}`, or run `trout setup sysroot {} ...`)", target.triple, target.triple))?;
        if !path.is_file() {
            return Err(format!(
                "binary link runtime archive `{}` does not exist",
                path.display()
            ));
        }
        Some(path)
    } else {
        None
    };

    let linker = opts.linker.clone().or_else(|| setting("TROUT_LINKER"));
    if let Some(path) = &linker {
        if !path.is_file() {
            return Err(format!(
                "binary link `--linker` path `{}` does not exist",
                path.display()
            ));
        }
    } else if discover_lld_for_target(target).is_none() {
        let tool = if target.is_wasm() {
            "wasm-ld or rust-lld"
        } else {
            "lld (ld.lld/ld64.lld)"
        };
        return Err(format!(
            "binary linking for {} requires {tool}; install lld or pass `--linker PATH`",
            target.triple
        ));
    }

    let rt_parent = runtime_archive.as_deref().and_then(Path::parent);
    let link_libs = base
        .iter()
        .flat_map(|p| [p.join("link-libs.txt"), p.join("lib/link-libs.txt")])
        .chain(
            rt_parent
                .into_iter()
                .chain(rt_parent.and_then(Path::parent))
                .map(|p| p.join("link-libs.txt")),
        )
        .find_map(|p| fs::read_to_string(p).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_link_libs(target).to_owned());
    Ok(ResolvedTargetLink {
        runtime_archive,
        link_libs,
        cross: CrossLinkConfig { sysroot, linker },
    })
}

/// Returns `<cache_root>/runtime/<sha256_hex>/libtrout_rt.a`, writing `bytes` there first
/// unless a file of the same length is already present. `sha256_hex` is the SHA-256 of `bytes`.
/// The write goes to a unique temporary file that is renamed into place, so concurrent
/// builds never observe a partial archive.
pub fn cached_runtime_archive(
    bytes: &[u8],
    sha256_hex: &str,
    cache_root: &Path,
) -> io::Result<PathBuf> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = cache_root.join("runtime").join(sha256_hex);
    let path = dir.join("libtrout_rt.a");
    if fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() == bytes.len() as u64) {
        return Ok(path);
    }
    fs::create_dir_all(&dir)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp = dir.join(format!(
        ".tmp-{}-{nanos}-{}",
        process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let written = fs::write(&tmp, bytes).and_then(|()| fs::rename(&tmp, &path));
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    prune_runtime_cache(&cache_root.join("runtime"), sha256_hex, SystemTime::now());
    Ok(path)
}

/// Directories of other runtime builds untouched for this long are removed. The margin keeps
/// a different trout version that is linking right now safe.
const STALE_RUNTIME_DIR: Duration = Duration::from_secs(24 * 60 * 60);
/// Temporary files older than this belong to a build that died mid-write.
const STALE_RUNTIME_TMP: Duration = Duration::from_secs(60 * 60);

/// Best-effort cleanup of `runtime/`: drops stale sibling hash directories and stale
/// `.tmp-*` files. Every error is ignored, and the `current` hash directory is never removed.
fn prune_runtime_cache(runtime: &Path, current: &str, now: SystemTime) {
    let age = |path: &Path| {
        fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
    };
    let Ok(entries) = fs::read_dir(runtime) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if name != current && age(&path).is_some_and(|a| a > STALE_RUNTIME_DIR) {
                let _ = fs::remove_dir_all(&path);
                continue;
            }
            if let Ok(inner) = fs::read_dir(&path) {
                for file in inner.flatten() {
                    let file = file.path();
                    if is_tmp(&file) && age(&file).is_some_and(|a| a > STALE_RUNTIME_TMP) {
                        let _ = fs::remove_file(&file);
                    }
                }
            }
        } else if is_tmp(&path) && age(&path).is_some_and(|a| a > STALE_RUNTIME_TMP) {
            let _ = fs::remove_file(&path);
        }
    }
}

fn is_tmp(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with(".tmp-"))
}

pub fn link_program(
    ret: MirType,
    obj: &[u8],
    lto: LtoMode,
    opt: &str,
    strip: bool,
    bin: &Path,
    dir: &Path,
) -> Result<(), LlvmError> {
    let entry: &[u8] = match ret {
        MirType::Unit => include_bytes!(concat!(env!("OUT_DIR"), "/main-unit.o")),
        MirType::I64 | MirType::Bool => include_bytes!(concat!(env!("OUT_DIR"), "/main-i64.o")),
        _ => {
            return Err(LlvmError {
                message: "main must return unit or an integer exit code".into(),
            });
        }
    };
    link(NativeEntry::Object(entry), obj, lto, opt, strip, bin, dir)
}

#[allow(clippy::too_many_arguments)]
pub fn link_program_for_target(
    ret: MirType,
    target: TargetProfile,
    obj: &[u8],
    lto: LtoMode,
    opt: &str,
    strip: bool,
    bin: &Path,
    dir: &Path,
    resolved_cross: Option<&ResolvedTargetLink>,
) -> Result<(), LlvmError> {
    let Some(cfg) = resolved_cross else {
        return link_program(ret, obj, lto, opt, strip, bin, dir);
    };
    let entry_obj;
    let entry = if target.is_freestanding_wasm() {
        NativeEntry::None
    } else {
        let unit_main = match ret {
            MirType::Unit => true,
            MirType::I64 | MirType::Bool => false,
            _ => {
                return Err(LlvmError {
                    message: "main must return unit or an integer exit code".into(),
                });
            }
        };
        entry_obj = compile_entry_object_for_target(ENTRY_C, unit_main, target, dir)?;
        NativeEntry::Object(&entry_obj)
    };
    link_entry_for_target(entry, target, obj, lto, opt, strip, bin, dir, cfg)
}

#[allow(clippy::too_many_arguments)]
pub fn link_entry_for_target(
    entry: NativeEntry<'_>,
    target: TargetProfile,
    obj: &[u8],
    lto: LtoMode,
    opt: &str,
    strip: bool,
    bin: &Path,
    dir: &Path,
    cfg: &ResolvedTargetLink,
) -> Result<(), LlvmError> {
    // A runtime archive from `--runtime-archive` or a sysroot is linked in place.
    let inputs = LinkInputs {
        entry,
        object: obj,
        runtime: cfg
            .runtime_archive
            .as_deref()
            .map(|_| (&[][..], cfg.link_libs.as_str())),
        runtime_archive: cfg.runtime_archive.as_deref(),
        strip,
    };
    link_native_for_target(inputs, target, lto, opt, bin, dir, &cfg.cross)
}

pub fn link(
    entry: NativeEntry<'_>,
    object: &[u8],
    lto: LtoMode,
    opt: &str,
    strip: bool,
    bin: &Path,
    dir: &Path,
) -> Result<(), LlvmError> {
    let runtime: &[u8] = include_bytes!(env!("TROUT_RUNTIME_ARCHIVE"));
    // Fall back to a per-build copy in the scratch directory if the cache is unusable.
    let cached = cached_runtime_archive(
        runtime,
        env!("TROUT_RUNTIME_SHA256"),
        &trout_check::pkg::global_cache_dir(None),
    )
    .ok();
    let link_with = |runtime_archive: Option<&Path>| {
        let inputs = LinkInputs {
            entry: match &entry {
                NativeEntry::None => NativeEntry::None,
                NativeEntry::Object(bytes) => NativeEntry::Object(bytes),
                NativeEntry::C(source) => NativeEntry::C(source),
            },
            object,
            runtime: Some((runtime, env!("TROUT_RUNTIME_LINK_LIBS"))),
            runtime_archive,
            strip,
        };
        link_native(inputs, lto, opt, bin, dir)
    };
    match link_with(cached.as_deref()) {
        Err(_) if cached.is_some() => {
            // A truncated or corrupt cache entry: drop it and link once from the embedded bytes.
            if let Some(path) = &cached {
                let _ = fs::remove_file(path);
            }
            link_with(None)
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("trout_native_cache_{name}_{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cached_archive_is_written_once_and_replaced_when_truncated() {
        let root = temp("write");
        let path = cached_runtime_archive(b"archive bytes", "abc123", &root).unwrap();
        assert_eq!(path, root.join("runtime/abc123/libtrout_rt.a"));
        assert_eq!(fs::read(&path).unwrap(), b"archive bytes");
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(
            cached_runtime_archive(b"archive bytes", "abc123", &root).unwrap(),
            path
        );
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);

        fs::write(&path, b"short").unwrap();
        cached_runtime_archive(b"archive bytes", "abc123", &root).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"archive bytes");
        let leftovers = fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(leftovers, 1, "temporary files are renamed away");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_cache_miss_prunes_stale_siblings_and_temporaries() {
        let root = temp("prune");
        let runtime = root.join("runtime");
        let set_age = |path: &Path, age: Duration| {
            let file = fs::File::open(path).unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
        };
        let hour = Duration::from_secs(3600);
        let old = runtime.join("old");
        let fresh = runtime.join("fresh");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&fresh).unwrap();
        fs::write(old.join("libtrout_rt.a"), b"old").unwrap();
        fs::write(fresh.join("libtrout_rt.a"), b"fresh").unwrap();
        set_age(&old, 25 * hour);
        set_age(&fresh, hour);
        let current = runtime.join("current");
        fs::create_dir_all(&current).unwrap();
        let stale_tmp = current.join(".tmp-1-2-3");
        let young_tmp = current.join(".tmp-4-5-6");
        fs::write(&stale_tmp, b"x").unwrap();
        fs::write(&young_tmp, b"x").unwrap();
        set_age(&stale_tmp, 2 * hour);
        set_age(&current, 48 * hour);

        let path = cached_runtime_archive(b"archive bytes", "current", &root).unwrap();
        assert!(path.is_file());
        assert!(!old.exists(), "old sibling is removed");
        assert!(fresh.join("libtrout_rt.a").is_file(), "fresh sibling stays");
        assert!(!stale_tmp.exists(), "old temporary file is removed");
        assert!(young_tmp.exists(), "recent temporary file stays");
        assert!(
            current.is_dir(),
            "the current hash directory is never pruned"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn unusable_cache_root_is_an_error() {
        let root = temp("unusable");
        let blocker = root.join("file");
        fs::write(&blocker, b"x").unwrap();
        assert!(cached_runtime_archive(b"bytes", "abc123", &blocker).is_err());
        fs::remove_dir_all(&root).ok();
    }
}
