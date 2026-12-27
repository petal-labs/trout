mod wasm_support;

use std::{path::Path, process::Command};
use trout_check::TargetProfile;

#[test]
fn published_siphash_and_blake3_vectors() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hash_vectors.tr");
    let mut targets = vec![vec!["--backend", "cranelift"], vec!["--release"]];
    if wasm_support::available(TargetProfile::WASM32_WASIP1) {
        targets.push(vec!["--target", "wasm32-wasip1"]);
    }
    for flags in targets {
        let output = Command::new(env!("CARGO_BIN_EXE_trout"))
            .arg("test")
            .args(&flags)
            .arg(&fixture)
            .output()
            .unwrap();
        assert!(output.status.success(), "{flags:?}: {output:?}");
    }
}
