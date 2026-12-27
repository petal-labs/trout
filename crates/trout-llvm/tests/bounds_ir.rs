//! LLVM IR shape for bounds checks, pool allocation and byte GEPs (#151).

use trout_check::TargetProfile;
use trout_llvm::emit_llvm_ir_for_target;
use trout_mir::{MirModule, lower_to_mir};
use trout_syntax::parse_source;

fn lower(src: &str) -> MirModule {
    lower_to_mir("ir", &[parse_source(src).unwrap()], &Default::default()).unwrap()
}

fn function_body<'a>(ir: &'a str, name: &str) -> &'a str {
    let start = ir
        .find(&format!("@{name}("))
        .unwrap_or_else(|| panic!("no @{name}"));
    let rest = &ir[start..];
    &rest[..rest.find("\n}\n").expect("function end")]
}

#[test]
fn index_check_is_one_unsigned_compare_and_one_trap() {
    let mir = lower("fn at(xs: Slice[i64], i: i64) -> i64 { xs[i] }");
    let ir = emit_llvm_ir_for_target(&mir, TargetProfile::host().unwrap());
    let body = function_body(&ir, "trout_at");
    assert_eq!(body.matches("icmp ult i64").count(), 1, "{body}");
    assert_eq!(
        body.matches("call void @trout_rt_trap(i64 105)").count(),
        1,
        "{body}"
    );
    assert!(!body.contains("icmp sge"), "{body}");
}

#[test]
fn pool_alloc_keeps_provenance_and_byte_geps_are_inbounds() {
    let mir = lower(
        r#"fn main() -> i64 {
    pool p = StackPool::fixed(256)
    let mut xs = p.alloc_slice[i64](3, 1)
    xs[1] = xs[0] + 2
    let b = match Bytes::from_str(mut p, "hi") {
        Ok(b) => b,
        Err(_) => return 2,
    }
    xs[1] + b[0]
}"#,
    );
    let ir = emit_llvm_ir_for_target(&mir, TargetProfile::host().unwrap());
    assert!(!ir.contains("ptrtoint"), "{ir}");
    assert!(!ir.contains("inttoptr"), "{ir}");
    assert!(ir.contains("getelementptr inbounds i8, ptr %"), "{ir}");
    // Byte loads/stores (the bounds-checked accesses) use inbounds GEPs.
    let lines: Vec<_> = ir.lines().collect();
    let mut seen = 0;
    for pair in lines.windows(2) {
        let access = pair[1].contains("load i8,") || pair[1].contains("store i8 ");
        if access && pair[0].contains("getelementptr") {
            seen += 1;
            assert!(
                pair[0].contains("getelementptr inbounds i8,"),
                "{}",
                pair[0]
            );
        }
    }
    assert!(seen >= 1, "expected a byte access GEP");
}

#[test]
fn wasm32_bounds_and_pool_ir_match_native_shape() {
    let mir = lower("fn at(xs: Slice[i64], i: i64) -> i64 { xs[i] }");
    let ir = emit_llvm_ir_for_target(&mir, TargetProfile::WASM32_UNKNOWN);
    let body = function_body(&ir, "trout_at");
    assert_eq!(body.matches("icmp ult i64").count(), 1, "{body}");
    assert!(!body.contains("icmp sge"), "{body}");

    let pool = lower(
        r#"fn main() -> i64 {
    pool p = StackPool::fixed(256)
    let mut xs = p.alloc_slice[i64](3, 1)
    xs[1] = xs[0] + 2
    xs[1]
}"#,
    );
    let ir = emit_llvm_ir_for_target(&pool, TargetProfile::WASM32_UNKNOWN);
    assert!(!ir.contains("ptrtoint"), "{ir}");
    assert!(!ir.contains("inttoptr"), "{ir}");
}
