//! Link a native entry point, compiled Trout object, and optional prebuilt runtime.
use super::{LlvmError, LtoMode, is_llvm_bitcode};
use std::{
    ffi::OsString,
    fs,
    path::Path,
    process::{Command, Output},
};

/// Returns the C compiler executable to use (`TROUT_CC` env override, defaulting to `clang`).
pub fn clang_binary() -> OsString {
    std::env::var_os("TROUT_CC")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| OsString::from("clang"))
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
        cmd.arg(opt).args(flags).arg(&entry).arg(object);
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
            .args(["-O3", "-x", "ir", "-c"])
            .arg(obj)
            .arg("-o")
            .arg(&native)
            .output()
            .map_err(link_io)?,
    )?;
    checked(link(&native, &[])?)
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
