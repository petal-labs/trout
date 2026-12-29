//! Native x64 MSVC linking. Keep the COFF driver, CRT defaults and response
//! file syntax separate from the Clang Unix driver.
use super::{CrossLinkConfig, LinkInputs, LlvmError, LtoMode, NativeEntry, checked, link_io};
use crate::{NativeScratch, compile_entry_object_for_target, is_llvm_bitcode};
use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};
use trout_check::TargetProfile;

const TARGET: TargetProfile = TargetProfile::WINDOWS_X64;

fn error(message: impl Into<String>) -> LlvmError {
    LlvmError {
        message: message.into(),
    }
}

#[cfg(not(windows))]
pub(super) fn find_tool(_: &str) -> Option<OsString> {
    None
}

#[cfg(windows)]
pub(super) fn find_tool(name: &str) -> Option<OsString> {
    let exe = format!("{name}.exe");
    env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| env::split_paths(&paths).collect::<Vec<_>>())
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(&exe))
        .chain(env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join("LLVM/bin").join(&exe)))
        .find(|path| path.is_file())
        .or_else(|| {
            find_msvc_tools::find_tool(TARGET.triple, &exe).map(|tool| tool.path().to_owned())
        })
        .map(PathBuf::into_os_string)
}

fn library_dirs(root: Option<&Path>) -> Result<Vec<PathBuf>, LlvmError> {
    let mut dirs = Vec::new();
    if let Some(root) = root {
        dirs.extend([root.join("lib/x64"), root.join("lib"), root.to_owned()]);
    }
    if let Some(paths) = env::var_os("LIB") {
        dirs.extend(env::split_paths(&paths).filter(|p| !p.as_os_str().is_empty()));
    }
    // The same discovery library used by cc-rs reads VS Setup and SDK
    // registrations in an ordinary PowerShell session. Do not mutate PATH.
    #[cfg(windows)]
    if !dirs.iter().any(|p| p.join("msvcrt.lib").is_file())
        || !dirs.iter().any(|p| p.join("kernel32.lib").is_file())
    {
        if let Some(tool) = find_msvc_tools::find_tool(TARGET.triple, "cl.exe") {
            for (key, paths) in tool.env() {
                if key == "LIB" {
                    dirs.extend(env::split_paths(paths));
                }
            }
        } else if let Some(sdk) = find_msvc_tools::find_windows_sdk("x86_64") {
            dirs.extend(sdk.libs().map(PathBuf::from));
        }
    }
    let mut selected = Vec::new();
    if let Some(sdk) = env::var_os("TROUT_WINDOWS_SDK").map(PathBuf::from) {
        // Accept a versioned Windows Kits Lib directory, or its parent SDK.
        let mut roots = vec![sdk.clone()];
        if let Ok(versions) = fs::read_dir(sdk.join("Lib")) {
            let mut versions: Vec<_> = versions.flatten().map(|e| e.path()).collect();
            versions.sort();
            roots.extend(versions.into_iter().rev());
        }
        let version = roots
            .into_iter()
            .find(|v| {
                v.join("um/x64/kernel32.lib").is_file() && v.join("ucrt/x64/ucrt.lib").is_file()
            })
            .ok_or_else(|| {
                error("Windows SDK missing x64 kernel32.lib or ucrt.lib under TROUT_WINDOWS_SDK")
            })?;
        selected.extend([version.join("um/x64"), version.join("ucrt/x64")]);
    } else {
        for name in ["kernel32.lib", "ucrt.lib"] {
            let dir = dirs.iter().find(|p| p.join(name).is_file())
                .ok_or_else(|| error(format!("Windows SDK missing {name}. Install the Windows 10/11 SDK or set TROUT_WINDOWS_SDK")))?;
            selected.push(dir.clone());
        }
    }
    let msvc = env::var_os("TROUT_MSVC_ROOT").map(|root| PathBuf::from(root).join("lib/x64"))
        .or_else(|| dirs.iter().find(|p| p.join("msvcrt.lib").is_file()).cloned())
        .filter(|dir| dir.join("msvcrt.lib").is_file() && dir.join("vcruntime.lib").is_file())
        .ok_or_else(|| error("MSVC x64 CRT missing msvcrt.lib or vcruntime.lib. Install Visual Studio C++ Build Tools or set TROUT_MSVC_ROOT"))?;
    selected.insert(0, msvc);
    selected.extend(dirs.into_iter().filter(|p| p.is_dir()));
    Ok(selected)
}

