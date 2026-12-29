//! Link a native or cross-OS entry point, compiled Trout object, and optional prebuilt runtime.
pub mod windows;
use super::{LlvmError, LtoMode, is_llvm_bitcode};
use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use trout_check::TargetProfile;

/// Returns the C compiler executable to use (`TROUT_CC` env override, defaulting to `clang`).
pub fn clang_binary() -> OsString {
    env::var_os("TROUT_CC")
        .filter(|v| !v.is_empty())
        .or_else(|| windows::find_tool("clang"))
        .unwrap_or_else(|| OsString::from("clang"))
}

/// Cross-OS linking configuration (target sysroot and optional explicit `lld` path).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CrossLinkConfig {
    pub sysroot: Option<PathBuf>,
    pub linker: Option<PathBuf>,
}

/// Finds the target's LLD driver, including rustc's bundled Wasm linker.
pub fn discover_lld_for_target(target: TargetProfile) -> Option<PathBuf> {
    if target == TargetProfile::WINDOWS_X64 {
        return windows::find_tool("lld-link").map(PathBuf::from);
    }
    let names: &[&str] = if target.is_wasm() {
        &["wasm-ld"]
    } else if target == TargetProfile::MACOS_ARM64 {
        &["ld64.lld", "lld"]
    } else {
        &["ld.lld", "lld"]
    };
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            for name in names {
                let cand = dir.join(format!("{name}{}", env::consts::EXE_SUFFIX));
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    let fallback_dirs = [
        "/opt/homebrew/opt/lld/bin",
        "/opt/homebrew/opt/llvm/bin",
        "/usr/local/opt/lld/bin",
        "/usr/local/opt/llvm/bin",
        "/usr/bin",
        "/usr/local/bin",
    ];
    for dir in fallback_dirs {
        for name in names {
            let cand = Path::new(dir).join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    if target.is_wasm() {
        if let Ok(llvm_dirs) = fs::read_dir("/usr/lib") {
            for dir in llvm_dirs.flatten() {
                if dir.file_name().to_string_lossy().starts_with("llvm-") {
                    let lld = dir.path().join("bin/wasm-ld");
                    if lld.is_file() {
                        return Some(lld);
                    }
                }
            }
        }
        return rust_wasm_lld();
    }
    None
}

fn rust_wasm_lld() -> Option<PathBuf> {
    // The host target libdir is <sysroot>/lib/rustlib/<host>/lib.
    let out = Command::new("rustc")
        .args(["--print", "target-libdir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let libdir = std::str::from_utf8(&out.stdout).ok()?.trim();
    let lld = Path::new(libdir)
        .parent()?
        .join(format!("bin/rust-lld{}", env::consts::EXE_SUFFIX));
    lld.is_file().then_some(lld)
}

/// Debian-style multiarch library directory name for a Linux target.
fn linux_multiarch(target: TargetProfile) -> Option<&'static str> {
    if target == TargetProfile::LINUX_X64 {
        Some("x86_64-linux-gnu")
    } else if target == TargetProfile::LINUX_ARM64 {
        Some("aarch64-linux-gnu")
    } else {
        None
    }
}

pub(crate) fn section_compile_args_for_target(target: TargetProfile) -> &'static [&'static str] {
    if target != TargetProfile::MACOS_ARM64 {
        &["-ffunction-sections", "-fdata-sections"]
    } else {
        &[]
    }
}

fn dead_strip_linker_args_for_target(target: TargetProfile) -> &'static [&'static str] {
    if target == TargetProfile::MACOS_ARM64 {
        &["-Wl,-dead_strip"]
    } else {
        &["-Wl,--gc-sections"]
    }
}

fn host_section_compile_args() -> &'static [&'static str] {
    if cfg!(target_os = "linux") {
        &["-ffunction-sections", "-fdata-sections"]
    } else {
        &[]
    }
}

fn host_dead_strip_linker_args() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["-Wl,-dead_strip"]
    } else if cfg!(target_os = "linux") {
        &["-Wl,--gc-sections"]
    } else {
        &[]
    }
}

