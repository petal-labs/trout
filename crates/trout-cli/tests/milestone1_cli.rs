//! End-to-end Milestone 1 CLI integration tests exercising the `trout` binary directly.

use std::path::PathBuf;
use std::process::Command;
use trout_kernel::JsonVal;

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
fn cli_verifies_milestone1_prefix_sums_and_returns_proven_json() {
    let root = repo_root();
    let out = Command::new(trout_bin())
        .args([
            "verify",
            "--json",
            root.join("examples/prefix_sums/prefix.spec.tr")
                .to_str()
                .unwrap(),
            root.join("examples/prefix_sums/prefix.tr")
                .to_str()
                .unwrap(),
        ])
        .output()
        .expect("failed to execute trout");
    assert!(
        out.status.success(),
        "expected verify success, stderr: {}\nstdout: {}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"verified\": true"));
    assert!(stdout.contains("\"status\": \"proven\""));
    assert!(stdout.contains("\"cert_hash\": \"sha256:"));
}

#[test]
fn cli_reports_no_certificate_for_function_without_contracts() {
    let root = repo_root();
    let out = Command::new(trout_bin())
        .args([
            "verify",
            root.join("examples/moving_avg/stats.tr").to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("failed to execute trout");
    assert!(out.status.success(), "expected verify success");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let json = trout_lsp::json_rpc::parse_json(&stdout).expect("verify --json is valid JSON");
    let JsonVal::Object(top) = json else {
        panic!("verify --json is not an object");
    };
    let Some(JsonVal::Array(reports)) = top.get("reports") else {
        panic!("verify --json has no reports array");
    };
    let report = reports
        .iter()
        .find_map(|r| match r {
            JsonVal::Object(o)
                if matches!(o.get("symbol"), Some(JsonVal::Str(s)) if s == "math.stats::moving_avg") =>
            {
                Some(o)
            }
            _ => None,
        })
        .expect("moving_avg report present");
    assert!(matches!(report.get("status"), Some(JsonVal::Str(s)) if s == "proven"));
    assert!(matches!(report.get("tier"), Some(JsonVal::Str(s)) if s == "none"));
    assert!(!report.contains_key("cert_hash"));
    assert!(!report.contains_key("cache_key"));
}

#[test]
fn cli_refutes_prefix_sums_wrong_len_mutant_with_validated_counterexample() {
    let root = repo_root();
    let out = Command::new(trout_bin())
        .args([
            "verify",
            "--json",
            root.join("examples/prefix_sums/prefix.spec.tr")
                .to_str()
                .unwrap(),
            root.join("examples/mutants/prefix_sums_wrong_len.tr")
                .to_str()
                .unwrap(),
        ])
        .output()
        .expect("failed to execute trout");
    assert!(!out.status.success(), "mutant must fail verification");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"verified\": false"));
    assert!(stdout.contains("\"status\": \"refuted\""));
    assert!(stdout.contains("\"code\": \"V0104\""));
    assert!(stdout.contains("\"validated\": true"));
}

#[test]
fn cli_returns_unknown_on_rlimit_exhaustion_without_counterexample() {
    let root = repo_root();
    let out = Command::new(trout_bin())
        .args([
            "verify",
            "--json",
            "--rlimit",
            "0",
            root.join("examples/prefix_sums/prefix.spec.tr")
                .to_str()
                .unwrap(),
            root.join("examples/prefix_sums/prefix.tr")
                .to_str()
                .unwrap(),
        ])
        .output()
        .expect("failed to execute trout");
    assert!(
        !out.status.success(),
        "unknown proof must fail verified build"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"status\": \"unknown\""));
    assert!(stdout.contains("\"reason\": \"rlimit_exceeded\""));
    assert!(!stdout.contains("\"counterexample\""));
}

#[test]
fn cli_catches_ghost_helper_tampering_against_baseline_spec_lock() {
    let root = repo_root();
    let tmp_lock = std::env::temp_dir().join("trout_test_auth_baseline.lock.spec");

    let lock_out = Command::new(trout_bin())
        .args([
            "spec",
            "lock",
            root.join("examples/spec_lock_tamper/auth.spec.tr")
                .to_str()
                .unwrap(),
            root.join("examples/spec_lock_tamper/auth_helpers.tr")
                .to_str()
                .unwrap(),
            "-o",
            tmp_lock.to_str().unwrap(),
        ])
        .output()
        .expect("failed to execute trout spec lock");
    assert!(lock_out.status.success());

    // Now swap ONLY the external ghost helper while keeping auth.spec.tr byte-identical!
    let verify_out = Command::new(trout_bin())
        .args([
            "verify",
            "--json",
            "--lock-baseline",
            tmp_lock.to_str().unwrap(),
            root.join("examples/spec_lock_tamper/auth.spec.tr")
                .to_str()
                .unwrap(),
            root.join("examples/mutants/auth_helpers_tampered.tr")
                .to_str()
                .unwrap(),
            root.join("examples/spec_lock_tamper/auth.tr")
                .to_str()
                .unwrap(),
        ])
        .output()
        .expect("failed to execute trout verify");
    let _ = std::fs::remove_file(&tmp_lock);
    assert!(
        !verify_out.status.success(),
        "tampered ghost helper must fail lock baseline"
    );
    let stdout = String::from_utf8_lossy(&verify_out.stdout);
    assert!(stdout.contains("\"code\": \"L0101\""));
}

#[test]
fn cli_query_surface_and_layout_produce_structured_json() {
    let root = repo_root();
    let surface = Command::new(trout_bin())
        .args([
            "query",
            "surface",
            "--json",
            root.join("examples/prefix_sums/prefix.spec.tr")
                .to_str()
                .unwrap(),
        ])
        .output()
        .expect("failed to run query surface");
    assert!(surface.status.success());
    let s_out = String::from_utf8_lossy(&surface.stdout);
    assert!(s_out.contains("math.prefix::prefix_sums"));
    assert!(s_out.contains("Alloc(p)"));
    assert!(s_out.contains("mut p: @stack"));

    let layout = Command::new(trout_bin())
        .args([
            "query",
            "layout",
            "--json",
            root.join("examples/fetch_context/planner.spec.tr")
                .to_str()
                .unwrap(),
            root.join("examples/fetch_context/planner.tr")
                .to_str()
                .unwrap(),
        ])
        .output()
        .expect("failed to run query layout");
    assert!(layout.status.success());
    let l_out = String::from_utf8_lossy(&layout.stdout);
    assert!(l_out.contains("\"Context\""));
    assert!(l_out.contains("\"agent.planner::fetch_context\""));
}
