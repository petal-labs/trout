//! Emit a Darwin probe before entering the fixed-frame function. Both Apple
//! Clang and upstream LLVM can lower this ordinary C ABI call and inline page
//! probes; the Darwin-specific x9 convention stays inside libtrout_rt.a.
use super::mir_ty_to_llvm;
use std::fmt::Write;
use trout_check::{TargetProfile, target::DARWIN_LARGE_FRAME_BYTES};
use trout_mir::{MirFn, MirType};

pub(super) fn header(out: &mut String, f: &MirFn, params: &str, bytes: u64, target: TargetProfile) {
    let ret = mir_ty_to_llvm(f.ret_ty);
    let name = &f.export_name;
    if target.is_wasm() {
        let linkage = if f.exported { "" } else { "internal " };
        let _ = write!(
            out,
            "define {linkage}{ret} @{name}({params}) local_unnamed_addr"
        );
        if target.is_freestanding_wasm() {
            // Keep optimized copies and fills inside linear memory without libc.
            if f.exported {
                let export = name.strip_prefix("trout_").unwrap_or(name);
                let _ = write!(out, r#" "wasm-export-name"="{export}""#);
            }
            let _ = write!(out, r#" "target-features"="+bulk-memory""#);
        }
        let _ = writeln!(out, " {{");
        return;
    }
    // MSVC x64 lowers large fixed frames through __chkstk. Leave probe
    // selection to the target and require SEH tables for non-leaf functions.
    let probes = if target == TargetProfile::WINDOWS_X64 {
        "uwtable"
    } else {
        r#""probe-stack"="inline-asm""#
    };
    let linkage = if f.exported { "dso_local" } else { "internal" };
    if target != TargetProfile::MACOS_ARM64 || bytes < DARWIN_LARGE_FRAME_BYTES {
        let _ = writeln!(
            out,
            "define {linkage} {ret} @{name}({params}) local_unnamed_addr {probes} {{"
        );
        return;
    }
    let _ = writeln!(out, "define {linkage} {ret} @{name}({params}) {probes} {{");
    let _ = writeln!(out, "  call void @trout_rt_probe_stack(i64 {bytes})");
    let args = f
        .params
        .iter()
        .map(|p| format!("{} %{}", mir_ty_to_llvm(p.ty), p.name))
        .collect::<Vec<_>>()
        .join(", ");
    if f.ret_ty == MirType::Unit {
        let _ = writeln!(out, "  call void @{name}.stack_body({args})\n  ret void");
    } else {
        let _ = writeln!(
            out,
            "  %stack.result = call {ret} @{name}.stack_body({args})\n  ret {ret} %stack.result"
        );
    }
    let _ = writeln!(
        out,
        "}}\n\ndefine internal {ret} @{name}.stack_body({params}) noinline {probes} {{"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use trout_mir::lower_to_mir;
    use trout_syntax::parse_source;

    #[test]
    fn linux_arm64_large_frames_use_inline_probes_without_runtime_call() {
        let src = include_str!("../../trout-cli/tests/fixtures/large_pool.tr");
        let mir = lower_to_mir("f", &[parse_source(src).unwrap()], &Default::default()).unwrap();
        let ir = crate::emit_llvm_ir_for_target(&mir, TargetProfile::LINUX_ARM64);
        assert!(ir.contains(r#""probe-stack"="inline-asm""#));
        assert!(!ir.contains("trout_rt_probe_stack"));
    }
}
