//! 3-Way Differential Conformance Harness (Spec v0.1 §9.2):
//! Verifies bit-identical outputs & exact stack-pool cursor accounting across:
//! 1. `trout-lir` reference interpreter
//! 2. `trout-cranelift` native host machine code
//! 3. `trout-llvm` (`clang -O3`) native host machine code with `noalias`, `nsw`, and `@llvm.assume`

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use trout_check::{VerifierPolicy, layout_of_slice};
use trout_cranelift::compile_mir_to_object;
use trout_lir::{ExecContext, StackPoolRuntime, Val};
use trout_llvm::compile_mir_to_o3_object;
use trout_mir::lower_to_mir;
use trout_syntax::parse_source;
use trout_verify::verify_workspace;

const HARNESS_C: &str = r#"
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

typedef struct {
    uint8_t *base;
    int64_t capacity;
    int64_t used;
} TroutStackPool;

typedef struct {
    int64_t ok;
    int64_t *ptr;
    int64_t len;
} TroutSliceRes;

extern void trout_prefix_sums(const int64_t *xs_ptr, int64_t xs_len, TroutStackPool *pool, TroutSliceRes *out_res);
extern void trout_try_prefix_sums(const int64_t *xs_ptr, int64_t xs_len, TroutStackPool *pool, TroutSliceRes *out_res);

static void print_case(const char *label, const TroutSliceRes *res, const TroutStackPool *pool) {
    printf("%s|ok=%lld|len=%lld|rem=%lld|vals=", label, (long long)res->ok, (long long)res->len, (long long)(pool->capacity - pool->used));
    if (res->ok == 1 && res->ptr != NULL) {
        int64_t show = res->len < 8 ? res->len : 8;
        for (int64_t i = 0; i < show; i++) {
            if (i > 0) printf(",");
            printf("%lld", (long long)res->ptr[i]);
        }
        if (res->len > 8) {
            printf(",...,%lld", (long long)res->ptr[res->len - 1]);
        }
    }
    printf("\n");
}

int main(void) {
    static uint8_t backing[65536];
    TroutSliceRes res = {0, NULL, 0};

    // Case 1: empty slice, exact fit (23 bytes)
    {
        TroutStackPool p = { backing, 23, 0 };
        trout_prefix_sums(NULL, 0, &p, &res);
        print_case("empty", &res, &p);
    }

    // Case 2: single element [42], exact fit (31 bytes)
    {
        int64_t xs[1] = { 42 };
        TroutStackPool p = { backing, 31, 0 };
        trout_prefix_sums(xs, 1, &p, &res);
        print_case("single", &res, &p);
    }

    // Case 3: [10, 20, -5, 7], exact fit (4*8 + 7 + 16 = 55 bytes)
    {
        int64_t xs[4] = { 10, 20, -5, 7 };
        TroutStackPool p = { backing, 55, 0 };
        trout_try_prefix_sums(xs, 4, &p, &res);
        print_case("exact4", &res, &p);
    }

    // Case 4: [10, 20, -5, 7], 1 byte short (54 bytes) -> Err(PoolFull), cursor unchanged (rem=54)
    {
        int64_t xs[4] = { 10, 20, -5, 7 };
        TroutStackPool p = { backing, 54, 0 };
        trout_try_prefix_sums(xs, 4, &p, &res);
        print_case("short4", &res, &p);
    }

    // Case 5: 2000-element alternating stress test
    {
        static int64_t xs[2000];
        for (int64_t i = 0; i < 2000; i++) {
            xs[i] = (i % 2 == 0) ? (i + 1) : -(i);
        }
        int64_t needed = 2000 * 8 + 7 + 16;
        TroutStackPool p = { backing, needed, 0 };
        trout_try_prefix_sums(xs, 2000, &p, &res);
        print_case("stress2000", &res, &p);
    }

    return 0;
}
"#;

