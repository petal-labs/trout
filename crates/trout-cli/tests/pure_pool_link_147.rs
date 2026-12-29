use std::fs;
use std::path::PathBuf;
use std::process::Command;

const NM: &str = if cfg!(windows) { "llvm-nm" } else { "nm" };

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn pure_pool_binary_links_no_io_runtime() {
    if Command::new(NM).arg("--version").output().is_err() {
        assert!(
            std::env::var_os("CI").is_none(),
            "nm is required in CI to check the linked symbols"
        );
        eprintln!("skipping: nm is not installed");
        return;
    }
    let dir = std::env::temp_dir().join(format!("trout_pure_pool_147_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let exe = dir
        .join("sieve")
        .with_extension(std::env::consts::EXE_EXTENSION);
    let build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", dir.join("cache"))
        .args(["build", "--bin", "--release", "--symbols", "-o"])
        .arg(&exe)
        .arg(repo_root().join("benchmarks/trout/sieve.tr"))
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let nm = Command::new(NM).arg(&exe).output().unwrap();
    let symbols = String::from_utf8_lossy(&nm.stdout).to_lowercase();
    fs::remove_dir_all(&dir).ok();
    assert!(
        symbols.contains("trout_rt_vm_drop"),
        "sieve must link the pool teardown"
    );
    for forbidden in ["brotli", "ml_dsa"] {
        assert!(
            !symbols.contains(forbidden),
            "a pure-pool program must not link `{forbidden}`"
        );
    }
}
