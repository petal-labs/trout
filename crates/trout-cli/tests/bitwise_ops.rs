//! End-to-end differential, precedence, verification, and negative tests for
//! bitwise operators (`&`, `|`, `^`, `~`) and integer bit intrinsics (#107).

use std::{fs, path::Path, process::Command};
use trout_check::{CheckOptions, TargetProfile, VerifierPolicy, check_workspace};
use trout_lir::{ExecContext, Val};
use trout_llvm::{NativeScratch, emit_llvm_ir_for_target};
use trout_mir::{interp::run_mir_main, lower_to_mir};
use trout_syntax::{format_file, parse_source};
use trout_verify::verify_workspace;

fn trout(args: &[&str], file: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_trout"))
        .args(args)
        .arg(file)
        .output()
        .unwrap()
}

#[test]
fn bitwise_ops_and_intrinsics_match_across_mir_cranelift_and_llvm() {
    let src = r#"fn apply_closure(x: i64, f: fn(i64) -> i64) -> i64 {
    f(x)
}

fn main() -> i64 ! IO {
    // Basic operators and Rust-aligned precedence:
    // comparisons bind looser than | < ^ < & < + < <<
    let a: i64 = 12
    let b: i64 = 10
    println(a & b)
    println(a | b)
    println(a ^ b)
    println(~0)
    println(~(-1))
    println(~5)
    println(if a & 1 == 0 { 1 } else { 0 })
    println(if (a | 1) & 1 == 1 { 1 } else { 0 })
    println(1 | 2 ^ 3 & 6)
    println(1 & 1 + 2)
    println(apply_closure(4, |x| x | 3))
    println(apply_closure(7, |x| x ^ 2))

    // Narrow unsigned complement masks to type width; signed preserves sign extension.
    let u8z: u8 = 0
    let u16z: u16 = 0
    let u32z: u32 = 0
    let u8a: u8 = 170
    let i8z: i8 = 0
    let i16z: i16 = 0
    let i32z: i32 = 0
    println((~u8z) as i64)
    println((~u16z) as i64)
    println((~u32z) as i64)
    println((~u8a) as i64)
    println((~i8z) as i64)
    println((~i16z) as i64)
    println((~i32z) as i64)

    // Bit intrinsics: method syntax and core:: syntax across widths (8, 16, 32, 64)
    let b0: u8 = 0
    let b1: u8 = 1
    let bhi: u8 = 128
    let bneg: i8 = -128
    println(b0.leading_zeros())
    println(b1.leading_zeros())
    println(bhi.leading_zeros())
    println(bneg.leading_zeros())
    println(b0.trailing_zeros())
    println(bhi.trailing_zeros())
    println(bneg.trailing_zeros())
    println(bneg.count_ones())
    println((~b0).count_ones())
    println(((-1) as i8).count_ones())
    println(core::leading_zeros(b0))
    println(core::trailing_zeros(bhi))
    println(core::count_ones(bhi | b1))

    // 16-bit and 32-bit intrinsics
    let w16: u16 = 4660
    let s16: i16 = 128
    let w32: u32 = 305419896
    let z32: u32 = 0
    println(w16.swap_bytes() as i64)
    println(s16.swap_bytes() as i64)
    println(w32.swap_bytes() as i64)
    println(core::swap_bytes(bhi) as i64)
    println(z32.leading_zeros())
    println(z32.trailing_zeros())
    println(w32.leading_zeros())
    println(w32.trailing_zeros())
    println(w32.count_ones())

    // Rotations across 8, 16, 32, 64 bits (including 0, width, and wrapping counts)
    let r8: u8 = 129
    println(r8.rotate_left(1) as i64)
    println(r8.rotate_right(1) as i64)
    println(r8.rotate_left(0) as i64)
    println(r8.rotate_right(8) as i64)
    let r32: u32 = 2147483649
    println(r32.rotate_left(1) as i64)
    println(r32.rotate_right(1) as i64)
    println(core::rotate_left(r32, 0) as i64)
    println(core::rotate_right(r32, 32) as i64)
    let rs16: i16 = 1
    println(rs16.rotate_right(1) as i64)

    // 64-bit intrinsics
    let z64: u64 = 0
    let one64: u64 = 1
    let pat64: u64 = ((19088743 as u64) << 32) | 2309737967
    println(z64.leading_zeros())
    println(z64.trailing_zeros())
    println(one64.leading_zeros())
    println(one64.trailing_zeros())
    println(pat64.count_ones())
    println(pat64.swap_bytes() as i64)
    println(one64.rotate_right(1) as i64)
    println(one64.rotate_left(63) as i64)
    println(core::rotate_left(one64, 64) as i64)
    println(((15 as i64) & 6).count_ones())
    0
}
"#;

    // Canonical formatter round-trip
    let ast = parse_source(src).expect("parse bitwise program");
    let formatted = format_file(&ast);
    let reparsed = parse_source(&formatted).expect("reparse formatted bitwise program");
    assert_eq!(format_file(&reparsed), formatted);

    // Checker & MIR reference interpreter
    let checked = check_workspace(std::slice::from_ref(&ast), &[], CheckOptions::default());
    assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
    let mir = lower_to_mir("bitwise_ops", &[ast], &Default::default()).unwrap();
    let reference = run_mir_main(&mir, 1_000_000).unwrap();
    assert_eq!(reference.ret_i64, 0);

    let expected = [
        // Basic ops & precedence
        "8",
        "14",
        "6",
        "-1",
        "0",
        "-6",
        "1",
        "1",
        "1", // 1 | (2 ^ (3 & 6)) = 1 | (2 ^ 2) = 1
        "1", // 1 & (1 + 2) = 1 & 3 = 1
        "7", // 4 | 3
        "5", // 7 ^ 2
        // Narrow complement
        "255",
        "65535",
        "4294967295",
        "85",
        "-1",
        "-1",
        "-1",
        // 8-bit intrinsics
        "8",
        "7",
        "0",
        "0",
        "8",
        "7",
        "7",
        "1",
        "8",
        "8",
        "8",
        "7",
        "2",
        // 16-bit and 32-bit intrinsics
        "13330",      // 0x1234 -> 0x3412
        "-32768",     // 0x0080i16 -> 0x8000i16 = -32768
        "2018915346", // 0x12345678 -> 0x78563412
        "128",
        "32",
        "32",
        "3",
        "3",
        "13",
        // Rotations
        "3",
        "192",
        "129",
        "129",
        "3",
        "3221225472",
        "2147483649",
        "2147483649",
        "-32768", // 1i16.rotate_right(1) = -32768
        // 64-bit intrinsics
        "64",
        "64",
        "63",
        "0",
        "32",
        "-1167088121787636991", // 0x0123456789ABCDEF.swap_bytes() = 0xEFCDAB8967452301 as i64
        "-9223372036854775808",
        "-9223372036854775808",
        "1",
        "2",
    ]
    .join("\n")
        + "\n";
    assert_eq!(
        String::from_utf8(reference.stdout_bytes.clone()).unwrap(),
        expected
    );

    // Cranelift and LLVM -O3 must match MIR byte-for-byte
    let scratch = NativeScratch::create().unwrap();
    let file = scratch.join("bitwise.tr");
    fs::write(&file, src).unwrap();
    for args in [
        &["run", "--backend", "cranelift"][..],
        &["run", "--release"][..],
    ] {
        let out = trout(args, &file);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, reference.stdout_bytes, "mismatch on {args:?}");
    }
}