/// Compiles `entry.c` for `target` using freestanding `clang -target <triple> -c`, requiring no
/// target C system headers on the host.
pub fn compile_entry_object_for_target(
    entry_c: &str,
    unit_main: bool,
    target: TargetProfile,
    dir: &Path,
) -> Result<Vec<u8>, LlvmError> {
    fs::create_dir_all(dir).map_err(link_io)?;
    let work = super::NativeScratch::in_dir(dir).map_err(link_io)?;
    let src = work.join("entry.c");
    let obj = work.join("entry").with_extension(target.object_extension);
    fs::write(&src, entry_c).map_err(link_io)?;

    let mut cmd = Command::new(clang_binary());
    cmd.args(["-target", target.triple, "-ffreestanding"]);
    if target.is_linux() {
        cmd.arg("-fPIC");
    }
    cmd.args(section_compile_args_for_target(target));
    cmd.arg(if unit_main {
        "-DTROUT_UNIT_MAIN"
    } else {
        "-UTROUT_UNIT_MAIN"
    });
    let out = cmd
        .arg("-c")
        .arg(&src)
        .arg("-o")
        .arg(&obj)
        .output()
        .map_err(link_io)?;
    checked(out)?;
    fs::read(&obj).map_err(link_io)
}

pub enum NativeEntry<'a> {
    /// A freestanding Wasm module exports functions directly.
    None,
    Object(&'a [u8]),
    C(&'a str),
}

pub struct LinkInputs<'a> {
    pub entry: NativeEntry<'a>,
    pub object: &'a [u8],
    /// Runtime archive bytes and its native link libraries.
    pub runtime: Option<(&'a [u8], &'a str)>,
    /// An on-disk copy of the runtime archive to link in place. When set, the archive bytes in
    /// `runtime` are not written to the scratch directory (and may be empty).
    pub runtime_archive: Option<&'a Path>,
    /// Drop the symbol table from the linked executable (ignored for Wasm targets).
    pub strip: bool,
}

/// Returns the archive path to pass to the linker, writing the bytes into `dir` when no
/// pre-staged copy was supplied.
fn stage_runtime(
    runtime: Option<(&[u8], &str)>,
    prestaged: Option<&Path>,
    dir: &Path,
) -> Result<Option<PathBuf>, LlvmError> {
    let Some((bytes, _)) = runtime else {
        return Ok(None);
    };
    if let Some(path) = prestaged {
        return Ok(Some(path.to_path_buf()));
    }
    let archive = dir.join("libtrout_rt.a");
    fs::write(&archive, bytes).map_err(link_io)?;
    Ok(Some(archive))
}

/// Linker flags that remove the symbol table from a linked executable.
fn strip_linker_args_for_target(target: TargetProfile) -> &'static [&'static str] {
    if target.is_wasm() {
        &[]
    } else if target == TargetProfile::MACOS_ARM64 {
        &["-Wl,-S,-x"]
    } else {
        &["-Wl,--strip-all"]
    }
}

/// Returns the LLD driver a native Linux host link should select with `-fuse-ld=lld`.
/// Clang resolves `-fuse-ld=lld` to `ld.lld`, so a bare `lld` is not enough.
fn host_lld_for_linux() -> Option<PathBuf> {
    let host = TargetProfile::host().ok().filter(|t| t.is_linux())?;
    discover_lld_for_target(host).filter(|p| p.file_name().is_some_and(|n| n == "ld.lld"))
}

/// Linker-selection and strip flags for a native host link.
fn host_link_flags(strip: bool, lld: bool) -> Vec<&'static str> {
    let mut flags = Vec::new();
    if lld {
        flags.push("-fuse-ld=lld");
    }
    if strip && let Ok(host) = TargetProfile::host() {
        flags.extend_from_slice(strip_linker_args_for_target(host));
    }
    flags
}

fn stage_entry(entry: NativeEntry<'_>, dir: &Path) -> Result<PathBuf, LlvmError> {
    let (name, bytes) = match entry {
        NativeEntry::Object(bytes) => ("entry.o", bytes),
        NativeEntry::C(source) => ("entry.c", source.as_bytes()),
        NativeEntry::None => {
            return Err(LlvmError {
                message: "missing command entry point".into(),
            });
        }
    };
    let path = dir.join(name);
    fs::write(&path, bytes).map_err(link_io)?;
    Ok(path)
}

/// Link an independently supplied C entry point and its self-contained native object.
pub fn link_native_executable(
    entry: &str,
    obj: &[u8],
    lto: LtoMode,
    opt: &str,
    bin: &Path,
    dir: &Path,
) -> Result<(), LlvmError> {
    link_native(
        LinkInputs {
            entry: NativeEntry::C(entry),
            object: obj,
            runtime: None,
            runtime_archive: None,
            strip: false,
        },
        lto,
        opt,
        bin,
        dir,
    )
}

