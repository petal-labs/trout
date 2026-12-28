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
            pool p = StackPool::fixed(4096)
            let text = match Bytes::try_alloc(mut p, 8, 0) {
                Ok(b) => b,
                Err(_) => return 4,
            }
            // op, x, y, w, h, radius, fill rgba, then padding words (Q64 coordinates).
            let cmds: Slice[i64] = [1, 640, 640, 6400, 6400, 0, 4278190335, 0, 0, 0, 0, 0]
            let s = native::scale_percent(w) / 100
            native::probe_pixel(w, 50 * s, 50 * s)
            let mut i = 0
            let mut shown = 0
            let mut fatal = 0
            while i < 5000 && shown < 1 {
                let _ = native::pump(w)
                let r = native::frame_draw(w, cmds, 1, text, 0.0, 0.0, 1.0)
                if r == native::FRAME_PRESENTED { shown = shown + 1 }
                if r == native::FRAME_FATAL { fatal = 100 }
                i = i + 1
            }
            let inside = native::probe_value(w)
            native::probe_pixel(w, 400 * s, 400 * s)
            let mut j = 0
            while j < 5000 && native::probe_value(w) == 0 - 1 {
                let _ = native::pump(w)
                let _ = native::frame_draw(w, cmds, 1, text, 0.0, 0.0, 1.0)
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
        .env("TROUT_UI_PASTEBOARD", format!("trout-ui-test-{name}"))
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
/// a click on "Add Task" and then Tab + Enter (focus moves to the first control) each add a
/// todo, starting from 3 (the shared `ui::todo` app). Exit 0 on success; otherwise the stage that failed.
const INTERACTIVE_MAIN: &str = r#"use native
use ui::a11y
use ui::engine
use ui::frame
use ui::test_host
use ui::todo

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
    let text = match Bytes::try_alloc(mut p, 64, 0) {
        Ok(b) => b,
        Err(_) => return 4,
    }
    let mut app = todo::App { count: 0, active_mask: 0, done_mask: 0, filter: 0, scroll_y: 0, caret: 0, anchor: 0, comp_start: 0, comp_end: 0, text: text }
    todo::app_init(mut app, text)
    let vw = 640 * frame::Q64
    let vh = 480 * frame::Q64
    let mut header = frame::new_header(vw, vh)
    let mut eng = engine::new_engine(vw, vh, frame::Q64)
    if todo::build(app, mut header, cols, mut a) != 0 { return 5 }
    eng.mark_rebuild()
    let (err, _rounds) = native::drive_frame(w, mut header, mut cols)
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
        if native::frame_draw(w, cols.draw_cmds, header.draw_cmd_count, cols.text_bytes, 0.0, 0.0, 0.0) == native::FRAME_PRESENTED { shown = 1 }
        i = i + 1
    }
    if shown < 1 { return 2 }

    native::post_mouse(w, native::POINTER_MOVE, cx, cy)
    native::post_mouse(w, native::POINTER_DOWN, cx, cy)
    native::post_mouse(w, native::POINTER_UP, cx, cy)
    let node = settle(w, mut eng, header, cols, a)
    if node != btn { return 10 }
    if todo::activate(mut app, mut header, cols, a, node) != 1 { return 11 }
    if app.count != 4 { return 12 }

    native::post_key(w, 48, false, 0)
    native::post_key(w, 36, false, 0)
    let node2 = settle(w, mut eng, header, cols, a)
    if node2 == frame::NO_NODE { return 20 }
    if todo::activate(mut app, mut header, cols, a, node2) != 1 { return 21 }
    native::close(w)
    if app.count < 4 { return 22 }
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

/// Lays the todo app out with Core Text metrics and draws it: the measured text sizes must be
/// positive, wrap taller when narrowed, and the framebuffer must show glyph pixels where the
/// first text command was placed (and none in an empty corner).
/// Exit 0 on success; otherwise the stage that failed.
const TEXT_MAIN: &str = r#"use native
use ui::frame
use ui::test_host
use ui::todo
use ui::a11y