// rustc emits space-separated native-static-libs. Quotes can enclose
// either a whole argument or just the value following /libpath:.
fn native_args(s: &str) -> Result<Vec<String>, LlvmError> {
    let mut args = Vec::new();
    let mut arg = String::new();
    let mut quoted = false;
    for c in s.chars().chain([' ']) {
        if c == '"' {
            quoted = !quoted;
        } else if !quoted && c.is_whitespace() {
            if !arg.is_empty() {
                let lower = arg.to_ascii_lowercase();
                if lower.starts_with('@')
                    || !(lower.starts_with("/libpath:")
                        || lower.starts_with("/defaultlib:")
                        || (!lower.starts_with(['/', '-']) && lower.ends_with(".lib")))
                {
                    return Err(error(format!(
                        "invalid Windows native library argument {arg:?}"
                    )));
                }
                args.push(std::mem::take(&mut arg));
            }
        } else {
            arg.push(c);
        }
    }
    if quoted {
        return Err(error("unterminated quote in Windows native libraries"));
    }
    Ok(args)
}

fn response(args: &[String]) -> Result<String, LlvmError> {
    let mut text = String::new();
    for arg in args {
        if arg.contains(['"', '\r', '\n', '\0']) {
            return Err(error("invalid character in Windows linker argument"));
        }
        text.push('"');
        text.push_str(arg);
        // A run of backslashes before the closing quote must be doubled.
        text.push_str(&arg[arg.trim_end_matches('\\').len()..]);
        text.push_str("\"\n");
    }
    Ok(text)
}

fn path_arg(path: &Path) -> Result<String, LlvmError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| error("Windows linker paths must be valid Unicode"))
}

/// Reject archives for other targets even if /OPT:REF would skip every member.
pub fn validate_runtime(path: &Path) -> Result<(), LlvmError> {
    let data = fs::read(path).map_err(|e| {
        error(format!(
            "cannot read runtime archive {}: {e}",
            path.display()
        ))
    })?;
    let invalid = || {
        error(format!(
            "invalid x64 MSVC runtime archive {}. Supply trout_rt.lib for {}",
            path.display(),
            TARGET.triple
        ))
    };
    let archive =
        object::read::archive::ArchiveFile::parse(data.as_slice()).map_err(|_| invalid())?;
    let symbols = archive
        .symbols()
        .map_err(|_| invalid())?
        .ok_or_else(invalid)?;
    for symbol in symbols {
        let symbol = symbol.map_err(|_| invalid())?;
        if symbol.name() == b"trout_rt_trap" {
            let member = archive.member(symbol.offset()).map_err(|_| invalid())?;
            let bytes = member.data(data.as_slice()).map_err(|_| invalid())?;
            if bytes.starts_with(&0x8664u16.to_le_bytes()) {
                return Ok(());
            }
            break;
        }
    }
    Err(invalid())
}

pub struct Report {
    pub linker: PathBuf,
    pub args: Vec<String>,
    pub elapsed: Duration,
}

