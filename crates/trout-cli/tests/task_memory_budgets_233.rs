//! Integration, differential, rollback, overflow, transfer-boundary, rapid-reuse,
//! and Wasm32 cross-compilation tests for per-task memory budgets & safe ownership transfer (#233).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use trout_core::JsonVal;
use trout_llvm::NativeScratch;
use trout_mir::interp::run_mir_main;
use trout_mir::lower_to_mir;
use trout_syntax::parse_source;

fn parse_obj(text: &str) -> BTreeMap<String, JsonVal> {
    match trout_lsp::json_rpc::parse_json(text).expect("valid JSON") {
        JsonVal::Object(map) => map,
        other => panic!("expected JSON object, got {other:?}"),
    }
}

fn as_int(map: &BTreeMap<String, JsonVal>, key: &str) -> i128 {
    match map.get(key) {
        Some(JsonVal::Int(n)) => *n,
        other => panic!("expected integer `{key}`, got {other:?}"),
    }
}

fn run_native_with_telemetry(
    dir: &Path,
    name: &str,
    src: &str,
    backend: &str,
) -> (String, BTreeMap<String, JsonVal>) {
    let file = dir.join(format!("{name}.tr"));
    fs::write(&file, src).unwrap();
    let exe = dir
        .join(format!("{name}_{backend}_bin"))
        .with_extension(std::env::consts::EXE_EXTENSION);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_trout"));
    cmd.env("TROUT_CACHE_DIR", dir.join("cache"));
    if backend == "llvm" {
        cmd.args(["build", "--bin", "--release", "-o"]);
    } else {
        cmd.args(["build", "--bin", "--backend", "cranelift", "-o"]);
    }
    let build = cmd.arg(&exe).arg(&file).output().unwrap();
    assert!(
        build.status.success(),
        "build ({backend}) failed for {name}:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr),
    );

    let tel_path = dir.join(format!("{name}_{backend}_tel.json"));
    let out = Command::new(&exe)
        .env("TROUT_TELEMETRY_OUT", &tel_path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "run ({backend}) failed for {name}: status={:?}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let tel = parse_obj(&fs::read_to_string(&tel_path).expect("telemetry written"));
    (String::from_utf8(out.stdout).unwrap(), tel)
}

fn lower_and_run_mir_interp(src: &str) -> i64 {
    let main_ast = parse_source(src).expect("parse main.tr");
    let linked: Vec<_> = trout_check::stdlib::link(vec![("main.tr".into(), src.into(), main_ast)])
        .expect("link stdlib")
        .into_iter()
        .map(|(_, _, f)| f)
        .collect();
    let mir =
        lower_to_mir("task_memory_budgets_233", &linked, &BTreeMap::new()).expect("lower to MIR");
    run_mir_main(&mir, 10_000_000)
        .expect("MIR interpreter run")
        .ret_i64
}

#[test]
fn compiler_and_runtime_bookkeeping_constants_match_host_target() {
    let host = trout_check::TargetProfile::host().expect("host target profile");
    let rt_slot = trout_runtime::runtime_slot_bookkeeping_bytes();
    let rt_shared = trout_runtime::shared_group_bookkeeping_bytes();
    eprintln!(
        "host={:?} rt_slot={rt_slot} rt_shared={rt_shared}",
        host.triple
    );
    assert_eq!(
        trout_check::runtime_slot_bytes_for_target(host),
        rt_slot,
        "layout.rs runtime_slot_bytes_for_target must match trout-runtime runtime_slot_bookkeeping_bytes on host"
    );
    assert_eq!(
        trout_check::shared_group_bytes_for_target(host),
        rt_shared,
        "layout.rs shared_group_bytes_for_target must match trout-runtime shared_group_bookkeeping_bytes on host"
    );
}

#[test]
fn budgeted_group_separates_budget_exceeded_from_full_and_rolls_back_atomically() {
    let src = r#"
use std::task
use std::clock

struct Ctx {
    bias: i64,
}

fn worker(ctx: Ctx, x: i64) -> Result[i64, i64] ! Async, Clock {
    let _ = clock::sleep_ms(1).await
    Ok(ctx.bias + x)
}

fn main() -> i64 ! Async, Clock {
    let mut tasks = TaskPool::fixed(64)
    pool frames = StackPool::fixed(65536)
    let ctx = Ctx { bias: 100 }

    // 1. Measure exact runtime layout for 1 slot on this target.
    let (frame_sz, slot_sz, shared_sz) = async scope(mut tasks) |s| {
        match s.group_with(mut frames, 1, ctx, worker) {
            Ok(mut probe) => {
                let fb = probe.frame_bytes()
                let sb = probe.slot_bytes()
                let sh = probe.shared_bytes()
                let _ = probe.drain().await
                (fb, sb, sh)
            },
            Err(_) => (-1, -1, -1),
        }
    }
    if frame_sz <= 0 || slot_sz <= 0 || shared_sz <= 0 {
        return 10
    }

    // 2. Group creation 1 byte short of 1 slot fails with BudgetExceeded.
    let per_slot = slot_sz
    let rt_slot = slot_sz - frame_sz
    let failed_creation_code = async scope(mut tasks) |s| {
        match s.group_with_budget(mut frames, 4, shared_sz + per_slot - 1, ctx, worker) {
            Ok(mut g) => {
                let _ = g.drain().await
                99
            },
            Err(task::BudgetExceeded) => 1,
            Err(_) => 2,
        }
    }
    if failed_creation_code != 1 {
        return 20 + failed_creation_code
    }

    // 3. Budget fits exactly 2 slots out of capacity 4:
    //    - 2 spawns succeed
    //    - 3rd spawn returns SpawnBudgetExceeded(30) (NOT SpawnFull), preserving input 30 untouched!
    //    - After draining 1 slot, a 4th spawn succeeds!
    let two_slot_budget = shared_sz + 2 * per_slot
    let budget_res = async scope(mut tasks) |s| {
        let mut g = match s.group_with_budget(mut frames, 4, two_slot_budget, ctx, worker) {
            Ok(gr) => gr,
            Err(_) => return 30,
        }
        if g.budget_bytes() != two_slot_budget {
            let _ = g.drain().await
            return 31
        }
        if g.reserved_bytes() != shared_sz {
            let _ = g.drain().await
            return 32
        }
        match g.try_spawn(10) {
            Ok(_) => {},
            Err(_) => {
                let _ = g.drain().await
                return 33
            },
        }
        match g.try_spawn(20) {
            Ok(_) => {},
            Err(_) => {
                let _ = g.drain().await
                return 34
            },
        }
        if g.reserved_bytes() != two_slot_budget {
            let _ = g.drain().await
            return 35
        }
        let returned_input = match g.try_spawn(30) {
            Ok(_) => -1,
            Err(task::SpawnBudgetExceeded(v)) => v,
            Err(_) => -2,
        }
        if returned_input != 30 {
            let _ = g.drain().await
            return 36
        }
        // Complete one slot, then verify another admission fits inside budget.
        let first_val = match g.next().await {
            Ok(Some(v)) => v,
            _ => -1,
        }
        match g.try_spawn(returned_input) {
            Ok(_) => {},
            Err(_) => {
                let _ = g.drain().await
                return 37
            },
        }
        let _ = g.close()
        let mut total = first_val
        while true {
            match g.next().await {
                Ok(Some(v)) => {
                    total += v
                },
                Ok(None) => break,
                Err(_) => {
                    let _ = g.drain().await
                    return 38
                },
            }
        }
        let _ = g.drain().await
        if total != 360 {
            return 39
        }
        0
    }
    if budget_res != 0 {
        return budget_res
    }

    // 4. Generous budget at capacity 2 -> 3rd spawn returns SpawnFull(99) (NOT SpawnBudgetExceeded).
    let full_res = async scope(mut tasks) |s| {
        let mut g = match s.group_with_budget(mut frames, 2, shared_sz + 8 * per_slot, ctx, worker) {
            Ok(gr) => gr,
            Err(_) => return 40,
        }
        let _ = g.try_spawn(1)
        let _ = g.try_spawn(2)
        let full_val = match g.try_spawn(99) {
            Ok(_) => -1,
            Err(task::SpawnFull(v)) => v,
            Err(_) => -2,
        }
        let _ = g.drain().await
        if full_val != 99 {
            return 41
        }
        0
    }
    if full_res != 0 {
        return full_res
    }

    // 5. checked_group_budget overflow returns None without trapping.
    match task::checked_group_budget(100000, frame_sz, rt_slot, shared_sz) {
        Some(_) => return 50,
        None => {},
    }
    match task::checked_group_budget(2, frame_sz, rt_slot, shared_sz) {
        Some(total) => {
            if total != two_slot_budget {
                return 51
            }
        },
        None => return 52,
    }

    // 6. Atomic frames StackPool rollback on failed GroupBegin:
    //    `tight` fits `exact_cap` frames (and NOT `exact_cap + 1`).
    //    First call requests `exact_cap` frames with budget 1 byte too small -> PoolAlloc succeeds then
    //    GroupBegin fails with BudgetExceeded and MUST roll back `tight.used` to 0!
    //    Second call requests `exact_cap + 1` -> fails with PoolExhausted and leaves `tight.used` at 0.
    //    Third call requests `exact_cap` with full budget -> SUCCEEDS (would fail if rollback leaked)!
    pool tight = StackPool::fixed(1024)
    let exact_cap = (1024 - 7) / frame_sz
    if exact_cap < 1 {
        return 60
    }
    let rb1 = async scope(mut tasks) |s| {
        match s.group_with_budget(mut tight, exact_cap, shared_sz + per_slot - 1, ctx, worker) {
            Ok(mut g) => {
                let _ = g.drain().await
                61
            },
            Err(task::BudgetExceeded) => 0,
            Err(_) => 62,
        }
    }
    if rb1 != 0 {
        return rb1
    }
    let rb2 = async scope(mut tasks) |s| {
        match s.group_with(mut tight, exact_cap + 1, ctx, worker) {
            Ok(mut g) => {
                let _ = g.drain().await
                63
            },
            Err(task::PoolExhausted) => 0,
            Err(_) => 64,
        }
    }
    if rb2 != 0 {
        return rb2
    }
    let rb3 = async scope(mut tasks) |s| {
        let mut g = match s.group_with(mut tight, exact_cap, ctx, worker) {
            Ok(gr) => gr,
            Err(_) => return 65,
        }
        let _ = g.try_spawn(7)
        let _ = g.drain().await
        0
    }
    if rb3 != 0 {
        return rb3
    }

    0
}
"#;

    let scratch = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (_, tel) = run_native_with_telemetry(&scratch, "budget_sep", src, backend);
        assert_eq!(
            as_int(&tel, "budget_rejections"),
            3,
            "expected 3 budget rejections (2 creation + 1 spawn) on {backend}: {tel:?}"
        );
        assert_eq!(
            as_int(&tel, "admission_stalls"),
            1,
            "expected 1 SpawnFull admission stall on {backend}: {tel:?}"
        );
        assert_eq!(
            as_int(&tel, "live_tasks"),
            0,
            "no live tasks may leak after exit on {backend}: {tel:?}"
        );
        assert_eq!(
            as_int(&tel, "reserved_bytes_live"),
            0,
            "no reserved bytes may leak after exit on {backend}: {tel:?}"
        );
        assert_eq!(
            as_int(&tel, "reserved_frame_bytes_live"),
            0,
            "no reserved frame bytes may leak after exit on {backend}: {tel:?}"
        );
        assert_eq!(
            as_int(&tel, "reserved_runtime_bytes_live"),
            0,
            "no reserved runtime bytes may leak after exit on {backend}: {tel:?}"
        );
        assert!(
            as_int(&tel, "reserved_frame_bytes_peak") > 0,
            "peak reserved frame bytes must be recorded on {backend}: {tel:?}"
        );
        assert!(
            as_int(&tel, "reserved_runtime_bytes_peak") > 0,
            "peak reserved runtime bytes must be recorded on {backend}: {tel:?}"
        );
        assert_eq!(
            as_int(&tel, "transfer_failures"),
            0,
            "clean transfers should have 0 transfer_failures on {backend}: {tel:?}"
        );
    }

    // Differential parity against MIR interpreter.
    assert_eq!(lower_and_run_mir_interp(src), 0);
}

