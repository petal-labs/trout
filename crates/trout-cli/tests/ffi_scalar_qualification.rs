//! Qualification of the native C scalar ABI (FFI F04): a real C library returns values whose
//! upper register bits are dirty, and the compiled program must normalize them on both native
//! backends. Guards trap in the documented order (`req` = 101 before C runs, `ens` = 102 after),
//! and invalid externs or calls emit no object file on any native target.

mod native_support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use trout_cranelift::compile_mir_to_object;
use trout_llvm::compile_mir_to_o3_object;
use trout_mir::lower_to_mir;
use trout_syntax::parse_source;

const EXTERNS: &str = r#"
trusted extern "C" {
    fn dirty_u8() -> u8 ! FFI
    fn dirty_u16() -> u16 ! FFI
    fn dirty_u32() -> u32 ! FFI
    fn dirty_i8() -> i8 ! FFI
    fn dirty_i16() -> i16 ! FFI
    fn dirty_i32() -> i32 ! FFI
    fn dirty_true() -> bool ! FFI
    fn dirty_false() -> bool ! FFI
    fn bump(n: i32) ! FFI
    fn get_counter() -> i32 ! FFI
    fn negzero() -> f64 ! FFI
    fn dnan() -> f64 ! FFI
    fn fsub() -> f32 ! FFI
    fn dsub() -> f64 ! FFI
    fn i64min() -> i64 ! FFI
    fn u64max() -> u64 ! FFI
    fn mixed(a: i32, b: f64, c: i8, d: f32, e: u16, f: i64, g: f64, h: u8, i: i32, j: f32, k: i16, l: i64) -> i64 ! FFI
    fn guarded(x: i32) -> i32 ! FFI
      req x >= 0
      ens ret > 0
}
"#;

const EXPORTS: &str = r#"
@unverified pub fn t_u8() -> i64 ! FFI { dirty_u8() as i64 }
@unverified pub fn t_u16() -> i64 ! FFI { dirty_u16() as i64 }
@unverified pub fn t_u32() -> i64 ! FFI { dirty_u32() as i64 }
@unverified pub fn t_i8() -> i64 ! FFI { dirty_i8() as i64 }
@unverified pub fn t_i16() -> i64 ! FFI { dirty_i16() as i64 }
@unverified pub fn t_i32() -> i64 ! FFI { dirty_i32() as i64 }
@unverified pub fn t_bool() -> i64 ! FFI {
    let t = if dirty_true() { 1 } else { 0 }
    let f = if dirty_false() { 1 } else { 0 }
    t * 10 + f
}
@unverified pub fn t_void() -> i64 ! FFI {
    bump(3)
    bump(4)
    get_counter() as i64
}
@unverified pub fn t_negzero() -> f64 ! FFI { negzero() }
@unverified pub fn t_nan() -> f64 ! FFI { dnan() }
@unverified pub fn t_fsub() -> f64 ! FFI { fsub() as f64 }
@unverified pub fn t_dsub() -> f64 ! FFI { dsub() }
@unverified pub fn t_i64min() -> i64 ! FFI { i64min() }
@unverified pub fn t_u64max() -> i64 ! FFI { u64max() as i64 }
@unverified pub fn t_mixed() -> i64 ! FFI {
    mixed(-7 as i32, 1.5, -3 as i8, 0.5 as f32, 65535 as u16, 1000000000000, 2.5, 200 as u8, -9 as i32, 1.0 as f32, -300 as i16, 5)
}
@unverified pub fn t_guard(x: i64) -> i64 ! FFI { guarded(x as i32) as i64 }
"#;

const C_LIB: &str = r#"
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

/* Each helper returns a full 64-bit register whose low bits are the intended value and whose
   upper bits are garbage; the C ABI leaves those bits undefined for narrow returns. */
int64_t dirty_u8(void) { return INT64_C(0x1234567890ABCDFF); }
int64_t dirty_u16(void) { return INT64_C(0x123456789ABCFFFF); }
int64_t dirty_u32(void) { return INT64_C(0x12345678FFFFFFFF); }
int64_t dirty_i8(void) { return INT64_C(0x1234567812345680); }
int64_t dirty_i16(void) { return INT64_C(0x1234567812348000); }
int64_t dirty_i32(void) { return INT64_C(0x7FFFFFFF80000000); }
int64_t dirty_true(void) { return INT64_C(0xAB01); }
int64_t dirty_false(void) { return INT64_C(0xAB00); }

static int32_t counter;
void bump(int32_t n) { counter += n; }
int32_t get_counter(void) { return counter; }

double negzero(void) { return -0.0; }
double dnan(void) { return __builtin_nan(""); }
float fsub(void) { return 1e-45f; }
double dsub(void) { return 5e-324; }
int64_t i64min(void) { return INT64_MIN; }
uint64_t u64max(void) { return UINT64_MAX; }

