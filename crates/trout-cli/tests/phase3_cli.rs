//! Phase 3 CLI integration tests: `trout sim` DST, `trout bench`, and `moving_avg` f64 LLVM IR.

use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn trout_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_trout"))
}

#[test]
fn cli_sim_runs_deterministic_fetch_context_simulation_with_cancel_ack() {
    let out = Command::new(trout_bin())
        .args(["sim", "--seed", "0xA1B2C3D4", "--json"])
        .output()
        .expect("failed running trout sim");
    assert!(
        out.status.success(),
        "trout sim failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"deterministic\": true"));
    assert!(stdout.contains("\"retried_count\": 1"));
    assert!(stdout.contains("\"cancelled_acked\": 1"));
    assert!(stdout.contains("\"reclaim_after_ack\": true"));
    assert!(stdout.contains("\"leaked_handles\": 0"));
}

#[test]
fn cli_bench_compares_cranelift_and_llvm_o3_compile_latency() {
    let root = repo_root();
    let out = Command::new(trout_bin())
        .args([
            "bench",
            "--iters",
            "2",
            "--json",
            root.join("examples/prefix_sums/prefix.spec.tr")
                .to_str()
                .unwrap(),
            root.join("examples/prefix_sums/prefix.tr")
                .to_str()
                .unwrap(),
        ])
        .output()
        .expect("failed running trout bench");
    assert!(
        out.status.success(),
        "trout bench failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"cranelift_p50_us\""));
    assert!(stdout.contains("\"llvm_o3_p50_us\""));
}

#[test]
fn cli_build_llvm_emits_strict_ieee754_for_moving_avg() {
    let root = repo_root();
    let out = Command::new(trout_bin())
        .args([
            "build",
            "--backend",
            "llvm",
            "--emit-ir",
            "--allow-unverified",
            root.join("examples/moving_avg/stats.spec.tr")
                .to_str()
                .unwrap(),
            root.join("examples/moving_avg/stats.tr").to_str().unwrap(),
        ])
        .output()
        .expect("failed running trout build moving_avg");
    assert!(
        out.status.success(),
        "moving_avg build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ir = String::from_utf8_lossy(&out.stdout);
    assert!(ir.contains("define dso_local void @trout_moving_avg"));
    assert!(ir.contains("fadd double"));
    assert!(ir.contains("fdiv double"));
    assert!(!ir.contains("fadd fast"));
}
