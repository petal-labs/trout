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

fn trout_bin() -> &'static str {
    env!("CARGO_BIN_EXE_trout")
}

#[test]
fn cli_run_and_test_stdlib_dyn_and_tests_across_cranelift_and_llvm_o3() {
    let path = repo_root().join("examples/runnable/stdlib_dyn_and_tests.tr");

    // 1. Canonical formatting gate
    let fmt = Command::new(trout_bin())
        .args(["fmt", "--check", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        fmt.status.success(),
        "stdlib_dyn_and_tests.tr must pass `trout fmt --check`: {}",
        String::from_utf8_lossy(&fmt.stderr)
    );

    // 2. Native `trout run` parity across Cranelift dev and LLVM O3 release
    let cl_run = Command::new(trout_bin())
        .args(["run", "--backend", "cranelift", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        cl_run.status.success(),
        "Cranelift run failed: {}",
        String::from_utf8_lossy(&cl_run.stderr)
    );
    let ll_run = Command::new(trout_bin())
        .args(["run", "--release", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        ll_run.status.success(),
        "LLVM release run failed: {}",
        String::from_utf8_lossy(&ll_run.stderr)
    );
    let expected = "phase7:7\n55\n27\n75\n";
    assert_eq!(String::from_utf8(cl_run.stdout).unwrap(), expected);
    assert_eq!(String::from_utf8(ll_run.stdout).unwrap(), expected);

    // 3. Native `trout test --json` on Cranelift dev
    let cl_test = Command::new(trout_bin())
        .args(["test", "--json", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        cl_test.status.success(),
        "Cranelift `trout test` failed: {}\n{}",
        String::from_utf8_lossy(&cl_test.stdout),
        String::from_utf8_lossy(&cl_test.stderr)
    );
    let cl_json = String::from_utf8(cl_test.stdout).unwrap();
    assert!(cl_json.contains("\"ok\": true"));
    assert!(cl_json.contains("\"passed\": 4"));
    assert!(cl_json.contains("\"failed\": 0"));
    assert!(cl_json.contains("\"test_pool_str_bytes_and_fmt\""));
    assert!(cl_json.contains("\"test_arena_slice_and_slot_pools\""));
    assert!(cl_json.contains("\"test_scoped_dyn_and_pool_boxed_dyn\""));
    assert!(cl_json.contains("\"sim_deterministic_planner_smoke\""));

    // 4. Native `trout test --release --seed 0x12345678 --json` on LLVM O3
    let ll_test = Command::new(trout_bin())
        .args([
            "test",
            "--release",
            "--seed",
            "0x12345678",
            "--json",
            path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        ll_test.status.success(),
        "LLVM O3 `trout test --release` failed: {}",
        String::from_utf8_lossy(&ll_test.stderr)
    );
    let ll_json = String::from_utf8(ll_test.stdout).unwrap();
    assert!(ll_json.contains("\"backend\": \"llvm\""));
    assert!(ll_json.contains("\"seed\": \"0x12345678\""));
    assert!(ll_json.contains("\"ok\": true"));
    assert!(ll_json.contains("\"passed\": 4"));
}

#[test]
fn cli_test_reports_failing_assert_with_nonzero_exit_and_runs_remaining_tests() {
    let tmp = std::env::temp_dir().join(format!("trout_p7_fail_test_{}.tr", std::process::id()));
    let src = r#"
@test
fn test_passes() {
    assert_eq(2 + 2, 4)
}

@test
fn test_fails_assertion() {
    assert_eq(2 + 2, 5)
}

@test
fn test_also_runs_after_failure() {
    assert(true)
}
"#;
    std::fs::write(&tmp, src).unwrap();

    let out = Command::new(trout_bin())
        .args(["test", "--json", tmp.to_str().unwrap()])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&tmp);

    assert!(
        !out.status.success(),
        "failing `@test` MUST make `trout test` exit non-zero"
    );
    let json = String::from_utf8(out.stdout).unwrap();
    assert!(json.contains("\"ok\": false"), "got: {json}");
    assert!(json.contains("\"passed\": 2"), "got: {json}");
    assert!(json.contains("\"failed\": 1"), "got: {json}");
    assert!(json.contains("\"exit_code\": 100"), "got: {json}");
    assert!(json.contains("assertion failed"), "got: {json}");
}
