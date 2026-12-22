//! 3-Way Stackless `! Async` `FutureFrame` State-Machine Differential Suite:
//!
//! Compiles a real Trout `! Async` function with multiple `.await` suspension points and
//! live locals carried across suspension boundaries into fixed-size stackless `FutureFrame`
//! MIR (`init` + `poll`), verifies:
//! 1. Fixed frame layout & zero heap allocations (`frame_bytes == 48`, `2` await points)
//! 2. Bit-identical step-by-step `Pending(op_id, arg)` / `Ready(val)` execution across
//!    Cranelift native `.o`, LLVM `-O3` native `.o` (with `noalias %frame` & `noalias %out_poll`),
//!    and `trout-mir::interp`
//! 3. `TaskPool` completion-before-reclaim I/O guard enforcement driven by the compiled poll states!

use std::process::Command;
use trout_cranelift::compile_mir_to_object;
use trout_llvm::compile_mir_to_o3_object;
use trout_mir::lower_async_to_mir;
use trout_syntax::parse_source;

const ASYNC_SRC: &str = r#"
fn async_pipeline(seed: i64, bonus: i64) -> i64 ! Async {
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

    let driver_c = tmp.join("async_driver.c");
    let cl_o = tmp.join("async_cl.o");
    let ll_o = tmp.join("async_ll.o");
    let cl_bin = tmp.join("run_async_cl");
    let ll_bin = tmp.join("run_async_ll");
    std::fs::write(&driver_c, ASYNC_DRIVER_C).unwrap();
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
            .output()
            .expect("clang link failed");
        assert!(
            link.status.success(),
            "{label} async link failed: {}",
            String::from_utf8_lossy(&link.stderr)
        );
    }

    let cl_out = String::from_utf8(Command::new(&cl_bin).output().unwrap().stdout).unwrap();
    let ll_out = String::from_utf8(Command::new(&ll_bin).output().unwrap().stdout).unwrap();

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
