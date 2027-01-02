//! Exact C scalar widths, signedness and extension across `trusted extern "C"`: a real C
//! library returns and takes narrow integers, and both native backends must declare the
//! C types, extend results before `ens` runs, and pack arguments the way C expects.

mod native_support;

use std::collections::BTreeMap;
use std::process::Command;
use trout_cranelift::compile_mir_to_object;
use trout_llvm::compile_mir_to_o3_object;
use trout_mir::{CAbiTy, lower_to_mir};
use trout_syntax::parse_source;

const TROUT_SRC: &str = r#"
trusted extern "C" {
    fn neg8() -> i8 ! FFI
      ens ret < 0
    fn neg16() -> i16 ! FFI
      ens ret < 0
    fn neg32() -> i32 ! FFI
      ens ret < 0
    fn neg32_checked() -> i32 ! FFI
      ens ret >= 0
    fn max_u8() -> u8 ! FFI
      ens ret == 255
    fn max_u16() -> u16 ! FFI
      ens ret == 65535
    fn max_u32() -> u32 ! FFI
      ens ret == 4294967295
    fn truth() -> bool ! FFI
      ens ret
    fn half(x: f32) -> f32 ! FFI
    fn many(a: i8, b: u8, c: i16, d: u16, e: i32, f: u32, g: bool, h: i8, i: u8, j: i16, k: u16, l: i32) -> i64 ! FFI
}

pub fn call_neg8() -> i64 ! FFI { neg8() as i64 }
pub fn call_neg16() -> i64 ! FFI { neg16() as i64 }
pub fn call_neg32() -> i64 ! FFI { neg32() as i64 }
pub fn call_neg32_checked() -> i64 ! FFI { neg32_checked() as i64 }
pub fn call_max_u8() -> i64 ! FFI { max_u8() as i64 }
pub fn call_max_u16() -> i64 ! FFI { max_u16() as i64 }
pub fn call_max_u32() -> i64 ! FFI { max_u32() as i64 }
pub fn call_truth() -> i64 ! FFI { if truth() { 1 } else { 0 } }
pub fn call_half() -> i64 ! FFI { half(5.0) as i64 }
pub fn call_many() -> i64 ! FFI {
    many(-1, 200, -300, 60000, -70000, 4000000000, true, -2, 250, -3, 65535, -5)
}
"#;

const C_LIB: &str = r#"
#include <stdint.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>

int8_t neg8(void) { return -1; }
int16_t neg16(void) { return -1; }
int32_t neg32(void) { return -1; }
int32_t neg32_checked(void) { return -1; }
uint8_t max_u8(void) { return 255; }
uint16_t max_u16(void) { return 65535; }
uint32_t max_u32(void) { return 4294967295u; }
bool truth(void) { return true; }
float half(float x) { return x / 2.0f; }

int64_t many(int8_t a, uint8_t b, int16_t c, uint16_t d, int32_t e, uint32_t f, bool g,
             int8_t h, uint8_t i, int16_t j, uint16_t k, int32_t l) {
    return (int64_t)a + b + c + d + e + f + g + h + i + j + k + l;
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
#include <stdlib.h>

extern int64_t trout_call_neg8(void);
extern int64_t trout_call_neg16(void);
extern int64_t trout_call_neg32(void);
extern int64_t trout_call_neg32_checked(void);
extern int64_t trout_call_max_u8(void);
extern int64_t trout_call_max_u16(void);
extern int64_t trout_call_max_u32(void);
extern int64_t trout_call_truth(void);
extern int64_t trout_call_half(void);
extern int64_t trout_call_many(void);

int main(int argc, char **argv) {
    if (argc > 1) {
        (void)trout_call_neg32_checked();
        return 0;
    }
    printf("%lld %lld %lld %lld %lld %lld %lld %lld %lld\n",
           (long long)trout_call_neg8(), (long long)trout_call_neg16(),
           (long long)trout_call_neg32(), (long long)trout_call_max_u8(),
           (long long)trout_call_max_u16(), (long long)trout_call_max_u32(),
           (long long)trout_call_truth(), (long long)trout_call_half(),
           (long long)trout_call_many());
    return 0;
}
"#;

#[test]
fn extern_imports_record_the_exact_c_types() {
    let ast = parse_source(TROUT_SRC).unwrap();
    let mir = lower_to_mir("ffi_scalar_mod", &[ast], &BTreeMap::new()).unwrap();
    let abi = |name: &str| {
        mir.extern_fns
            .iter()
            .find(|f| f.name == name)
            .and_then(|f| f.c_abi.clone())
            .unwrap_or_else(|| panic!("no C ABI for {name}"))
    };
    assert_eq!(abi("neg8").ret, CAbiTy::I8);
    assert_eq!(abi("max_u16").ret, CAbiTy::U16);
    assert_eq!(abi("truth").ret, CAbiTy::Bool);
    assert_eq!(abi("half").params, [CAbiTy::F32]);
    assert_eq!(
        abi("many").params[..7],
        [
            CAbiTy::I8,
            CAbiTy::U8,
            CAbiTy::I16,
            CAbiTy::U16,
            CAbiTy::I32,
            CAbiTy::U32,
            CAbiTy::Bool
        ]
    );
}

#[test]
fn narrow_c_scalars_round_trip_on_cranelift_and_llvm() {
    let ast = parse_source(TROUT_SRC).unwrap();
    let mir = lower_to_mir("ffi_scalar_mod", &[ast], &BTreeMap::new()).unwrap();

    let scratch = std::env::temp_dir().join(format!("trout_ffi_scalar_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).unwrap();
    let ext = env!("TROUT_ENTRY_EXT");
    let lib_c = scratch.join("lib.c");
    let driver_c = scratch.join("driver.c");
    let lib_obj = scratch.join("lib").with_extension(ext);
    std::fs::write(&lib_c, C_LIB).unwrap();
    std::fs::write(&driver_c, DRIVER).unwrap();
    let cc = Command::new("clang")
        .args(["-O2", "-c", lib_c.to_str().unwrap(), "-o"])
        .arg(&lib_obj)
        .output()
        .unwrap();
    assert!(
        cc.status.success(),
        "{}",
        String::from_utf8_lossy(&cc.stderr)
    );

    let cl_obj = scratch.join("cl").with_extension(ext);
    let ll_obj = scratch.join("ll").with_extension(ext);
    std::fs::write(&cl_obj, compile_mir_to_object(&mir).unwrap().object_bytes).unwrap();
    std::fs::write(
        &ll_obj,
        compile_mir_to_o3_object(&mir, &scratch)
            .unwrap()
            .object_bytes,
    )
    .unwrap();

    for (label, obj) in [("cranelift", &cl_obj), ("llvm-o3", &ll_obj)] {
        let bin = scratch
            .join(format!("bin_{label}"))
            .with_extension(std::env::consts::EXE_EXTENSION);
        let link = Command::new("clang")
            .arg(&driver_c)
            .arg(&lib_obj)
            .arg(obj)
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
        assert_eq!(
            String::from_utf8(run.stdout).unwrap(),
            "-1 -1 -1 255 65535 4294967295 1 2 4000055675\n",
            "{label}"
        );

        // `int32_t` -1 must reach `ens ret >= 0` as -1, not 4294967295.
        let trapped = Command::new(&bin).arg("check").output().unwrap();
        assert_eq!(trapped.status.code(), Some(102), "{label}");
    }
    let _ = std::fs::remove_dir_all(&scratch);
}
