//! Link-content checks for the per-subsystem runtime entry points (#169): a program links a
//! subsystem's code only when it calls that subsystem.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn has_nm() -> bool {
    if Command::new("nm").arg("--version").output().is_ok() {
        return true;
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "nm is required in CI to check the linked symbols"
    );
    eprintln!("skipping: nm is not installed");
    false
}

/// Builds `source` with `--bin --release`, plus `--symbols` when asked, into `dir`.
fn build(dir: &Path, source: &Path, symbols: bool) -> PathBuf {
    let exe = dir.join(if symbols { "with_symbols" } else { "stripped" });
    let mut args = vec!["build", "--bin", "--release"];
    if symbols {
        args.push("--symbols");
    }
    let build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", dir.join("cache"))
        .args(args)
        .arg("-o")
        .arg(&exe)
        .arg(source)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    exe
}

/// Lowercased `nm` listing of `source` built with symbols.
fn symbols(name: &str, source: &Path) -> String {
    let dir = std::env::temp_dir().join(format!("trout_split_169_{}_{name}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let exe = build(&dir, source, true);
    let nm = Command::new("nm").arg(&exe).output().unwrap();
    assert!(
        nm.status.success(),
        "{}",
        String::from_utf8_lossy(&nm.stderr)
    );
    let symbols = String::from_utf8_lossy(&nm.stdout).to_lowercase();
    let stripped = build(&dir, source, false);
    eprintln!(
        "{name}: {} bytes stripped (--bin --release)",
        fs::metadata(stripped).unwrap().len()
    );
    fs::remove_dir_all(&dir).ok();
    symbols
}

#[test]
fn sha256_program_links_no_compression_or_pq() {
    if !has_nm() {
        return;
    }
    let symbols = symbols(
        "sha256_rt_4mb",
        &repo_root().join("benchmarks/trout/sha256_rt_4mb.tr"),
    );
    assert!(
        symbols.contains("trout_rt_crypto_hash_input"),
        "sha256_rt_4mb must call the CryptoHash entry point"
    );
    for forbidden in ["brotli", "ruzstd", "ml_dsa"] {
        assert!(
            !symbols.contains(forbidden),
            "a SHA-256 program must not link `{forbidden}`"
        );
    }
}

#[test]
fn compression_program_links_brotli() {
    if !has_nm() {
        return;
    }
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/compression_pipe.tr");
    let symbols = symbols("compression_pipe", &fixture);
    assert!(
        symbols.contains("brotli"),
        "a std::compress program must link brotli, or the negative checks prove nothing"
    );
}
