mod wasm_support;

use std::path::PathBuf;
use std::process::Command;
use trout_check::TargetProfile;
use trout_llvm::NativeScratch;

const WASM_SOURCES: [&str; 11] = [
    "frame",
    "layout",
    "draw",
    "edit",
    "a11y",
    "view",
    "test_host",
    "engine",
    "core_step",
    "todo",
    "web",
];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn build_web_wasm(out: &std::path::Path) {
    let src = repo_root().join("packages/trout-ui/src");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_trout"));
    cmd.current_dir(&src).args([
        "build",
        "--bin",
        "--release",
        "--lto",
        "thin",
        "--target",
        "wasm32-unknown-unknown",
        "-o",
    ]);
    cmd.arg(out);
    for name in WASM_SOURCES {
        cmd.arg(format!("{name}.tr"));
    }
    let build = cmd.output().expect("build trout-ui web wasm");
    assert!(
        build.status.success(),
        "web wasm build failed:\n{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
}

#[test]
fn trout_ui_web_core_is_formatted_and_strictly_verified() {
    let src = repo_root().join("packages/trout-ui/src");
    let files: Vec<String> = WASM_SOURCES.iter().map(|n| format!("{n}.tr")).collect();
    for args in [vec!["fmt", "--check"], vec!["verify", "--strict"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .current_dir(&src)
            .args(&args)
            .args(&files)
            .output()
            .expect("run trout");
        assert!(
            out.status.success(),
            "trout {args:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn trout_ui_web_session_drives_freestanding_wasm_core() {
    if !wasm_support::available(TargetProfile::WASM32_UNKNOWN) {
        return;
    }
    let dir = NativeScratch::create().expect("scratch dir");
    let wasm = dir.join("trout_ui_web.wasm");
    build_web_wasm(&wasm);
    let run = Command::new("node")
        .arg(repo_root().join("packages/trout-ui-web/test/session_test.mjs"))
        .arg(&wasm)
        .output()
        .expect("run node session_test.mjs");
    assert!(
        run.status.success(),
        "session test failed:\n{}\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn trout_ui_png_renders_canvas2d_when_playwright_available() {
    let have = Command::new("python3")
        .args(["-c", "import playwright.sync_api"])
        .status()
        .is_ok_and(|s| s.success());
    if !have || !wasm_support::available(TargetProfile::WASM32_UNKNOWN) {
        eprintln!("skipping trout ui png: Playwright or Wasm toolchain unavailable");
        return;
    }
    let dir = NativeScratch::create().expect("scratch dir");
    let wasm = dir.join("trout_ui_web.wasm");
    build_web_wasm(&wasm);
    let png = dir.join("out.png");
    let run = Command::new("python3")
        .env("TROUT_BIN", env!("CARGO_BIN_EXE_trout"))
        .arg(repo_root().join("packages/trout-ui/bin/trout-ui"))
        .args(["png", "--viewport", "320x240", "--wasm"])
        .arg(&wasm)
        .arg("-o")
        .arg(&png)
        .output()
        .expect("run trout-ui png");
    if !run.status.success() {
        let err = String::from_utf8_lossy(&run.stderr);
        if err.contains("Executable doesn't exist")
            && std::env::var_os("TROUT_REQUIRE_WASM_TESTS").is_none()
        {
            eprintln!("skipping trout ui png: Chromium not installed");
            return;
        }
        panic!("trout ui png failed:\n{err}");
    }
    let data = std::fs::read(&png).expect("png written");
    assert_eq!(&data[..8], b"\x89PNG\r\n\x1a\n");
    assert!(data.len() > 1500, "png looks blank ({} bytes)", data.len());
}

#[test]
fn trout_ui_web_ime_proxy_follows_cdp_composition_when_playwright_available() {
    let have = Command::new("python3")
        .args(["-c", "import playwright.sync_api"])
        .status()
        .is_ok_and(|s| s.success());
    if !have || !wasm_support::available(TargetProfile::WASM32_UNKNOWN) {
        eprintln!("skipping IME browser test: Playwright or Wasm toolchain unavailable");
        return;
    }
    let dir = NativeScratch::create().expect("scratch dir");
    let wasm = dir.join("trout_ui_web.wasm");
    build_web_wasm(&wasm);
    let run = Command::new("python3")
        .arg(repo_root().join("packages/trout-ui-web/test/ime_test.py"))
        .arg(&wasm)
        .output()
        .expect("run ime_test.py");
    if !run.status.success() {
        let err = String::from_utf8_lossy(&run.stderr);
        if err.contains("Executable doesn't exist")
            && std::env::var_os("TROUT_REQUIRE_WASM_TESTS").is_none()
        {
            eprintln!("skipping IME browser test: Chromium not installed");
            return;
        }
        panic!("IME browser test failed:\n{err}");
    }
}

#[test]
fn trout_ui_web_webgpu_matches_canvas2d_when_available() {
    let have = Command::new("python3")
        .args(["-c", "import playwright.sync_api"])
        .status()
        .is_ok_and(|s| s.success());
    if !have || !wasm_support::available(TargetProfile::WASM32_UNKNOWN) {
        eprintln!("skipping WebGPU browser test: Playwright or Wasm toolchain unavailable");
        return;
    }
    let dir = NativeScratch::create().expect("scratch dir");
    let wasm = dir.join("trout_ui_web.wasm");
    build_web_wasm(&wasm);
    let run = Command::new("python3")
        .arg(repo_root().join("packages/trout-ui-web/test/webgpu_test.py"))
        .arg(&wasm)
        .output()
        .expect("run webgpu_test.py");
    if run.status.code() == Some(77) {
        eprintln!("skipping WebGPU browser test: no WebGPU adapter");
        return;
    }
    if !run.status.success() {
        let err = String::from_utf8_lossy(&run.stderr);
        if err.contains("Executable doesn't exist")
            && std::env::var_os("TROUT_REQUIRE_WASM_TESTS").is_none()
        {
            eprintln!("skipping WebGPU browser test: Chromium not installed");
            return;
        }
        panic!("WebGPU browser test failed:\n{err}");
    }
}

#[test]
fn trout_ui_web_a11y_mirror_hidpi_resize_and_device_loss_when_playwright_available() {
    let have = Command::new("python3")
        .args(["-c", "import playwright.sync_api"])
        .status()
        .is_ok_and(|s| s.success());
    if !have || !wasm_support::available(TargetProfile::WASM32_UNKNOWN) {
        eprintln!("skipping hardening browser test: Playwright or Wasm toolchain unavailable");
        return;
    }
    let dir = NativeScratch::create().expect("scratch dir");
    let wasm = dir.join("trout_ui_web.wasm");
    build_web_wasm(&wasm);
    let run = Command::new("python3")
        .arg(repo_root().join("packages/trout-ui-web/test/hardening_test.py"))
        .arg(&wasm)
        .output()
        .expect("run hardening_test.py");
    if !run.status.success() {
        let err = String::from_utf8_lossy(&run.stderr);
        if err.contains("Executable doesn't exist")
            && std::env::var_os("TROUT_REQUIRE_WASM_TESTS").is_none()
        {
            eprintln!("skipping hardening browser test: Chromium not installed");
            return;
        }
        panic!("hardening browser test failed:\n{err}");
    }
}
