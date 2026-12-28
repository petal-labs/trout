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

const DRAW_MAIN: &str = r#"use native

fn main() -> i64 ! FFI {
    match native::open(640, 480) {
        None => 1,
        Some(w) => {
            // op, x, y, w, h, radius, fill rgba, then padding words (Q64 coordinates).
            let cmds: Slice[i64] = [1, 640, 640, 6400, 6400, 0, 4278190335, 0, 0, 0, 0, 0]
            let s = native::scale_percent(w) / 100
            native::probe_pixel(w, 50 * s, 50 * s)
            let mut i = 0
            let mut shown = 0
            let mut fatal = 0
            while i < 5000 && shown < 1 {
                let _ = native::pump(w)
                let r = native::frame_draw(w, cmds, 1, 0.0, 0.0, 1.0)
                if r == native::FRAME_PRESENTED { shown = shown + 1 }
                if r == native::FRAME_FATAL { fatal = 100 }
                i = i + 1
            }
            let inside = native::probe_value(w)
            native::probe_pixel(w, 400 * s, 400 * s)
            let mut j = 0
            while j < 5000 && native::probe_value(w) == 0 - 1 {
                let _ = native::pump(w)
                let _ = native::frame_draw(w, cmds, 1, 0.0, 0.0, 1.0)
                j = j + 1
            }
            let outside = native::probe_value(w)
            native::close(w)
            if fatal > 0 { fatal } else if shown < 1 { 2 } else if inside != 4278190335 || outside != 65535 { 3 } else { s + 40 }
        },
    }
}
"#;