int64_t mixed(int32_t a, double b, int8_t c, float d, uint16_t e, int64_t f, double g,
              uint8_t h, int32_t i, float j, int16_t k, int64_t l) {
    return (int64_t)(a + b + c + d + e + f + g + h + i + j + k + l);
}

int32_t guarded(int32_t x) {
    fputs("C-EXECUTED\n", stderr);
    return x;
}

void trout_rt_trap(int64_t code) {
    fprintf(stderr, "TRAP=%lld\n", (long long)code);
    fflush(stderr);
    exit((int)(code & 0xFF));
}
"#;

const DRIVER: &str = r#"
#include <stdint.h>
#include <stdio.h>
#include <string.h>

extern int64_t trout_t_u8(void), trout_t_u16(void), trout_t_u32(void), trout_t_i8(void);
extern int64_t trout_t_i16(void), trout_t_i32(void), trout_t_bool(void), trout_t_void(void);
extern int64_t trout_t_i64min(void), trout_t_u64max(void), trout_t_mixed(void);
extern int64_t trout_t_guard(int64_t);
extern double trout_t_negzero(void), trout_t_nan(void), trout_t_fsub(void), trout_t_dsub(void);

static void bits(double d) {
    uint64_t u;
    memcpy(&u, &d, sizeof u);
    printf("%016llx\n", (unsigned long long)u);
}