#[test]
fn three_way_differential_lir_vs_cranelift_vs_llvm_o3_is_bit_identical() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    let spec = parse_source(
        &std::fs::read_to_string(root.join("examples/prefix_sums/prefix.spec.tr")).unwrap(),
    )
    .unwrap();
    let imp = parse_source(
        &std::fs::read_to_string(root.join("examples/prefix_sums/prefix.tr")).unwrap(),
    )
    .unwrap();
    let files = vec![spec, imp];

    // 1. Formally verify first -> guarantees proven invariants flow into MIR/LLVM O3!
    let reports = verify_workspace(&files, &[], &VerifierPolicy::default());
    let mut proven = BTreeMap::new();
    for r in &reports {
        assert!(r.overall.is_proven(), "`{}` must be proven", r.symbol);
        proven.insert(r.symbol.clone(), true);
    }

    // 2. Lower to ONE shared Typed MIR module
    let mir = lower_to_mir("math.prefix", &files, &proven).unwrap();

    // 3. Compile with BOTH Cranelift (dev) AND LLVM O3 (release)
    let tmp = std::env::temp_dir().join(format!("trout_diff_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let cranelift_art = compile_mir_to_object(&mir).expect("Cranelift compilation failed");
    let llvm_art = compile_mir_to_o3_object(&mir, &tmp).expect("LLVM O3 compilation failed");

    // Verify LLVM O3 IR actually emitted justified noalias, proven nsw, and @llvm.assume!
    assert!(llvm_art.llvm_ir.contains("ptr noalias %pool"));
    assert!(llvm_art.llvm_ir.contains("ptr noalias %out_res"));
    assert!(llvm_art.llvm_ir.contains("add nsw i64"));
    assert!(llvm_art.llvm_ir.contains("call void @llvm.assume(i1"));

    // 4. Link both native `.o` files against the identical C driver
    let harness_c = tmp.join("harness.c");
    let cranelift_o = tmp.join("cranelift.o");
    let llvm_o = tmp.join("llvm_o3.o");
    let cranelift_bin = tmp.join("runner_cranelift");
    let llvm_bin = tmp.join("runner_llvm_o3");

    std::fs::write(&harness_c, HARNESS_C).unwrap();
    std::fs::write(&cranelift_o, &cranelift_art.object_bytes).unwrap();
    std::fs::write(&llvm_o, &llvm_art.object_bytes).unwrap();

    let link_cl = Command::new("clang")
        .args([
            "-O0",
            harness_c.to_str().unwrap(),
            cranelift_o.to_str().unwrap(),
            "-o",
            cranelift_bin.to_str().unwrap(),
        ])
        .output()
        .expect("failed linking Cranelift binary");
    assert!(
        link_cl.status.success(),
        "Cranelift link failed: {}",
        String::from_utf8_lossy(&link_cl.stderr)
    );

    let link_ll = Command::new("clang")
        .args([
            "-O3",
            harness_c.to_str().unwrap(),
            llvm_o.to_str().unwrap(),
            "-o",
            llvm_bin.to_str().unwrap(),
        ])
        .output()
        .expect("failed linking LLVM O3 binary");
    assert!(
        link_ll.status.success(),
        "LLVM link failed: {}",
        String::from_utf8_lossy(&link_ll.stderr)
    );

    // 5. Execute BOTH native binaries and compare against trout-lir reference interpreter!
    let cl_run = Command::new(&cranelift_bin).output().unwrap();
    assert!(cl_run.status.success());
    let cl_stdout = String::from_utf8(cl_run.stdout).unwrap();

    let ll_run = Command::new(&llvm_bin).output().unwrap();
    assert!(ll_run.status.success());
    let ll_stdout = String::from_utf8(ll_run.stdout).unwrap();

    // 6. Compute exact expected reference trace from trout-lir interpreter
    let lir_stdout = run_lir_reference_cases(&files);

    assert_eq!(
        cl_stdout, ll_stdout,
        "Cranelift and LLVM O3 native outputs MUST be bit-identical"
    );
    assert_eq!(
        cl_stdout, lir_stdout,
        "Native Cranelift/LLVM O3 outputs MUST match trout-lir reference interpreter bit-for-bit"
    );

    let _ = std::fs::remove_dir_all(&tmp);
    eprintln!(
        "Differential 3-way pass! Cranelift compile: {:?}, LLVM O3 compile: {:?}",
        cranelift_art.compile_time, llvm_art.compile_time
    );
}

fn run_lir_reference_cases(files: &[trout_syntax::SourceFile]) -> String {
    let mut exec = ExecContext::from_files(files, 1_000_000);
    let mut out = String::new();

    let mut fmt_case = |label: &str, ok: i64, elems: Option<&[Val]>, rem: u64| {
        let len = elems.map_or(0, |s| s.len());
        let mut vals = String::new();
        if let Some(s) = elems {
            let show = s.len().min(8);
            for (i, v) in s.iter().take(show).enumerate() {
                if i > 0 {
                    vals.push(',');
                }
                vals.push_str(&v.as_i64().unwrap().to_string());
            }
            if s.len() > 8 {
                vals.push_str(",...,");
                vals.push_str(&s.last().unwrap().as_i64().unwrap().to_string());
            }
        }
        out.push_str(&format!(
            "{label}|ok={ok}|len={len}|rem={rem}|vals={vals}\n"
        ));
    };

    // Case 1: empty
    let mut p1 = StackPoolRuntime::new(layout_of_slice("i64", 0).unwrap());
    let Val::Slice(s1) = exec
        .call_fn("prefix_sums", vec![Val::Slice(vec![])], Some(&mut p1))
        .unwrap()
    else {
        panic!();
    };
    fmt_case("empty", 1, Some(&s1), p1.remaining());

    // Case 2: single [42]
    let mut p2 = StackPoolRuntime::new(layout_of_slice("i64", 1).unwrap());
    let Val::Slice(s2) = exec
        .call_fn(
            "prefix_sums",
            vec![Val::Slice(vec![Val::Int(42)])],
            Some(&mut p2),
        )
        .unwrap()
    else {
        panic!();
    };
    fmt_case("single", 1, Some(&s2), p2.remaining());

    // Case 3: exact4
    let xs4 = Val::Slice(vec![Val::Int(10), Val::Int(20), Val::Int(-5), Val::Int(7)]);
    let mut p3 = StackPoolRuntime::new(layout_of_slice("i64", 4).unwrap());
    let Val::Result(Ok(b3)) = exec
        .call_fn("try_prefix_sums", vec![xs4.clone()], Some(&mut p3))
        .unwrap()
    else {
        panic!();
    };
    let Val::Slice(s3) = *b3 else { panic!() };
    fmt_case("exact4", 1, Some(&s3), p3.remaining());

    // Case 4: short4 (1 byte short)
    let mut p4 = StackPoolRuntime::new(layout_of_slice("i64", 4).unwrap() - 1);
    let Val::Result(Err(_)) = exec
        .call_fn("try_prefix_sums", vec![xs4], Some(&mut p4))
        .unwrap()
    else {
        panic!();
    };
    fmt_case("short4", 0, None, p4.remaining());

    // Case 5: stress2000
    let xs2000: Vec<Val> = (0..2000i64)
        .map(|i| Val::Int(if i % 2 == 0 { i + 1 } else { -i }))
        .collect();
    let mut p5 = StackPoolRuntime::new(layout_of_slice("i64", 2000).unwrap());
    let Val::Result(Ok(b5)) = exec
        .call_fn("try_prefix_sums", vec![Val::Slice(xs2000)], Some(&mut p5))
        .unwrap()
    else {
        panic!();
    };
    let Val::Slice(s5) = *b5 else { panic!() };
    fmt_case("stress2000", 1, Some(&s5), p5.remaining());

    out
}
