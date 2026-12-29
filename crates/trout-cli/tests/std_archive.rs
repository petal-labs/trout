use std::{path::Path, process::Command};
use trout_llvm::NativeScratch;

#[test]
fn exchanges_tar_gzip_and_zip_with_python() {
    let dir = NativeScratch::create().unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let binary = dir
        .join("archive")
        .with_extension(std::env::consts::EXE_EXTENSION);
    let build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["build", "--release", "--bin", "-o"])
        .arg(&binary)
        .arg(fixtures.join("archive_pipe.tr"))
        .output()
        .unwrap();
    assert!(build.status.success(), "{build:?}");
    let exchange = Command::new(if cfg!(windows) { "python" } else { "python3" })
        .arg(fixtures.join("archive_reference.py"))
        .arg(binary)
        .output()
        .unwrap();
    assert!(exchange.status.success(), "{exchange:?}");
}