int main(int argc, char **argv) {
    if (argc > 1) return (int)trout_t_guard(argv[1][0] == 'r' ? -1 : 0);
    printf("%lld\n%lld\n%lld\n%lld\n%lld\n%lld\n%lld\n%lld\n",
           (long long)trout_t_u8(), (long long)trout_t_u16(), (long long)trout_t_u32(),
           (long long)trout_t_i8(), (long long)trout_t_i16(), (long long)trout_t_i32(),
           (long long)trout_t_bool(), (long long)trout_t_void());
    bits(trout_t_negzero());
    printf("%d\n", trout_t_nan() != trout_t_nan());
    bits(trout_t_fsub());
    bits(trout_t_dsub());
    printf("%lld\n%lld\n%lld\n", (long long)trout_t_i64min(), (long long)trout_t_u64max(),
           (long long)trout_t_mixed());
    return 0;
}
"#;

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("trout_ffi_qual_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn clang(args: &[&str]) {
    let out = Command::new("clang").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn dirty_registers_void_floats_and_stack_args_match_on_both_backends() {
    let src = format!("{EXTERNS}{EXPORTS}");
    let mir = lower_to_mir(
        "ffi_qualification",
        &[parse_source(&src).unwrap()],
        &BTreeMap::new(),
    )
    .unwrap();
    let dir = scratch("run");
    let ext = env!("TROUT_ENTRY_EXT");
    let (lib_c, driver_c) = (dir.join("lib.c"), dir.join("driver.c"));
    let lib_obj = dir.join("lib").with_extension(ext);
    std::fs::write(&lib_c, C_LIB).unwrap();
    std::fs::write(&driver_c, DRIVER).unwrap();
    clang(&[
        "-O2",
        "-c",
        lib_c.to_str().unwrap(),
        "-o",
        lib_obj.to_str().unwrap(),
    ]);

    let mixed =
        (-7.0 + 1.5 - 3.0 + 0.5 + 65535.0 + 1e12 + 2.5 + 200.0 - 9.0 + 1.0 - 300.0 + 5.0) as i64;
    let expected = format!(
        "255\n65535\n4294967295\n-128\n-32768\n-2147483648\n10\n7\n\
         8000000000000000\n1\n36a0000000000000\n0000000000000001\n\
         -9223372036854775808\n-1\n{mixed}\n"
    );

    let cl = compile_mir_to_object(&mir).unwrap().object_bytes;
    let ll = compile_mir_to_o3_object(&mir, &dir).unwrap().object_bytes;
    for (label, bytes) in [("cranelift", cl), ("llvm-o3", ll)] {
        let obj = dir.join(label).with_extension(ext);
        std::fs::write(&obj, bytes).unwrap();
        let bin = dir
            .join(format!("bin_{label}"))
            .with_extension(std::env::consts::EXE_EXTENSION);
        let link = Command::new("clang")
            .arg(&driver_c)
            .arg(&lib_obj)
            .arg(&obj)
            .arg("-o")
            .arg(&bin)
            .args(native_support::runtime_link_args())
            .output()
            .unwrap();
        assert!(
            link.status.success(),
            "link failed for {label}: {}",
            String::from_utf8_lossy(&link.stderr)
        );
        let run = Command::new(&bin).output().unwrap();
        assert!(run.status.success(), "{label} run failed");
        assert_eq!(String::from_utf8(run.stdout).unwrap(), expected, "{label}");

        // `req` traps 101 before C runs: C's sentinel never reaches stderr.
        let req = Command::new(&bin).arg("req").output().unwrap();
        let err = String::from_utf8_lossy(&req.stderr);
        assert_eq!(req.status.code(), Some(101), "{label}: {err}");
        assert!(
            !err.contains("C-EXECUTED"),
            "{label}: C ran before req: {err}"
        );

        // `ens` traps 102 after C returned.
        let ens = Command::new(&bin).arg("ens").output().unwrap();
        let err = String::from_utf8_lossy(&ens.stderr);
        assert_eq!(ens.status.code(), Some(102), "{label}: {err}");
        assert!(err.contains("C-EXECUTED"), "{label}: C did not run: {err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn package(dir: &Path, body: &str) -> PathBuf {
    std::fs::write(dir.join("main.tr"), body).unwrap();
    let manifest = dir.join("trout.toml");
    std::fs::write(
        &manifest,
        "[package]\nname = \"qual\"\nversion = \"0.1.0\"\nentry = \"main.tr\"\n\n\
         [trust]\nmodules = [\"main.tr\"]\n",
    )
    .unwrap();
    manifest
}

fn build(manifest: &Path, out: &Path, extra: &[&str]) -> (bool, String) {
    let _ = std::fs::remove_file(out);
    let run = Command::new(env!("CARGO_BIN_EXE_trout"))
        .arg("build")
        .arg("--manifest")
        .arg(manifest)
        .args(extra)
        .arg("-o")
        .arg(out)
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&run.stdout).to_string() + &String::from_utf8_lossy(&run.stderr);
    (run.status.success(), text)
}

/// Every native target crossed with both backends (`--release` selects LLVM `-O3`).
fn native_matrix() -> Vec<Vec<&'static str>> {
    let mut all = Vec::new();
    for target in [
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "aarch64-apple-darwin",
        "x86_64-pc-windows-msvc",
    ] {
        all.push(vec!["--target", target]);
        all.push(vec!["--target", target, "--release"]);
    }
    all
}

#[test]
fn valid_externs_emit_objects_for_every_native_target_and_backend() {
    let dir = scratch("emit");
    let manifest = package(&dir, &format!("{EXTERNS}{EXPORTS}"));
    for flags in native_matrix() {
        let out = dir.join("out.o");
        let (ok, text) = build(&manifest, &out, &flags);
        assert!(ok, "{flags:?}: {text}");
        assert!(
            std::fs::metadata(&out).is_ok_and(|m| m.len() > 0),
            "{flags:?}: no object"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_externs_and_calls_emit_no_object_on_any_target() {
    let cases: [(&str, &str, &str); 6] = [
        (
            "unknown ABI",
            "trusted extern \"bogus\" {\n    fn f() -> i32 ! FFI\n}\n@unverified pub fn go() -> i32 ! FFI { f() }\n",
            "E0328",
        ),
        (
            "arity mismatch",
            "trusted extern \"C\" {\n    fn f(a: i32) -> i32 ! FFI\n}\n@unverified pub fn go() -> i32 ! FFI { f(1, 2) }\n",
            "E0216",
        ),
        (
            "type mismatch",
            "trusted extern \"C\" {\n    fn f(a: i32) -> i32 ! FFI\n}\n@unverified pub fn go() -> i32 ! FFI { f(true) }\n",
            "E0216",
        ),
        (
            "stack pool",
            "trusted extern \"C\" {\n    fn f(p: StackPool) -> i32 ! FFI\n}\n@unverified pub fn go() -> i32 ! FFI { 0 }\n",
            "E0328",
        ),
        (
            "function parameter",
            "trusted extern \"C\" {\n    fn f(cb: fn(i32) -> i32) -> i32 ! FFI\n}\n@unverified pub fn go() -> i32 ! FFI { 0 }\n",
            "E0328",
        ),
        (
            "aggregate",
            "pub struct P { a: i32, b: i32 }\ntrusted extern \"C\" {\n    fn f(p: P) -> i32 ! FFI\n}\n@unverified pub fn go() -> i32 ! FFI { 0 }\n",
            "E0328",
        ),
    ];
    let dir = scratch("neg");
    for (label, body, code) in cases {
        let manifest = package(&dir, body);
        for flags in native_matrix() {
            let out = dir.join("out.o");
            let (ok, text) = build(&manifest, &out, &flags);
            assert!(!ok, "{label} {flags:?} unexpectedly built");
            assert!(text.contains(code), "{label} {flags:?}: {text}");
            assert!(!out.exists(), "{label} {flags:?} emitted an object");
        }
    }

    // WebAssembly has no C ABI to import from.
    let manifest = package(&dir, &format!("{EXTERNS}{EXPORTS}"));
    for target in ["wasm32-unknown-unknown", "wasm32-wasip1"] {
        let out = dir.join("out.wasm");
        let (ok, text) = build(&manifest, &out, &["--target", target]);
        assert!(!ok && !out.exists(), "{target}: {text}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