#[test]
fn bitwise_contracts_verify_on_tier0_and_validate_in_lir() {
    let valid = r#"fn low_byte(x: i64) -> i64
  ens ret >= 0 && ret <= 255
{
    x & 255
}

fn const_bits() -> i64
  ens ret == 14
{
    ((12 & 10) ^ 6) | (~0 & 14)
}

fn invert_u8_const() -> u8
  ens ret == 255
{
    let mut x: u8 = 0
    for _ in 0..1 {
        x = ~x
    }
    x
}

fn invert_u8_loop(x: u8) -> u8
  ens ret >= 0 && ret <= 255
{
    let mut y: u8 = x
    for _ in 0..1 {
        let m = (y & 15) | (0 ^ 0)
        y = ~(m & 255)
    }
    y
}
"#;
    let ast = parse_source(valid).unwrap();
    let reports = verify_workspace(std::slice::from_ref(&ast), &[], &VerifierPolicy::default());
    for report in &reports {
        assert!(report.overall.is_proven(), "{report:#?}");
        assert!(report.proven_obligations() >= 1, "{report:#?}");
    }

    // LIR counterexample evaluator agrees on bitwise ops
    let files = [ast];
    let mut lir = ExecContext::from_files(&files, 1000);
    assert_eq!(
        lir.call_fn("low_byte", vec![Val::Int(-1)], None).unwrap(),
        Val::Int(255)
    );
    assert_eq!(
        lir.call_fn("const_bits", vec![], None).unwrap(),
        Val::Int(14)
    );

    // Unprovable / too-tight bounds and unsigned ~x == -1 must NOT be proven
    for bad in [
        r#"fn bad_mask(x: i64) -> i64
  ens ret >= 0 && ret <= 15
{
    x & 255
}
"#,
        r#"fn bad_u8_not() -> u8
  ens ret == -1
{
    let x: u8 = 0
    ~x
}
"#,
        r#"fn bad_u8_not_loop() -> u8
  ens ret == -1
{
    let mut x: u8 = 0
    for _ in 0..1 {
        x = ~x
    }
    x
}
"#,
    ] {
        let bad_reports = verify_workspace(
            &[parse_source(bad).unwrap()],
            &[],
            &VerifierPolicy::default(),
        );
        assert!(
            !bad_reports[0].overall.is_proven(),
            "expected unprovable for `{bad}`, got {bad_reports:#?}"
        );
    }
}