fn first_text_cmd(cols: frame::FrameCols, count: i64) -> i64 {
    let mut i = 0
    while i < count {
        if cols.draw_cmds[i * frame::DRAW_CMD_STRIDE] == frame::CMD_TEXT { return i }
        i = i + 1
    }
    0 - 1
}

fn present(w: native::Window, cols: frame::FrameCols, header: frame::FrameHeader) -> bool ! FFI {
    let mut i = 0
    while i < 5000 {
        let _ = native::pump(w)
        if native::frame_draw(w, cols.draw_cmds, header.draw_cmd_count, cols.text_bytes, 0.0, 0.0, 0.0) == native::FRAME_PRESENTED { return true }
        i = i + 1
    }
    false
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
    let text = match Bytes::try_alloc(mut p, 64, 0) {
        Ok(b) => b,
        Err(_) => return 4,
    }
    let mut app = todo::App { count: 0, active_mask: 0, done_mask: 0, filter: 0, scroll_y: 0, caret: 0, anchor: 0, comp_start: 0, comp_end: 0, text: text }
    todo::app_init(mut app, text)
    let mut header = frame::new_header(640 * frame::Q64, 480 * frame::Q64)
    if todo::build(app, mut header, cols, mut a) != 0 { return 5 }
    let (err, _rounds) = native::drive_frame(w, mut header, mut cols)
    if err != test_host::ERR_OK { return 6 }
    let t = first_text_cmd(cols, header.draw_cmd_count)
    if t < 0 { return 7 }
    let base = t * frame::DRAW_CMD_STRIDE
    let font = cols.draw_cmds[base + 5]
    let off = cols.draw_cmds[base + 7]
    let len = cols.draw_cmds[base + 8]
    let (tw, th) = native::measure_text(w, cols.text_bytes, off, len, font, 0)
    if tw <= 0 || th <= 0 { return 8 }
    if th * 4 < font * 5 { return 9 }
    let (nw, nh) = native::measure_text(w, cols.text_bytes, off, len, font, tw / 2)
    if nw > tw || nh < th { return 10 }

    let s = native::scale_percent(w) / 100
    let x = cols.draw_cmds[base + 1] / frame::Q64
    let y = cols.draw_cmds[base + 2] / frame::Q64
    native::probe_region(w, x * s, y * s, 60, 20)
    let mut tries = 0
    while tries < 200 && native::probe_changed(w) < 0 {
        if !present(w, cols, header) { return 2 }
        tries = tries + 1
    }
    if native::probe_changed(w) <= 0 { return 11 }
    native::probe_region(w, 630 * s, 470 * s, 8, 8)
    tries = 0
    while tries < 200 && native::probe_changed(w) < 0 {
        if !present(w, cols, header) { return 2 }
        tries = tries + 1
    }
    let empty = native::probe_changed(w)
    native::close(w)
    if empty != 0 { return 12 }
    0
}
"#;

#[test]
fn core_text_measures_and_draws_the_todo_app() {
    let Some((code, stderr)) = run_demo("text", TEXT_MAIN) else {
        return;
    };
    assert_eq!(code, Some(0), "{stderr}");
}

/// Runs the event-driven `native::run_todo` loop against real AppKit events posted up front:
/// eight clicks on "Add Task" in a short window grow the list past its viewport, a scroll-wheel event over the
/// list scrolls it (the loop must re-layout between events to know the list overflowed), and a
/// queued close ends the loop. Exit 0 on success; otherwise the stage that failed.
const RUN_MAIN: &str = r#"use native
use ui::a11y
use ui::frame
use ui::test_host
use ui::todo

fn first_button(a: a11y::A11yCols, n: i64) -> i64 {
    let mut i = 0
    while i < n {
        if a.role[i] == a11y::ROLE_BUTTON { return i }
        i = i + 1
    }
    0 - 1
}