pub fn link(
    inputs: LinkInputs<'_>,
    lto: LtoMode,
    bin: &Path,
    dir: &Path,
    cross: &CrossLinkConfig,
) -> Result<Report, LlvmError> {
    if (lto == LtoMode::Thin) != is_llvm_bitcode(inputs.object) {
        return Err(error(
            "Win64 ThinLTO requires LLVM bitcode and --lto=thin together",
        ));
    }
    let linker = cross
        .linker
        .clone()
        .or_else(|| super::discover_lld_for_target(TARGET))
        .filter(|p| p.is_file())
        .ok_or_else(|| {
            error("lld-link.exe not found. Install LLVM for Windows or specify --linker PATH")
        })?;
    let libs = library_dirs(cross.sysroot.as_deref())?;
    fs::create_dir_all(dir).map_err(link_io)?;
    let work = NativeScratch::in_dir(dir).map_err(link_io)?;
    let entry = work.join("entry.obj");
    match inputs.entry {
        NativeEntry::C(source) => fs::write(
            &entry,
            compile_entry_object_for_target(source, false, TARGET, &work)?,
        ),
        NativeEntry::Object(bytes) => fs::write(&entry, bytes),
        NativeEntry::None => return Err(error("missing Windows entry point")),
    }
    .map_err(link_io)?;
    let obj = work.join("trout.obj");
    fs::write(&obj, inputs.object).map_err(link_io)?;
    // Link in a private directory on the destination volume. A locked or
    // interrupted replacement cannot truncate the last good executable.
    let parent = bin
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let publication = NativeScratch::in_dir(parent).map_err(link_io)?;
    let staged = publication.join("program.exe");
    let mut args = vec![
        "/machine:x64".into(),
        "/subsystem:console".into(),
        // Optimized regex calls can nest several large frames. Reserve 8 MiB
        // of address space and leave page commitment and probing to Windows.
        "/stack:8388608".into(),
        "/opt:ref".into(),
        "/incremental:no".into(),
        format!("/out:{}", path_arg(&staged)?),
    ];
    if !inputs.strip {
        args.push("/debug:dwarf".into());
    }
    if lto == LtoMode::Thin {
        args.push("/opt:lldlto=3".into());
    }
    for lib in libs {
        args.push(format!("/libpath:{}", path_arg(&lib)?));
    }
    args.extend([path_arg(&entry)?, path_arg(&obj)?]);
    if let Some((bytes, flags)) = inputs.runtime {
        let archive = if let Some(path) = inputs.runtime_archive {
            if bytes.is_empty() {
                validate_runtime(path)?;
            }
            path.to_owned()
        } else {
            let path = work.join("trout_rt.lib");
            fs::write(&path, bytes).map_err(link_io)?;
            path
        };
        args.push(path_arg(&archive)?);
        args.extend(native_args(flags)?);
    }
    // Freestanding Clang entries have no CRT directives. The test dispatcher
    // calls printf without the inline <stdio.h> implementation.
    args.extend(
        [
            "msvcrt.lib",
            "vcruntime.lib",
            "ucrt.lib",
            "legacy_stdio_definitions.lib",
            "kernel32.lib",
        ]
        .map(str::to_owned),
    );
    let rsp = work.join("link.rsp");
    fs::write(&rsp, response(&args)?).map_err(link_io)?;
    let start = Instant::now();
    let mut flag = OsString::from("@");
    flag.push(&rsp);
    let output = Command::new(&linker)
        .arg(flag)
        .output()
        .map_err(|e| error(format!("cannot invoke lld-link {}: {e}", linker.display())))?;
    checked(output)?;
    let elapsed = start.elapsed();
    fs::rename(&staged, bin).map_err(|e| {
        error(format!(
            "cannot replace executable {} (check whether it is in use): {e}",
            bin.display()
        ))
    })?;
    Ok(Report {
        linker,
        args,
        elapsed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_response_round_trips_native_search_paths() {
        let args = native_args(r#"/libpath:"C:\Program Files\雪" "C:\more libs\extra.lib" /defaultlib:msvcrt kernel32.lib"#).unwrap();
        assert_eq!(
            args,
            [
                r"/libpath:C:\Program Files\雪",
                r"C:\more libs\extra.lib",
                "/defaultlib:msvcrt",
                "kernel32.lib"
            ]
        );
        assert_eq!(
            response(&["C:\\dir with spaces\\".into()]).unwrap(),
            "\"C:\\dir with spaces\\\\\"\n"
        );
        assert!(native_args("/libpath:\"unterminated").is_err());
        for bad in ["@second.rsp", "/out:wrong.exe", "/machine:arm64"] {
            assert!(native_args(bad).is_err());
        }
        assert!(response(&["line\nbreak".into()]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn interrupted_link_never_publishes_partial_executable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = NativeScratch::create().unwrap();
        let root = dir.join("Win SDK 雪");
        fs::create_dir(&root).unwrap();
        for file in ["kernel32.lib", "ucrt.lib", "msvcrt.lib", "vcruntime.lib"] {
            fs::write(root.join(file), b"").unwrap();
        }
        let linker = root.join("fake lld-link");
        fs::write(
            &linker,
            r#"#!/bin/sh
output=$(sed -n 's|^"/out:\(.*\)"$|\1|p' "$(printf '%s' "$1" | cut -c2-)")
printf partial > "$output" || exit 2
echo "interrupted after write" >&2
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&linker, fs::Permissions::from_mode(0o700)).unwrap();
        let bin = dir.join("good.exe");
        fs::write(&bin, b"original").unwrap();
        let inputs = LinkInputs {
            entry: NativeEntry::Object(b"entry"),
            object: b"body",
            runtime: None,
            runtime_archive: None,
            strip: true,
        };
        let cross = CrossLinkConfig {
            sysroot: Some(root),
            linker: Some(linker),
        };
        let err = link(inputs, LtoMode::None, &bin, &dir, &cross)
            .err()
            .unwrap();
        assert!(err.message.contains("interrupted after write"), "{err}");
        assert_eq!(fs::read(&bin).unwrap(), b"original");
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 2);
    }
}