#[test]
fn bitwise_intrinsics_emit_llvm_ir_for_wasm32() {
    let src = r#"fn mix(a: u64, b: u64) -> i64 {
    let x = ((a & b) | (a ^ b)) ^ ~a
    x.leading_zeros()
        + x.trailing_zeros()
        + x.count_ones()
        + (x.swap_bytes() as i64)
        + (x.rotate_left(7) as i64)
        + (x.rotate_right(11) as i64)
}

fn main() -> i64 {
    mix(12345, 67890)
}
"#;
    let ast = parse_source(src).unwrap();
    let checked = check_workspace(std::slice::from_ref(&ast), &[], CheckOptions::default());
    assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
    let mir = lower_to_mir("wasm_bits", &[ast], &Default::default()).unwrap();
    let ir = emit_llvm_ir_for_target(&mir, TargetProfile::WASM32_UNKNOWN);
    for needle in [
        "target triple = \"wasm32-unknown-unknown\"",
        "@llvm.ctlz.i64",
        "@llvm.cttz.i64",
        "@llvm.ctpop.i64",
        "@llvm.bswap.i64",
        "@llvm.fshl.i64",
        "@llvm.fshr.i64",
    ] {
        assert!(ir.contains(needle), "missing `{needle}` in Wasm IR:\n{ir}");
    }
}

#[test]
fn rotate_32_matches_rust_semantics_across_mir_cranelift_and_llvm() {
    let src = r#"fn show_u(x: u32) -> i64 ! IO {
    println(x.rotate_left(0) as i64)
    println(x.rotate_right(0) as i64)
    println(x.rotate_left(1) as i64)
    println(x.rotate_right(1) as i64)
    println(x.rotate_left(31) as i64)
    println(x.rotate_right(31) as i64)
    println(x.rotate_left(32) as i64)
    println(x.rotate_right(32) as i64)
    println(x.rotate_left(33) as i64)
    println(x.rotate_right(33) as i64)
    0
}

fn show_i(x: i32) -> i64 ! IO {
    println(x.rotate_left(0) as i64)
    println(x.rotate_right(0) as i64)
    println(x.rotate_left(1) as i64)
    println(x.rotate_right(1) as i64)
    println(x.rotate_left(31) as i64)
    println(x.rotate_right(31) as i64)
    println(x.rotate_left(32) as i64)
    println(x.rotate_right(32) as i64)
    println(x.rotate_left(33) as i64)
    println(x.rotate_right(33) as i64)
    0
}

