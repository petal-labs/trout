//! Phase 8 ThinLTO & General-Pipeline 3-Way Differential Suite:
//!
//! Verifies that `compile_mir_to_o3_object_with_lto(..., LtoMode::Thin)` emits genuine
//! LLVM bitcode (`BC\xC0\xDE`), links cleanly into a standalone executable via
//! `link_native_executable`, and produces bit-identical stdout + exit code vs
//! `trout-mir::interp` and `trout-cranelift` on `examples/runnable/bench_matrix_pool.tr`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use trout_cranelift::compile_mir_to_object;
use trout_llvm::{
    LtoMode, compile_mir_to_o3_object_with_lto, is_llvm_bitcode, link_native_executable,
};
use trout_mir::interp::run_mir_main;
use trout_mir::lower_to_mir;
use trout_syntax::parse_source;

const STANDALONE_SHIM_C: &str = r#"
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

extern int64_t trout_main(void);

void trout_rt_print_i64(int64_t v) { printf("%lld\n", (long long)v); }
void trout_rt_print_f64(double v) { printf("%.6g\n", v); }
void trout_rt_print_str(const char *s) { printf("%s\n", s); }
void trout_rt_print_bytes(const int64_t *p, int64_t n) {
    for (int64_t i = 0; i < n; ++i) putchar((int)(p[i] & 0xFF));
    putchar('\n');
}
void trout_rt_trap(int64_t code) { exit((int)(code & 0xFF)); }

int main(void) {
    int64_t r = trout_main();
    printf("RET=%lld\n", (long long)r);
    return 0;
}
"#;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn thinlto_bitcode_and_standalone_binary_match_cranelift_and_interp() {
    let path = repo_root().join("examples/runnable/bench_matrix_pool.tr");
    let src = std::fs::read_to_string(&path).unwrap();
    let ast = parse_source(&src).unwrap();
    let mir = lower_to_mir("bench_matrix_pool", &[ast], &BTreeMap::new()).unwrap();

    // 1. Reference oracle via MIR interpreter
    let interp = run_mir_main(&mir, 2_000_000).unwrap();
    let mut expected = interp.stdout.join("\n");
    if !expected.is_empty() {
        expected.push('\n');
    }
    expected.push_str(&format!("RET={}\n", interp.ret_i64));
    assert_eq!(interp.ret_i64, 0);

    let scratch = std::env::temp_dir().join(format!("trout_p8_thinlto_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).unwrap();

    // 2. Cranelift standalone binary
    let cl_art = compile_mir_to_object(&mir).unwrap();
    let cl_bin = scratch.join("bench_cl");
    link_native_executable(
        STANDALONE_SHIM_C,
        &cl_art.object_bytes,
        LtoMode::None,
        "-O0",
        &cl_bin,
        &scratch.join("cl"),
    )
    .unwrap();
    let cl_run = Command::new(&cl_bin).output().unwrap();
    assert!(cl_run.status.success());
    let cl_stdout = String::from_utf8(cl_run.stdout).unwrap();

    // 3. LLVM -O3 ThinLTO bitcode + standalone binary
    let thin_art = compile_mir_to_o3_object_with_lto(&mir, &scratch, LtoMode::Thin).unwrap();
    assert_eq!(thin_art.lto, LtoMode::Thin);
    assert!(
        is_llvm_bitcode(&thin_art.object_bytes),
        "expected LLVM ThinLTO bitcode magic header, got {:?}",
        &thin_art.object_bytes[..8.min(thin_art.object_bytes.len())]
    );
    let thin_bin = scratch.join("bench_thinlto");
    link_native_executable(
        STANDALONE_SHIM_C,
        &thin_art.object_bytes,
        LtoMode::Thin,
        "-O3",
        &thin_bin,
        &scratch.join("thin"),
    )
    .unwrap();
    let thin_run = Command::new(&thin_bin).output().unwrap();
    assert!(thin_run.status.success());
    let thin_stdout = String::from_utf8(thin_run.stdout).unwrap();

    let _ = std::fs::remove_dir_all(&scratch);

    assert_eq!(cl_stdout, expected, "Cranelift diverged from MIR interp!");
    assert_eq!(thin_stdout, expected, "ThinLTO diverged from MIR interp!");
}