fn first_scroll(cols: frame::FrameCols, n: i64) -> i64 {
    let mut i = 0
    while i < n {
        if cols.kind[i] == frame::KIND_SCROLL { return i }
        i = i + 1
    }
    0 - 1
}

fn main() -> i64 ! FFI {
    let w = match native::open(640, 200) {
        Some(x) => x,
        None => return 1,
    }
    pool p = StackPool::fixed(262144)
    let mut cols = match test_host::alloc_frame_cols(mut p, 256, 1024, 16384) {
        Ok(c) => c,
        Err(_) => return 4,
    }
    let mut a = match a11y::alloc_a11y_cols(mut p, 256, 8192) {
        Ok(x) => x,
        Err(_) => return 4,
    }
    let text = match Bytes::try_alloc(mut p, 64, 0) {
        Ok(b) => b,
        Err(_) => return 4,
    }
    let mut app = todo::App { count: 0, active_mask: 0, done_mask: 0, filter: 0, scroll_y: 0, caret: 0, anchor: 0, comp_start: 0, comp_end: 0, text: text }
    todo::app_init(mut app, text)
    let mut header = frame::new_header(640 * frame::Q64, 200 * frame::Q64)
    if todo::build(app, mut header, cols, mut a) != 0 { return 5 }
    let (err, _rounds) = native::drive_frame(w, mut header, mut cols)
    if err != test_host::ERR_OK { return 6 }
    let btn = first_button(a, header.node_count)
    let list = first_scroll(cols, header.node_count)
    if btn < 0 || list < 0 { return 7 }
    let r = test_host::rect_of(cols, btn)
    let lr = test_host::rect_of(cols, list)

    // The surface reports occluded frames while the window settles; wait for a real one.
    let mut shown = 0
    let mut i = 0
    while i < 5000 && shown < 1 {
        let _ = native::pump(w)
        if native::frame_draw(w, cols.draw_cmds, header.draw_cmd_count, cols.text_bytes, 0.0, 0.0, 0.0) == native::FRAME_PRESENTED { shown = 1 }
        i = i + 1
    }
    if shown < 1 { return 2 }

    let mut k = 0
    while k < 8 {
        native::post_mouse(w, native::POINTER_MOVE, r.x + r.w / 2, r.y + r.h / 2)
        native::post_mouse(w, native::POINTER_DOWN, r.x + r.w / 2, r.y + r.h / 2)
        native::post_mouse(w, native::POINTER_UP, r.x + r.w / 2, r.y + r.h / 2)
        k = k + 1
    }
    native::post_scroll(w, lr.x + lr.w / 2, lr.y + lr.h / 2, 0, 0 - 120)
    native::post_close(w)
    let frames = native::run_todo(w, mut app, mut cols, mut a)
    if frames < 0 { return 10 }
    if app.count < 6 { return 12 }
    if app.scroll_y <= 0 { return 13 }
    0
}
"#;

#[test]
fn event_driven_loop_handles_clicks_and_wheel_scrolling() {
    let Some((code, stderr)) = run_demo("run", RUN_MAIN) else {
        return;
    };
    assert_eq!(code, Some(0), "{stderr}");
}

/// Types into the note field through the real AppKit input path: a click focuses it, a key
/// press arrives via `interpretKeyEvents`, and the IME hooks drive `setMarkedText` /
/// `insertText` / `unmarkText` on the window's NSTextInputClient. Expects "h日本" with the caret
/// at its end and no composition. Exit 0 on success; otherwise the stage that failed.
const TEXT_INPUT_MAIN: &str = r#"use native
use ui::a11y
use ui::frame
use ui::test_host
use ui::todo

fn head(b: Bytes, n: i64) -> Bytes {
    match core::view(b, 0, n) {
        Some(v) => v,
        None => b,
    }
}

fn first_textbox(a: a11y::A11yCols, n: i64) -> i64 {
    let mut i = 0
    while i < n {
        if a.role[i] == a11y::ROLE_TEXTBOX { return i }
        i = i + 1
    }
    0 - 1
}