#[test]
fn rapid_slot_reuse_and_repeated_budget_rejections_do_not_leak_memory_or_slots() {
    let src = r#"
use std::task
use std::clock

fn worker(x: i64) -> Result[i64, i64] ! Async, Clock {
    pool local_buf = StackPool::fixed(256)
    let _ = clock::sleep_ms(1).await
    Ok(x + 1)
}

fn main() -> i64 ! Async, Clock {
    let mut tasks = TaskPool::fixed(8)
    pool frames = StackPool::fixed(65536)

    let (slot_sz, shared_sz) = async scope(mut tasks) |s| {
        match s.group(mut frames, 1, worker) {
            Ok(mut p) => {
                let sb = p.slot_bytes()
                let sh = p.shared_bytes()
                let _ = p.drain().await
                (sb, sh)
            },
            Err(_) => (-1, -1),
        }
    }
    let two_slot_budget = shared_sz + 2 * slot_sz

    let total = async scope(mut tasks) |s| {
        let mut g = match s.group_budgeted(mut frames, 4, two_slot_budget, worker) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let mut completed: i64 = 0
        let mut rejected: i64 = 0
        let mut i: i64 = 0
        while i < 120 {
            let _ = g.try_spawn(i)
            let _ = g.try_spawn(i + 1)
            match g.try_spawn(i + 2) {
                Ok(_) => return -2,
                Err(task::SpawnBudgetExceeded(v)) => {
                    if v != i + 2 {
                        return -3
                    }
                    rejected += 1
                },
                Err(_) => return -4,
            }
            // Drain both slots before next wave.
            match g.next().await {
                Ok(Some(_)) => { completed += 1 },
                _ => return -5,
            }
            match g.next().await {
                Ok(Some(_)) => { completed += 1 },
                _ => return -6,
            }
            if g.reserved_bytes() != shared_sz {
                return -7
            }
            i += 2
        }
        let _ = g.drain().await
        if completed != 120 || rejected != 60 {
            return -8
        }
        0
    }
    total
}
"#;

    let scratch = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (_, tel) = run_native_with_telemetry(&scratch, "rapid_reuse", src, backend);
        assert_eq!(as_int(&tel, "tasks_admitted"), 120);
        assert_eq!(as_int(&tel, "slots_reclaimed"), 120);
        assert_eq!(as_int(&tel, "live_tasks"), 0);
        assert_eq!(as_int(&tel, "peak_tasks"), 2);
        assert_eq!(as_int(&tel, "budget_rejections"), 60);
        assert_eq!(as_int(&tel, "reserved_bytes_live"), 0);
        assert_eq!(as_int(&tel, "reserved_frame_bytes_live"), 0);
        assert_eq!(as_int(&tel, "reserved_runtime_bytes_live"), 0);
    }
}