pub fn link_native(
    inputs: LinkInputs<'_>,
    lto: LtoMode,
    opt: &str,
    bin: &Path,
    dir: &Path,
) -> Result<(), LlvmError> {
    if cfg!(windows) {
        return windows::link(inputs, lto, bin, dir, &CrossLinkConfig::default()).map(drop);
    }
    let strip = inputs.strip;
    link_native_unstripped(inputs, lto, opt, bin, dir)?;
    // ld64's `-S -x` leaves exported symbols such as `_trout_main`; the system `strip` removes
    // them too. Stripping is best effort: the linker flags already dropped most symbols.
    if strip && cfg!(target_os = "macos") {
        // Apple's strip re-signs the binary; a `strip` from PATH (Homebrew llvm-strip) would not.
        let system = Path::new("/usr/bin/strip");
        let _ = if system.is_file() {
            Command::new(system).arg(bin).output()
        } else {
            Command::new("xcrun").arg("strip").arg(bin).output()
        };
    }
    Ok(())
}

fn link_native_unstripped(
    inputs: LinkInputs<'_>,
    lto: LtoMode,
    opt: &str,
    bin: &Path,
    dir: &Path,
) -> Result<(), LlvmError> {
    fs::create_dir_all(dir).map_err(link_io)?;
    let dir = super::NativeScratch::in_dir(dir).map_err(link_io)?;
    let is_c_entry = matches!(inputs.entry, NativeEntry::C(_));
    let entry = stage_entry(inputs.entry, &dir)?;
    let obj = dir.join("trout.o");
    fs::write(&obj, inputs.object).map_err(link_io)?;
    let archive = stage_runtime(inputs.runtime, inputs.runtime_archive, &dir)?;
    let cc = clang_binary();
    let host_lld = host_lld_for_linux().is_some();
    let link = |object: &Path, flags: &[&str], lld: bool| {
        let mut cmd = Command::new(&cc);
        cmd.arg(opt);
        if is_c_entry {
            cmd.args(host_section_compile_args());
        }
        cmd.args(host_dead_strip_linker_args())
            .args(host_link_flags(inputs.strip, lld))
            .args(flags)
            .arg(&entry)
            .arg(object);
        if let (Some((_, libs)), Some(archive)) = (inputs.runtime, &archive) {
            cmd.arg(archive).args(libs.split_whitespace());
        }
        cmd.arg("-o").arg(bin).output().map_err(link_io)
    };
    // Prefer lld on Linux, but fall back to the system linker if it cannot link this program.
    let link_preferred = |object: &Path, flags: &[&str]| {
        let out = link(object, flags, host_lld)?;
        if host_lld && !out.status.success() {
            return link(object, flags, false);
        }
        Ok(out)
    };
    if lto != LtoMode::Thin && !is_llvm_bitcode(inputs.object) {
        return checked(link_preferred(&obj, &[])?);
    }
    let direct = link_preferred(&obj, &["-flto=thin"])?;
    if direct.status.success() || cfg!(target_os = "macos") {
        return checked(direct);
    }
    if !host_lld
        && link(&obj, &["-flto=thin", "-fuse-ld=lld"], false)?
            .status
            .success()
    {
        return Ok(());
    }

    // Preserve support for Linux hosts without a linker plugin.
    let native = dir.join("lowered.o");
    checked(
        Command::new(&cc)
            .arg("-O3")
            .args(host_section_compile_args())
            .args(["-x", "ir", "-c"])
            .arg(obj)
            .arg("-o")
            .arg(&native)
            .output()
            .map_err(link_io)?,
    )?;
    checked(link_preferred(&native, &[])?)
}

