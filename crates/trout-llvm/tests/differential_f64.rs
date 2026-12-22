//! 3-Way Differential Conformance Harness for Benchmark 2 (`moving_avg`, IEEE-754 binary64):
//! Verifies bit-exact binary64 outputs (via IEEE-754 hex bit patterns!) & stack-pool cursors across:
//! 1. `trout-lir` reference interpreter
//! 2. `trout-cranelift` native machine code
//! 3. `trout-llvm` (`clang -O3`, strict IEEE-754, zero `-ffast-math`)

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use trout_check::layout_of_slice;
use trout_cranelift::compile_mir_to_object;
use trout_lir::{ExecContext, StackPoolRuntime, Val};
use trout_llvm::compile_mir_to_o3_object;
use trout_mir::lower_to_mir;
use trout_syntax::parse_source;

const MOVING_AVG_HARNESS_C: &str = r#"
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef struct {
    uint8_t *base;
    int64_t capacity;
    int64_t used;
} TroutStackPool;

typedef struct {
    int64_t ok;
    double *ptr;
    int64_t len;
} TroutSliceResF64;

extern void trout_moving_avg(const double *xs_ptr, int64_t xs_len, int64_t window, TroutStackPool *pool, TroutSliceResF64 *out_res);

static uint64_t f64_bits(double v) {
    uint64_t b = 0;
    memcpy(&b, &v, sizeof(b));
    return b;
}

static void print_case(const char *label, const TroutSliceResF64 *res, const TroutStackPool *pool) {
    printf("%s|ok=%lld|len=%lld|rem=%lld|bits=", label, (long long)res->ok, (long long)res->len, (long long)(pool->capacity - pool->used));
    if (res->ok == 1 && res->ptr != NULL) {
        for (int64_t i = 0; i < res->len; i++) {
            if (i > 0) printf(",");
            printf("%016llx", (unsigned long long)f64_bits(res->ptr[i]));
        }
    }
    printf("\n");
}

int main(void) {
    static uint8_t backing[4096];
    TroutSliceResF64 res = {0, NULL, 0};

    // Case 1: [2.0, 4.0, 6.0], window=2 -> [3.0, 5.0]
    {
        double xs[3] = { 2.0, 4.0, 6.0 };
        TroutStackPool p = { backing, 2 * 8 + 7 + 16, 0 };
        trout_moving_avg(xs, 3, 2, &p, &res);
        print_case("basic", &res, &p);
    }

    // Case 2: [1e16, 1.0, 1.0], window=2 -> [5e15 + 0.5, 1.0] (catastrophic cancellation test!)
    {
        double xs[3] = { 1e16, 1.0, 1.0 };
        TroutStackPool p = { backing, 2 * 8 + 7 + 16, 0 };
        trout_moving_avg(xs, 3, 2, &p, &res);
        print_case("cancellation", &res, &p);
    }

    // Case 3: 1 byte short -> Err(PoolFull), cursor unchanged
    {
        double xs[3] = { 2.0, 4.0, 6.0 };
        TroutStackPool p = { backing, 2 * 8 + 7 + 16 - 1, 0 };
        trout_moving_avg(xs, 3, 2, &p, &res);
        print_case("short", &res, &p);
    }

    return 0;
}
"#;

