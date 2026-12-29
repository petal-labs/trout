use std::fs;
use std::path::PathBuf;
use std::process::Command;

const STRIP: &str = if cfg!(windows) { "llvm-strip" } else { "strip" };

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
    let exe = dir
        .join(name)
        .with_extension(std::env::consts::EXE_EXTENSION);
    let build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", dir.join("cache"))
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
    let strip = Command::new(STRIP).arg(&exe).output().unwrap();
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
    if Command::new(STRIP).arg("--version").output().is_err() {
        assert!(
            std::env::var_os("CI").is_none(),
            "strip is required in CI to measure binary sizes"
        );
        eprintln!("skipping: strip is not installed");
        return;
    }
    // Ceilings are the measured stripped sizes plus headroom. Executables are padded to
    // the target's segment alignment, which sets the floor regardless of code size:
    // Mach-O arm64 uses 16 KB pages (hello: 33.8 KB, sieve and json_parse: 50.6 KB)
    // and the GNU linker on aarch64 Linux pads to 64 KB (every program here: 67.8 KB, of
    // which `.text` is about 3.5 KB). With ld.lld, which Linux links now prefer, aarch64
    // is about 15 KB; the 72 KB ceiling covers the GNU ld fallback. x86-64 Linux has 4 KB pages (hello 14 KB).
    let limits: [(&str, u64); 3] = if cfg!(target_os = "macos") {
        [
            ("hello", 40 * 1024),
            ("sieve", 56 * 1024),
            // json_parse sits on a 16 KB page boundary (50.6 KB locally, 67 KB with the
            // macos-15 CI toolchain), so it gets one more page; x86-64 Linux, with 4 KB
            // pages, is the tight guard against runtime growth.
            ("json_parse", 72 * 1024),
        ]
    } else if cfg!(target_arch = "aarch64") {
        [
            ("hello", 72 * 1024),
            ("sieve", 72 * 1024),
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
