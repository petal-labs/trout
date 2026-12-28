//! `trout-ui-native`: opens a real macOS window, creates a wgpu-native Metal
//! device and presents frames. It needs a wgpu-native release unpack
//! (`lib/libwgpu_native.a`, `include/webgpu/`) named by `TROUT_WGPU_NATIVE_DIR`
//! and a window server, so it only runs when that variable is set.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::path::{Path, PathBuf};
use std::process::Command;

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dest = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &dest);
        } else {
            std::fs::copy(e.path(), dest).unwrap();
        }
    }
}

#[test]
fn window_presents_frames_through_pinned_archive() {
    let Some(wgpu) = std::env::var_os("TROUT_WGPU_NATIVE_DIR") else {
        eprintln!("skipped: TROUT_WGPU_NATIVE_DIR is not set");
        return;
    };
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir = std::env::temp_dir().join(format!("trout_ui_native_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let pkg = dir.join("pkg");
    copy_dir(&repo.join("packages/trout-ui-native"), &pkg);

    let build = Command::new(repo.join("packages/trout-ui-native/native/build.sh"))
        .arg(&wgpu)
        .arg(dir.join("out"))
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    std::fs::copy(
        dir.join("out/libtrout_ui_native.a"),
        pkg.join("libtrout_ui_native.a"),
    )
    .unwrap();
    let sha = std::fs::read_to_string(dir.join("out/libtrout_ui_native.a.sha256")).unwrap();

    let mut manifest = std::fs::read_to_string(pkg.join("trout.toml")).unwrap();
    manifest.push_str(&format!(
        "[ffi.native.aarch64-apple-darwin]\narchive = \"libtrout_ui_native.a\"\nsha256 = \"{}\"\n\
         frameworks = [\"Cocoa\", \"AppKit\", \"Metal\", \"QuartzCore\", \"Foundation\", \"IOKit\", \"CoreFoundation\"]\n\
         libs = [\"objc\"]\n",
        sha.trim()
    ));
    std::fs::write(pkg.join("trout.toml"), manifest).unwrap();

    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("trout.toml"),
        "[package]\nname = \"demo\"\nentry = \"src/main.tr\"\n\
         [dependencies]\nnative = { path = \"pkg\", allow_effects = [\"FFI\"] }\n\
         [trust]\nmodules = []\nffi = [\"trout-ui-native\"]\n\
         [capabilities]\n\"trout-ui-native\" = [\"FFI\"]\n",
    )
    .unwrap();
    // The first frames after opening can report an occluded window while AppKit settles, so
    // pump until three frames were presented. Exit code: HiDPI scale factor + 40, 100 on a
    // fatal surface error, 1 when no window, 2 when no frame ever presented.
    let main = r#"use native

fn main() -> i64 ! FFI {
    match native::open(640, 480) {
        None => 1,
        Some(w) => {
            let mut i = 0
            let mut shown = 0
            let mut fatal = 0
            while i < 5000 && shown < 3 {
                let _ = native::pump(w)
                let r = native::frame_clear(w, 0.1, 0.4, 0.2)
                if r == native::FRAME_PRESENTED { shown = shown + 1 }
                if r == native::FRAME_FATAL { fatal = 100 }
                i = i + 1
            }
            let s = native::scale_percent(w)
            native::close(w)
            if fatal > 0 { fatal } else if shown < 3 { 2 } else { s / 100 + 40 }
        },
    }
}
"#;
    std::fs::write(dir.join("src/main.tr"), main).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["run", "--manifest"])
        .arg(dir.join("trout.toml"))
        .output()
        .unwrap();
    let code = out.status.code();
    assert!(
        matches!(code, Some(41..=44)),
        "code {code:?}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