/// Builds the package against a wgpu-native unpack, writes `main` as the demo program and runs
/// it. Returns `None` when `TROUT_WGPU_NATIVE_DIR` is unset.
fn run_demo(name: &str, main: &str) -> Option<(Option<i32>, String)> {
    // One window server session: run the window tests one at a time.
    static WINDOWS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _serial = WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(wgpu) = std::env::var_os("TROUT_WGPU_NATIVE_DIR") else {
        eprintln!("skipped: TROUT_WGPU_NATIVE_DIR is not set");
        return None;
    };
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir = std::env::temp_dir().join(format!("trout_ui_native_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let pkg = dir.join("pkg");
    copy_dir(&repo.join("packages/trout-ui-native"), &pkg);
    copy_dir(&repo.join("packages/trout-ui"), &dir.join("trout-ui"));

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
         ui = { path = \"trout-ui\" }\n\
         [trust]\nmodules = []\nffi = [\"trout-ui-native\"]\n\
         [capabilities]\n\"trout-ui-native\" = [\"FFI\"]\n",
    )
    .unwrap();
    // Draws a red 100x100 logical-pixel rect at (10, 10) over the 1/4/9 clear colour and
    // reads back two physical pixels: inside the rect (red) and outside it (clear blue). The first frames after
    // opening can report an occluded window while AppKit settles, so pump until a frame is
    // presented. Exit codes: 1 no window, 2 no frame presented, 3 wrong pixel, 100 fatal
    // surface error, otherwise the HiDPI scale factor (whole number on Apple displays) + 40.
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/main.tr"), main).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(["run", "--manifest"])
        .arg(dir.join("trout.toml"))
        .output()
        .unwrap();
    Some((
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

#[test]
fn window_presents_frames_through_pinned_archive() {
    let Some((code, stderr)) = run_demo("draw", DRAW_MAIN) else {
        return;
    };
    assert!(matches!(code, Some(41..=44)), "code {code:?}\n{stderr}");
}

/// Runs the todo app in a real window. Real AppKit mouse and key events are posted and must
/// travel pump -> event queue -> `native::dispatch` -> engine -> app message:
/// a click on the first button and then Tab + Enter (focus moves to the first control) each
/// activate its `Add` message. Exit 0 on success; otherwise the stage that failed.
const INTERACTIVE_MAIN: &str = r#"use native
use ui::a11y
use ui::engine
use ui::frame
use ui::test_host
use ui::view

enum Msg {
    Add,
}

fn build(mut header: frame::FrameHeader, cols: frame::FrameCols, mut a: a11y::A11yCols) -> i64 {
    pool p = StackPool::fixed(32768)
    let cap = cols.parent.len
    let msgs = match p.try_alloc_slice[Option[Msg]](cap, None) {
        Ok(s) => s.freeze(),
        Err(_) => return 0 - 1,
    }
    let os = match p.try_alloc_slice[i64](cap + 2, 0) {
        Ok(s) => s.freeze(),
        Err(_) => return 0 - 1,
    }
    let lcs = match p.try_alloc_slice[i64](cap + 2, 0) {
        Ok(s) => s.freeze(),
        Err(_) => return 0 - 1,
    }
    let mut v = view::new_view_with_a11y[Msg](frame::new_header(header.viewport_w_q64, header.viewport_h_q64), cols, a, msgs, os, lcs)
    let root = v.col("root", frame::default_opts().with_fill().with_bg(0x0d1117ff).with_pad(frame::pt(12)).with_gap(frame::pt(10)))
    let b = frame::default_opts().with_h(frame::pt(28)).with_pad(frame::pt(6)).with_bg(0x1f6febff).with_fg(0xffffffff, frame::pt(14))
    let _ = v.button("add", "Add", b, Add)
    let _ = v.button("again", "Again", b, Add)
    v.end(root)
    header = v.finish()
    a.meta_len = v.a11y.meta_len
    0
}

// 1 when the node's message is `Add`.
fn activated(header: frame::FrameHeader, cols: frame::FrameCols, a: a11y::A11yCols, node: i64) -> i64 {
    pool p = StackPool::fixed(32768)
    let cap = cols.parent.len
    let msgs = match p.try_alloc_slice[Option[Msg]](cap, None) {
        Ok(s) => s.freeze(),
        Err(_) => return 0 - 1,
    }
    let os = match p.try_alloc_slice[i64](cap + 2, 0) {
        Ok(s) => s.freeze(),
        Err(_) => return 0 - 1,
    }
    let lcs = match p.try_alloc_slice[i64](cap + 2, 0) {
        Ok(s) => s.freeze(),
        Err(_) => return 0 - 1,
    }
    let mut v = view::new_view_with_a11y[Msg](frame::new_header(header.viewport_w_q64, header.viewport_h_q64), cols, a, msgs, os, lcs)
    let root = v.col("root", frame::default_opts().with_fill().with_bg(0x0d1117ff).with_pad(frame::pt(12)).with_gap(frame::pt(10)))
    let b = frame::default_opts().with_h(frame::pt(28)).with_pad(frame::pt(6)).with_bg(0x1f6febff).with_fg(0xffffffff, frame::pt(14))
    let _ = v.button("add", "Add", b, Add)
    let _ = v.button("again", "Again", b, Add)
    v.end(root)
    match v.message_at(node) {
        Some(_) => 1,
        None => 0,
    }
}

fn first_button(a: a11y::A11yCols, n: i64) -> i64 {
    let mut i = 0
    while i < n {
        if a.role[i] == a11y::ROLE_BUTTON { return i }
        i = i + 1
    }
    0 - 1
}

// Pumps until `want` events arrived or the budget ran out; returns the last activated node.
fn settle(w: native::Window, mut eng: engine::Engine, header: frame::FrameHeader, cols: frame::FrameCols, a: a11y::A11yCols) -> i64 ! FFI {
    let mut hit = frame::NO_NODE
    let mut i = 0
    while i < 400 && hit == frame::NO_NODE {
        let _ = native::pump(w)
        let mut ev = native::next_event(w)
        while ev.kind != native::EV_NONE {
            let d = native::dispatch(mut eng, header, cols, a, ev)
            if d.activated_node != frame::NO_NODE { hit = d.activated_node }
            ev = native::next_event(w)
        }
        i = i + 1
    }
    hit
}

fn main() -> i64 ! FFI {
    let w = match native::open(640, 480) {
        Some(x) => x,
        None => return 1,
    }
    pool p = StackPool::fixed(262144)
    let mut cols = match test_host::alloc_frame_cols(mut p, 128, 512, 8192) {
        Ok(c) => c,
        Err(_) => return 4,
    }
    let mut a = match a11y::alloc_a11y_cols(mut p, 128, 4096) {
        Ok(x) => x,
        Err(_) => return 4,
    }
    let vw = 640 * frame::Q64
    let vh = 480 * frame::Q64
    let mut header = frame::new_header(vw, vh)
    let mut eng = engine::new_engine(vw, vh, frame::Q64)
    if build(mut header, cols, mut a) != 0 { return 5 }
    eng.mark_rebuild()
    let (err, _k) = eng.step(16, mut header, mut cols)
    if err != test_host::ERR_OK { return 6 }
    let btn = first_button(a, header.node_count)
    if btn < 0 { return 7 }
    let r = test_host::rect_of(cols, btn)
    let cx = r.x + r.w / 2
    let cy = r.y + r.h / 2

    let mut shown = 0
    let mut i = 0
    while i < 5000 && shown < 1 {
        let _ = native::pump(w)
        if native::frame_draw(w, cols.draw_cmds, header.draw_cmd_count, 0.0, 0.0, 0.0) == native::FRAME_PRESENTED { shown = 1 }
        i = i + 1
    }
    if shown < 1 { return 2 }

    native::post_mouse(w, native::POINTER_MOVE, cx, cy)
    native::post_mouse(w, native::POINTER_DOWN, cx, cy)
    native::post_mouse(w, native::POINTER_UP, cx, cy)
    let node = settle(w, mut eng, header, cols, a)
    if node != btn { return 10 }
    if activated(header, cols, a, node) != 1 { return 11 }

    native::post_key(w, 48, false, 0)
    native::post_key(w, 36, false, 0)
    let node2 = settle(w, mut eng, header, cols, a)
    if node2 == frame::NO_NODE { return 20 }
    if activated(header, cols, a, node2) != 1 { return 21 }
    native::close(w)
    0
}
"#;

#[test]
fn real_mouse_and_key_events_drive_the_todo_app() {
    let Some((code, stderr)) = run_demo("interactive", INTERACTIVE_MAIN) else {
        return;
    };
    assert_eq!(code, Some(0), "{stderr}");
}

/// The native host and the web host must render rects from the same WGSL text.
#[test]
fn rect_shader_matches_the_web_host_literal() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages");
    let shared = std::fs::read_to_string(root.join("trout-ui/shaders/rect.wgsl")).unwrap();
    let mjs = std::fs::read_to_string(root.join("trout-ui-web/web/webgpu.mjs")).unwrap();
    let start = mjs
        .find("const RECT_WGSL = /* wgsl */ `")
        .expect("RECT_WGSL literal")
        + "const RECT_WGSL = /* wgsl */ `".len();
    let end = start + mjs[start..].find("`;").expect("end of RECT_WGSL");
    assert_eq!(shared, &mjs[start..end]);
}
