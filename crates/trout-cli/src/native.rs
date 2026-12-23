use std::{
    env, fs,
    path::{Path, PathBuf},
};
use trout_check::TargetProfile;
use trout_llvm::{
    CrossLinkConfig, LinkInputs, LlvmError, LtoMode, NativeEntry, compile_entry_object_for_target,
    discover_lld_for_target, link_native, link_native_for_target,
};
use trout_mir::MirType;

const ENTRY_C: &str = include_str!("../../trout-rt-abi/entry.c");

#[derive(Debug, Clone, Default)]
pub struct CrossBuildOptions {
    pub sysroot: Option<PathBuf>,
    pub runtime_archive: Option<PathBuf>,
    pub linker: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ResolvedTargetLink {
    pub runtime_archive: PathBuf,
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
        let has_sysroot =
            root.join("sysroot").is_dir() || root.join("usr").is_dir() || root.join("lib").is_dir();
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
    if target == TargetProfile::MACOS_ARM64 {
        "-liconv -lSystem -lc -lm"
    } else {
        "-lgcc_s -lutil -lrt -lpthread -lm -ldl -lc"
    }
}

/// Resolves sysroot, prebuilt `libtrout_rt.a`, and `lld` linker for cross-OS `--bin --target` builds.
/// Validated before object emission so misconfigured cross-links fail fast with actionable guidance.
pub fn resolve_cross_target_link(
    target: TargetProfile,
    opts: &CrossBuildOptions,
) -> Result<ResolvedTargetLink, String> {
    let suffix = triple_env_suffix(target.triple);
    let env_sysroot = env::var_os(format!("TROUT_SYSROOT_{suffix}"))
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("TROUT_SYSROOT").filter(|v| !v.is_empty()))
        .map(PathBuf::from);
    let env_runtime = env::var_os(format!("TROUT_RUNTIME_ARCHIVE_{suffix}"))
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("TROUT_RUNTIME_ARCHIVE").filter(|v| !v.is_empty()))
        .map(PathBuf::from);
    let env_linker = env::var_os(format!("TROUT_LINKER_{suffix}"))
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("TROUT_LINKER").filter(|v| !v.is_empty()))
        .map(PathBuf::from);

    let installed_bundle = default_sysroot_dir(target.triple).filter(|p| p.is_dir());
    let raw_sysroot = opts
        .sysroot
        .clone()
        .or(env_sysroot)
        .or_else(|| installed_bundle.clone());

    let Some(base_dir) = raw_sysroot else {
        return Err(format!(
            "cross-OS binary linking for {} requires a target sysroot and prebuilt `libtrout_rt.a` \
             (pass `--sysroot DIR --runtime-archive PATH`, set `TROUT_SYSROOT_{suffix}`, \
             or run `trout setup sysroot {} ...`)",
            target.triple, target.triple
        ));
    };
    if !base_dir.is_dir() {
        return Err(format!(
            "cross-OS binary link sysroot `{}` does not exist or is not a directory",
            base_dir.display()
        ));
    }

    // Support both a Trout bundle dir (`<dir>/sysroot` + `<dir>/lib/libtrout_rt.a`) and a raw OS sysroot.
    let effective_sysroot = if base_dir.join("sysroot").is_dir() {
        base_dir.join("sysroot")
    } else {
        base_dir.clone()
    };

    let runtime_archive = opts
        .runtime_archive
        .clone()
        .or(env_runtime)
        .or_else(|| {
            [
                base_dir.join("lib/libtrout_rt.a"),
                base_dir.join("libtrout_rt.a"),
                effective_sysroot.join("lib/libtrout_rt.a"),
            ]
            .into_iter()
            .find(|cand| cand.is_file())
        })
        .ok_or_else(|| {
            format!(
                "cross-OS binary linking for {} could not find target `libtrout_rt.a` in `{}` \
                 (pass `--runtime-archive PATH` or place it at `{}/lib/libtrout_rt.a`)",
                target.triple,
                base_dir.display(),
                base_dir.display()
            )
        })?;

    if !runtime_archive.is_file() {
        return Err(format!(
            "cross-OS binary link runtime archive `{}` does not exist",
            runtime_archive.display()
        ));
    }

    let linker = opts.linker.clone().or(env_linker);
    if let Some(ref lp) = linker {
        if !lp.is_file() {
            return Err(format!(
                "cross-OS binary link `--linker` path `{}` does not exist",
                lp.display()
            ));
        }
    } else if discover_lld_for_target(target).is_none() {
        return Err(format!(
            "cross-OS binary linking for {} requires `lld` (`ld.lld`/`ld64.lld`); \
             install `lld` (e.g. `brew install lld` on macOS or `apt install lld` on Linux) or pass `--linker PATH`",
            target.triple
        ));
    }

    let mut link_libs_candidates = vec![
        base_dir.join("link-libs.txt"),
        base_dir.join("lib/link-libs.txt"),
    ];
    if let Some(rt_parent) = runtime_archive.parent() {
        link_libs_candidates.push(rt_parent.join("link-libs.txt"));
        if let Some(rt_grand) = rt_parent.parent() {
            link_libs_candidates.push(rt_grand.join("link-libs.txt"));
        }
    }
    let link_libs = link_libs_candidates
        .into_iter()
        .find_map(|p| fs::read_to_string(p).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_link_libs(target).to_string());

    Ok(ResolvedTargetLink {
        runtime_archive,
        link_libs,
        cross: CrossLinkConfig {
            sysroot: Some(effective_sysroot),
            linker,
        },
    })
}

pub fn link_program(
    ret: MirType,
    obj: &[u8],
    lto: LtoMode,
    opt: &str,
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
    link(NativeEntry::Object(entry), obj, lto, opt, bin, dir)
}

#[allow(clippy::too_many_arguments)]
pub fn link_program_for_target(
    ret: MirType,
    target: TargetProfile,
    obj: &[u8],
    lto: LtoMode,
    opt: &str,
    bin: &Path,
    dir: &Path,
    resolved_cross: Option<&ResolvedTargetLink>,
) -> Result<(), LlvmError> {
    let Some(cfg) = resolved_cross else {
        return link_program(ret, obj, lto, opt, bin, dir);
    };
    let unit_main = match ret {
        MirType::Unit => true,
        MirType::I64 | MirType::Bool => false,
        _ => {
            return Err(LlvmError {
                message: "main must return unit or an integer exit code".into(),
            });
        }
    };
    let entry_obj = compile_entry_object_for_target(ENTRY_C, unit_main, target, dir)?;
    let rt_bytes = fs::read(&cfg.runtime_archive).map_err(|e| LlvmError {
        message: format!(
            "failed reading target runtime archive `{}`: {e}",
            cfg.runtime_archive.display()
        ),
    })?;
    let inputs = LinkInputs {
        entry: NativeEntry::Object(&entry_obj),
        object: obj,
        runtime: Some((&rt_bytes, cfg.link_libs.as_str())),
    };
    link_native_for_target(inputs, target, lto, opt, bin, dir, &cfg.cross)
}

pub fn link(
    entry: NativeEntry<'_>,
    object: &[u8],
    lto: LtoMode,
    opt: &str,
    bin: &Path,
    dir: &Path,
) -> Result<(), LlvmError> {
    let inputs = LinkInputs {
        entry,
        object,
        runtime: Some((
            include_bytes!(env!("TROUT_RUNTIME_ARCHIVE")),
            env!("TROUT_RUNTIME_LINK_LIBS"),
        )),
    };
    link_native(inputs, lto, opt, bin, dir)
}