#[test]
fn three_way_differential_moving_avg_binary64_is_bit_exact() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    let spec = parse_source(
        &std::fs::read_to_string(root.join("examples/moving_avg/stats.spec.tr")).unwrap(),
    )
    .unwrap();
    let imp =
        parse_source(&std::fs::read_to_string(root.join("examples/moving_avg/stats.tr")).unwrap())
            .unwrap();
    let files = vec![spec, imp];

    let mut proven = BTreeMap::new();
    proven.insert("math.stats::moving_avg".into(), true);
    let mir = lower_to_mir("math.stats", &files, &proven).unwrap();

    let tmp = std::env::temp_dir().join(format!("trout_diff_f64_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let cl_art = compile_mir_to_object(&mir).expect("Cranelift f64 compile failed");
    let ll_art = compile_mir_to_o3_object(&mir, &tmp).expect("LLVM O3 f64 compile failed");

    // Verify strict IEEE-754: NO fast-math flags in emitted LLVM IR!
    assert!(ll_art.llvm_ir.contains("fadd double"));
    assert!(ll_art.llvm_ir.contains("fdiv double"));
    assert!(!ll_art.llvm_ir.contains("fadd fast"));
    assert!(!ll_art.llvm_ir.contains("fdiv fast"));

    let harness_c = tmp.join("harness_f64.c");
    let cl_o = tmp.join("cl_f64.o");
    let ll_o = tmp.join("ll_f64.o");
    let cl_bin = tmp.join("run_cl_f64");
    let ll_bin = tmp.join("run_ll_f64");
    std::fs::write(&harness_c, MOVING_AVG_HARNESS_C).unwrap();
    std::fs::write(&cl_o, &cl_art.object_bytes).unwrap();
    std::fs::write(&ll_o, &ll_art.object_bytes).unwrap();

    assert!(
        Command::new("clang")
            .args([
                "-O0",
                harness_c.to_str().unwrap(),
                cl_o.to_str().unwrap(),
                "-o",
                cl_bin.to_str().unwrap()
            ])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("clang")
            .args([
                "-O3",
                harness_c.to_str().unwrap(),
                ll_o.to_str().unwrap(),
                "-o",
                ll_bin.to_str().unwrap()
            ])
            .status()
            .unwrap()
            .success()
    );

    let cl_out = String::from_utf8(Command::new(&cl_bin).output().unwrap().stdout).unwrap();
    let ll_out = String::from_utf8(Command::new(&ll_bin).output().unwrap().stdout).unwrap();
    let lir_out = run_lir_moving_avg(&files);

    assert_eq!(cl_out, ll_out, "Cranelift vs LLVM O3 binary64 mismatch");
    assert_eq!(cl_out, lir_out, "Native vs trout-lir binary64 mismatch");
    // Explicitly check last window of [1e16, 1.0, 1.0] equals exact IEEE-754 1.0 (0x3ff0000000000000)!
    assert!(cl_out.contains("3ff0000000000000"));

    let _ = std::fs::remove_dir_all(&tmp);
    eprintln!(
        "Differential f64 moving_avg pass! Cranelift: {:?}, LLVM O3: {:?}",
        cl_art.compile_time, ll_art.compile_time
    );
}

fn run_lir_moving_avg(files: &[trout_syntax::SourceFile]) -> String {
    let mut exec = ExecContext::from_files(files, 100_000);
    let mut out = String::new();
    let needed2 = layout_of_slice("f64", 2).unwrap();

    let cases: &[(&str, &[f64], i64, u64)] = &[
        ("basic", &[2.0, 4.0, 6.0], 2, needed2),
        ("cancellation", &[1e16, 1.0, 1.0], 2, needed2),
        ("short", &[2.0, 4.0, 6.0], 2, needed2 - 1),
    ];

    for (label, data, w, cap) in cases {
        let mut p = StackPoolRuntime::new(*cap);
        let xs = Val::Slice(data.iter().copied().map(Val::Float).collect());
        let res = exec
            .call_fn("moving_avg", vec![xs, Val::Int(*w)], Some(&mut p))
            .unwrap();
        match res {
            Val::Result(Ok(boxed)) => {
                let Val::Slice(elems) = *boxed else { panic!() };
                let bits: Vec<String> = elems
                    .iter()
                    .map(|v| match v {
                        Val::Float(f) => format!("{:016x}", f.to_bits()),
                        _ => panic!(),
                    })
                    .collect();
                out.push_str(&format!(
                    "{label}|ok=1|len={}|rem={}|bits={}\n",
                    elems.len(),
                    p.remaining(),
                    bits.join(",")
                ));
            }
            Val::Result(Err(_)) => {
                out.push_str(&format!("{label}|ok=0|len=0|rem={}|bits=\n", p.remaining()));
            }
            _ => panic!(),
        }
    }
    out
}
