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

fn assert_scaffold_policy(manifest: &std::path::Path) {
    let text = std::fs::read_to_string(manifest).unwrap();
    let policy = trout_check::TroutManifest::parse_toml(&text).unwrap();
    assert!(text.lines().any(|line| line == "[verify]"));
    assert_eq!(policy.rlimit, 100_000);
}

#[test]
fn cli_new_scaffold_verify_cache_test_and_build_standalone_thinlto_binary() {
    let base = std::env::temp_dir().join(format!("trout_p8_new_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    let proj_dir = base.join("demo_app");
    let manifest = proj_dir.join("trout.toml");
    let main_tr = proj_dir.join("src/main.tr");
    let cache_dir = base.join("disk_cache");
    let out_bin = base.join("demo_app_bin");

    // 1. `trout new <dir> --json`
    let new_out = Command::new(trout_bin())
        .args(["new", proj_dir.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        new_out.status.success(),
        "`trout new` failed: {}",
        String::from_utf8_lossy(&new_out.stderr)
    );
    let new_json = String::from_utf8(new_out.stdout).unwrap();
    assert!(new_json.contains("\"name\": \"demo_app\""));
    assert_scaffold_policy(&manifest);
    assert!(main_tr.exists());

    // 2. Scaffolded code MUST already be canonically formatted
    let fmt = Command::new(trout_bin())
        .args(["fmt", "--check", main_tr.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        fmt.status.success(),
        "scaffolded main.tr must pass `trout fmt --check`: {}",
        String::from_utf8_lossy(&fmt.stderr)
    );

    // 3. Cold `trout verify --cache-dir` writes proofs to disk; warm call hits disk cache!
    let ver_cold = Command::new(trout_bin())
        .args([
            "verify",
            "--json",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--manifest",
            manifest.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        ver_cold.status.success(),
        "cold verify failed: {}",
        String::from_utf8_lossy(&ver_cold.stderr)
    );
    let cold_json = String::from_utf8(ver_cold.stdout).unwrap();
    assert!(cold_json.contains("\"verified\": true"));
    assert!(cold_json.contains("\"disk_proof_hits\": 0"));
    assert!(!cold_json.contains("\"disk_proof_writes\": 0"));

    let ver_warm = Command::new(trout_bin())
        .args([
            "verify",
            "--json",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--manifest",
            manifest.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(ver_warm.status.success());
    let warm_json = String::from_utf8(ver_warm.stdout).unwrap();
    assert!(warm_json.contains("\"verified\": true"));
    assert!(
        !warm_json.contains("\"disk_proof_hits\": 0"),
        "expected warm proof disk cache hit, got: {warm_json}"
    );

    // 4. `trout test --manifest` passes both `@test` and `@sim_test`
    let test_out = Command::new(trout_bin())
        .args(["test", "--json", "--manifest", manifest.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        test_out.status.success(),
        "scaffolded `trout test` failed: {}",
        String::from_utf8_lossy(&test_out.stderr)
    );
    let test_json = String::from_utf8(test_out.stdout).unwrap();
    assert!(test_json.contains("\"ok\": true"));
    assert!(test_json.contains("\"passed\": 2"));

    // 5. Cold & warm `trout build --bin --release --lto=thin --cache-dir`
    let b_cold = Command::new(trout_bin())
        .args([
            "build",
            "--bin",
            "--release",
            "--lto=thin",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--json",
            "-o",
            out_bin.to_str().unwrap(),
            "--manifest",
            manifest.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        b_cold.status.success(),
        "cold ThinLTO binary build failed: {}",
        String::from_utf8_lossy(&b_cold.stderr)
    );
    let bc_json = String::from_utf8(b_cold.stdout).unwrap();
    assert!(bc_json.contains("\"artifact_kind\": \"binary\""));
    assert!(bc_json.contains("\"lto\": \"thin\""));
    assert!(bc_json.contains("\"object_cache_hit\": false"));

    let b_warm = Command::new(trout_bin())
        .args([
            "build",
            "--bin",
            "--release",
            "--lto=thin",
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--json",
            "-o",
            out_bin.to_str().unwrap(),
            "--manifest",
            manifest.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(b_warm.status.success());
    let bw_json = String::from_utf8(b_warm.stdout).unwrap();
    assert!(
        bw_json.contains("\"object_cache_hit\": true"),
        "expected warm object cache hit, got: {bw_json}"
    );

    // 6. Execute standalone packaged binary directly (zero compiler/runtime wrapper!)
    let exec = Command::new(&out_bin).output().unwrap();
    assert!(exec.status.success());
    assert_eq!(String::from_utf8(exec.stdout).unwrap(), "demo_app:100\n");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn cli_init_and_general_pipeline_bench_report_compile_and_runtime_parity() {
    // 1. `trout init` inside an existing empty directory
    let init_dir = std::env::temp_dir().join(format!("trout_p8_init_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&init_dir);
    std::fs::create_dir_all(&init_dir).unwrap();

    let init_out = Command::new(trout_bin())
        .args(["init", init_dir.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        init_out.status.success(),
        "`trout init` failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    assert_scaffold_policy(&init_dir.join("trout.toml"));
    assert!(init_dir.join("src/main.tr").exists());

    // Re-running `trout init` must refuse to overwrite existing project
    let init_dup = Command::new(trout_bin())
        .args(["init", init_dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!init_dup.status.success());
    let _ = std::fs::remove_dir_all(&init_dir);

    // 2. General-pipeline compile + runtime benchmark with bit-identical backend parity
    let bench_file = repo_root().join("examples/runnable/bench_matrix_pool.tr");
    let fmt = Command::new(trout_bin())
        .args(["fmt", "--check", bench_file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        fmt.status.success(),
        "bench_matrix_pool.tr must be formatted"
    );

    let bench = Command::new(trout_bin())
        .args([
            "bench",
            "--iters",
            "3",
            "--json",
            bench_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        bench.status.success(),
        "`trout bench` failed: {}",
        String::from_utf8_lossy(&bench.stderr)
    );
    let b_json = String::from_utf8(bench.stdout).unwrap();
    assert!(b_json.contains("\"cranelift_p50_us\""));
    assert!(b_json.contains("\"llvm_o3_p50_us\""));
    assert!(b_json.contains("\"cranelift_run_p50_us\""));
    assert!(b_json.contains("\"llvm_o3_run_p50_us\""));
    assert!(b_json.contains("\"parity_ok\": true"), "got: {b_json}");
}

/// `trout new` and `trout init` derive the package name from the directory name, so a
/// name the manifest parser refuses is refused up front, with a valid suggestion, and
/// nothing is written.
#[test]
fn scaffolds_refuse_directory_names_that_are_not_package_names() {
    let base = std::env::temp_dir().join(format!("trout_p8_names_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    let bad = base.join("MyApp");
    let out = Command::new(trout_bin())
        .args(["new", bad.to_str().unwrap()])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "`trout new MyApp` accepted");
    assert!(err.contains("E0149"), "{err}");
    assert!(err.contains("`MyApp`"), "{err}");
    assert!(err.contains("myapp"), "{err}");
    assert!(!bad.exists(), "`trout new` created a directory it refused");

    let good = base.join("my-app");
    let out = Command::new(trout_bin())
        .args(["new", good.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = std::fs::read_to_string(good.join("trout.toml")).unwrap();
    let manifest = trout_check::TroutManifest::parse_toml(&text).unwrap();
    assert_eq!(manifest.package_name, "my-app");

    let init_dir = base.join("Bad.Name");
    std::fs::create_dir_all(&init_dir).unwrap();
    let out = Command::new(trout_bin())
        .args(["init", init_dir.to_str().unwrap()])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "`trout init` in `Bad.Name` accepted");
    assert!(err.contains("E0149"), "{err}");
    assert!(err.contains("bad-name"), "{err}");
    assert_eq!(std::fs::read_dir(&init_dir).unwrap().count(), 0);
    let _ = std::fs::remove_dir_all(&base);
}

/// A warm proof cache never hides a spec gap: a spec function implemented only by test
/// code fails `verify` on every run, cold or warm.
#[test]
fn warm_proof_cache_never_hides_a_spec_gap() {
    let base = std::env::temp_dir().join(format!("trout_p8_gap_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("app/src")).unwrap();
    let manifest = base.join("app/trout.toml");
    std::fs::write(
        &manifest,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n",
    )
    .unwrap();
    std::fs::write(
        base.join("app/src/main.tr"),
        "spec pol {\n    pub fn f(x: i64) -> i64\n      ens ret >= 1\n}\n\n\
         impl pol {\n    @test\n    fn f(x: i64) -> i64 {\n        1\n    }\n}\n\n\
         pub fn g() -> i64 {\n    1\n}\n",
    )
    .unwrap();
    let cache_dir = base.join("disk_cache");
    for run in ["cold", "warm"] {
        let out = Command::new(trout_bin())
            .args([
                "verify",
                "--cache-dir",
                cache_dir.to_str().unwrap(),
                "--manifest",
                manifest.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(!out.status.success(), "{run} verify passed:\n{stdout}");
        assert!(stdout.contains("pol::f -> unknown"), "{run}:\n{stdout}");
    }
    let _ = std::fs::remove_dir_all(&base);
}

/// Two impls of one spec for different types are two symbols: a proof of one never
/// answers for the other, cold or warm.
#[test]
fn warm_proof_cache_keeps_impls_of_one_spec_apart() {
    let base = std::env::temp_dir().join(format!("trout_p8_impls_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("app/src")).unwrap();
    let manifest = base.join("app/trout.toml");
    std::fs::write(
        &manifest,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nentry = \"src/main.tr\"\n",
    )
    .unwrap();
    std::fs::write(
        base.join("app/src/main.tr"),
        "spec Scorer {\n    fn score(self, x: i64) -> i64\n      ens ret >= 0\n}\n\n\
         pub struct A {\n    v: i64,\n}\n\npub struct B {\n    v: i64,\n}\n\n\
         impl Scorer for A {\n    pub fn score(self, x: i64) -> i64 {\n        1\n    }\n}\n\n\
         impl Scorer for B {\n    pub fn score(self, x: i64) -> i64 {\n        0 - 1\n    }\n}\n",
    )
    .unwrap();
    let cache_dir = base.join("disk_cache");
    for run in ["cold", "warm"] {
        let out = Command::new(trout_bin())
            .args([
                "verify",
                "--cache-dir",
                cache_dir.to_str().unwrap(),
                "--manifest",
                manifest.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(!out.status.success(), "{run} verify passed:\n{stdout}");
        assert!(
            stdout.contains("A::Scorer::score -> proven"),
            "{run}:\n{stdout}"
        );
        assert!(
            stdout.contains("B::Scorer::score -> refuted"),
            "{run}:\n{stdout}"
        );
    }
    let _ = std::fs::remove_dir_all(&base);
}