/// Links a standalone executable for `target` (native host OR cross-OS via `lld` + target sysroot).
pub fn link_native_for_target(
    inputs: LinkInputs<'_>,
    target: TargetProfile,
    lto: LtoMode,
    opt: &str,
    bin: &Path,
    dir: &Path,
    cross: &CrossLinkConfig,
) -> Result<(), LlvmError> {
    target
        .require_linking()
        .map_err(|message| LlvmError { message })?;
    if target == TargetProfile::WINDOWS_X64 {
        return windows::link(inputs, lto, bin, dir, cross).map(drop);
    }
    if TargetProfile::host().ok() == Some(target)
        && cross.sysroot.is_none()
        && cross.linker.is_none()
    {
        return link_native(inputs, lto, opt, bin, dir);
    }

    let lld_path = cross
        .linker
        .clone()
        .or_else(|| discover_lld_for_target(target))
        .ok_or_else(|| LlvmError {
            message: if target.is_wasm() {
                format!("linking {} requires wasm-ld or rust-lld; install lld or pass --linker PATH", target.triple)
            } else { format!(
                "cross-OS linking for {} requires `lld` (`ld.lld`/`ld64.lld`); install `lld` (e.g. `brew install lld` on macOS or `apt install lld` on Linux) or pass `--linker PATH`",
                target.triple
            ) },
        })?;

    fs::create_dir_all(dir).map_err(link_io)?;
    let work = super::NativeScratch::in_dir(dir).map_err(link_io)?;
    let is_c_entry = matches!(inputs.entry, NativeEntry::C(_));
    let entry = match inputs.entry {
        NativeEntry::None if target.is_freestanding_wasm() => None,
        NativeEntry::C(src) if target.is_wasm() => {
            let bytes = compile_entry_object_for_target(src, false, target, &work)?;
            Some(stage_entry(NativeEntry::Object(&bytes), &work)?)
        }
        entry => Some(stage_entry(entry, &work)?),
    };
    let obj = work.join("trout.o");
    fs::write(&obj, inputs.object).map_err(link_io)?;
    let archive = stage_runtime(inputs.runtime, inputs.runtime_archive, &work)?;

    let cc = clang_binary();
    let link_cross = |object: &Path, extra_flags: &[&str]| {
        if target.is_wasm() {
            let link_wasm = |linker: &Path| {
                let mut cmd = wasm_link_command(linker, target, cross.sysroot.as_deref())?;
                cmd.args(&entry).arg(object);
                if let (Some((_, libs)), Some(archive)) = (inputs.runtime, &archive) {
                    cmd.arg(archive).args(libs.split_whitespace());
                }
                if target.is_wasi()
                    && !inputs
                        .runtime
                        .is_some_and(|(_, libs)| libs.split_whitespace().any(|lib| lib == "-lc"))
                {
                    cmd.arg("-lc");
                }
                cmd.arg("-o").arg(bin).output().map_err(link_io)
            };
            let out = link_wasm(&lld_path)?;
            // rustc's self-contained libc and runtime archive may require features
            // newer than the system wasm-ld. Honor an explicitly selected linker.
            if !out.status.success()
                && cross.linker.is_none()
                && let Some(rust_lld) = rust_wasm_lld().filter(|path| *path != lld_path)
            {
                return link_wasm(&rust_lld);
            }
            return Ok(out);
        }
        let mut cmd = Command::new(&cc);
        cmd.arg(format!("--target={}", target.triple));
        cmd.arg(format!("--ld-path={}", lld_path.display()));
        if let Some(lld_dir) = lld_path.parent() {
            let mut paths = vec![lld_dir.to_path_buf()];
            if let Some(existing) = env::var_os("PATH") {
                paths.extend(env::split_paths(&existing));
            }
            if let Ok(joined) = env::join_paths(paths) {
                cmd.env("PATH", joined);
            }
        }
        if let Some(ref sysroot) = cross.sysroot {
            if target == TargetProfile::MACOS_ARM64 {
                cmd.arg("-isysroot").arg(sysroot);
                let usr_lib = sysroot.join("usr/lib");
                if usr_lib.is_dir() {
                    cmd.arg("-L").arg(&usr_lib);
                }
            } else {
                cmd.arg(format!("--sysroot={}", sysroot.display()));
                let gcc_root = sysroot.join("usr");
                if gcc_root.join("lib/gcc").is_dir() {
                    cmd.arg(format!("--gcc-toolchain={}", gcc_root.display()));
                }
                let multiarch = linux_multiarch(target);
                let libdirs = multiarch
                    .into_iter()
                    .flat_map(|ma| [format!("usr/lib/{ma}"), format!("lib/{ma}")])
                    .chain(["usr/lib".to_string(), "lib".to_string()]);
                for rel in libdirs {
                    let cand = sysroot.join(rel);
                    if cand.is_dir() {
                        cmd.arg("-L").arg(cand);
                    }
                }
            }
        }
        cmd.arg(opt);
        if is_c_entry {
            cmd.args(section_compile_args_for_target(target));
        }
        cmd.args(dead_strip_linker_args_for_target(target));
        if inputs.strip {
            cmd.args(strip_linker_args_for_target(target));
        }
        cmd.args(extra_flags).args(&entry).arg(object);
        if let (Some((_, libs)), Some(archive)) = (inputs.runtime, &archive) {
            cmd.arg(archive).args(libs.split_whitespace());
        }
        cmd.arg("-o").arg(bin).output().map_err(link_io)
    };

    if lto != LtoMode::Thin && !is_llvm_bitcode(inputs.object) {
        return checked(link_cross(&obj, &[])?);
    }

    let direct = link_cross(&obj, &["-flto=thin"])?;
    if direct.status.success() {
        return Ok(());
    }

    // Fallback when host clang bitcode version differs from cross `lld`: lower bitcode to target native `.o` first.
    let lowered = work.join("lowered.o");
    let mut lower_cmd = Command::new(&cc);
    lower_cmd.args(["-O3", "-target", target.triple]);
    if target.is_linux() {
        lower_cmd.arg("-fPIC");
    }
    lower_cmd.args(section_compile_args_for_target(target));
    checked(
        lower_cmd
            .args(["-x", "ir", "-c"])
            .arg(&obj)
            .arg("-o")
            .arg(&lowered)
            .output()
            .map_err(link_io)?,
    )?;
    checked(link_cross(&lowered, &[])?)
}

