//! Phase 7 3-Way Differential & Real C-Linked FFI Contract Guard Suite:
//!
//! 1. Verifies zero-GC pool-backed `Str` / `Bytes` / `fmt::concat` / `fmt::concat_u64`,
//!    fixed `ArenaPool` / `SlicePool` (`rollback_to`) / `SlotPool` (generation & cross-pool isolation),
//!    and scoped `dyn Spec` + pool-allocated `Box[dyn Spec] @p` static-vtable dispatch are
//!    BIT-IDENTICAL across `trout-mir::interp` == `trout-cranelift` == `trout-llvm` (`-O3`).
//! 2. Compiles a REAL C library (`ffi_lib.c` via `clang -c`) and links it against BOTH
//!    Cranelift `.o` and LLVM `-O3` `.o` to verify compiler-synthesized `trusted extern "C"`
//!    `req` (exit 101 BEFORE C runs) and `ens` (exit 102 AFTER buggy C returns) runtime guards.

mod native_support;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use trout_check::{CheckOptions, check_workspace};
use trout_cranelift::compile_mir_to_object;
use trout_llvm::compile_mir_to_o3_object;
use trout_mir::interp::{run_mir_fn, run_mir_main};
use trout_mir::{lower_to_mir, lower_to_mir_with_tests};
use trout_syntax::parse_source;

const RUNTIME_DRIVER_C: &str = r#"
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

extern int64_t trout_main(void);

