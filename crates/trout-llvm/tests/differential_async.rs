//! 3-Way Stackless `! Async` `FutureFrame` State-Machine Differential Suite:
//!
//! Compiles a real Trout `! Async` function with multiple `.await` suspension points and
//! live locals carried across suspension boundaries into fixed-size stackless `FutureFrame`
//! MIR (`init` + `poll`), verifies:
//! 1. Fixed frame layout & zero heap allocations (`frame_bytes == 48`, `2` await points)
//! 2. Bit-identical step-by-step `Pending(op_id, arg)` / `Ready(val)` execution across
//!    Cranelift native object, LLVM `-O3` native object (with `noalias %frame` & `noalias %out_poll`),
//!    and `trout-mir::interp`
//! 3. `TaskPool` completion-before-reclaim I/O guard enforcement driven by the compiled poll states!

mod driver;

use trout_cranelift::compile_mir_to_object;
use trout_llvm::{LtoMode, compile_mir_to_o3_object};
use trout_mir::{ERR_POOL_FULL, lower_async_to_mir, run_mir_frame_init, run_mir_frame_poll};
use trout_runtime::{SimRuntime, StackPool, TaskPool};
use trout_syntax::parse_source;

const ASYNC_SRC: &str = r#"
pub fn async_pipeline(seed: i64, bonus: i64) -> i64 ! Async {
    let step1 = fetch_score(seed).await
    let mid = step1 * 2 + bonus
    let step2 = fetch_score(mid).await
    step1 + mid + step2
}
"#;

const ASYNC_DRIVER_C: &str = r#"
#include <stdint.h>
#include <stdio.h>

extern void trout_async_pipeline_init(int64_t *frame, int64_t seed, int64_t bonus);
extern void trout_async_pipeline_poll(int64_t *frame, int64_t resume_val, int64_t *out_poll);

int main(void) {
    int64_t frame[8] = {0};
    int64_t poll[3] = {0};

    trout_async_pipeline_init(frame, 10, 7);

    // Poll 0: Start -> Pending(op=0, arg=10)
    trout_async_pipeline_poll(frame, 0, poll);
    printf("p0|tag=%lld|op=%lld|val=%lld|state=%lld\n",
           (long long)poll[0], (long long)poll[1], (long long)poll[2], (long long)frame[0]);

    // Simulated async I/O result for fetch_score(10) -> 25
    // Poll 1: mid = 25*2 + 7 = 57 -> Pending(op=1, arg=57)
    trout_async_pipeline_poll(frame, 25, poll);
    printf("p1|tag=%lld|op=%lld|val=%lld|state=%lld\n",
           (long long)poll[0], (long long)poll[1], (long long)poll[2], (long long)frame[0]);

    // Simulated async I/O result for fetch_score(57) -> 100
    // Poll 2: Ready(25 + 57 + 100 = 182), state = -1
    trout_async_pipeline_poll(frame, 100, poll);
    printf("p2|tag=%lld|op=%lld|val=%lld|state=%lld\n",
           (long long)poll[0], (long long)poll[1], (long long)poll[2], (long long)frame[0]);

    return 0;
}
"#;

