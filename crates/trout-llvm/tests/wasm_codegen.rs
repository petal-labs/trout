use std::{fs, process::Command};
use trout_check::TargetProfile;
use trout_llvm::{
    LtoMode, NativeScratch, clang_binary, compile_mir_to_object_for_target,
    discover_lld_for_target, emit_llvm_ir_for_target, is_llvm_bitcode,
};
use trout_mir::{MirModule, lower_to_mir};
use trout_syntax::parse_source;

const TARGETS: [TargetProfile; 2] = [TargetProfile::WASM32_WASIP1, TargetProfile::WASM32_UNKNOWN];
const PRINTS: &str = r#"
struct Item { count: i64, label: Str }
pub fn add(a: i64, b: i64) -> i64 { a + b }
fn main() -> i64 ! IO {
    let item = Item { count: 7, label: "hello" }
    assert(item.count == 7)
    println(add(item.count, 2))
    println(1.5)
    println("literal")
    println(item.label)
    0
}"#;

fn lower(src: &str) -> MirModule {
    lower_to_mir("wasm", &[parse_source(src).unwrap()], &Default::default()).unwrap()
}

#[test]
fn wasm_ir_uses_word_slots_and_describes_the_host_abi() {
    let mir = lower(PRINTS);
    for target in TARGETS {
        let ir = emit_llvm_ir_for_target(&mir, target);
        assert!(ir.contains(&format!("target triple = \"{}\"", target.triple)));
        assert!(ir.contains(&format!(
            "target datalayout = \"{}\"",
            target.llvm_datalayout
        )));
        assert!(!ir.contains("probe-stack"));
        assert!(!ir.contains("getelementptr inbounds ptr,"));
        let lines: Vec<_> = ir.lines().collect();
        for operation in [" = load ptr,", "store ptr "] {
            assert!(
                lines
                    .windows(2)
                    .any(|lines| lines[0].contains("getelementptr inbounds i64,")
                        && lines[1].contains(operation)),
                "{operation} must index 8-byte words"
            );
        }
        for (name, params) in [
            ("print_i64", "i64"),
            ("print_f64", "double"),
            ("print_str", "ptr"),
            ("print_bytes", "ptr, i64"),
        ] {
            let mut declaration = format!("declare void @trout_rt_{name}({params})");
            if target.is_freestanding_wasm() {
                declaration.push_str(&format!(
                    r#" "wasm-import-module"="trout" "wasm-import-name"="{name}""#
                ));
            }
            assert!(ir.lines().any(|line| line == declaration), "{declaration}");
        }
        if target.is_freestanding_wasm() {
            assert!(ir.contains(r#""wasm-export-name"="add""#));
            assert!(ir.contains(r#""wasm-export-name"="main""#));
            assert!(ir.contains("define weak hidden void @__multi3("));
            assert!(!ir.contains("mul i128"));
            assert!(ir.contains("call void @llvm.trap()"));
            assert!(!ir.contains("@trout_rt_trap"));
        } else {
            assert!(!ir.contains("__multi3"));
            assert!(!ir.contains("wasm-export-name"));
            assert!(!ir.contains("wasm-import-module"));
            assert!(ir.contains("call void @trout_rt_trap(i64 "));
        }
    }
}

#[test]
fn compiles_wasm_objects_and_thin_bitcode_for_both_targets() {
    let has_wasm = Command::new(clang_binary())
        .arg("--print-targets")
        .output()
        .is_ok_and(|out| {
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("wasm32")
        });
    if !has_wasm {
        assert!(
            std::env::var_os("TROUT_REQUIRE_WASM_TESTS").is_none(),
            "clang lacks wasm32"
        );
        return;
    }
    let dir = NativeScratch::create().unwrap();
    for src in [
        PRINTS,
        include_str!("../../../examples/runnable/generics_math.tr"),
        include_str!("../../trout-cli/tests/fixtures/large_pool.tr"),
    ] {
        let mir = lower(src);
        for target in TARGETS {
            for lto in [LtoMode::None, LtoMode::Thin] {
                let object = compile_mir_to_object_for_target(&mir, &dir, lto, target).unwrap();
                match lto {
                    LtoMode::None => assert!(object.object_bytes.starts_with(b"\0asm\x01\0\0\0")),
                    LtoMode::Thin => assert!(is_llvm_bitcode(&object.object_bytes)),
                }
            }
        }
    }
}

#[test]
fn freestanding_exports_and_llvm_used_cover_only_exported_functions() {
    let target = TargetProfile::WASM32_UNKNOWN;
    let mir = lower(
        "pub fn add(a: i64, b: i64) -> i64 { a +% b }\nfn helper(a: i64) -> i64 { a }\nfn main() -> i64 { helper(add(1, 2)) }",
    );
    let ir = emit_llvm_ir_for_target(&mir, target);
    assert!(ir.contains(r#""wasm-export-name"="add""#));
    assert!(ir.contains(r#""wasm-export-name"="main""#));
    assert!(!ir.contains(r#""wasm-export-name"="helper""#));
    let used = ir.lines().find(|l| l.starts_with("@llvm.used")).unwrap();
    assert!(
        used.contains("@trout_add") && used.contains("@trout_main"),
        "{used}"
    );
    assert!(!used.contains("helper"), "{used}");

    let mir = lower("fn helper(a: i64) -> i64 { a }");
    let ir = emit_llvm_ir_for_target(&mir, target);
    assert!(!ir.contains("@llvm.used"), "{ir}");
    assert!(!ir.contains("wasm-export-name"));
}

#[test]
fn wasm_multi3_matches_128_bit_multiplication() {
    let target = TargetProfile::WASM32_UNKNOWN;
    let has_wasm = Command::new(clang_binary())
        .arg("--print-targets")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("wasm32"));
    let (true, Some(lld), true) = (
        has_wasm,
        discover_lld_for_target(target),
        Command::new("node").arg("--version").output().is_ok(),
    ) else {
        return;
    };
    let ir = emit_llvm_ir_for_target(&lower("fn main() -> i64 { 0 }"), target);
    let start = ir.find("define weak hidden void @__multi3(").unwrap();
    let definition = &ir[start..start + ir[start..].find("\n}\n").unwrap() + 3];
    let dir = NativeScratch::create().unwrap();
    let driver = format!(
        r#"target triple = "{triple}"
target datalayout = "{layout}"
{definition}
define i64 @mul_lo(i64 %a_lo, i64 %a_hi, i64 %b_lo, i64 %b_hi) "wasm-export-name"="mul_lo" {{
  %slot = alloca [2 x i64], align 8
  call void @__multi3(ptr %slot, i64 %a_lo, i64 %a_hi, i64 %b_lo, i64 %b_hi)
  %v = load i64, ptr %slot, align 8
  ret i64 %v
}}
define i64 @mul_hi(i64 %a_lo, i64 %a_hi, i64 %b_lo, i64 %b_hi) "wasm-export-name"="mul_hi" {{
  %slot = alloca [2 x i64], align 8
  call void @__multi3(ptr %slot, i64 %a_lo, i64 %a_hi, i64 %b_lo, i64 %b_hi)
  %p = getelementptr inbounds i8, ptr %slot, i32 8
  %v = load i64, ptr %p, align 8
  ret i64 %v
}}
"#,
        triple = target.triple,
        layout = target.llvm_datalayout,
    );
    fs::write(dir.join("multi3.ll"), driver).unwrap();
    let out = Command::new(clang_binary())
        .args(["-target", target.triple, "-O0", "-c"])
        .arg(dir.join("multi3.ll"))
        .arg("-o")
        .arg(dir.join("multi3.o"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut link = Command::new(&lld);
    if lld
        .file_stem()
        .is_some_and(|n| n == "rust-lld" || n == "lld")
    {
        link.args(["-flavor", "wasm"]);
    }
    let out = link
        .args(["--no-entry", "--export=mul_lo", "--export=mul_hi"])
        .arg(dir.join("multi3.o"))
        .arg("-o")
        .arg(dir.join("multi3.wasm"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let check = r#"
        const m = new WebAssembly.Module(require('node:fs').readFileSync('multi3.wasm'));
        const { mul_lo, mul_hi } = new WebAssembly.Instance(m).exports;
        const M64 = (1n << 64n) - 1n;
        const M128 = (1n << 128n) - 1n;
        const edge = [0n, 1n, 2n, 0xFFFFFFFFn, 0x100000000n, 0xFFFFFFFFFFFFFFFFn,
            0x8000000000000000n, 0x7FFFFFFFFFFFFFFFn, 0xFFFFFFFF00000000n,
            0x00000001FFFFFFFFn, (1n << 127n), M128, M128 - 1n,
            0x123456789ABCDEF0FEDCBA9876543210n];
        let seed = 0x9E3779B97F4A7C15n;
        const next = () => { seed = (seed * 6364136223846793005n + 1442695040888963407n) & M64; return seed; };
        let checked = 0;
        const check = (a, b) => {
            const want = (a * b) & M128;
            const args = [a & M64, a >> 64n, b & M64, b >> 64n].map(x => BigInt.asIntN(64, x));
            const lo = BigInt.asUintN(64, mul_lo(...args));
            const hi = BigInt.asUintN(64, mul_hi(...args));
            if ((hi << 64n | lo) !== want) {
                console.error(`mismatch ${a.toString(16)} * ${b.toString(16)}: got ${(hi << 64n | lo).toString(16)} want ${want.toString(16)}`);
                process.exit(1);
            }
            checked++;
        };
        // Every pair of edge values, including 0xFFFFFFFFFFFFFFFF^2, (2^128-1)^2 and 2^127 * 2.
        for (const a of edge) for (const b of edge) check(a, b);
        const edgeCases = checked;
        if (edgeCases !== edge.length * edge.length) { console.error('edge loop incomplete'); process.exit(1); }
        // Pseudo-random sample: each `a` meets the values whose index is congruent to its own mod 7.
        const values = edge.slice();
        for (let i = 0; i < 200; i++) values.push((next() << 64n | next()) & M128);
        values.forEach((a, ai) => {
            for (let j = ai % 7; j < values.length; j += 7) check(a, values[j]);
        });
        if (checked < edgeCases + 1000) { console.error('too few cases'); process.exit(1); }
    "#;
    let out = Command::new("node")
        .current_dir(&*dir)
        .args(["-e", check])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
