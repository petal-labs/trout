//! Link an independent C caller to the exact archive shipped with the compiler.
mod native_support;

use std::{fs, process::Command};

#[test]
fn archive_runs_os_and_sim_callbacks_and_preserves_output() {
    let tmp = std::env::temp_dir().join(format!("trout_abi_test_{}", std::process::id()));
    fs::create_dir(&tmp).unwrap();
    let driver = tmp.join("driver.c");
    let exe = tmp
        .join("driver")
        .with_extension(std::env::consts::EXE_EXTENSION);
    fs::write(
        &driver,
        r#"
#include "trout_rt.h"
static void ready(int64_t *frame, int64_t event, int64_t child, int64_t value, int64_t *out) {
    out[0] = 1;
    out[1] = frame[0];
}
static void pair(int64_t *frame, int64_t event, int64_t child, int64_t value, int64_t *out) {
    if (event == 0) { out[0] = 3; out[3] = 16; out[4] = 16; }
    else if (++frame[0] == 2) { out[0] = 1; out[1] = frame[1] + value; }
    else { frame[1] = value; }
}
int main(void) {
    int64_t frame[2] = {42, 0};
    trout_rt_result os = trout_rt_drive_os(ready, frame, 64, 0x7f000001, 1, 100);
    if (os.tag != 0 || os.value != 42) return 1;
    trout_rt_child a = {1, 10, 0, 1}, b = {2, 11, 0, 1};
    frame[0] = 0;
    trout_rt_result sim = trout_rt_drive_sim(pair, frame, 64, 123, a, b);
    if (sim.tag != 0 || sim.value != 21) return 2;
    if (trout_rt_drive_sim(0, frame, 64, 0, a, b).tag == 0) return 3;
    if (trout_rt_drive_os(ready, 0, 64, 0, 0, 1).tag == 0) return 4;
    trout_rt_print_i64(-42);
    trout_rt_print_f64(1.23456789);
    trout_rt_print_str("ok");
    uint8_t words[] = {65, 66};
    trout_rt_print_bytes(words, 2);
    trout_rt_print_bytes(0, 0);
    return 0;
}
"#,
    )
    .unwrap();
    let out = run_driver(&driver, &exe, None);
    assert_eq!(out.stdout, b"-42\n1.23457\nok\nAB\n\n");
    fs::remove_dir_all(tmp).unwrap();
}

fn run_driver(
    driver: &std::path::Path,
    exe: &std::path::Path,
    object: Option<&std::path::Path>,
) -> std::process::Output {
    let include = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../trout-rt-abi/include");
    let out = Command::new("clang")
        .arg("-I")
        .arg(include)
        .arg(driver)
        .args(object)
        .args(native_support::runtime_link_args())
        .arg("-o")
        .arg(exe)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = Command::new(exe).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    out
}

#[test]
fn compiled_trout_poll_functions_run_inside_the_static_runtime() {
    let tmp = std::env::temp_dir().join(format!("trout_compiled_scope_{}", std::process::id()));
    fs::create_dir(&tmp).unwrap();
    let src = include_str!("../../trout-llvm/tests/fixtures/fetch_pair.tr");
    let lowered =
        trout_mir::lower_async_to_mir("scope", &[trout_syntax::parse_source(src).unwrap()])
            .unwrap();
    let driver = tmp.join("scope.c");
    let object = tmp.join("scope").with_extension(env!("TROUT_ENTRY_EXT"));
    let exe = tmp
        .join("scope")
        .with_extension(std::env::consts::EXE_EXTENSION);
    let source = r#"
#include "trout_rt.h"
extern void trout_fetch_pair_init(int64_t *, int64_t, int64_t);
extern void trout_fetch_pair_poll(int64_t *, int64_t, int64_t, int64_t, int64_t *);
int main(void) {
    int64_t frame[FRAME_WORDS] = {0};
    trout_fetch_pair_init(frame, 40, 2048);
    trout_rt_child a = {20, 7, 0, 5}, b = {35, 5, 0, 5};
    trout_rt_result result = trout_rt_drive_sim(trout_fetch_pair_poll, frame, 2048, 42, a, b);
    if (result.tag != 0 || result.value != 75) return 1;
    /* A failed initial split returns from the actual compiled poll before I/O. */
    trout_fetch_pair_init(frame, 40, -10);
    result = trout_rt_drive_os(trout_fetch_pair_poll, frame, 2048, 0x7f000001, 1, 100);
    return result.tag == 1 && result.value == -101 ? 0 : 2;
}
"#;
    fs::write(
        &driver,
        source.replace("FRAME_WORDS", &lowered.frames[0].frame_words.to_string()),
    )
    .unwrap();
    for bytes in [
        trout_cranelift::compile_mir_to_object(&lowered.mir)
            .unwrap()
            .object_bytes,
        trout_llvm::compile_mir_to_o3_object(&lowered.mir, &tmp)
            .unwrap()
            .object_bytes,
    ] {
        fs::write(&object, bytes).unwrap();
        run_driver(&driver, &exe, Some(&object));
    }
    fs::remove_dir_all(tmp).unwrap();
}

#[cfg(unix)]
#[test]
fn concurrent_console_lines_do_not_interleave() {
    let tmp = std::env::temp_dir().join(format!("trout_console_lines_{}", std::process::id()));
    fs::create_dir(&tmp).unwrap();
    let driver = tmp.join("lines.c");
    let exe = tmp
        .join("lines")
        .with_extension(std::env::consts::EXE_EXTENSION);
    fs::write(
        &driver,
        r#"
#include <pthread.h>
#include "trout_rt.h"
static void *spin(void *text) {
    for (int i = 0; i < 2000; i++) trout_rt_print_str((const char *)text);
    return 0;
}
int main(void) {
    pthread_t a, b;
    pthread_create(&a, 0, spin, "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
    pthread_create(&b, 0, spin, "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB");
    pthread_join(a, 0);
    pthread_join(b, 0);
    return 0;
}
"#,
    )
    .unwrap();
    let out = run_driver(&driver, &exe, None);
    let text = String::from_utf8(out.stdout).unwrap();
    let (a, b) = ("A".repeat(40), "B".repeat(40));
    assert_eq!(text.lines().count(), 4000);
    assert!(text.lines().all(|l| l == a || l == b));
    assert_eq!(text.lines().filter(|l| *l == a).count(), 2000);
    fs::remove_dir_all(tmp).unwrap();
}

#[cfg(unix)]
#[test]
fn long_console_lines_take_the_vectored_path() {
    let tmp = std::env::temp_dir().join(format!("trout_console_long_{}", std::process::id()));
    fs::create_dir(&tmp).unwrap();
    let driver = tmp.join("long.c");
    let exe = tmp
        .join("long")
        .with_extension(std::env::consts::EXE_EXTENSION);
    let line = "x".repeat(100_000);
    fs::write(
        &driver,
        format!(
            "#include \"trout_rt.h\"\nint main(void) {{ trout_rt_print_str(\"{line}\"); trout_rt_print_str(\"{}\"); return 0; }}\n",
            "y".repeat(511)
        ),
    )
    .unwrap();
    let out = run_driver(&driver, &exe, None);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!("{line}\n{}\n", "y".repeat(511))
    );
    fs::remove_dir_all(tmp).unwrap();
}
