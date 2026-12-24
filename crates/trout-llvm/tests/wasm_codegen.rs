use std::process::Command;
use trout_check::TargetProfile;
use trout_llvm::{
    LtoMode, NativeScratch, clang_binary, compile_mir_to_object_for_target,
    emit_llvm_ir_for_target, is_llvm_bitcode,
};
use trout_mir::{MirModule, lower_to_mir};
use trout_syntax::parse_source;

const TARGETS: [TargetProfile; 2] = [TargetProfile::WASM32_WASIP1, TargetProfile::WASM32_UNKNOWN];
const PRINTS: &str = r#"
struct Item { count: i64, label: Str }
fn add(a: i64, b: i64) -> i64 { a + b }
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
            assert!(ir.contains("call void @llvm.trap()"));
            assert!(!ir.contains("@trout_rt_trap"));
        } else {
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
