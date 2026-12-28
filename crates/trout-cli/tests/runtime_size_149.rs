use std::fs;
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

/// Stripped size of `benchmarks/trout/<name>.tr` built with `--bin --release`.
fn stripped_size(name: &str) -> u64 {
    let dir = std::env::temp_dir().join(format!("trout_rt_size_149_{}_{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let exe = dir.join(name);
    let build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--bin", "--release", "-o"])
        .arg(&exe)
        .arg(repo_root().join(format!("benchmarks/trout/{name}.tr")))
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let strip = Command::new("strip").arg(&exe).output().unwrap();
    assert!(
        strip.status.success(),
        "{}",
        String::from_utf8_lossy(&strip.stderr)
    );
    let size = fs::metadata(&exe).unwrap().len();
    fs::remove_dir_all(&dir).ok();
    size
}

#[test]
fn hello_and_pure_pool_binaries_are_small() {
    if Command::new("strip").arg("--version").output().is_err() && !cfg!(target_os = "macos") {
        assert!(
            std::env::var_os("CI").is_none(),
            "strip is required in CI to measure binary sizes"
        );
        eprintln!("skipping: strip is not installed");
        return;
    }
    // Mach-O arm64 pads each segment to 16 KB pages, so a stripped executable has
    // a floor of about 32 KB regardless of code size; the macOS ceilings are the
    // measured sizes plus one page of headroom.
    let limits: [(&str, u64); 3] = if cfg!(target_os = "macos") {
        [
            ("hello", 40 * 1024),
            ("sieve", 56 * 1024),
            ("json_parse", 72 * 1024),
        ]
    } else {
        [
            ("hello", 25 * 1024),
            ("sieve", 25 * 1024),
            ("json_parse", 40 * 1024),
        ]
    };
    for (name, limit) in limits {
        let size = stripped_size(name);
        eprintln!("{name}: {size} bytes stripped");
        assert!(size < limit, "{name} is {size} bytes, limit {limit}");
    }
}