fn main() -> i64 ! FFI {
    let w = match native::open(640, 480) {
        Some(x) => x,
        None => return 1,
    }
    pool p = StackPool::fixed(262144)
    let mut cols = match test_host::alloc_frame_cols(mut p, 256, 1024, 16384) {
        Ok(c) => c,
        Err(_) => return 4,
    }
    let mut a = match a11y::alloc_a11y_cols(mut p, 256, 8192) {
        Ok(x) => x,
        Err(_) => return 4,
    }
    let text = match Bytes::try_alloc(mut p, 64, 0) {
        Ok(b) => b,
        Err(_) => return 4,
    }
    let mut app = todo::App { count: 0, active_mask: 0, done_mask: 0, filter: 0, scroll_y: 0, caret: 0, anchor: 0, comp_start: 0, comp_end: 0, text: text }
    todo::app_init(mut app, text)
    let mut header = frame::new_header(640 * frame::Q64, 480 * frame::Q64)
    if todo::build(app, mut header, cols, mut a) != 0 { return 5 }
    let (err, _rounds) = native::drive_frame(w, mut header, mut cols)
    if err != test_host::ERR_OK { return 6 }
    let fld = first_textbox(a, header.node_count)
    if fld < 0 { return 7 }
    let r = test_host::rect_of(cols, fld)

    let mut shown = 0
    let mut i = 0
    while i < 5000 && shown < 1 {
        let _ = native::pump(w)
        if native::frame_draw(w, cols.draw_cmds, header.draw_cmd_count, cols.text_bytes, 0.0, 0.0, 0.0) == native::FRAME_PRESENTED { shown = 1 }
        i = i + 1
    }
    if shown < 1 { return 2 }

    native::post_mouse(w, native::POINTER_MOVE, r.x + r.w / 2, r.y + r.h / 2)
    native::post_mouse(w, native::POINTER_DOWN, r.x + r.w / 2, r.y + r.h / 2)
    native::post_mouse(w, native::POINTER_UP, r.x + r.w / 2, r.y + r.h / 2)
    native::post_key(w, 4, false, 104)
    let mut sc = match Bytes::try_alloc(mut p, 16, 0) {
        Ok(b) => b,
        Err(_) => return 4,
    }
    // "にほ" (UTF-8) is marked text with the caret between the two characters.
    sc[0] = 227
    sc[1] = 129
    sc[2] = 171
    sc[3] = 227
    sc[4] = 129
    sc[5] = 187
    native::post_ime(w, 1, head(sc, 6), 1, 0)
    // "日本" replaces it.
    sc[0] = 230
    sc[1] = 151
    sc[2] = 165
    sc[3] = 230
    sc[4] = 156
    sc[5] = 172
    native::post_ime(w, 2, head(sc, 6), 0, 0)
    // "x" is composed then cancelled by an empty unmark.
    sc[0] = 120
    native::post_ime(w, 1, head(sc, 1), 1, 0)
    native::post_ime(w, 3, head(sc, 0), 0, 0)
    native::post_key(w, 51, false, 127)
    native::post_close(w)
    let frames = native::run_todo(w, mut app, mut cols, mut a)
    if frames < 0 { return 10 }
    if app.text.len != 7 { return 20 + app.text.len }
    if app.text[0] != 104 || app.text[1] != 230 || app.text[2] != 151 || app.text[3] != 165 { return 12 }
    if app.text[4] != 230 || app.text[5] != 156 || app.text[6] != 172 { return 13 }
    if app.caret != 7 || app.anchor != 7 { return 14 }
    if app.comp_start >= 0 { return 15 }
    let (_rx, _ry, rw, rh) = native::ime_rect(w)
    if rw < 1 || rh < 1 { return 16 }
    0
}
"#;