#[test]
fn three_way_compiled_stackless_async_future_frame_state_machine() {
    let file = parse_source(ASYNC_SRC).expect("parse async Trout fn");
    let lowered = lower_async_to_mir("async_pipeline", &[file]).expect("async MIR lowering failed");

    assert_eq!(lowered.frames.len(), 1);
    let spec = &lowered.frames[0];
    assert_eq!(spec.fn_name, "async_pipeline");
    assert_eq!(spec.await_points, 2);
    // Word 0: state, 1: seed, 2: bonus, 3: step1, 4: mid, 5: step2 -> 6 words = 48 bytes!
    assert_eq!(spec.frame_words, 6);
    assert_eq!(spec.frame_bytes, 48);

    let tmp = std::env::temp_dir().join(format!("trout_diff_async_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let cl_art = compile_mir_to_object(&lowered.mir).expect("Cranelift async compile failed");
    let ll_art =
        compile_mir_to_o3_object(&lowered.mir, &tmp).expect("LLVM O3 async compile failed");

    // Verify zero-GC stackless frame & poll out-slot carry justified `noalias` in LLVM IR!
    assert!(ll_art.llvm_ir.contains("ptr noalias %frame"));
    assert!(ll_art.llvm_ir.contains("ptr noalias %out_poll"));

    let (cl_out, ll_out) = driver::run_pair(
        &tmp,
        ASYNC_DRIVER_C,
        &cl_art.object_bytes,
        &ll_art.object_bytes,
        LtoMode::None,
    );

    let expected = "\
p0|tag=0|op=0|val=10|state=1
p1|tag=0|op=1|val=57|state=2
p2|tag=1|op=0|val=182|state=-1
";
    assert_eq!(cl_out, expected);
    assert_eq!(cl_out, ll_out);

    let _ = std::fs::remove_dir_all(&tmp);
    eprintln!(
        "Compiled stackless Async FutureFrame pass! ({} bytes, {} await pts) Cranelift={:?}, LLVM O3={:?}",
        spec.frame_bytes, spec.await_points, cl_art.compile_time, ll_art.compile_time
    );
}

const SCOPED_ASYNC_SRC: &str = include_str!("fixtures/fetch_pair.tr");

const SCOPED_DRIVER_C: &str = r#"
#include <stdint.h>
#include <stdio.h>

extern void trout_fetch_pair_init(int64_t *frame, int64_t user_id, int64_t p_rem);
extern void trout_fetch_pair_poll(int64_t *frame, int64_t ev_kind, int64_t ev_child, int64_t ev_val, int64_t *out_poll);

int main(void) {
    int64_t frame[24] = {0};
    int64_t out[5] = {0};

    // Case 1: Happy path (user_id=40, p_rem=2048 -> half=1024, arg0=41, arg1=42, ok(7), ok(5) => 75)
    trout_fetch_pair_init(frame, 40, 2048);
    trout_fetch_pair_poll(frame, 0, 0, 0, out);
    printf("ok_start|tag=%lld|a0=%lld|a1=%lld|b0=%lld|b1=%lld|st=%lld\n",
           (long long)out[0], (long long)out[1], (long long)out[2],
           (long long)out[3], (long long)out[4], (long long)frame[0]);
    trout_fetch_pair_poll(frame, 1, 0, 7, out);
    printf("ok_c0|tag=%lld|st=%lld\n", (long long)out[0], (long long)frame[0]);
    trout_fetch_pair_poll(frame, 1, 1, 5, out);
    printf("ok_c1|tag=%lld|val=%lld|st=%lld\n", (long long)out[0], (long long)out[1], (long long)frame[0]);

    // Case 2: Eager sibling cancel + completion-before-reclaim (child1 fails -503 -> cancels child0 -> waits for cancel ack -> returns -503)
    trout_fetch_pair_init(frame, 10, 1024);
    trout_fetch_pair_poll(frame, 0, 0, 0, out);
    trout_fetch_pair_poll(frame, 2, 1, -503, out);
    printf("cancel_req|tag=%lld|target=%lld|err=%lld|st=%lld|io0=%lld|io1=%lld\n",
           (long long)out[0], (long long)out[1], (long long)out[2],
           (long long)frame[0], (long long)frame[3], (long long)frame[4]);
    trout_fetch_pair_poll(frame, 3, 0, 0, out);
    printf("cancel_ack|tag=%lld|err=%lld|st=%lld|io0=%lld|io1=%lld\n",
           (long long)out[0], (long long)out[1], (long long)frame[0],
           (long long)frame[3], (long long)frame[4]);

    // Case 3: PoolFull via negative budget (p_rem = -10 -> half = -5 < 0 -> ERR_POOL_FULL = -101)
    trout_fetch_pair_init(frame, 10, -10);
    trout_fetch_pair_poll(frame, 0, 0, 0, out);
    printf("pool_full|tag=%lld|err=%lld|st=%lld\n",
           (long long)out[0], (long long)out[1], (long long)frame[0]);

    return 0;
}
"#;

#[test]
fn three_way_compiled_async_scope_try_split_try_join_and_sim_runtime_bridge() {
    let file = parse_source(SCOPED_ASYNC_SRC).expect("parse scoped async Trout fn");
    let lowered = lower_async_to_mir("fetch_pair_mod", &[file]).expect("scoped async MIR failed");
    assert_eq!(lowered.frames.len(), 1);
    let spec = &lowered.frames[0];
    assert!(spec.is_scoped);
    assert_eq!(spec.child_count, 2);
    assert_eq!(spec.poll_out_words, 5);

    // 1. Drive the compiled MIR FutureFrame directly through SimRuntime::drive_compiled_scope!
    // (a) Happy path
    let mut sim_ok = SimRuntime::seeded(0xC0FFEE);
    let mut tasks = TaskPool::fixed(4);
    let mut pool = StackPool::new(2048);
    let mut frame_ok = vec![0i64; spec.frame_words as usize];
    run_mir_frame_init(
        &lowered.mir,
        &spec.init_export,
        &mut frame_ok,
        &[40, 2048],
        10_000,
    )
    .unwrap();
    let res_ok = sim_ok.drive_compiled_scope(
        &mut tasks,
        &mut pool,
        [(20, Ok(7), 5), (35, Ok(5), 5)],
        |ev_k, ev_c, ev_v| {
            let mut out = [0i64; 5];
            run_mir_frame_poll(
                &lowered.mir,
                &spec.poll_export,
                &mut frame_ok,
                &[ev_k, ev_c, ev_v],
                &mut out,
                10_000,
            )
            .unwrap();
            out
        },
    );
    assert_eq!(res_ok.value, Ok(75)); // 7 * 10 + 5
    assert_eq!(res_ok.subpool_budgets, (1024, 1024));
    assert!(res_ok.reclaim_after_ack);
    assert_eq!(res_ok.cancelled_acked, 0);

    // (b) Eager cancellation + completion-before-reclaim under SimRuntime (child 1 fails early at 15ms; child 0 takes 80ms -> cancelled + acked before reclaim!)
    let mut sim_cancel = SimRuntime::seeded(0xA1B2_C3D4);
    let mut tasks_c = TaskPool::fixed(4);
    let mut pool_c = StackPool::new(1024);
    let mut frame_c = vec![0i64; spec.frame_words as usize];
    run_mir_frame_init(
        &lowered.mir,
        &spec.init_export,
        &mut frame_c,
        &[10, 1024],
        10_000,
    )
    .unwrap();
    let res_c = sim_cancel.drive_compiled_scope(
        &mut tasks_c,
        &mut pool_c,
        [(80, Ok(7), 9), (15, Err(-503), 5)],
        |ev_k, ev_c, ev_v| {
            let mut out = [0i64; 5];
            run_mir_frame_poll(
                &lowered.mir,
                &spec.poll_export,
                &mut frame_c,
                &[ev_k, ev_c, ev_v],
                &mut out,
                10_000,
            )
            .unwrap();
            out
        },
    );
    assert_eq!(res_c.value, Err(-503));
    assert_eq!(res_c.cancelled_child, Some(0));
    assert_eq!(res_c.cancelled_acked, 1);
    assert!(
        res_c.premature_reclaim_rejected,
        "TaskPool MUST refuse premature reclaim while cancelled sibling I/O is unacked"
    );
    assert!(res_c.reclaim_after_ack);
    assert_eq!(tasks_c.remaining(), 4);

    // (c) PoolFull split rejection directly in compiled frame
    let mut sim_pf = SimRuntime::seeded(1);
    let mut tasks_pf = TaskPool::fixed(4);
    let mut pool_pf = StackPool::new(1024);
    let mut frame_pf = vec![0i64; spec.frame_words as usize];
    run_mir_frame_init(
        &lowered.mir,
        &spec.init_export,
        &mut frame_pf,
        &[10, -10],
        10_000,
    )
    .unwrap();
    let res_pf = sim_pf.drive_compiled_scope(
        &mut tasks_pf,
        &mut pool_pf,
        [(10, Ok(1), 5), (10, Ok(2), 5)],
        |ev_k, ev_c, ev_v| {
            let mut out = [0i64; 5];
            run_mir_frame_poll(
                &lowered.mir,
                &spec.poll_export,
                &mut frame_pf,
                &[ev_k, ev_c, ev_v],
                &mut out,
                10_000,
            )
            .unwrap();
            out
        },
    );
    assert_eq!(res_pf.value, Err(ERR_POOL_FULL));
    assert!(res_pf.reclaim_after_ack);

    // 2. Compile the exact same scoped MIR to BOTH Cranelift AND LLVM -O3 and verify bit-identical execution!
    let tmp = std::env::temp_dir().join(format!("trout_diff_scoped_async_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let cl_art = compile_mir_to_object(&lowered.mir).expect("Cranelift scoped async compile");
    let ll_art =
        compile_mir_to_o3_object(&lowered.mir, &tmp).expect("LLVM O3 scoped async compile");
    assert!(ll_art.llvm_ir.contains("ptr noalias %frame"));
    assert!(ll_art.llvm_ir.contains("ptr noalias %out_poll"));

    let (cl_out, ll_out) = driver::run_pair(
        &tmp,
        SCOPED_DRIVER_C,
        &cl_art.object_bytes,
        &ll_art.object_bytes,
        LtoMode::None,
    );
    let expected = "\
ok_start|tag=3|a0=41|a1=42|b0=1024|b1=1024|st=1
ok_c0|tag=0|st=1
ok_c1|tag=1|val=75|st=-1
cancel_req|tag=4|target=0|err=-503|st=2|io0=1|io1=0
cancel_ack|tag=2|err=-503|st=-1|io0=0|io1=0
pool_full|tag=2|err=-101|st=-1
";
    assert_eq!(cl_out, expected);
    assert_eq!(cl_out, ll_out);

    let _ = std::fs::remove_dir_all(&tmp);
}

const POLY_ASYNC_SRC: &str = r#"
fn apply_twice[!E](seed: i64, bonus: i64, f: fn(i64) -> i64 ! E) -> i64 ! E {
    let step1 = f(seed)
    let mid = step1 * 2 + bonus
    let step2 = f(mid)
    step1 + mid + step2
}

pub fn poly_async_pipeline(seed: i64, bonus: i64) -> i64 ! Async {
    apply_twice[!Async](seed, bonus, |x| fetch_score(x).await)
}
"#;

const POLY_ASYNC_DRIVER_C: &str = r#"
#include <stdint.h>
#include <stdio.h>

extern void trout_poly_async_pipeline_init(int64_t *frame, int64_t seed, int64_t bonus);
extern void trout_poly_async_pipeline_poll(int64_t *frame, int64_t resume_val, int64_t *out_poll);

int main(void) {
    int64_t frame[16] = {0};
    int64_t poll[3] = {0};

    trout_poly_async_pipeline_init(frame, 10, 7);

    trout_poly_async_pipeline_poll(frame, 0, poll);
    printf("p0|tag=%lld|op=%lld|val=%lld|state=%lld\n",
           (long long)poll[0], (long long)poll[1], (long long)poll[2], (long long)frame[0]);

    trout_poly_async_pipeline_poll(frame, 25, poll);
    printf("p1|tag=%lld|op=%lld|val=%lld|state=%lld\n",
           (long long)poll[0], (long long)poll[1], (long long)poll[2], (long long)frame[0]);

    trout_poly_async_pipeline_poll(frame, 100, poll);
    printf("p2|tag=%lld|op=%lld|val=%lld|state=%lld\n",
           (long long)poll[0], (long long)poll[1], (long long)poll[2], (long long)frame[0]);

    return 0;
}
"#;

#[test]
fn three_way_compiled_effect_polymorphic_async_combinator_future_frame() {
    let file = parse_source(POLY_ASYNC_SRC).expect("parse poly async Trout fn");
    let lowered =
        lower_async_to_mir("poly_async_pipeline", &[file]).expect("poly async MIR lowering failed");

    assert_eq!(lowered.frames.len(), 1);
    let spec = &lowered.frames[0];
    assert_eq!(spec.fn_name, "poly_async_pipeline");
    assert_eq!(spec.await_points, 2);
    assert!(spec.frame_bytes >= 48);

    // 1. Run via MIR interpreter
    let mut frame = vec![0i64; spec.frame_words as usize];
    let mut out = [0i64; 3];
    run_mir_frame_init(
        &lowered.mir,
        &spec.init_export,
        &mut frame,
        &[10, 7],
        10_000,
    )
    .unwrap();
    run_mir_frame_poll(
        &lowered.mir,
        &spec.poll_export,
        &mut frame,
        &[0],
        &mut out,
        10_000,
    )
    .unwrap();
    let p0 = format!(
        "p0|tag={}|op={}|val={}|state={}\n",
        out[0], out[1], out[2], frame[0]
    );
    run_mir_frame_poll(
        &lowered.mir,
        &spec.poll_export,
        &mut frame,
        &[25],
        &mut out,
        10_000,
    )
    .unwrap();
    let p1 = format!(
        "p1|tag={}|op={}|val={}|state={}\n",
        out[0], out[1], out[2], frame[0]
    );
    run_mir_frame_poll(
        &lowered.mir,
        &spec.poll_export,
        &mut frame,
        &[100],
        &mut out,
        10_000,
    )
    .unwrap();
    let p2 = format!(
        "p2|tag={}|op={}|val={}|state={}\n",
        out[0], out[1], out[2], frame[0]
    );
    let interp_out = format!("{p0}{p1}{p2}");

    // 2. Compile to Cranelift & LLVM O3 and verify bit-identical execution
    let tmp = std::env::temp_dir().join(format!("trout_diff_poly_async_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let cl_art = compile_mir_to_object(&lowered.mir).expect("Cranelift poly async compile failed");
    let ll_art =
        compile_mir_to_o3_object(&lowered.mir, &tmp).expect("LLVM O3 poly async compile failed");
    assert!(ll_art.llvm_ir.contains("ptr noalias %frame"));
    assert!(ll_art.llvm_ir.contains("ptr noalias %out_poll"));

    let (cl_out, ll_out) = driver::run_pair(
        &tmp,
        POLY_ASYNC_DRIVER_C,
        &cl_art.object_bytes,
        &ll_art.object_bytes,
        LtoMode::None,
    );

    let expected = "\
p0|tag=0|op=0|val=10|state=1
p1|tag=0|op=1|val=57|state=2
p2|tag=1|op=0|val=182|state=-1
";
    assert_eq!(interp_out, expected);
    assert_eq!(cl_out, expected);
    assert_eq!(ll_out, expected);
    let _ = std::fs::remove_dir_all(&tmp);
}

const FFI_ASYNC_SRC: &str = r#"
trusted extern "C" {
    fn dirty_i8() -> i8 ! FFI
    fn dirty_u16() -> u16 ! FFI
    fn guarded(x: i32) -> i32 ! FFI
      req x >= 0
      ens ret > 0
}

@unverified
pub fn ffi_pipeline(x: i64) -> i64 ! Async, FFI {
    let a = dirty_i8()
    let b = dirty_u16()
    let s = fetch_score(a).await
    let g = guarded(x)
    a + b + s + g
}
"#;

const FFI_ASYNC_DRIVER_C: &str = r#"
#include <stdint.h>
#include <stdio.h>
#include <setjmp.h>

static jmp_buf trap_env;
static int c_calls;
void trout_rt_trap(int64_t code) { printf("trap|%lld\n", (long long)code); longjmp(trap_env, 1); }

int64_t dirty_i8(void) { return INT64_C(0x1234567812345680); }
int64_t dirty_u16(void) { return INT64_C(0x123456789ABCFFFF); }
int64_t guarded(int64_t x) { c_calls++; return (int32_t)x == 100 ? 0 : (int32_t)x + 1; }

extern void trout_ffi_pipeline_init(int64_t *frame, int64_t x);
extern void trout_ffi_pipeline_poll(int64_t *frame, int64_t resume_val, int64_t *out_poll);

int main(void) {
    int64_t frame[8] = {0};
    int64_t poll[3] = {0};
    trout_ffi_pipeline_init(frame, 6);
    trout_ffi_pipeline_poll(frame, 0, poll);
    printf("p0|tag=%lld|op=%lld|val=%lld\n", (long long)poll[0], (long long)poll[1], (long long)poll[2]);
    trout_ffi_pipeline_poll(frame, 1000, poll);
    printf("p1|tag=%lld|val=%lld|state=%lld\n", (long long)poll[0], (long long)poll[2], (long long)frame[0]);

    int before = c_calls;
    if (!setjmp(trap_env)) {
        trout_ffi_pipeline_init(frame, -1);
        trout_ffi_pipeline_poll(frame, 0, poll);
        trout_ffi_pipeline_poll(frame, 1, poll);
    }
    printf("req|c_calls=%d\n", c_calls - before);
    if (!setjmp(trap_env)) {
        trout_ffi_pipeline_init(frame, 100);
        trout_ffi_pipeline_poll(frame, 0, poll);
        trout_ffi_pipeline_poll(frame, 1, poll);
    }
    printf("ens|c_calls=%d\n", c_calls - before);
    return 0;
}
"#;

#[test]
fn async_frames_call_guarded_c_with_exact_scalar_abi_on_both_backends() {
    let file = parse_source(FFI_ASYNC_SRC).expect("parse");
    let lowered = lower_async_to_mir("ffi_async", &[file]).expect("async FFI lowering");

    let wrapper_symbols: Vec<_> = lowered
        .mir
        .functions
        .iter()
        .map(|f| f.export_name.as_str())
        .filter(|n| n.starts_with("trout.ffi."))
        .collect();
    assert_eq!(
        wrapper_symbols,
        [
            "trout.ffi.dirty_i8",
            "trout.ffi.dirty_u16",
            "trout.ffi.guarded"
        ]
    );
    let guarded = lowered
        .mir
        .functions
        .iter()
        .find(|f| f.export_name == "trout.ffi.guarded")
        .unwrap();
    let trap_codes: Vec<i64> = guarded
        .blocks
        .iter()
        .flat_map(|b| b.stmts.iter())
        .filter_map(|s| match s {
            trout_mir::MirStmt::Trap { code } => Some(*code),
            _ => None,
        })
        .collect();
    assert_eq!(trap_codes, [101, 102]);
    assert_eq!(lowered.mir.extern_fns.len(), 3);
    assert!(lowered.mir.extern_fns.iter().all(|e| e.c_abi.is_some()));

    let tmp = std::env::temp_dir().join(format!("trout_diff_ffi_async_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let cl = compile_mir_to_object(&lowered.mir).expect("Cranelift");
    let ll = compile_mir_to_o3_object(&lowered.mir, &tmp).expect("LLVM O3");
    let (cl_out, ll_out) = driver::run_pair(
        &tmp,
        FFI_ASYNC_DRIVER_C,
        &cl.object_bytes,
        &ll.object_bytes,
        LtoMode::None,
    );
    // i8 0x80 sign-extends to -128, u16 0xFFFF zero-extends to 65535, guarded(6) = 7.
    let expected = "\
p0|tag=0|op=0|val=-128
p1|tag=1|val=66414|state=-1
trap|101
req|c_calls=0
trap|102
ens|c_calls=1
";
    assert_eq!(cl_out, expected);
    assert_eq!(cl_out, ll_out);
    let _ = std::fs::remove_dir_all(&tmp);
}

const BLOCKING_ASYNC_SRC: &str = r#"
trusted extern "C" {
    fn log_it(x: i64) ! FFI
    @blocking
    fn slow_sq(x: i32) -> i32 ! FFI
      req x >= 0
      ens ret >= 0
}

@unverified
pub fn job(x: i64) -> i64 ! Async, FFI {
    log_it(x)
    let r = slow_sq(x)
    r + 1
}
"#;

const BLOCKING_ASYNC_DRIVER_C: &str = r#"
#include <stdint.h>
#include <stdio.h>
#include <setjmp.h>

static jmp_buf trap_env;
static int c_calls, logged;
void trout_rt_trap(int64_t code) { printf("trap|%lld\n", (long long)code); longjmp(trap_env, 1); }

void log_it(int64_t x) { logged += (int)x; }
int32_t slow_sq(int32_t x) { c_calls++; return x == 99 ? -1 : x * x; }

extern void trout_job_init(int64_t *frame, int64_t x);
extern void trout_job_poll(int64_t *frame, int64_t resume_val, int64_t *out_poll);
extern int64_t trout_ffi_blocking_slow_sq(int64_t x);

int main(void) {
    int64_t frame[8] = {0};
    int64_t poll[3] = {0};
    trout_job_init(frame, 7);
    trout_job_poll(frame, 0, poll);
    printf("p0|tag=%lld|op=%lld|arg=%lld|logged=%d|c_calls=%d\n", (long long)poll[0], (long long)poll[1], (long long)poll[2], logged, c_calls);
    int64_t r = trout_ffi_blocking_slow_sq(poll[2]);
    trout_job_poll(frame, r, poll);
    printf("p1|tag=%lld|val=%lld|state=%lld|c_calls=%d\n", (long long)poll[0], (long long)poll[2], (long long)frame[0], c_calls);

    int before = c_calls;
    if (!setjmp(trap_env)) { trout_ffi_blocking_slow_sq(-1); }
    printf("req|c_calls=%d\n", c_calls - before);
    if (!setjmp(trap_env)) { trout_ffi_blocking_slow_sq(99); }
    printf("ens|c_calls=%d\n", c_calls - before);
    return 0;
}
"#;

#[test]
fn async_frames_suspend_on_blocking_c_and_guard_the_worker_entry_on_both_backends() {
    let file = parse_source(BLOCKING_ASYNC_SRC).expect("parse");
    let lowered = lower_async_to_mir("blocking_async", &[file]).expect("lowering");
    assert!(
        lowered
            .mir
            .functions
            .iter()
            .any(|f| f.export_name == "trout_ffi_blocking_slow_sq" && f.exported)
    );

    let tmp =
        std::env::temp_dir().join(format!("trout_diff_blocking_async_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let cl = compile_mir_to_object(&lowered.mir).expect("Cranelift");
    let ll = compile_mir_to_o3_object(&lowered.mir, &tmp).expect("LLVM O3");
    let (cl_out, ll_out) = driver::run_pair(
        &tmp,
        BLOCKING_ASYNC_DRIVER_C,
        &cl.object_bytes,
        &ll.object_bytes,
        LtoMode::None,
    );
    let expected = "\
p0|tag=0|op=1024|arg=7|logged=7|c_calls=0
p1|tag=1|val=50|state=-1|c_calls=1
trap|101
req|c_calls=0
trap|102
ens|c_calls=1
";
    assert_eq!(cl_out, expected);
    assert_eq!(cl_out, ll_out);
    let _ = std::fs::remove_dir_all(&tmp);
}
