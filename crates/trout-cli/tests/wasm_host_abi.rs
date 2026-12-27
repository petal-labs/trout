mod wasm_support;

use std::path::PathBuf;
use std::process::Command;
use trout_check::TargetProfile;
use trout_llvm::NativeScratch;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/wasm_abi")
        .join(name)
}

#[test]
fn wasm_abi_probe_formats_and_verifies_strictly() {
    let bin = env!("CARGO_BIN_EXE_trout");
    let probe = fixture("abi_probe.tr");

    let fmt = Command::new(bin)
        .args(["fmt", "--check"])
        .arg(&probe)
        .output()
        .expect("run trout fmt --check");
    assert!(
        fmt.status.success(),
        "abi_probe.tr must be canonically formatted:\n{}",
        String::from_utf8_lossy(&fmt.stderr)
    );

    let verify = Command::new(bin)
        .args(["verify", "--strict"])
        .arg(&probe)
        .output()
        .expect("run trout verify --strict");
    assert!(
        verify.status.success(),
        "abi_probe.tr must verify strictly:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&verify.stdout),
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn freestanding_wasm_host_abi_roundtrip_and_memory_growth() {
    if !wasm_support::available(TargetProfile::WASM32_UNKNOWN) {
        return;
    }

    let bin = env!("CARGO_BIN_EXE_trout");
    let probe = fixture("abi_probe.tr");
    let host_script = fixture("host_test.mjs");
    let dir = NativeScratch::create().expect("create scratch dir");

    for lto in ["off", "thin"] {
        let wasm_out = dir.join(format!("abi_probe_{lto}.wasm"));
        let build = Command::new(bin)
            .args([
                "build",
                "--bin",
                "--target",
                "wasm32-unknown-unknown",
                &format!("--lto={lto}"),
                "-o",
            ])
            .arg(&wasm_out)
            .arg(&probe)
            .output()
            .expect("build freestanding wasm");
        assert!(
            build.status.success(),
            "wasm build (--lto={lto}) failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );

        let run = Command::new("node")
            .arg(&host_script)
            .arg(&wasm_out)
            .output()
            .expect("run node host_test.mjs");
        assert!(
            run.status.success(),
            "host_test.mjs failed (--lto={lto}):\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(
            String::from_utf8_lossy(&run.stdout).contains("wasm_host_abi: ok"),
            "unexpected host_test.mjs output: {}",
            String::from_utf8_lossy(&run.stdout)
        );
    }
}