#[test]
fn text_input_and_ime_edit_the_note_field() {
    let Some((code, stderr)) = run_demo("textinput", TEXT_INPUT_MAIN) else {
        return;
    };
    assert_eq!(code, Some(0), "{stderr}");
}

/// The native host and the web host must render rects and glyphs from the same WGSL text.
/// Editing beyond the IME: typed text, Cmd+A / Cmd+C / Cmd+X / Cmd+V through a private
/// pasteboard, click-to-place caret and drag selection. Exit 0 on success.
const EDIT_MAIN: &str = r#"use native
use ui::a11y
use ui::frame
use ui::test_host
use ui::todo

fn first_textbox(a: a11y::A11yCols, n: i64) -> i64 {
    let mut i = 0
    while i < n {
        if a.role[i] == a11y::ROLE_TEXTBOX { return i }
        i = i + 1
    }
    0 - 1
}

fn type_hello(w: native::Window) ! FFI {
    native::post_key(w, 4, false, 104)
    native::post_key(w, 4, false, 101)
    native::post_key(w, 4, false, 108)
    native::post_key(w, 4, false, 108)
    native::post_key(w, 4, false, 111)
}

fn click(w: native::Window, x: i64, y: i64) ! FFI {
    native::post_mouse(w, native::POINTER_MOVE, x, y)
    native::post_mouse(w, native::POINTER_DOWN, x, y)
    native::post_mouse(w, native::POINTER_UP, x, y)
}

fn main() -> i64 ! FFI {
    let w = match native::open(640, 480) {
        Some(x) => x,
        None => return 1,
    }
    pool p = StackPool::fixed(262144)
    let mut cols = match test_host::alloc_frame_cols(mut p, 256, 1024, 16384) {
        Ok(c) => c,
        Err(_) => return 4,
    }
    let mut a = match a11y::alloc_a11y_cols(mut p, 256, 8192) {
        Ok(x) => x,
        Err(_) => return 4,
    }
    let text = match Bytes::try_alloc(mut p, 64, 0) {
        Ok(b) => b,
        Err(_) => return 4,
    }
    let mut app = todo::App { count: 0, active_mask: 0, done_mask: 0, filter: 0, scroll_y: 0, caret: 0, anchor: 0, comp_start: 0, comp_end: 0, text: text }
    todo::app_init(mut app, text)
    let mut header = frame::new_header(640 * frame::Q64, 480 * frame::Q64)
    if todo::build(app, mut header, cols, mut a) != 0 { return 5 }
    let (err, _rounds) = native::drive_frame(w, mut header, mut cols)
    if err != test_host::ERR_OK { return 6 }
    let fld = first_textbox(a, header.node_count)
    if fld < 0 { return 7 }
    let r = test_host::rect_of(cols, fld)
    let origin = test_host::rect_of(cols, fld + 1).x
    let cy = r.y + r.h / 2

    let mut shown = 0
    let mut i = 0
    while i < 5000 && shown < 1 {
        let _ = native::pump(w)
        if native::frame_draw(w, cols.draw_cmds, header.draw_cmd_count, cols.text_bytes, 0.0, 0.0, 0.0) == native::FRAME_PRESENTED { shown = 1 }
        i = i + 1
    }
    if shown < 1 { return 2 }

    click(w, r.x + r.w / 2, cy)
    type_hello(w)
    // Select all, copy, cut: the field empties and the clipboard holds "hello".
    native::post_key_mod(w, 0, 2, 97)
    native::post_key_mod(w, 8, 2, 99)
    native::post_key_mod(w, 7, 2, 120)
    // Paste twice.
    native::post_key_mod(w, 9, 2, 118)
    native::post_key_mod(w, 9, 2, 118)
    // Click at the start of the text, paste again there.
    click(w, origin + 64, cy)
    native::post_key_mod(w, 9, 2, 118)
    // Drag from the start to past the end selects everything.
    native::post_mouse(w, native::POINTER_DOWN, origin + 64, cy)
    native::post_mouse(w, native::POINTER_MOVE, r.x + r.w - 4 * 64, cy)
    native::post_mouse(w, native::POINTER_UP, r.x + r.w - 4 * 64, cy)
    native::post_close(w)
    let frames = native::run_todo(w, mut app, mut cols, mut a)
    if frames < 0 { return 10 }
    if app.text.len != 15 { return 20 + app.text.len }
    if app.text[0] != 104 || app.text[4] != 111 || app.text[5] != 104 || app.text[14] != 111 { return 12 }
    if app.anchor != 0 { return 40 + app.anchor }
    if app.caret != 15 { return 60 + app.caret }
    0
}
"#;

