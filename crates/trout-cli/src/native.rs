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

pub const HOST_ARCHIVE: &str = if cfg!(target_env = "msvc") {
    "trout_rt.lib"
} else {
    "libtrout_rt.a"
};
const EMBEDDED: &[u8] = include_bytes!(env!("TROUT_RUNTIME_ARCHIVE"));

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
        let archive = if triple == TargetProfile::WINDOWS_X64.triple {
            "trout_rt.lib"
        } else {
            "libtrout_rt.a"
        };
        let has_runtime = root.join("lib").join(archive).is_file() || root.join(archive).is_file();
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
    if target == TargetProfile::WINDOWS_X64 {
        target.require_linking()?;
        if let Some(root) = &base
            && !root.is_dir()
        {
            return Err(format!(
                "Windows sysroot {} is not a directory",
                root.display()
            ));
        }
        let linker = opts.linker.clone().or_else(|| setting("TROUT_LINKER"));
        if let Some(path) = &linker
            && !path.is_file()
        {
            return Err(format!(
                "Windows lld-link does not exist at {}",
                path.display()
            ));
        }
        let runtime_archive = opts
            .runtime_archive
            .clone()
            .or_else(|| setting("TROUT_RUNTIME_ARCHIVE"))
            .or_else(|| {
                base.iter()
                    .flat_map(|p| [p.join("lib").join("trout_rt.lib"), p.join("trout_rt.lib")])
                    .find(|p| p.is_file())
            });
        let mut link_libs = env!("TROUT_RUNTIME_LINK_LIBS").to_owned();
        if let Some(path) = base.as_ref().and_then(|p| {
            [p.join("link-libs.txt"), p.join("lib/link-libs.txt")]
                .into_iter()
                .find(|p| p.is_file())
        }) {
            link_libs.push(' ');
            link_libs.push_str(
                &fs::read_to_string(&path)
                    .map_err(|e| format!("cannot read {}: {e}", path.display()))?,
            );
        }
        return Ok(ResolvedTargetLink {
            runtime_archive,
            link_libs,
            cross: CrossLinkConfig {
                sysroot: base.map(|root| {
                    let sub = root.join("sysroot");
                    if sub.is_dir() { sub } else { root }
                }),
                linker,
            },
        });
    }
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

/// Stage the bundled archive under its content hash. On Windows verify even
/// equal-length hits, since LLD need not read any unused archive members.
/// The write goes to a unique temporary file that is renamed into place, so concurrent
/// builds never observe a partial archive.
pub fn cached_runtime_archive(
    bytes: &[u8],
    sha256_hex: &str,
    cache_root: &Path,
) -> io::Result<PathBuf> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = cache_root.join("runtime").join(sha256_hex);
    let path = dir.join(HOST_ARCHIVE);
    if fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() == bytes.len() as u64)
        && (!cfg!(windows) || archive_matches(&path, bytes))
    {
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

fn archive_matches(path: &Path, bytes: &[u8]) -> bool {
    use io::Read;
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut buffer = [0u8; 32768];
    bytes.chunks(buffer.len()).all(|expected| {
        let chunk = &mut buffer[..expected.len()];
        file.read_exact(chunk).is_ok() && chunk == expected
    })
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

fn host_entry(ret: MirType) -> Result<&'static [u8], LlvmError> {
    match ret {
        MirType::Unit => Ok(include_bytes!(concat!(
            env!("OUT_DIR"),
            "/main-unit.",
            env!("TROUT_ENTRY_EXT")
        ))),
        MirType::I64 | MirType::Bool => Ok(include_bytes!(concat!(
            env!("OUT_DIR"),
            "/main-i64.",
            env!("TROUT_ENTRY_EXT")
        ))),
        _ => Err(LlvmError {
            message: "main must return unit or an integer exit code".into(),
        }),
    }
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
    let entry = host_entry(ret)?;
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
    let entry = if target == TargetProfile::WINDOWS_X64 {
        NativeEntry::Object(host_entry(ret)?)
    } else if target.is_freestanding_wasm() {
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
    if target == TargetProfile::WINDOWS_X64 {
        use std::{io::Write, time::Instant};
        use trout_core::JsonVal;
        let start = Instant::now();
        let cached = if cfg.runtime_archive.is_none() {
            cached_runtime_archive(
                EMBEDDED,
                env!("TROUT_RUNTIME_SHA256"),
                &trout_check::pkg::global_cache_dir(None),
            )
            .ok()
        } else {
            None
        };
        let bytes = if cfg.runtime_archive.is_some() {
            &[][..]
        } else {
            EMBEDDED
        };
        let inputs = LinkInputs {
            entry,
            object: obj,
            runtime: Some((bytes, &cfg.link_libs)),
            runtime_archive: cfg.runtime_archive.as_deref().or(cached.as_deref()),
            strip,
        };
        let archive_us = start.elapsed().as_micros();
        let report = trout_llvm::windows::link(inputs, lto, bin, dir, &cfg.cross)?;
        if let Some(trace) = env::var_os("TROUT_LINK_TRACE").filter(|p| !p.is_empty()) {
            let row = JsonVal::Object(
                [
                    (
                        "linker".into(),
                        JsonVal::Str(report.linker.display().to_string()),
                    ),
                    (
                        "args".into(),
                        JsonVal::Array(report.args.into_iter().map(JsonVal::Str).collect()),
                    ),
                    ("archive_us".into(), JsonVal::Int(archive_us as i128)),
                    (
                        "link_us".into(),
                        JsonVal::Int(report.elapsed.as_micros() as i128),
                    ),
                ]
                .into(),
            );
            let line = row.to_pretty_string().replace('\n', "") + "\n";
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(trace)
                .and_then(|mut file| file.write_all(line.as_bytes()))
                .map_err(|e| LlvmError {
                    message: format!("cannot record TROUT_LINK_TRACE: {e}"),
                })?;
        }
        return Ok(());
    }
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
    if cfg!(windows) {
        let target = TargetProfile::WINDOWS_X64;
        let cfg = resolve_cross_target_link(target, &CrossBuildOptions::default(), true)
            .map_err(|message| LlvmError { message })?;
        return link_entry_for_target(entry, target, object, lto, opt, strip, bin, dir, &cfg);
    }
    let runtime = EMBEDDED;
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
        assert_eq!(path, root.join("runtime/abc123").join(HOST_ARCHIVE));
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
            #[cfg(windows)]
            let file = {
                use std::os::windows::fs::OpenOptionsExt;
                // SetFileTime on directories needs FILE_FLAG_BACKUP_SEMANTICS
                // and FILE_WRITE_ATTRIBUTES on the same handle.
                fs::OpenOptions::new()
                    .access_mode(0x100)
                    .custom_flags(0x0200_0000)
                    .open(path)
                    .unwrap()
            };
            #[cfg(not(windows))]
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
