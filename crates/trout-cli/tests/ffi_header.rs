//! `trout build --emit-header`: a C shim compiled with `-Wall -Wextra -Werror` against the
//! generated header links and runs on both native backends, and signature drift is a C error.

mod native_support;

use std::path::{Path, PathBuf};
use std::process::Command;

const SRC: &str = r#"
trusted extern "C" {
    fn shim_add(a: i32, b: u8) -> i32 ! FFI
      req a >= 0
    fn shim_scale(x: f64, k: f32) -> f64 ! FFI
    fn shim_log(code: u16) ! FFI
    @blocking
    fn shim_slow(n: i32) -> i32 ! FFI
      req n >= 0
}

@unverified pub fn call_add(a: i64, b: i64) -> i64 ! FFI {
    shim_add(a as i32, b as u8) as i64
}

@unverified pub fn call_scale(x: f64) -> f64 ! FFI {
    shim_scale(x, 2.0 as f32)
}

@unverified pub fn call_log(code: i64) ! FFI {
    shim_log(code as u16)
}

pub fn pure_neg(x: i64, f: bool) -> i64 {
    if f { 0 - x } else { x }
}

pub fn pair(x: i64, y: f64) -> (i64, f64) {
    (x, y)
}
"#;

const SHIM: &str = r#"
#include <stdio.h>
#include "api.h"

int32_t shim_add(int32_t a, uint8_t b) { return a + (int32_t)b; }
double shim_scale(double x, float k) { return x * (double)k; }
int32_t shim_slow(int32_t n) { return n * 2; }
void shim_log(uint16_t code) { printf("log=%u\n", (unsigned)code); }
void trout_rt_trap(int64_t code) { printf("trap=%lld\n", (long long)code); }

int main(void) {
    trout_call_log(513);
    printf("worker %d=%lld\n", TROUT_BLOCKING_SHIM_SLOW, (long long)trout_ffi_blocking_shim_slow(21));
    printf("%lld %.1f %lld %lld\n", (long long)trout_call_add(40, 255),
           trout_call_scale(1.5), (long long)trout_pure_neg(7, 1),
           (long long)trout_pure_neg(7, 0));
    return 0;
}
"#;

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("trout_ffi_hdr_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn package(dir: &Path) -> PathBuf {
    std::fs::write(dir.join("main.tr"), SRC).unwrap();
    let manifest = dir.join("trout.toml");
    std::fs::write(
        &manifest,
        "[package]\nname = \"hdr\"\nversion = \"0.1.0\"\nentry = \"main.tr\"\n\n\
         [trust]\nmodules = [\"main.tr\"]\n",
    )
    .unwrap();
    manifest
}

fn cc(args: &[&std::ffi::OsStr]) -> std::process::Output {
    Command::new("clang")
        .args(["-Wall", "-Wextra", "-Werror"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn generated_header_builds_and_runs_on_both_backends() {
    let dir = scratch("run");
    let manifest = package(&dir);
    let ext = env!("TROUT_ENTRY_EXT");
    let header = dir.join("api.h");
    let mut first = String::new();
    for (label, flags) in [("cranelift", vec![]), ("llvm", vec!["--release"])] {
        let obj = dir.join(label).with_extension(ext);
        let build = Command::new(env!("CARGO_BIN_EXE_trout"))
            .args(["build", "--manifest"])
            .arg(&manifest)
            .args(&flags)
            .arg("--emit-header")
            .arg(&header)
            .arg("-o")
            .arg(&obj)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{}",
            String::from_utf8_lossy(&build.stderr)
        );
        let text = std::fs::read_to_string(&header).unwrap();
        if first.is_empty() {
            first = text.clone();
        }
        assert_eq!(text, first, "header must not depend on the backend");

        let shim = dir.join("shim.c");
        std::fs::write(&shim, SHIM).unwrap();
        let bin = dir.join(format!("bin_{label}"));
        let mut args: Vec<&std::ffi::OsStr> = vec![
            "-I".as_ref(),
            dir.as_os_str(),
            shim.as_os_str(),
            obj.as_os_str(),
            "-o".as_ref(),
            bin.as_os_str(),
        ];
        let rt = native_support::runtime_link_args();
        args.extend(rt.iter().map(|a| std::ffi::OsStr::new(*a)));
        let link = cc(&args);
        assert!(
            link.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&link.stderr)
        );
        let run = Command::new(&bin).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            "log=513\nworker 0=42\n295 3.0 -7 7\n",
            "{label}"
        );
    }
    assert!(
        first.contains("int32_t shim_add(int32_t, uint8_t);"),
        "{first}"
    );
    assert!(
        first.contains("int64_t trout_call_add(int64_t a, int64_t b);"),
        "{first}"
    );
    assert!(
        first.contains("omitted (internal calling convention): trout_pair"),
        "{first}"
    );

    // Drifting a definition away from the `.tr` declaration is rejected by the C compiler.
    let drift = dir.join("drift.c");
    std::fs::write(
        &drift,
        "#include \"api.h\"\nint64_t shim_add(int32_t a, uint8_t b) { return a + b; }\n",
    )
    .unwrap();
    let out = cc(&[
        "-I".as_ref(),
        dir.as_os_str(),
        "-c".as_ref(),
        drift.as_os_str(),
        "-o".as_ref(),
        dir.join("d.o").as_os_str(),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("conflicting types"));
    let _ = std::fs::remove_dir_all(&dir);
}