#[test]
fn clipboard_shortcuts_click_to_place_and_drag_select() {
    let Some((code, stderr)) = run_demo("edit", EDIT_MAIN) else {
        return;
    };
    assert_eq!(code, Some(0), "{stderr}");
}

/// Resizing the window raises EV_RESIZE and the next frame presents at the new size; a lost
/// surface configuration is reconfigured and the host's retry presents. Exit 0 on success.
const RESIZE_MAIN: &str = r#"use native

fn present(w: native::Window, cmds: Slice[i64], text: Bytes) -> i64 ! FFI {
    let mut i = 0
    while i < 5000 {
        let _ = native::pump(w)
        let r = native::frame_draw(w, cmds, 1, text, 0.0, 0.0, 1.0)
        if r == native::FRAME_PRESENTED { return 0 }
        if r == native::FRAME_FATAL { return 100 }
        i = i + 1
    }
    2
}

fn main() -> i64 ! FFI {
    let w = match native::open(640, 480) {
        Some(x) => x,
        None => return 1,
    }
    pool p = StackPool::fixed(4096)
    let text = match Bytes::try_alloc(mut p, 8, 0) {
        Ok(b) => b,
        Err(_) => return 4,
    }
    let cmds: Slice[i64] = [1, 640, 640, 6400, 6400, 0, 4278190335, 0, 0, 0, 0, 0]
    if present(w, cmds, text) != 0 { return 2 }
    native::post_resize(w, 800, 300)
    let mut got = 0
    let mut i = 0
    while i < 5000 && got < 1 {
        let _ = native::pump(w)
        let mut ev = native::next_event(w)
        while ev.kind != native::EV_NONE {
            if ev.kind == native::EV_RESIZE && ev.a == 800 * 64 && ev.b == 300 * 64 { got = 1 }
            ev = native::next_event(w)
        }
        i = i + 1
    }
    if got < 1 { return 3 }
    if present(w, cmds, text) != 0 { return 4 }
    let s = native::scale_percent(w) / 100
    if native::width_px(w) != 800 * s { return 5 }
    if native::height_px(w) != 300 * s { return 6 }
    native::lose_surface(w)
    let first = native::frame_draw(w, cmds, 1, text, 0.0, 0.0, 1.0)
    if first == native::FRAME_FATAL { return 7 }
    if present(w, cmds, text) != 0 { return 8 }
    native::close(w)
    0
}
"#;

#[test]
fn resize_and_surface_loss_recover() {
    let Some((code, stderr)) = run_demo("resize", RESIZE_MAIN) else {
        return;
    };
    assert_eq!(code, Some(0), "{stderr}");
}

#[test]
fn shaders_match_the_web_host_literals() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages");
    let mjs = std::fs::read_to_string(root.join("trout-ui-web/web/webgpu.mjs")).unwrap();
    for (file, literal) in [("rect.wgsl", "RECT_WGSL"), ("glyph.wgsl", "GLYPH_WGSL")] {
        let shared = std::fs::read_to_string(root.join("trout-ui/shaders").join(file)).unwrap();
        let open = format!("const {literal} = /* wgsl */ `");
        let start = mjs.find(&open).expect("WGSL literal") + open.len();
        let end = start + mjs[start..].find("`;").expect("end of WGSL literal");
        assert_eq!(shared, &mjs[start..end], "{file}");
    }
}