fn main() -> i64 ! IO {
    show_u(2147483649)
    show_u(3735928559)
    show_i(0 - 2)
    show_i(-2147483648)
    show_i(305419896)
    0
}
"#;
    let expected: Vec<&str> = vec![
        "2147483649",
        "2147483649",
        "3",
        "3221225472",
        "3221225472",
        "3",
        "2147483649",
        "2147483649",
        "3",
        "3221225472",
        "3735928559",
        "3735928559",
        "3176889823",
        "4015447927",
        "4015447927",
        "3176889823",
        "3735928559",
        "3735928559",
        "3176889823",
        "4015447927",
        "-2",
        "-2",
        "-3",
        "2147483647",
        "2147483647",
        "-3",
        "-2",
        "-2",
        "-3",
        "2147483647",
        "-2147483648",
        "-2147483648",
        "1",
        "1073741824",
        "1073741824",
        "1",
        "-2147483648",
        "-2147483648",
        "1",
        "1073741824",
        "305419896",
        "305419896",
        "610839792",
        "152709948",
        "152709948",
        "610839792",
        "305419896",
        "305419896",
        "610839792",
        "152709948",
    ];
    let expected = expected.join("\n") + "\n";

    // MIR reference interpreter pins the Rotl32/Rotr32 arms directly.
    let ast = parse_source(src).unwrap();
    let checked = check_workspace(std::slice::from_ref(&ast), &[], CheckOptions::default());
    assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
    let mir = lower_to_mir("rotate32", &[ast], &Default::default()).unwrap();
    let reference = run_mir_main(&mir, 1_000_000).unwrap();
    assert_eq!(reference.ret_i64, 0);
    assert_eq!(
        String::from_utf8(reference.stdout_bytes.clone()).unwrap(),
        expected
    );

    let scratch = NativeScratch::create().unwrap();
    let file = scratch.join("rotate32.tr");
    fs::write(&file, src).unwrap();
    for args in [
        &["run", "--backend", "cranelift"][..],
        &["run", "--release"][..],
    ] {
        let out = trout(args, &file);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            expected,
            "mismatch on {args:?}"
        );
    }
}

#[test]
fn rotate_32_emits_native_i32_funnel_shifts_in_llvm_ir() {
    let src = r#"fn mix(a: u32, b: i32) -> i64 {
    (a.rotate_left(7) as i64) + (a.rotate_right(11) as i64)
        + (b.rotate_left(5) as i64) + (b.rotate_right(9) as i64)
}

fn main() -> i64 {
    mix(12345, 67890)
}
"#;
    let ast = parse_source(src).unwrap();
    let checked = check_workspace(std::slice::from_ref(&ast), &[], CheckOptions::default());
    assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
    let mir = lower_to_mir("rot32_ir", &[ast], &Default::default()).unwrap();
    for target in [
        TargetProfile::WASM32_UNKNOWN,
        TargetProfile::host().unwrap(),
    ] {
        let ir = emit_llvm_ir_for_target(&mir, target);
        for needle in ["@llvm.fshl.i32", "@llvm.fshr.i32"] {
            assert!(ir.contains(needle), "missing `{needle}` in IR:\n{ir}");
        }
        assert!(
            !ir.contains("@llvm.fshl.i64") && !ir.contains("@llvm.fshr.i64"),
            "32-bit rotates must not use 64-bit funnel shifts:\n{ir}"
        );
    }
}

#[test]
fn bitwise_ops_reject_non_integer_operands_and_bad_arities() {
    for bad in [
        "fn f() -> bool { ~true }",
        "fn f() -> f64 { ~1.5 }",
        "fn f() -> f64 { 1.5 & 2.5 }",
        "fn f() -> bool { true | false }",
        "fn f() -> i64 { \"a\" ^ \"b\" }",
        "fn f(x: i64) -> i64 { x.leading_zeros(1) }",
        "fn f(x: i64) -> i64 { x.rotate_left() }",
        "fn f() -> i64 { core::count_ones(true) }",
        "fn f(x: u32) -> u32 { core::rotate_right(x) }",
    ] {
        let ast = parse_source(bad).unwrap_or_else(|e| panic!("parse failed for `{bad}`: {e:?}"));
        let checked = check_workspace(&[ast], &[], CheckOptions::default());
        assert!(
            checked.diagnostics.iter().any(|d| d.code == "E0216"),
            "expected E0216 for `{bad}`, got {:?}",
            checked.diagnostics
        );
    }
}