fn wasm_link_command(
    linker: &Path,
    target: TargetProfile,
    sysroot: Option<&Path>,
) -> Result<Command, LlvmError> {
    let mut cmd = Command::new(linker);
    if linker
        .file_stem()
        .is_some_and(|name| name == "rust-lld" || name == "lld")
    {
        cmd.args(["-flavor", "wasm"]);
    }
    // A downward-growing stack at zero traps on overflow. Reserve room for
    // Trout's large local @stack pools, matching rustc's 1 MiB Wasm stack.
    cmd.args([
        "--gc-sections",
        "--export-memory",
        "--stack-first",
        "-z",
        "stack-size=1048576",
    ]);
    if target.is_wasi() {
        let (crt, libdir) = wasi_command_crt(sysroot.ok_or_else(|| LlvmError {
            message:
                "wasm32-wasip1 needs a WASI sysroot containing the command CRT and libc.a".into(),
        })?)?;
        cmd.arg(crt).arg("-L").arg(libdir);
    } else {
        cmd.arg("--no-entry");
    }
    Ok(cmd)
}

/// A Rust target distributes its CRT and libc together; a wasi-sdk sysroot
/// instead nests the same files under a target-specific library directory.
fn wasi_command_crt(sysroot: &Path) -> Result<(PathBuf, PathBuf), LlvmError> {
    for dir in ["", "lib/wasm32-wasip1", "lib/wasm32-wasi", "lib"] {
        let libdir = sysroot.join(dir);
        if libdir.join("libc.a").is_file() {
            for name in ["crt1-command.o", "crt1.o"] {
                let crt = libdir.join(name);
                if crt.is_file() {
                    return Ok((crt, libdir));
                }
            }
        }
    }
    Err(LlvmError {
        message: format!(
            "could not find WASI command CRT (crt1-command.o or crt1.o) and libc.a under {}",
            sysroot.display()
        ),
    })
}

fn link_io(e: std::io::Error) -> LlvmError {
    LlvmError {
        message: format!("native link: {e}"),
    }
}