#[test]
fn sim_test_verifies_budget_rejection_and_cancellation_at_transfer_boundaries() {
    let src = r#"
use std::task
use std::clock

fn slow_worker(x: i64) -> Result[i64, i64] ! Async, Clock {
    let _ = clock::sleep_ms(5).await
    if x < 0 {
        return Err(x)
    }
    Ok(x * 2)
}

@sim_test(233)
fn test_budget_and_cancel_boundaries() ! Async, Clock {
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(32768)
    let (per_slot, shared) = async scope(mut tasks) |s| {
        match s.group(mut frames, 1, slow_worker) {
            Ok(mut probe) => {
                let ps = probe.slot_bytes()
                let sh = probe.shared_bytes()
                let _ = probe.drain().await
                (ps, sh)
            },
            Err(_) => (-1, -1),
        }
    }
    assert(per_slot > 0 && shared > 0)
    let ok = async scope(mut tasks) |s| {
        let mut g = match s.group_budgeted(mut frames, 4, shared + 2 * per_slot, slow_worker) {
            Ok(gr) => gr,
            Err(_) => return,
        }
        // Admit 1 failing task and 1 sibling, hit budget limit on 3rd, then drain cancellation.
        let _ = g.try_spawn(-7)
        let _ = g.try_spawn(21)
        let rejected_ok = match g.try_spawn(99) {
            Err(task::SpawnBudgetExceeded(v)) => v == 99,
            _ => false,
        }
        assert(rejected_ok)
        let saw_err = match g.drain().await {
            Err(e) => e == -7,
            Ok(_) => false,
        }
        assert(saw_err)
        assert_eq(g.reserved_bytes(), shared)
        true
    }
    assert(ok)
}
"#;

    let scratch = NativeScratch::create().unwrap();
    let file = scratch.join("sim_budget.tr");
    fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", scratch.join("cache"))
        .args(["test", "--backend", "cranelift"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sim_test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn budgeted_task_group_compiles_for_wasm32_target() {
    let src = r#"
use std::task

fn worker(x: i64) -> Result[i64, i64] ! Async {
    Ok(x + 1)
}

pub fn run_wasm() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(16384)
    async scope(mut tasks) |s| {
        let mut g = match s.group_budgeted(mut frames, 2, 8192, worker) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let _ = g.try_spawn(41)
        let _ = g.close()
        let out = match g.next().await {
            Ok(Some(v)) => v,
            _ => -2,
        }
        let _ = g.drain().await
        out
    }
}
"#;

    let scratch = NativeScratch::create().unwrap();
    let file = scratch.join("wasm_budget.tr");
    fs::write(&file, src).unwrap();

    for target in ["wasm32-wasip1", "wasm32-unknown-unknown"] {
        let emit = Command::new(env!("CARGO_BIN_EXE_trout"))
            .env("TROUT_CACHE_DIR", scratch.join("cache"))
            .args(["build", "--target", target, "--emit-ir"])
            .arg(&file)
            .output()
            .unwrap();
        assert!(
            emit.status.success(),
            "wasm emit-ir ({target}) failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&emit.stdout),
            String::from_utf8_lossy(&emit.stderr),
        );
        let ir = String::from_utf8(emit.stdout).unwrap();
        assert!(
            ir.contains(&format!("target triple = \"{target}\"")),
            "expected target triple `{target}` in emitted IR"
        );
        assert!(
            ir.contains("define internal i64 @__trout_tg_poll_0"),
            "expected single reusable poll helper in emitted IR for `{target}`"
        );
        // Op::GroupBegin (809) must pass non-null frame_bytes via inttoptr, never null.
        assert!(
            ir.contains("inttoptr i64 "),
            "expected inttoptr frame_bytes in emitted IR for `{target}`"
        );
    }

    // When host clang includes the wasm32 target (Linux/Windows/WASI CI), also emit a Wasm object.
    let out_wasm = scratch.join("wasm_budget.wasm");
    let build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", scratch.join("cache"))
        .args(["build", "--target", "wasm32-wasip1", "-o"])
        .arg(&out_wasm)
        .arg(&file)
        .output()
        .unwrap();
    if build.status.success() {
        assert!(out_wasm.exists(), "expected wasm output artifact");
    } else {
        let stderr = String::from_utf8_lossy(&build.stderr);
        assert!(
            stderr.contains("No available targets are compatible with triple"),
            "unexpected wasm32-wasip1 build failure:\nstdout: {}\nstderr: {stderr}",
            String::from_utf8_lossy(&build.stdout),
        );
    }
}

#[test]
fn budget_rejection_preserves_linear_tcp_stream_without_leaking_handle() {
    let src = r#"
use std::clock
use std::net
use std::task

fn conn_worker(move stream: net::TcpStream) -> Result[i64, i64] ! Async, Net, Clock {
    let _ = clock::sleep_ms(10).await
    let _ = net::close_stream(move stream)
    Ok(1)
}

@sim_test(2330)
fn sim_budget_rejection_returns_tcp_stream_untouched() ! Async, Net, Clock {
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(32768)
    pool np = StackPool::fixed(4096)

    let (slot_sz, shared_sz) = async scope(mut tasks) |s| {
        match s.group(mut frames, 1, conn_worker) {
            Ok(mut p) => {
                let sb = p.slot_bytes()
                let sh = p.shared_bytes()
                let _ = p.drain().await
                (sb, sh)
            },
            Err(_) => (-1, -1),
        }
    }
    assert(slot_sz > 0 && shared_sz > 0)

    let mut listener = match net::listen(mut np, "127.0.0.1:41233") {
        Ok(l) => l,
        Err(_) => { assert(false); return },
    }

    // Connect two virtual loopback streams.
    let c1 = match net::connect(mut np, "127.0.0.1:41233", 500).await {
        Ok(s) => s,
        Err(_) => { let _ = net::close_listener(move listener); assert(false); return },
    }
    let s1 = match net::accept(mut np, mut listener, 500).await {
        Ok(s) => s,
        Err(_) => {
            let _ = net::close_stream(move c1)
            let _ = net::close_listener(move listener)
            assert(false)
            return
        },
    }
    let c2 = match net::connect(mut np, "127.0.0.1:41233", 500).await {
        Ok(s) => s,
        Err(_) => {
            let _ = net::close_stream(move s1)
            let _ = net::close_stream(move c1)
            let _ = net::close_listener(move listener)
            assert(false)
            return
        },
    }
    let s2 = match net::accept(mut np, mut listener, 500).await {
        Ok(s) => s,
        Err(_) => {
            let _ = net::close_stream(move c2)
            let _ = net::close_stream(move s1)
            let _ = net::close_stream(move c1)
            let _ = net::close_listener(move listener)
            assert(false)
            return
        },
    }

    // Budget fits exactly 1 slot out of capacity 2:
    // - 1st stream `s1` is admitted and re-owned by slot 0
    // - 2nd stream `s2` is rejected with `SpawnBudgetExceeded(returned_s2)` WITHOUT consuming/leaking it!
    // - Caller cleanly closes `returned_s2`, then drains slot 0!
    let done = async scope(mut tasks) |s| {
        match s.group_budgeted(mut frames, 2, shared_sz + slot_sz, conn_worker) {
            Ok(mut g) => {
                let first_ok = match g.try_spawn(move s1) {
                    Ok(_) => true,
                    Err(task::SpawnFull(back)) => { let _ = net::close_stream(move back); false },
                    Err(task::SpawnDrainRequired(back)) => { let _ = net::close_stream(move back); false },
                    Err(task::SpawnClosed(back)) => { let _ = net::close_stream(move back); false },
                    Err(task::SpawnFailed(back)) => { let _ = net::close_stream(move back); false },
                    Err(task::SpawnCancelled(back)) => { let _ = net::close_stream(move back); false },
                    Err(task::SpawnBudgetExceeded(back)) => { let _ = net::close_stream(move back); false },
                }
                let rejected = match g.try_spawn(move s2) {
                    Ok(_) => false,
                    Err(task::SpawnBudgetExceeded(returned)) => {
                        let _ = net::close_stream(move returned)
                        true
                    },
                    Err(task::SpawnFull(returned)) => { let _ = net::close_stream(move returned); false },
                    Err(task::SpawnDrainRequired(returned)) => { let _ = net::close_stream(move returned); false },
                    Err(task::SpawnClosed(returned)) => { let _ = net::close_stream(move returned); false },
                    Err(task::SpawnFailed(returned)) => { let _ = net::close_stream(move returned); false },
                    Err(task::SpawnCancelled(returned)) => { let _ = net::close_stream(move returned); false },
                }
                let drained = match g.drain().await {
                    Ok(n) => n,
                    Err(_) => -3,
                }
                if first_ok && rejected && drained == 1 { 1 } else { -4 }
            },
            Err(_) => {
                let _ = net::close_stream(move s1)
                let _ = net::close_stream(move s2)
                -1
            },
        }
    }
    let _ = net::close_stream(move c1)
    let _ = net::close_stream(move c2)
    let _ = net::close_listener(move listener)
    assert_eq(done, 1)
}
"#;

    let scratch = NativeScratch::create().unwrap();
    let file = scratch.join("sim_tcp_budget.tr");
    fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", scratch.join("cache"))
        .args(["test", "--backend", "cranelift"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sim_tcp_budget failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}
