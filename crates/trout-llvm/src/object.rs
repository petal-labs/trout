use super::{LlvmArtifact, LlvmError, LtoMode, emit_llvm_ir_for_target};
use std::{path::Path, process::Command, time::Instant};
use trout_check::TargetProfile;
use trout_mir::MirModule;

/// Emits LLVM IR and compiles it with `clang -O3` to a native object file (`.o`).
pub fn compile_mir_to_o3_object(
    mir: &MirModule,
    scratch_dir: &Path,
) -> Result<LlvmArtifact, LlvmError> {
    compile_mir_to_o3_object_with_lto(mir, scratch_dir, LtoMode::None)
}

/// Emits LLVM IR and compiles it with `clang -O3` (optionally `-flto=thin` producing LLVM ThinLTO bitcode).
pub fn compile_mir_to_o3_object_with_lto(
    mir: &MirModule,
    scratch_dir: &Path,
    lto: LtoMode,
) -> Result<LlvmArtifact, LlvmError> {
    let target = TargetProfile::host().map_err(|message| LlvmError { message })?;
    compile_mir_to_object_for_target(mir, scratch_dir, lto, target)
}

pub fn compile_mir_to_object_for_target(
    mir: &MirModule,
    scratch_dir: &Path,
    lto: LtoMode,
    target: TargetProfile,
) -> Result<LlvmArtifact, LlvmError> {
    target
        .require_codegen()
        .map_err(|message| LlvmError { message })?;
    let start = Instant::now();
    let llvm_ir = emit_llvm_ir_for_target(mir, target);
    let work = super::NativeScratch::in_dir(scratch_dir).map_err(|e| LlvmError {
        message: format!("failed creating LLVM scratch directory: {e}"),
    })?;
    let ll_path = work.join("module.ll");
    let obj_path = work.join("module").with_extension(target.object_extension);

    std::fs::write(&ll_path, &llvm_ir).map_err(|e| LlvmError {
        message: format!("failed writing LLVM IR: {e}"),
    })?;

    let mut clang = Command::new(super::clang_binary());
    clang.args(["-O3", "-target", target.triple]);
    if target.is_linux() {
        clang.arg("-fPIC");
    }
    if target.is_wasi() {
        // Clang expands the profile's wasm32-wasip1 spelling to wasm32-unknown-wasip1.
        clang.arg("-Wno-override-module");
    }
    if lto == LtoMode::Thin {
        clang.arg("-flto=thin");
    }
    if target.is_linux() {
        clang.args(super::link::section_compile_args_for_target(target));
    }
    let status = clang
        .args(["-x", "ir", "-c"])
        .arg(&ll_path)
        .arg("-o")
        .arg(&obj_path)
        .output()
        .map_err(|e| LlvmError {
            message: format!("failed invoking `clang -O3`: {e}"),
        })?;

    if !status.status.success() {
        return Err(LlvmError {
            message: format!(
                "`clang -O3` ({}) failed: {}",
                lto.as_str(),
                String::from_utf8_lossy(&status.stderr)
            ),
        });
    }

    let object_bytes = std::fs::read(&obj_path).map_err(|e| LlvmError {
        message: format!("failed reading compiled LLVM .o: {e}"),
    })?;

    Ok(LlvmArtifact {
        llvm_ir,
        object_bytes,
        compile_time: start.elapsed(),
        lto,
    })
}

/// Returns `true` when `bytes` begins with LLVM bitcode magic (`BC\xC0\xDE` or bitcode wrapper `0x0B17C0DE`).
pub fn is_llvm_bitcode(bytes: &[u8]) -> bool {
    bytes.starts_with(b"BC\xc0\xde") || bytes.starts_with(&[0xDE, 0xC0, 0x17, 0x0B])
}
