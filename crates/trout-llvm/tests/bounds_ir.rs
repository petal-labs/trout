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
    let mut b = match Bytes::from_str(mut p, "hi") {
        Ok(b) => b,
        Err(_) => return 2,
    }
    b[1] = 7
    xs[1] + b[0]
}"#,
    );
    let ir = emit_llvm_ir_for_target(&mir, TargetProfile::host().unwrap());
    assert!(!ir.contains("ptrtoint"), "{ir}");
    assert!(!ir.contains("inttoptr"), "{ir}");
    assert!(ir.contains("getelementptr inbounds i8, ptr %"), "{ir}");
    // Byte loads/stores (the bounds-checked accesses) use inbounds GEPs.
    let lines: Vec<_> = ir.lines().collect();
    let (mut loads, mut stores) = (0, 0);
    for (n, line) in lines.iter().enumerate() {
        let Some((reg, rest)) = line.trim().split_once(" = getelementptr ") else {
            continue;
        };
        if !rest.contains(" i8, ptr ") {
            continue;
        }
        let load = format!("load i8, ptr {reg},");
        let store = format!(", ptr {reg},");
        for later in &lines[n + 1..] {
            if later.contains(&load) {
                loads += 1;
                assert!(rest.starts_with("inbounds i8,"), "{line}");
                break;
            }
            if later.contains("store i8 ") && later.contains(&store) {
                stores += 1;
                assert!(rest.starts_with("inbounds i8,"), "{line}");
                break;
            }
        }
    }
    assert!(loads >= 1, "expected a checked byte load GEP");
    assert!(stores >= 1, "expected a checked byte store GEP");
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

#[test]
fn only_entry_and_pub_fns_are_dso_local_and_trap_is_noreturn_cold() {
    let mir = lower(
        "pub fn a(x: i64) -> i64 { x + 1 }\nfn b(xs: Slice[i64]) -> i64 { xs[0] }\nfn main() -> i64 { a(1) }\n",
    );
    let ir = emit_llvm_ir_for_target(&mir, TargetProfile::LINUX_X64);
    assert!(ir.contains("define dso_local i64 @trout_main("), "{ir}");
    assert!(ir.contains("define dso_local i64 @trout_a("), "{ir}");
    assert!(ir.contains("define internal i64 @trout_b("), "{ir}");
    assert!(
        ir.contains("declare void @trout_rt_trap(i64) noreturn cold nounwind"),
        "{ir}"
    );
}

const SPLIT_PROGRAM: &str = r#"@unverified
fn main() -> i64 {
    pool p = StackPool::fixed(512)
    let (mut a, mut b) = match p.try_split(5, 200) {
        Ok(v) => v,
        Err(_) => return 1,
    }
    let mut xs = b.alloc_slice[i64](4, 7)
    xs[1] = 9
    xs[0] + xs[1]
}"#;

#[test]
fn pool_alloc_aligns_the_absolute_address_with_ptrmask() {
    let mir = lower(SPLIT_PROGRAM);
    let ir = emit_llvm_ir_for_target(&mir, TargetProfile::host().unwrap());
    assert!(
        ir.contains("declare ptr @llvm.ptrmask.p0.i64(ptr, i64)"),
        "{ir}"
    );
    assert!(ir.contains("call ptr @llvm.ptrmask.p0.i64(ptr %"), "{ir}");
    assert!(ir.contains(", i64 -8)"), "{ir}");
    assert!(!ir.contains("ptrtoint"), "{ir}");
    assert!(!ir.contains("inttoptr"), "{ir}");
}

#[test]
fn wasm32_pool_alloc_uses_the_i32_ptrmask() {
    let mir = lower(SPLIT_PROGRAM);
    let ir = emit_llvm_ir_for_target(&mir, TargetProfile::WASM32_UNKNOWN);
    assert!(
        ir.contains("declare ptr @llvm.ptrmask.p0.i32(ptr, i32)"),
        "{ir}"
    );
    assert!(ir.contains("call ptr @llvm.ptrmask.p0.i32(ptr %"), "{ir}");
    assert!(ir.contains(", i32 -8)"), "{ir}");
    assert!(!ir.contains("@llvm.ptrmask.p0.i64"), "{ir}");
    assert!(!ir.contains("ptrtoint"), "{ir}");
    assert!(!ir.contains("inttoptr"), "{ir}");
}

#[test]
fn byte_pool_alloc_needs_no_ptrmask() {
    let mir = lower(
        r#"fn main() -> i64 {
    pool p = StackPool::fixed(64)
    let b = match Bytes::from_str(mut p, "hi") {
        Ok(b) => b,
        Err(_) => return 2,
    }
    b[0]
}"#,
    );
    let ir = emit_llvm_ir_for_target(&mir, TargetProfile::host().unwrap());
    assert!(!ir.contains("ptrmask"), "{ir}");
}
