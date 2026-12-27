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

#[test]
fn ui_spike_draw_kernel_formats_verifies_and_meets_wasm_budget() {
    let bin = env!("CARGO_BIN_EXE_trout");
    let kernel = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../benchmarks/ui_web_spike/draw_kernel.tr");

    let fmt = Command::new(bin)
        .args(["fmt", "--check"])
        .arg(&kernel)
        .output()
        .expect("run trout fmt --check on draw_kernel.tr");
    assert!(
        fmt.status.success(),
        "draw_kernel.tr must be canonically formatted:\n{}",
        String::from_utf8_lossy(&fmt.stderr)
    );

    let verify = Command::new(bin)
        .args(["verify", "--strict"])
        .arg(&kernel)
        .output()
        .expect("run trout verify --strict on draw_kernel.tr");
    assert!(
        verify.status.success(),
        "draw_kernel.tr must verify strictly:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&verify.stdout),
        String::from_utf8_lossy(&verify.stderr)
    );

    if !wasm_support::available(TargetProfile::WASM32_UNKNOWN) {
        return;
    }

    let dir = NativeScratch::create().expect("create scratch dir");
    let wasm_out = dir.join("draw_kernel.wasm");
    let build = Command::new(bin)
        .args([
            "build",
            "--bin",
            "--target",
            "wasm32-unknown-unknown",
            "--lto=thin",
            "-o",
        ])
        .arg(&wasm_out)
        .arg(&kernel)
        .output()
        .expect("build draw_kernel.wasm");
    assert!(
        build.status.success(),
        "draw_kernel.wasm build failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    // Smoke-test zero-import instantiation, gzipped size <= 60 KB, and both draw-list kernels.
    let node_check = r#"
import fs from "node:fs";
import zlib from "node:zlib";
const bytes = fs.readFileSync(process.argv[1]);
const gz = zlib.gzipSync(bytes, { level: 9 });
if (gz.length > 60 * 1024) throw new Error(`gzip size ${gz.length} exceeds 60 KB`);
const mod = await WebAssembly.compile(bytes);
if (WebAssembly.Module.imports(mod).length !== 0) throw new Error("expected 0 Wasm imports");
const { exports } = await WebAssembly.instantiate(mod, {});
if (exports.abi_version() !== 1n) throw new Error(`bad abi_version ${exports.abi_version()}`);
const base = exports.memory.grow(10) * 65536;
const dv = new DataView(exports.memory.buffer);
const st = base, rHdr = base + 80, tHdr = base + 96, rData = base + 128, tData = base + 128 + 4096 * 12 * 8;
dv.setUint32(rHdr, rData, true); dv.setBigInt64(rHdr + 8, BigInt(4096 * 12), true);
dv.setUint32(tHdr, tData, true); dv.setBigInt64(tHdr + 8, BigInt(4096 * 6), true);
dv.setBigInt64(st + 0, 1n, true);
dv.setBigInt64(st + 8, 1280n * 64n, true);
dv.setBigInt64(st + 16, 800n * 64n, true);
dv.setBigInt64(st + 24, 0n, true);
dv.setBigInt64(st + 32, 64n, true);
dv.setBigInt64(st + 40, 2n, true);
exports.step_scroll_list(st, rHdr, tHdr, 2000n);
if (dv.getBigInt64(st + 48, true) !== 116n || dv.getBigInt64(st + 56, true) !== 47n || dv.getBigInt64(st + 64, true) !== 0n) {
  throw new Error(`unexpected scroll list counts at scrollY=0: ${dv.getBigInt64(st + 48, true)}/${dv.getBigInt64(st + 56, true)}`);
}
dv.setBigInt64(st + 24, 24n * 64n, true);
exports.step_scroll_list(st, rHdr, tHdr, 2000n);
if (dv.getBigInt64(st + 48, true) !== 121n || dv.getBigInt64(st + 56, true) !== 49n || dv.getBigInt64(st + 64, true) !== 0n) {
  throw new Error(`unexpected scroll list counts at scrollY=24: ${dv.getBigInt64(st + 48, true)}/${dv.getBigInt64(st + 56, true)}`);
}
exports.step_dense_grid(st, rHdr, tHdr, 50n, 40n, 32n * 64n, 16n * 64n);
if (dv.getBigInt64(st + 48, true) !== 2000n || dv.getBigInt64(st + 56, true) !== 2000n || dv.getBigInt64(st + 64, true) !== 0n) {
  throw new Error("unexpected dense grid counts");
}
console.log(`draw_kernel: ok raw=${bytes.length} gz=${gz.length}`);
"#;
    let run = Command::new("node")
        .args(["--input-type=module", "-e", node_check])
        .arg(&wasm_out)
        .output()
        .expect("run node draw_kernel smoke test");
    assert!(
        run.status.success(),
        "draw_kernel node check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(
        String::from_utf8_lossy(&run.stdout).contains("draw_kernel: ok"),
        "unexpected draw_kernel output: {}",
        String::from_utf8_lossy(&run.stdout)
    );
}
