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
fn cli_run_executes_fizzbuzz_identically_on_cranelift_and_llvm_o3() {
    let file = repo_root().join("examples/runnable/fizzbuzz.tr");

    let fmt = Command::new(trout_bin())
        .args(["fmt", "--check", file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        fmt.status.success(),
        "fizzbuzz.tr must be canonically formatted: {}",
        String::from_utf8_lossy(&fmt.stderr)
    );

    let cl = Command::new(trout_bin())
        .args(["run", "--backend", "cranelift", file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        cl.status.success(),
        "cranelift run failed: {}",
        String::from_utf8_lossy(&cl.stderr)
    );

    let ll = Command::new(trout_bin())
        .args(["run", "--backend", "llvm", file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        ll.status.success(),
        "llvm run failed: {}",
        String::from_utf8_lossy(&ll.stderr)
    );

    let cl_out = String::from_utf8(cl.stdout).unwrap();
    let ll_out = String::from_utf8(ll.stdout).unwrap();
    assert_eq!(cl_out, ll_out);
    assert_eq!(
        cl_out,
        "1\n2\nFizz\n4\nBuzz\nFizz\n7\n8\nFizz\nBuzz\n11\nFizz\n13\n14\nFizzBuzz\n"
    );
}

#[test]
fn cli_run_executes_inventory_and_generics_math_with_json_and_backend_parity() {
    let cases = [
        (
            "examples/runnable/inventory.tr",
            "inventory_ok\n3\n1\n11\n255\n-99\n",
        ),
        ("examples/runnable/generics_math.tr", "25\n55\n2.5\n6\n"),
    ];

    for (rel, expected_stdout) in cases {
        let path = repo_root().join(rel);

        let fmt = Command::new(trout_bin())
            .args(["fmt", "--check", path.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            fmt.status.success(),
            "{rel} must pass `trout fmt --check`: {}",
            String::from_utf8_lossy(&fmt.stderr)
        );

        let verify = Command::new(trout_bin())
            .args(["verify", path.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            verify.status.success(),
            "{rel} must pass `trout verify`: {}",
            String::from_utf8_lossy(&verify.stderr)
        );

        let cl = Command::new(trout_bin())
            .args(["run", "--backend", "cranelift", path.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(cl.status.success());
        let ll = Command::new(trout_bin())
            .args(["run", "--release", path.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(ll.status.success());

        let cl_out = String::from_utf8(cl.stdout).unwrap();
        let ll_out = String::from_utf8(ll.stdout).unwrap();
        assert_eq!(cl_out, expected_stdout, "stdout mismatch for {rel}");
        assert_eq!(cl_out, ll_out, "backend parity mismatch for {rel}");

        let json_run = Command::new(trout_bin())
            .args(["run", "--json", path.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(json_run.status.success());
        let jout = String::from_utf8(json_run.stdout).unwrap();
        assert!(jout.contains("\"exit_code\": 0"));
        assert!(jout.contains("\"backend\": \"cranelift\""));
    }
}
