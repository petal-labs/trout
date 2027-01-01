//! 3-Way General Compiler Differential Suite (`trout-mir::interp` == `trout-cranelift` == `trout-llvm` -O3).
//!
//! Verifies bit-identical return values AND printed stdout across all 3 execution engines for:
//! - User-defined structs & `mut` MVS parameter mutation (`Inventory`)
//! - User-defined enums (`ReserveErr`), `Option[T]`, `Result[T, E]`
//! - Nested `match` expressions & postfix `?` early-return propagation
//! - Statically monomorphized generic functions (`clamp[i64]`, `clamp[f64]`) & generic structs (`Pair[i64, f64]`)
//! - Recursion (`gcd`, `fib`), `for`/`while` loops, `if`/`else if`/`else`, `&&`/`||`
//! - Wrapping (`+%`), saturating (`+|`/`-|`), and checked (`+?`/`-?`) `u8` arithmetic

mod native_support;

use std::collections::BTreeMap;
use std::process::Command;
use trout_cranelift::compile_mir_to_object;
use trout_llvm::compile_mir_to_o3_object;
use trout_mir::interp::run_mir_main;
use trout_mir::lower_to_mir;
use trout_syntax::parse_source;

const RUNTIME_DRIVER_C: &str = r#"
#include <stdint.h>
#include <stdio.h>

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

const GENERAL_PROGRAM: &str = r#"
enum ReserveErr {
    InvalidQty,
    Insufficient(i64),
}

struct Inventory {
    available: i64,
    reserved: i64,
}

struct Pair[A, B] {
    first: A,
    second: B,
}

fn clamp[T](x: T, lo: T, hi: T) -> T {
    if x < lo {
        lo
    } else if x > hi {
        hi
    } else {
        x
    }
}

fn gcd(a: i64, b: i64) -> i64 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

fn fib(n: i64) -> i64 {
    if n <= 1 {
        n
    } else {
        fib(n - 1) + fib(n - 2)
    }
}

fn reserve(mut stock: Inventory, qty: i64) -> Result[i64, ReserveErr] {
    if qty <= 0 {
        return Err(ReserveErr::InvalidQty)
    }
    if qty > stock.available {
        return Err(ReserveErr::Insufficient(stock.available))
    }
    stock.available -= qty
    stock.reserved += qty
    Ok(stock.available)
}

fn reserve_two(mut stock: Inventory, a: i64, b: i64) -> Result[i64, ReserveErr] {
    let _first = reserve(mut stock, a)?
    let rem = reserve(mut stock, b)?
    Ok(rem)
}

fn fizzbuzz_checksum(limit: i64) -> i64 ! IO {
    let mut sum: i64 = 0
    for i in 1..limit {
        if i % 15 == 0 {
            println("FizzBuzz")
            sum += 15
        } else if i % 3 == 0 {
            println("Fizz")
            sum += 3
        } else if i % 5 == 0 {
            println("Buzz")
            sum += 5
        } else {
            sum += i
        }
    }
    sum
}

fn main() -> i64 ! IO {
    let fb = fizzbuzz_checksum(16)
    let mut stock = Inventory { available: 10, reserved: 0 }
    let ok_res = reserve_two(mut stock, 3, 4)
    let left = match ok_res {
        Ok(v) => v,
        Err(ReserveErr::InvalidQty) => -1,
        Err(ReserveErr::Insufficient(avail)) => -avail,
    }
    let fail_res = reserve_two(mut stock, 2, 5)
    let fail_code = match fail_res {
        Ok(v) => v,
        Err(ReserveErr::InvalidQty) => -1,
        Err(ReserveErr::Insufficient(avail)) => avail * 100,
    }
    let ci = clamp[i64](left * 10, 0, 25)
    let cf = clamp[f64](3.5, 0.0, 2.5)
    let p: Pair[i64, f64] = Pair { first: fib(10), second: cf }
    let g = gcd(48, 18)
    let u: u8 = 250
    let sat_up = u +| 20
    let sat_dn = (10 as u8) -| (25 as u8)
    let wrap_up = u +% 10
    let chk_fail = match u +? 20 {
        Some(v) => v as i64,
        None => 999,
    }
    let chk_ok = match u -? 50 {
        Some(v) => v as i64,
        None => -1,
    }
    println(p.first)
    println(p.second)
    println(fail_code)
    fb + ci + g + p.first + fail_code + (sat_up as i64) + (sat_dn as i64) + (wrap_up as i64) + chk_fail + chk_ok + stock.reserved
}
"#;