#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#endif
int main(void) {
#ifdef _WIN32
    _setmode(_fileno(stdout), _O_BINARY);
#endif
    int64_t ret = trout_main();
    printf("RET=%lld\n", (long long)ret);
    return 0;
}
"#;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn three_way_differential_pool_stdlib_str_bytes_arena_slice_slot_and_dyn_spec() {
    let example_path = repo_root().join("examples/runnable/stdlib_dyn_and_tests.tr");
    let src = std::fs::read_to_string(&example_path).unwrap();
    let ast = parse_source(&src).unwrap();

    let checked = check_workspace(std::slice::from_ref(&ast), &[], CheckOptions::default());
    assert!(
        checked.diagnostics.is_empty(),
        "stdlib_dyn_and_tests.tr must pass static checks: {:?}",
        checked.diagnostics
    );

    // 1. Verify all `@test` functions pass directly in the pure-Rust MIR reference interpreter!
    let mir_tests =
        lower_to_mir_with_tests("phase7_tests", std::slice::from_ref(&ast), &BTreeMap::new())
            .expect("lower_to_mir_with_tests failed");
    for test_export in [
        "trout_test_pool_str_bytes_and_fmt",
        "trout_test_arena_slice_and_slot_pools",
        "trout_test_scoped_dyn_and_pool_boxed_dyn",
    ] {
        run_mir_fn(&mir_tests, test_export, &[], 500_000)
            .unwrap_or_else(|e| panic!("MIR interp failed on `{test_export}`: {e}"));
    }

    // 2. Compare `main()` stdout + exit code bit-identically across Interp == Cranelift == LLVM O3
    let mir = lower_to_mir("phase7_main", &[ast], &BTreeMap::new()).unwrap();
    let interp_out = run_mir_main(&mir, 500_000).unwrap();
    let mut expected_stdout = interp_out.stdout.join("\n");
    if !expected_stdout.is_empty() {
        expected_stdout.push('\n');
    }
    expected_stdout.push_str(&format!("RET={}\n", interp_out.ret_i64));
    assert_eq!(expected_stdout, "phase7:7\n55\n27\n75\nRET=0\n");

    let scratch = std::env::temp_dir().join(format!("trout_p7_diff_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).unwrap();

    let driver_c = scratch.join("driver.c");
    std::fs::write(&driver_c, RUNTIME_DRIVER_C).unwrap();

    // Cranelift native object + execute
    let cl_art = compile_mir_to_object(&mir).unwrap();
    let cl_obj = scratch.join("cl").with_extension(env!("TROUT_ENTRY_EXT"));
    let cl_bin = scratch
        .join("cl_bin")
        .with_extension(std::env::consts::EXE_EXTENSION);
    std::fs::write(&cl_obj, &cl_art.object_bytes).unwrap();
    let st = Command::new("clang")
        .args([
            "-O0",
            driver_c.to_str().unwrap(),
            cl_obj.to_str().unwrap(),
            "-o",
            cl_bin.to_str().unwrap(),
        ])
        .args(native_support::runtime_link_args())
        .output()
        .unwrap();
    assert!(
        st.status.success(),
        "Cranelift link failed: {}",
        String::from_utf8_lossy(&st.stderr)
    );
    let cl_run = Command::new(&cl_bin).output().unwrap();
    assert!(cl_run.status.success());
    let cl_stdout = String::from_utf8(cl_run.stdout).unwrap();

    // LLVM -O3 native object + execute
    let ll_art = compile_mir_to_o3_object(&mir, &scratch).unwrap();
    let ll_obj = scratch.join("ll").with_extension(env!("TROUT_ENTRY_EXT"));
    let ll_bin = scratch
        .join("ll_bin")
        .with_extension(std::env::consts::EXE_EXTENSION);
    std::fs::write(&ll_obj, &ll_art.object_bytes).unwrap();
    let st = Command::new("clang")
        .args([
            "-O3",
            driver_c.to_str().unwrap(),
            ll_obj.to_str().unwrap(),
            "-o",
            ll_bin.to_str().unwrap(),
        ])
        .args(native_support::runtime_link_args())
        .output()
        .unwrap();
    assert!(
        st.status.success(),
        "LLVM link failed: {}",
        String::from_utf8_lossy(&st.stderr)
    );
    let ll_run = Command::new(&ll_bin).output().unwrap();
    assert!(ll_run.status.success());
    let ll_stdout = String::from_utf8(ll_run.stdout).unwrap();

    let _ = std::fs::remove_dir_all(&scratch);

    assert_eq!(
        cl_stdout, expected_stdout,
        "Cranelift diverged from MIR interp!"
    );
    assert_eq!(
        ll_stdout, expected_stdout,
        "LLVM -O3 diverged from MIR interp!"
    );
}

#[test]
fn real_c_linked_trusted_extern_ffi_guards_on_cranelift_and_llvm_o3() {
    let trout_src = r#"
trusted extern "C" {
    fn c_checked_add(a: i64, b: i64) -> i64 ! FFI
      req a >= 0
      req b >= 0
      ens ret >= a
      ens ret >= b

    fn c_buggy_neg(x: i64) -> i64 ! FFI
      req x >= 0
      ens ret >= 0

    fn c_get_calls() -> i64 ! FFI
}

@unverified pub fn call_ok() -> i64 ! FFI {
    let sum = c_checked_add(10, 32)
    let calls = c_get_calls()
    sum * 100 + calls
}

@unverified pub fn call_bad_req() -> i64 ! FFI {
    c_checked_add(-5, 10)
}

@unverified pub fn call_bad_ens() -> i64 ! FFI {
    c_buggy_neg(7)
}
"#;

    let ast = parse_source(trout_src).unwrap();

    // 1. Static check: WITHOUT `[trust]` approval must emit L0102; WITH approval passes cleanly!
    let unapproved = check_workspace(std::slice::from_ref(&ast), &[], CheckOptions::default());
    assert!(
        unapproved.diagnostics.iter().any(|d| d.code == "L0102"),
        "expected L0102 without approved [trust], got {:?}",
        unapproved.diagnostics
    );
    let approved = check_workspace(
        std::slice::from_ref(&ast),
        &["ffi.c_math".to_string()],
        CheckOptions::default(),
    );
    assert!(
        approved.diagnostics.is_empty(),
        "approved FFI module should pass static check: {:?}",
        approved.diagnostics
    );

    // 2. Lower to MIR and verify `MirExternFn` imports + `trout.ffi.*` guarded wrappers exist!
    let mir = lower_to_mir("ffi_guard_mod", &[ast], &BTreeMap::new()).unwrap();
    assert_eq!(mir.extern_fns.len(), 3);
    assert!(
        mir.functions
            .iter()
            .any(|f| f.export_name == "trout.ffi.c_checked_add")
    );
    assert!(
        mir.functions
            .iter()
            .any(|f| f.export_name == "trout.ffi.c_buggy_neg")
    );

    // 3. Compile REAL C library + C driver and link against BOTH Cranelift and LLVM -O3 objects!
    let scratch = std::env::temp_dir().join(format!("trout_p7_ffi_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).unwrap();

    let c_lib_src = r#"
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

static int64_t g_c_calls = 0;

int64_t c_checked_add(int64_t a, int64_t b) {
    g_c_calls += 1;
    return a + b;
}

int64_t c_buggy_neg(int64_t x) {
    g_c_calls += 1;
    (void)x;
    return -1; // Violates `ens ret >= 0`!
}

int64_t c_get_calls(void) {
    return g_c_calls;
}

void trout_rt_trap(int64_t code) {
    fprintf(stderr, "TRAP=%lld CALLS=%lld\n", (long long)code, (long long)g_c_calls);
    fflush(stderr);
    exit((int)(code & 0xFF));
}
"#;
    let driver_src = r#"
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

extern int64_t trout_call_ok(void);
extern int64_t trout_call_bad_req(void);
extern int64_t trout_call_bad_ens(void);

#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#endif
int main(int argc, char **argv) {
#ifdef _WIN32
    _setmode(_fileno(stdout), _O_BINARY);
#endif
    if (argc < 2) return 2;
    int mode = atoi(argv[1]);
    if (mode == 0) {
        printf("OK=%lld\n", (long long)trout_call_ok());
        return 0;
    } else if (mode == 1) {
        (void)trout_call_bad_req();
        return 0;
    } else {
        (void)trout_call_bad_ens();
        return 0;
    }
}
"#;
    let c_lib_path = scratch.join("ffi_lib.c");
    let c_lib_obj = scratch
        .join("ffi_lib")
        .with_extension(env!("TROUT_ENTRY_EXT"));
    let driver_path = scratch.join("ffi_driver.c");
    std::fs::write(&c_lib_path, c_lib_src).unwrap();
    std::fs::write(&driver_path, driver_src).unwrap();

    let cc_lib = Command::new("clang")
        .args([
            "-O2",
            "-c",
            c_lib_path.to_str().unwrap(),
            "-o",
            c_lib_obj.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        cc_lib.status.success(),
        "C library compile failed: {}",
        String::from_utf8_lossy(&cc_lib.stderr)
    );

    let cl_obj = scratch
        .join("ffi_cl")
        .with_extension(env!("TROUT_ENTRY_EXT"));
    let ll_obj = scratch
        .join("ffi_ll")
        .with_extension(env!("TROUT_ENTRY_EXT"));
    std::fs::write(&cl_obj, &compile_mir_to_object(&mir).unwrap().object_bytes).unwrap();
    std::fs::write(
        &ll_obj,
        &compile_mir_to_o3_object(&mir, &scratch)
            .unwrap()
            .object_bytes,
    )
    .unwrap();

    for (label, opt_flag, trout_obj) in [("cranelift", "-O0", &cl_obj), ("llvm-o3", "-O3", &ll_obj)]
    {
        let bin = scratch
            .join(format!("ffi_bin_{label}"))
            .with_extension(std::env::consts::EXE_EXTENSION);
        let link = Command::new("clang")
            .args([
                opt_flag,
                driver_path.to_str().unwrap(),
                c_lib_obj.to_str().unwrap(),
                trout_obj.to_str().unwrap(),
                "-o",
                bin.to_str().unwrap(),
            ])
            .args(native_support::runtime_link_args())
            .output()
            .unwrap();
        assert!(
            link.status.success(),
            "link failed for {label}: {}",
            String::from_utf8_lossy(&link.stderr)
        );

        // (a) Valid FFI call: 42 * 100 + 1 call = 4201
        let ok_run = Command::new(&bin).arg("0").output().unwrap();
        assert!(ok_run.status.success(), "{label} mode 0 failed");
        assert_eq!(String::from_utf8(ok_run.stdout).unwrap(), "OK=4201\n");

        // (b) `req` violation: MUST trap with code 101 BEFORE C runs (CALLS=0!)
        let req_run = Command::new(&bin).arg("1").output().unwrap();
        assert_eq!(
            req_run.status.code(),
            Some(101),
            "{label} req violation expected exit 101, got {:?}",
            req_run.status.code()
        );
        let req_err = String::from_utf8(req_run.stderr).unwrap();
        assert!(
            req_err.contains("TRAP=101 CALLS=0"),
            "{label} req guard must trap BEFORE C executes, got: {req_err}"
        );

        // (c) `ens` violation: C runs once (CALLS=1) and returns -1 -> MUST trap with code 102!
        let ens_run = Command::new(&bin).arg("2").output().unwrap();
        assert_eq!(
            ens_run.status.code(),
            Some(102),
            "{label} ens violation expected exit 102, got {:?}",
            ens_run.status.code()
        );
        let ens_err = String::from_utf8(ens_run.stderr).unwrap();
        assert!(
            ens_err.contains("TRAP=102 CALLS=1"),
            "{label} ens guard must trap AFTER buggy C returns, got: {ens_err}"
        );
    }

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn only_called_externs_are_imported_and_wrappers_cannot_collide_with_trout_functions() {
    let src = "trusted extern \"C\" {\n    fn foo() -> i64 ! FFI\n    fn never_called(x: i64) -> i64 ! FFI\n}\n\
               pub fn ffi_foo() -> i64 { 7 }\n\
               pub fn go() -> i64 ! FFI { foo() + ffi_foo() }\n";
    let ast = parse_source(src).unwrap();
    let mir = lower_to_mir("ffi_usage_mod", &[ast], &BTreeMap::new()).unwrap();
    let imports: Vec<&str> = mir
        .extern_fns
        .iter()
        .map(|f| f.name.as_str())
        .filter(|n| !n.starts_with("trout_rt_"))
        .collect();
    assert_eq!(imports, ["foo"]);
    let exports: Vec<&str> = mir
        .functions
        .iter()
        .map(|f| f.export_name.as_str())
        .collect();
    assert!(exports.contains(&"trout.ffi.foo"));
    assert!(exports.contains(&"trout_ffi_foo"));
    assert!(!exports.iter().any(|n| n.contains("never_called")));
}

#[test]
fn link_name_imports_the_c_symbol_once_and_keeps_trout_named_wrappers() {
    let src = "trusted extern \"C\" {\n    @link_name(\"c_ver\")\n    fn ver_a() -> i64 ! FFI\n    @link_name(\"c_ver\")\n    fn ver_b() -> i64 ! FFI\n}\n\
               pub fn go() -> i64 ! FFI { ver_a() + ver_b() }\n";
    let ast = parse_source(src).unwrap();
    let mir = lower_to_mir("link_name_mod", &[ast], &BTreeMap::new()).unwrap();
    let imports: Vec<&str> = mir
        .extern_fns
        .iter()
        .map(|f| f.name.as_str())
        .filter(|n| !n.starts_with("trout_rt_"))
        .collect();
    assert_eq!(imports, ["c_ver"]);
    let exports: Vec<&str> = mir
        .functions
        .iter()
        .map(|f| f.export_name.as_str())
        .collect();
    assert!(exports.contains(&"trout.ffi.ver_a") && exports.contains(&"trout.ffi.ver_b"));
}
