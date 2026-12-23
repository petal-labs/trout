//! Link a native or cross-OS entry point, compiled Trout object, and optional prebuilt runtime.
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
        .unwrap_or_else(|| OsString::from("clang"))
}

/// Cross-OS linking configuration (target sysroot and optional explicit `lld` path).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CrossLinkConfig {
    pub sysroot: Option<PathBuf>,
    pub linker: Option<PathBuf>,
}

/// Discovers an `lld` linker suitable for `target` (`ld.lld` for Linux ELF, `ld64.lld` for macOS Mach-O).
pub fn discover_lld_for_target(target: TargetProfile) -> Option<PathBuf> {
    let names: &[&str] = if target == TargetProfile::MACOS_ARM64 {
        &["ld64.lld", "lld"]
    } else {
        &["ld.lld", "lld"]
    };
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            for name in names {
                let cand = dir.join(name);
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
    None
}

fn is_elf_target(target: TargetProfile) -> bool {
    target != TargetProfile::MACOS_ARM64
}

fn section_compile_args_for_target(target: TargetProfile) -> &'static [&'static str] {
    if is_elf_target(target) {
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
    if target == TargetProfile::LINUX_X64 {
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
    Object(&'a [u8]),
    C(&'a str),
}

pub struct LinkInputs<'a> {
    pub entry: NativeEntry<'a>,
    pub object: &'a [u8],
    pub runtime: Option<(&'a [u8], &'a str)>,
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
    fs::create_dir_all(dir).map_err(link_io)?;
    let dir = super::NativeScratch::in_dir(dir).map_err(link_io)?;
    let is_c_entry = matches!(inputs.entry, NativeEntry::C(_));
    let (name, data) = match inputs.entry {
        NativeEntry::C(src) => ("entry.c", src.as_bytes()),
        NativeEntry::Object(bytes) => ("entry.o", bytes),
    };
    let entry = dir.join(name);
    let obj = dir.join("trout.o");
    let archive = dir.join("libtrout_rt.a");
    fs::write(&entry, data).map_err(link_io)?;
    fs::write(&obj, inputs.object).map_err(link_io)?;
    if let Some((bytes, _)) = inputs.runtime {
        fs::write(&archive, bytes).map_err(link_io)?;
    }
    let cc = clang_binary();
    let link = |object: &Path, flags: &[&str]| {
        let mut cmd = Command::new(&cc);
        cmd.arg(opt);
        if is_c_entry {
            cmd.args(host_section_compile_args());
        }
        cmd.args(host_dead_strip_linker_args())
            .args(flags)
            .arg(&entry)
            .arg(object);
        if let Some((_, libs)) = inputs.runtime {
            cmd.arg(&archive).args(libs.split_whitespace());
        }
        cmd.arg("-o").arg(bin).output().map_err(link_io)
    };
    if lto != LtoMode::Thin && !is_llvm_bitcode(inputs.object) {
        return checked(link(&obj, &[])?);
    }
    let direct = link(&obj, &["-flto=thin"])?;
    if direct.status.success() || cfg!(target_os = "macos") {
        return checked(direct);
    }
    if link(&obj, &["-flto=thin", "-fuse-ld=lld"])?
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
    checked(link(&native, &[])?)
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
            message: format!(
                "cross-OS linking for {} requires `lld` (`ld.lld`/`ld64.lld`); install `lld` (e.g. `brew install lld` on macOS or `apt install lld` on Linux) or pass `--linker PATH`",
                target.triple
            ),
        })?;

    fs::create_dir_all(dir).map_err(link_io)?;
    let work = super::NativeScratch::in_dir(dir).map_err(link_io)?;
    let is_c_entry = matches!(inputs.entry, NativeEntry::C(_));
    let (entry_name, entry_data) = match inputs.entry {
        NativeEntry::C(src) => ("entry.c", src.as_bytes()),
        NativeEntry::Object(bytes) => ("entry.o", bytes),
    };
    let entry = work.join(entry_name);
    let obj = work.join("trout.o");
    let archive = work.join("libtrout_rt.a");
    fs::write(&entry, entry_data).map_err(link_io)?;
    fs::write(&obj, inputs.object).map_err(link_io)?;
    if let Some((bytes, _)) = inputs.runtime {
        fs::write(&archive, bytes).map_err(link_io)?;
    }

    let cc = clang_binary();
    let link_cross = |object: &Path, extra_flags: &[&str]| {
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
                for rel in [
                    "usr/lib/x86_64-linux-gnu",
                    "lib/x86_64-linux-gnu",
                    "usr/lib",
                    "lib",
                ] {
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
        cmd.args(dead_strip_linker_args_for_target(target))
            .args(extra_flags)
            .arg(&entry)
            .arg(object);
        if let Some((_, libs)) = inputs.runtime {
            cmd.arg(&archive).args(libs.split_whitespace());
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
    if target == TargetProfile::LINUX_X64 {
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
            (TargetProfile::MACOS_ARM64, "ld64.lld", "-dead_strip"),
        ] {
            let case_dir = work.join(target.triple);
            fs::create_dir_all(&case_dir).unwrap();
            let entry_obj =
                compile_entry_object_for_target(entry_c, false, target, &case_dir).unwrap();
            if target == TargetProfile::LINUX_X64 {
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
}