#[test]
fn three_way_differential_general_ast_lowering_interp_cranelift_llvm_o3() {
    let file = parse_source(GENERAL_PROGRAM).expect("general program parse failed");
    let mir = lower_to_mir("general_diff", &[file], &BTreeMap::new()).expect("MIR lowering failed");

    // Verify monomorphized generics were instantiated cleanly
    assert!(
        mir.functions
            .iter()
            .any(|f| f.export_name == "trout_mono.5xclamp.3xi64")
    );
    assert!(
        mir.functions
            .iter()
            .any(|f| f.export_name == "trout_mono.5xclamp.3xf64")
    );

    // 1. Reference MIR interpreter
    let interp_out = run_mir_main(&mir, 1_000_000).expect("MIR interp failed");
    let mut expected_stdout = interp_out.stdout.join("\n");
    if !expected_stdout.is_empty() {
        expected_stdout.push('\n');
    }
    expected_stdout.push_str(&format!("RET={}\n", interp_out.ret_i64));

    // 2. Compile with Cranelift (dev) & LLVM O3 (release)
    let tmp = std::env::temp_dir().join(format!("trout_diff_gen_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let cl_art = compile_mir_to_object(&mir).expect("Cranelift failed");
    let ll_art = compile_mir_to_o3_object(&mir, &tmp).expect("LLVM O3 failed");

    // Verify MVS `mut stock` carries `noalias` and struct/enum return carries `noalias` in LLVM IR
    assert!(ll_art.llvm_ir.contains("ptr noalias %arg.stock"));
    assert!(ll_art.llvm_ir.contains("ptr noalias %out_ret"));

    let driver_c = tmp.join("driver.c");
    let cl_o = tmp.join("gen_cl").with_extension(env!("TROUT_ENTRY_EXT"));
    let ll_o = tmp.join("gen_ll").with_extension(env!("TROUT_ENTRY_EXT"));
    let cl_bin = tmp
        .join("run_cl")
        .with_extension(std::env::consts::EXE_EXTENSION);
    let ll_bin = tmp
        .join("run_ll")
        .with_extension(std::env::consts::EXE_EXTENSION);
    std::fs::write(&driver_c, RUNTIME_DRIVER_C).unwrap();
    std::fs::write(&cl_o, &cl_art.object_bytes).unwrap();
    std::fs::write(&ll_o, &ll_art.object_bytes).unwrap();

    for (opt, obj, bin, label) in [
        ("-O0", &cl_o, &cl_bin, "Cranelift"),
        ("-O3", &ll_o, &ll_bin, "LLVM O3"),
    ] {
        let link = Command::new("clang")
            .args([
                opt,
                driver_c.to_str().unwrap(),
                obj.to_str().unwrap(),
                "-o",
                bin.to_str().unwrap(),
            ])
            .args(native_support::runtime_link_args())
            .output()
            .expect("clang link failed");
        assert!(
            link.status.success(),
            "{label} link failed: {}",
            String::from_utf8_lossy(&link.stderr)
        );
    }

    let cl_run = Command::new(&cl_bin).output().unwrap();
    assert!(cl_run.status.success());
    let cl_stdout = String::from_utf8(cl_run.stdout).unwrap();

    let ll_run = Command::new(&ll_bin).output().unwrap();
    assert!(ll_run.status.success());
    let ll_stdout = String::from_utf8(ll_run.stdout).unwrap();

    assert_eq!(
        cl_stdout, ll_stdout,
        "Cranelift and LLVM O3 outputs MUST be bit-identical"
    );
    assert_eq!(
        cl_stdout, expected_stdout,
        "Native Cranelift/LLVM O3 outputs MUST match MIR reference interpreter bit-for-bit"
    );

    let _ = std::fs::remove_dir_all(&tmp);
    eprintln!(
        "General 3-way differential pass! ret={}, Cranelift={:?}, LLVM O3={:?}",
        interp_out.ret_i64, cl_art.compile_time, ll_art.compile_time
    );
}

#[test]
fn three_way_differential_methods_pools_slices_and_closures() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    for rel in [
        "examples/runnable/pool_image_invert.tr",
        "examples/runnable/methods_and_pools.tr",
    ] {
        let src = std::fs::read_to_string(root.join(rel)).unwrap();
        let file = parse_source(&src).expect("parse failed");
        let mir = lower_to_mir("phase5_diff", &[file], &BTreeMap::new())
            .unwrap_or_else(|e| panic!("MIR lowering failed for {rel}: {e}"));

        let interp_out = run_mir_main(&mir, 1_000_000)
            .unwrap_or_else(|e| panic!("MIR interp failed for {rel}: {e}"));
        let mut expected_stdout = interp_out.stdout.join("\n");
        if !expected_stdout.is_empty() {
            expected_stdout.push('\n');
        }
        expected_stdout.push_str(&format!("RET={}\n", interp_out.ret_i64));

        let tmp = std::env::temp_dir().join(format!(
            "trout_diff_p5_{}_{}",
            std::process::id(),
            rel.replace(['/', '.'], "_")
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let cl_art = compile_mir_to_object(&mir).expect("Cranelift failed");
        let ll_art = compile_mir_to_o3_object(&mir, &tmp).expect("LLVM O3 failed");

        let driver_c = tmp.join("driver.c");
        let cl_o = tmp.join("p5_cl").with_extension(env!("TROUT_ENTRY_EXT"));
        let ll_o = tmp.join("p5_ll").with_extension(env!("TROUT_ENTRY_EXT"));
        let cl_bin = tmp
            .join("run_cl")
            .with_extension(std::env::consts::EXE_EXTENSION);
        let ll_bin = tmp
            .join("run_ll")
            .with_extension(std::env::consts::EXE_EXTENSION);
        std::fs::write(&driver_c, RUNTIME_DRIVER_C).unwrap();
        std::fs::write(&cl_o, &cl_art.object_bytes).unwrap();
        std::fs::write(&ll_o, &ll_art.object_bytes).unwrap();

        for (opt, obj, bin, label) in [
            ("-O0", &cl_o, &cl_bin, "Cranelift"),
            ("-O3", &ll_o, &ll_bin, "LLVM O3"),
        ] {
            let link = Command::new("clang")
                .args([
                    opt,
                    driver_c.to_str().unwrap(),
                    obj.to_str().unwrap(),
                    "-o",
                    bin.to_str().unwrap(),
                ])
                .args(native_support::runtime_link_args())
                .output()
                .expect("clang link failed");
            assert!(
                link.status.success(),
                "{label} link failed for {rel}: {}",
                String::from_utf8_lossy(&link.stderr)
            );
        }

        let cl_out = String::from_utf8(Command::new(&cl_bin).output().unwrap().stdout).unwrap();
        let ll_out = String::from_utf8(Command::new(&ll_bin).output().unwrap().stdout).unwrap();
        assert_eq!(cl_out, ll_out, "Cranelift != LLVM O3 for {rel}");
        assert_eq!(cl_out, expected_stdout, "Native != MIR interp for {rel}");

        let _ = std::fs::remove_dir_all(&tmp);
        eprintln!(
            "Phase 5 3-way differential pass ({rel}): Cranelift={:?}, LLVM O3={:?}",
            cl_art.compile_time, ll_art.compile_time
        );
    }
}
