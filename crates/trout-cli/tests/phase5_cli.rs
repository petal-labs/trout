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
fn cli_run_executes_pool_image_invert_and_methods_closures_across_backends() {
    let cases = [
        (
            "examples/runnable/pool_image_invert.tr",
            "255\n200\n55\n0\n-1\n",
        ),
        ("examples/runnable/methods_and_pools.tr", "110\n1102\n72\n"),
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

        let cl = Command::new(trout_bin())
            .args(["run", "--backend", "cranelift", path.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            cl.status.success(),
            "cranelift run failed for {rel}: {}",
            String::from_utf8_lossy(&cl.stderr)
        );

        let ll = Command::new(trout_bin())
            .args(["run", "--release", path.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            ll.status.success(),
            "llvm run failed for {rel}: {}",
            String::from_utf8_lossy(&ll.stderr)
        );

        let cl_out = String::from_utf8(cl.stdout).unwrap();
        let ll_out = String::from_utf8(ll.stdout).unwrap();
        assert_eq!(cl_out, expected_stdout, "stdout mismatch for {rel}");
        assert_eq!(cl_out, ll_out, "Cranelift != LLVM O3 for {rel}");
    }
}

#[test]
fn cli_manifest_resolves_multifile_project_and_enforces_trust_policy() {
    let manifest = repo_root().join("examples/project_demo/trout.toml");

    let verify = Command::new(trout_bin())
        .args(["verify", "--json", "--manifest", manifest.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "manifest verify failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let v_out = String::from_utf8(verify.stdout).unwrap();
    assert!(v_out.contains("\"verified\": true"));

    let cl = Command::new(trout_bin())
        .args(["run", "--manifest", manifest.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(cl.status.success());

    let ll = Command::new(trout_bin())
        .args(["run", "--release", "--manifest", manifest.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(ll.status.success());

    let expected = "100\n6\n125\n30\n";
    assert_eq!(String::from_utf8(cl.stdout).unwrap(), expected);
    assert_eq!(String::from_utf8(ll.stdout).unwrap(), expected);

    // Test `[trust]` enforcement via trout.toml: approved passes, unapproved fails L0102
    let tmp = std::env::temp_dir().join(format!("trout_trust_cli_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(
        tmp.join("src/main.tr"),
        "trusted extern \"C\" {\n    fn c_clock_ns() -> i64 ! FFI\n}\nfn main() -> i64 { 0 }\n",
    )
    .unwrap();

    // Without `[trust].modules` -> MUST fail with L0102
    std::fs::write(
        tmp.join("trout.toml"),
        "[package]\nname = \"t\"\nentry = \"src/main.tr\"\n[trust]\nmodules = []\n",
    )
    .unwrap();
    let denied = Command::new(trout_bin())
        .args([
            "check",
            "--manifest",
            tmp.join("trout.toml").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("L0102"));

    // With `[trust].modules = ["src/main.tr"]` -> passes check & appears in trust-audit!
    std::fs::write(
        tmp.join("trout.toml"),
        "[package]\nname = \"t\"\nentry = \"src/main.tr\"\n[trust]\nmodules = [\"src/main.tr\"]\n",
    )
    .unwrap();
    let allowed = Command::new(trout_bin())
        .args([
            "check",
            "--manifest",
            tmp.join("trout.toml").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        allowed.status.success(),
        "approved trust module should pass check: {}",
        String::from_utf8_lossy(&allowed.stderr)
    );
    let audit = Command::new(trout_bin())
        .args([
            "query",
            "trust-audit",
            "--json",
            "--manifest",
            tmp.join("trout.toml").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(audit.status.success());
    assert!(
        String::from_utf8(audit.stdout)
            .unwrap()
            .contains("c_clock_ns")
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