fn checked(out: Output) -> Result<(), LlvmError> {
    if out.status.success() {
        Ok(())
    } else {
        Err(LlvmError {
            message: format!(
                "native link failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dead_strip_flags_match_target_object_format() {
        assert_eq!(
            dead_strip_linker_args_for_target(TargetProfile::LINUX_X64),
            &["-Wl,--gc-sections"]
        );
        assert_eq!(
            section_compile_args_for_target(TargetProfile::LINUX_X64),
            &["-ffunction-sections", "-fdata-sections"]
        );
        assert_eq!(
            dead_strip_linker_args_for_target(TargetProfile::MACOS_ARM64),
            &["-Wl,-dead_strip"]
        );
        assert!(section_compile_args_for_target(TargetProfile::MACOS_ARM64).is_empty());
        assert_eq!(
            dead_strip_linker_args_for_target(TargetProfile::LINUX_ARM64),
            &["-Wl,--gc-sections"]
        );
        assert_eq!(
            section_compile_args_for_target(TargetProfile::LINUX_ARM64),
            &["-ffunction-sections", "-fdata-sections"]
        );
        for target in [TargetProfile::WASM32_UNKNOWN, TargetProfile::WASM32_WASIP1] {
            assert_eq!(
                dead_strip_linker_args_for_target(target),
                &["-Wl,--gc-sections"]
            );
            assert_eq!(
                section_compile_args_for_target(target),
                &["-ffunction-sections", "-fdata-sections"]
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn cross_link_forwards_gc_sections_on_elf_and_dead_strip_on_macho() {
        use std::os::unix::fs::PermissionsExt;

        let work = super::super::NativeScratch::create().unwrap();
        let entry_c =
            "extern long long trout_main(void); int main(void) { return (int)trout_main(); }\n";

        for (target, linker_name, expected_flag) in [
            (TargetProfile::LINUX_X64, "ld.lld", "--gc-sections"),
            (TargetProfile::LINUX_ARM64, "ld.lld", "--gc-sections"),
            (TargetProfile::MACOS_ARM64, "ld64.lld", "-dead_strip"),
        ] {
            let case_dir = work.join(target.triple);
            fs::create_dir_all(&case_dir).unwrap();
            let entry_obj =
                compile_entry_object_for_target(entry_c, false, target, &case_dir).unwrap();
            if target.is_linux() {
                assert!(
                    entry_obj
                        .windows(b".text.main".len())
                        .any(|w| w == b".text.main"),
                    "expected ELF entry object to be compiled with -ffunction-sections (.text.main)"
                );
            }

            let args_log = case_dir.join("ld_args.txt");
            let mock_ld = case_dir.join(linker_name);
            let script = format!(
                "#!/bin/sh\n\
                 set -e\n\
                 printf '%s\\n' \"$@\" > \"{}\"\n\
                 out=\"\"\n\
                 prev=\"\"\n\
                 for a in \"$@\"; do\n\
                   if [ \"$prev\" = \"-o\" ]; then out=\"$a\"; fi\n\
                   prev=\"$a\"\n\
                 done\n\
                 printf 'MOCK_BIN\\n' > \"$out\"\n",
                args_log.display()
            );
            fs::write(&mock_ld, script).unwrap();
            let mut perms = fs::metadata(&mock_ld).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&mock_ld, perms).unwrap();

            let out_bin = case_dir.join("out_bin");
            let cross = CrossLinkConfig {
                sysroot: None,
                linker: Some(mock_ld),
            };
            link_native_for_target(
                LinkInputs {
                    entry: NativeEntry::Object(&entry_obj),
                    object: &entry_obj,
                    runtime: None,
                    runtime_archive: None,
                    strip: false,
                },
                target,
                LtoMode::None,
                "-O3",
                &out_bin,
                &case_dir,
                &cross,
            )
            .unwrap();

            let logged = fs::read_to_string(&args_log).unwrap();
            assert!(
                logged.lines().any(|line| line.trim() == expected_flag),
                "expected `{expected_flag}` to be forwarded to {linker_name} for {}, got:\n{logged}",
                target.triple
            );
        }
    }

    #[test]
    fn linux_host_links_prefer_lld_and_release_links_strip() {
        let flags = host_link_flags(false, true);
        assert_eq!(flags, ["-fuse-ld=lld"]);
        assert!(host_link_flags(false, false).is_empty());
        for (target, expected) in [
            (TargetProfile::LINUX_X64, "-Wl,--strip-all"),
            (TargetProfile::LINUX_ARM64, "-Wl,--strip-all"),
            (TargetProfile::MACOS_ARM64, "-Wl,-S,-x"),
        ] {
            assert_eq!(strip_linker_args_for_target(target), [expected]);
        }
        assert!(strip_linker_args_for_target(TargetProfile::WASM32_WASIP1).is_empty());
    }

    #[test]
    fn linux_multiarch_names_the_gnu_library_directory() {
        assert_eq!(
            linux_multiarch(TargetProfile::LINUX_X64),
            Some("x86_64-linux-gnu")
        );
        assert_eq!(
            linux_multiarch(TargetProfile::LINUX_ARM64),
            Some("aarch64-linux-gnu")
        );
        assert_eq!(linux_multiarch(TargetProfile::MACOS_ARM64), None);
        assert_eq!(linux_multiarch(TargetProfile::WASM32_WASIP1), None);
    }
}
