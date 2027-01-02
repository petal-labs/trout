//! Integration, differential, fault-injection, TCP handoff, SimRuntime, Wasm, and compile-fail
//! tests for bounded dynamic task groups (#231).

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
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

fn as_bool(map: &BTreeMap<String, JsonVal>, key: &str) -> bool {
    match map.get(key) {
        Some(JsonVal::Bool(b)) => *b,
        other => panic!("expected bool `{key}`, got {other:?}"),
    }
}

fn as_str<'a>(map: &'a BTreeMap<String, JsonVal>, key: &str) -> &'a str {
    match map.get(key) {
        Some(JsonVal::Str(s)) => s.as_str(),
        other => panic!("expected string `{key}`, got {other:?}"),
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
    let mir = lower_to_mir("dynamic_task_group_231", &[main_ast], &BTreeMap::new())
        .expect("lower to MIR");
    run_mir_main(&mir, 5_000_000)
        .expect("MIR interpreter run")
        .ret_i64
}

fn assert_check_fails(dir: &Path, name: &str, src: &str, expected_substr: &str) {
    let file = dir.join(format!("{name}.tr"));
    fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", dir.join("cache"))
        .args(["check"])
        .arg(&file)
        .output()
        .unwrap();
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "expected `trout check` to fail for {name}, but it succeeded:\n{combined}"
    );
    assert!(
        combined.contains(expected_substr),
        "expected diagnostic containing `{expected_substr}` for {name}, got:\n{combined}"
    );
}

#[test]
fn three_way_differential_bounded_reuse_fifo_and_capacities() {
    let src = r#"
use std::task

fn square_worker(x: i64) -> Result[i64, i64] {
    Ok(x * x + 1)
}

fn run_cap(cap: i64, total: i64) -> Result[i64, i64] ! Async {
    let mut tasks = TaskPool::fixed(64)
    pool frames = StackPool::fixed(131072)
    let mut sum: i64 = 0
    let mut expected_next: i64 = 1
    let mut fifo_ok: bool = true

    let status: i64 = async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, cap, square_worker) {
            Ok(group) => group,
            Err(_) => return Err(-1000),
        }
        let mut i: i64 = 1
        while i <= total {
            match g.try_spawn(i) {
                Ok(_) => {
                    i += 1
                },
                Err(task::SpawnFull(rejected)) => {
                    if rejected != i {
                        fifo_ok = false
                    }
                    match g.next().await {
                        Ok(Some(v)) => {
                            if v != expected_next * expected_next + 1 {
                                fifo_ok = false
                            }
                            expected_next += 1
                            sum += v
                        },
                        Ok(None) => {
                            let _ = g.drain().await
                            return Err(-1001)
                        },
                        Err(_) => {
                            let _ = g.drain().await
                            return Err(-1002)
                        },
                    }
                },
                Err(_) => {
                    let _ = g.drain().await
                    return Err(-1003)
                },
            }
        }
        let _ = g.close()
        let mut draining: bool = true
        while draining {
            match g.next().await {
                Ok(Some(v)) => {
                    if v != expected_next * expected_next + 1 {
                        fifo_ok = false
                    }
                    expected_next += 1
                    sum += v
                },
                Ok(None) => {
                    draining = false
                },
                Err(e) => {
                    let _ = g.drain().await
                    return Err(-e)
                },
            }
        }
        match g.drain().await {
            Ok(_) => 0,
            Err(e) => -e,
        }
    }

    if status != 0 || !fifo_ok || expected_next != total + 1 {
        return Err(status)
    }
    Ok(sum)
}

fn main() -> i64 ! Async {
    let a: i64 = match run_cap(1, 20).await {
        Ok(v) => v,
        Err(_) => return 1,
    }
    let b: i64 = match run_cap(2, 20).await {
        Ok(v) => v,
        Err(_) => return 2,
    }
    let c: i64 = match run_cap(16, 40).await {
        Ok(v) => v,
        Err(_) => return 3,
    }
    let d: i64 = match run_cap(64, 80).await {
        Ok(v) => v,
        Err(_) => return 4,
    }
    if a != b {
        return 5
    }
    a + c + d
}
"#;

    // 1. MIR interpreter
    let mir_ret = lower_and_run_mir_interp(src);
    // Expected: sum_{i=1..20}(i^2+1)=2890; sum_{i=1..40}(i^2+1)=22180; sum_{i=1..80}(i^2+1)=173960
    assert_eq!(mir_ret, 2890 + 22180 + 173960);

    // 2. Cranelift & 3. LLVM -O3 (wrap main to print checksum & return 0)
    let native_src = format!(
        "{}\nfn main() -> i64 ! Async, IO {{ let r: i64 = run_all().await; println(r); 0 }}\n",
        src.replace("fn main() -> i64 ! Async", "fn run_all() -> i64 ! Async")
    );

    let dir = NativeScratch::create().unwrap();
    let (cl_out, cl_tel) = run_native_with_telemetry(&dir, "diff_reuse", &native_src, "cranelift");
    let (ll_out, ll_tel) = run_native_with_telemetry(&dir, "diff_reuse", &native_src, "llvm");

    assert_eq!(cl_out.trim(), mir_ret.to_string());
    assert_eq!(ll_out.trim(), mir_ret.to_string());

    for tel in [&cl_tel, &ll_tel] {
        assert!(as_bool(tel, "reconciled"), "{tel:?}");
        assert_eq!(as_int(tel, "tasks_admitted"), 20 + 20 + 40 + 80);
        assert_eq!(as_int(tel, "tasks_completed"), 160);
        assert_eq!(as_int(tel, "slots_reclaimed"), 160);
        assert_eq!(as_int(tel, "live_tasks"), 0);
        assert_eq!(as_int(tel, "live_scopes"), 0);
        assert_eq!(as_int(tel, "handles_live"), 0);
        assert_eq!(as_int(tel, "threads_spawned"), 0);
        assert!(as_int(tel, "peak_tasks") <= 64);
    }
}

#[test]
fn admission_errors_drain_required_permits_close_and_closures() {
    let src = r#"
use std::task

struct ScaleCtx {
    factor: i64,
    offset: i64,
}

fn double_worker(x: i64) -> Result[i64, i64] {
    Ok(x * 2)
}

fn main() -> i64 ! Async, IO {
    // 1. Capacity validation: 0, negative, > tasks.capacity, > MAX_GROUP_CAPACITY
    let mut tasks_small = TaskPool::fixed(4)
    pool frames_ok = StackPool::fixed(65536)
    let mut bad_caps: i64 = 0
    bad_caps += async scope(mut tasks_small) |s| {
        match s.group(mut frames_ok, 0, double_worker) {
            Err(task::InvalidCapacity) => 1,
            _ => 0,
        }
    }
    bad_caps += async scope(mut tasks_small) |s| {
        match s.group(mut frames_ok, -3, double_worker) {
            Err(task::InvalidCapacity) => 1,
            _ => 0,
        }
    }
    bad_caps += async scope(mut tasks_small) |s| {
        match s.group(mut frames_ok, 5, double_worker) {
            Err(task::InvalidCapacity) => 1,
            _ => 0,
        }
    }
    bad_caps += async scope(mut tasks_small) |s| {
        match s.group(mut frames_ok, 100000, double_worker) {
            Err(task::InvalidCapacity) => 1,
            _ => 0,
        }
    }
    if bad_caps != 4 {
        println(100 + bad_caps)
        return 1
    }

    // 2. Undersized StackPool -> Err(PoolExhausted)
    let mut tasks_p = TaskPool::fixed(8)
    pool frames_tiny = StackPool::fixed(16)
    let pool_err: i64 = async scope(mut tasks_p) |s| {
        match s.group(mut frames_tiny, 8, double_worker) {
            Err(task::PoolExhausted) => 1,
            _ => 0,
        }
    }
    if pool_err != 1 {
        println(200)
        return 2
    }

    // 3. Permit reserve/release, Full vs DrainRequired, Close, try_next
    let mut tasks_m = TaskPool::fixed(4)
    pool frames_m = StackPool::fixed(65536)
    let proto_ok: i64 = async scope(mut tasks_m) |s| {
        let mut g = match s.group(mut frames_m, 2, double_worker) {
            Ok(group) => group,
            Err(_) => return -1,
        }
        // Reserve two permits, release one, spawn one, then fill second
        let p1 = match g.try_reserve() {
            Ok(p) => p,
            Err(_) => {
                let _ = g.drain().await
                return -2
            },
        }
        let p2 = match g.try_reserve() {
            Ok(p) => p,
            Err(_) => {
                let _ = g.release_permit(move p1)
                let _ = g.drain().await
                return -3
            },
        }
        // Third reserve must return Full
        match g.try_reserve() {
            Err(task::Full) => {},
            _ => {
                let _ = g.release_permit(move p1)
                let _ = g.release_permit(move p2)
                let _ = g.drain().await
                return -4
            },
        }
        let _ = g.release_permit(move p2)
        let _ = g.spawn_reserved(move p1, 10)
        match g.try_spawn(20) {
            Ok(_) => {},
            Err(_) => {
                let _ = g.drain().await
                return -5
            },
        }
        // Both slots completed synchronously inside try_spawn/spawn_reserved;
        // reserve().await and spawn().await must return DrainRequired instead of deadlocking!
        match g.reserve().await {
            Err(task::DrainRequired) => {},
            _ => {
                let _ = g.drain().await
                return -6
            },
        }
        match g.spawn(99).await {
            Err(task::SpawnDrainRequired(v)) => {
                if v != 99 {
                    let _ = g.drain().await
                    return -7
                }
            },
            _ => {
                let _ = g.drain().await
                return -8
            },
        }
        // Close refuses further admission with Closed while allowing drain of completed items
        let _ = g.close()
        if !g.is_closed() {
            let _ = g.drain().await
            return -9
        }
        match g.try_reserve() {
            Err(task::Closed) => {},
            _ => {
                let _ = g.drain().await
                return -10
            },
        }
        match g.try_spawn(77) {
            Err(task::SpawnClosed(v)) => {
                if v != 77 {
                    let _ = g.drain().await
                    return -11
                }
            },
            _ => {
                let _ = g.drain().await
                return -12
            },
        }
        let mut sum: i64 = 0
        match g.try_next() {
            Ok(Some(v)) => { sum += v },
            _ => {
                let _ = g.drain().await
                return -13
            },
        }
        match g.next().await {
            Ok(Some(v)) => { sum += v },
            _ => {
                let _ = g.drain().await
                return -14
            },
        }
        match g.next().await {
            Ok(None) => {},
            _ => {
                let _ = g.drain().await
                return -15
            },
        }
        let _ = g.drain().await
        sum
    }
    if proto_ok != 60 {
        println(300 + proto_ok)
        return 3
    }

    // 4. Capture-free closure worker with group_with
    let mut tasks_c = TaskPool::fixed(4)
    pool frames_c = StackPool::fixed(65536)
    let ctx: ScaleCtx = ScaleCtx { factor: 3, offset: 5 }
    let closure_sum: i64 = async scope(mut tasks_c) |s| {
        let mut g = match s.group_with[i64](
            mut frames_c,
            2,
            ctx,
            |c, x| Ok(x * c.factor + c.offset)
        ) {
            Ok(group) => group,
            Err(_) => return -1,
        }
        let _ = g.try_spawn(2)
        let _ = g.try_spawn(4)
        let mut total: i64 = 0
        let mut n: i64 = 0
        while n < 2 {
            match g.next().await {
                Ok(Some(v)) => {
                    total += v
                    n += 1
                },
                _ => { n = 2 },
            }
        }
        let _ = g.drain().await
        total
    }
    // (2*3+5) + (4*3+5) = 11 + 17 = 28
    if closure_sum != 28 {
        println(400 + closure_sum)
        return 4
    }

    println(proto_ok + closure_sum)
    0
}
"#;

    let dir = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (out, tel) = run_native_with_telemetry(&dir, "admission_proto", src, backend);
        assert_eq!(out.trim(), "88", "backend={backend}");
        assert!(as_bool(&tel, "reconciled"), "backend={backend}: {tel:?}");
        assert_eq!(as_int(&tel, "live_tasks"), 0);
        assert_eq!(as_int(&tel, "live_scopes"), 0);
        assert_eq!(as_int(&tel, "handles_live"), 0);
        assert_eq!(as_int(&tel, "threads_spawned"), 0);
    }
}

#[test]
fn cancellation_fault_injection_fail_fast_reuse_early_return_and_outer_race() {
    let src = r#"
use std::clock
use std::task

fn timed_worker(code: i64) -> Result[i64, i64] ! Async, Clock {
    if code < 0 {
        // Fast failure: first causal error
        clock::sleep_ms(1).await
        return Err(-code)
    }
    if code == 999 {
        // Long sleeper meant to be cancelled
        clock::sleep_ms(500).await
        return Ok(999)
    }
    clock::sleep_ms(code).await
    Ok(code * 10)
}

fn test_fail_fast() -> i64 ! Async, Clock {
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(65536)
    let via_next: i64 = async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 4, timed_worker) {
            Ok(group) => group,
            Err(_) => return -1,
        }
        // Admit 2 long sleepers and 2 failing tasks (first fails at 1ms with Err(42))
        let _ = g.try_spawn(999)
        let _ = g.try_spawn(-42)
        let _ = g.try_spawn(999)
        let _ = g.try_spawn(-77)

        let first_err: i64 = match g.next().await {
            Err(e) => e,
            _ => -10,
        }
        // Group must be failed and reject new admissions with Failed
        let failed_flag: bool = g.is_failed()
        let admit_err: i64 = match g.try_spawn(1) {
            Err(task::SpawnFailed(v)) => v,
            _ => -20,
        }
        // Error was already delivered by next(); drain() reclaims remaining cancelled siblings cleanly.
        let drain_ok: bool = match g.drain().await {
            Ok(0) => true,
            _ => false,
        }
        if first_err == 42 && failed_flag && admit_err == 1 && drain_ok {
            1
        } else {
            -first_err
        }
    }
    // Also verify direct drain().await surfaces the first causal error when not consumed via next().
    let via_drain: i64 = async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 4, timed_worker) {
            Ok(group) => group,
            Err(_) => return -2,
        }
        let _ = g.try_spawn(999)
        let _ = g.try_spawn(-55)
        let _ = g.try_spawn(999)
        match g.drain().await {
            Err(e) => if e == 55 { 1 } else { -e },
            Ok(_) => -30,
        }
    }
    if via_next == 1 && via_drain == 1 { 1 } else { via_next * 100 + via_drain }
}

fn test_cancel_while_parked_and_slot_reuse() -> i64 ! Async, Clock {
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(65536)
    // Wave 1: admit long sleepers, cancel_all, drain
    let w1: i64 = async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 2, timed_worker) {
            Ok(group) => group,
            Err(_) => return -1,
        }
        let _ = g.try_spawn(999)
        let _ = g.try_spawn(999)
        let _ = g.cancel_all()
        match g.try_spawn(5) {
            Err(task::SpawnCancelled(v)) => {
                if v != 5 {
                    let _ = g.drain().await
                    return -2
                }
            },
            _ => {
                let _ = g.drain().await
                return -3
            },
        }
        match g.drain().await {
            Ok(_) => 1,
            Err(_) => -4,
        }
    }
    // Wave 2: reuse same pools immediately; stale timers from wave 1 must not interfere
    let w2: i64 = async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 2, timed_worker) {
            Ok(group) => group,
            Err(_) => return -5,
        }
        let _ = g.try_spawn(2)
        let _ = g.try_spawn(3)
        let mut sum: i64 = 0
        let mut got: i64 = 0
        while got < 2 {
            match g.next().await {
                Ok(Some(v)) => {
                    sum += v
                    got += 1
                },
                _ => { got = 2 },
            }
        }
        let _ = g.drain().await
        sum
    }
    if w1 == 1 && w2 == 50 { 1 } else { 0 }
}

fn test_early_return_teardown() -> Result[i64, i64] ! Async, Clock {
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(65536)
    let v: i64 = async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 2, timed_worker) {
            Ok(group) => group,
            Err(_) => return Err(-1),
        }
        let _ = g.try_spawn(999)
        let _ = g.try_spawn(999)
        // Return early from enclosing function without calling drain():
        // structured teardown must cancel & drain both children cleanly.
        return Ok(7)
    }
    Ok(v)
}

fn blocked_producer() -> i64 ! Async, Clock {
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(65536)
    async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 2, timed_worker) {
            Ok(group) => group,
            Err(_) => return -1,
        }
        let _ = g.try_spawn(999)
        let _ = g.try_spawn(999)
        // Block waiting for space while both slots sleep for 500ms; outer race cancels us at 5ms.
        let _ = g.reserve().await
        let _ = g.drain().await
        10
    }
}

fn quick_timer() -> i64 ! Async, Clock {
    clock::sleep_ms(5).await
    100
}

fn test_outer_race_cancels_blocked_producer() -> i64 ! Async, Clock {
    let mut outer = TaskPool::fixed(2)
    async scope(mut outer) |s| {
        let a = s.spawn(blocked_producer())
        let b = s.spawn(quick_timer())
        s.race(a, b).await
    }
}

fn main() -> i64 ! Async, Clock, IO {
    let a: i64 = test_fail_fast().await
    let b: i64 = test_cancel_while_parked_and_slot_reuse().await
    let c: i64 = match test_early_return_teardown().await {
        Ok(v) => v,
        Err(_) => 0,
    }
    let d: i64 = test_outer_race_cancels_blocked_producer().await
    println(a + b + c + d)
    0
}
"#;

    let dir = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (out, tel) = run_native_with_telemetry(&dir, "cancel_faults", src, backend);
        // 1 + 1 + 7 + 100 = 109
        assert_eq!(out.trim(), "109", "backend={backend}");
        assert!(as_bool(&tel, "reconciled"), "backend={backend}: {tel:?}");
        assert_eq!(as_int(&tel, "live_tasks"), 0);
        assert_eq!(as_int(&tel, "live_scopes"), 0);
        assert_eq!(as_int(&tel, "handles_live"), 0);
        assert_eq!(as_int(&tel, "outstanding_io_current"), 0);
        assert_eq!(as_int(&tel, "threads_spawned"), 0);
        assert!(as_int(&tel, "cancellations_requested") >= 6);
        assert_eq!(
            as_int(&tel, "cancellations_requested"),
            as_int(&tel, "cancellations_acked")
        );
    }
}

#[test]
fn tcp_single_owner_connection_handoff_mixed_slow_and_fast_peers() {
    let src = r#"
use std::net
use std::task

struct EchoCtx {
    reply_delta: i64,
}

fn handle_conn(ctx: EchoCtx, move stream: net::TcpStream) -> Result[i64, i64] ! Async, Net {
    let mut st = stream
    pool buf_pool = StackPool::fixed(4096)
    let mut buf = match Bytes::try_alloc(mut buf_pool, 16, 0) {
        Ok(b) => b,
        Err(_) => {
            let _ = net::close_stream(move st)
            return Err(1)
        },
    }
    let n: i64 = match st.receive(mut buf, 5000).await {
        Ok(k) => k,
        Err(_) => {
            let _ = net::close_stream(move st)
            return Err(2)
        },
    }
    if n <= 0 {
        let _ = net::close_stream(move st)
        return Ok(0)
    }
    let first: i64 = (buf[0] as i64) + ctx.reply_delta
    let mut reply = match Bytes::try_alloc(mut buf_pool, 1, (first & 255) as u8) {
        Ok(b) => b,
        Err(_) => {
            let _ = net::close_stream(move st)
            return Err(3)
        },
    }
    let _ = st.send_all(reply, 5000).await
    let _ = net::close_stream(move st)
    Ok(n)
}

fn main() -> i64 ! Async, Net, IO {
    pool lp = StackPool::fixed(2048)
    let mut listener = match net::listen(mut lp, "127.0.0.1:0") {
        Ok(l) => l,
        Err(_) => return 1,
    }
    let mut abuf = match Bytes::try_alloc(mut lp, 64, 0) {
        Ok(b) => b,
        Err(_) => {
            let _ = listener.close()
            return 2
        },
    }
    let alen: i64 = match net::listener_addr(listener, mut abuf) {
        Ok(n) => n,
        Err(_) => {
            let _ = listener.close()
            return 3
        },
    }
    let aview = match core::view(abuf, 0, alen) {
        Some(v) => v,
        None => {
            let _ = listener.close()
            return 4
        },
    }
    let addr_str = match Str::from_bytes(mut lp, aview) {
        Ok(s) => s,
        Err(_) => {
            let _ = listener.close()
            return 5
        },
    }
    println(addr_str)

    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(131072)
    pool accept_pool = StackPool::fixed(4096)
    let ctx: EchoCtx = EchoCtx { reply_delta: 1 }

    // Capacity 2: slow peer 1 stalls on read while fast peer 1 completes concurrently,
    // slow peer 2 fills slot 1, peer 4 is refused and closed without leak, then peer 2 finishes
    // and slow peer 1 is cancelled cleanly!
    let completed: i64 = async scope(mut tasks) |s| {
        let mut g = match s.group_with(mut frames, 2, ctx, handle_conn) {
            Ok(group) => group,
            Err(_) => return -1,
        }

        let mut fast_done: i64 = 0
        let mut refused_ok: i64 = 0
        let mut accepted: i64 = 0
        while accepted < 4 {
            let stream = match listener.accept(mut accept_pool, 5000).await {
                Ok(st) => st,
                Err(_) => break,
            }
            // Reclaim any slots that completed while waiting in accept().await.
            let mut more: bool = true
            while more {
                match g.try_next() {
                    Ok(Some(_)) => { fast_done += 1 },
                    _ => { more = false },
                }
            }
            accepted += 1
            match g.try_spawn(move stream) {
                Ok(_) => {},
                Err(task::SpawnFull(rejected)) => {
                    let _ = net::close_stream(move rejected)
                    refused_ok += 1
                },
                Err(task::SpawnDrainRequired(rejected)) => {
                    let _ = net::close_stream(move rejected)
                },
                Err(task::SpawnClosed(rejected)) => {
                    let _ = net::close_stream(move rejected)
                },
                Err(task::SpawnFailed(rejected)) => {
                    let _ = net::close_stream(move rejected)
                },
                Err(task::SpawnCancelled(rejected)) => {
                    let _ = net::close_stream(move rejected)
                },
                Err(task::SpawnBudgetExceeded(rejected)) => {
                    let _ = net::close_stream(move rejected)
                },
            }
        }
        while fast_done < 2 {
            match g.next().await {
                Ok(Some(_)) => { fast_done += 1 },
                _ => break,
            }
        }
        let _ = g.cancel_all()
        let _ = g.drain().await
        fast_done * 10 + refused_ok
    }
    let _ = listener.close()
    println(completed)
    0
}
"#;

    let dir = NativeScratch::create().unwrap();
    let file = dir.join("tcp_handoff.tr");
    fs::write(&file, src).unwrap();
    let exe = dir
        .join("tcp_handoff_bin")
        .with_extension(std::env::consts::EXE_EXTENSION);
    let build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", dir.join("cache"))
        .args(["build", "--bin", "--backend", "cranelift", "-o"])
        .arg(&exe)
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "build failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let tel_path = dir.join("tcp_handoff_tel.json");
    let mut child = Command::new(&exe)
        .env("TROUT_TELEMETRY_OUT", &tel_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdout = child.stdout.take().unwrap();
    let mut addr_buf = Vec::new();
    let mut byte = [0u8; 1];
    while stdout.read_exact(&mut byte).is_ok() {
        if byte[0] == b'\n' {
            break;
        }
        addr_buf.push(byte[0]);
    }
    let addr = String::from_utf8(addr_buf).unwrap().trim().to_owned();
    assert!(addr.starts_with("127.0.0.1:"), "unexpected addr: {addr}");

    // 1. Slow peer connects and sends nothing (occupies slot 0)
    let slow_peer = TcpStream::connect(&addr).unwrap();
    thread::sleep(Duration::from_millis(20));

    // 2. Fast peer 1 connects, sends 'A' (65), expects 'B' (66) while slow peer is stalled!
    let t0 = Instant::now();
    let mut fast1 = TcpStream::connect(&addr).unwrap();
    fast1
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    fast1.write_all(b"A").unwrap();
    let mut reply1 = [0u8; 16];
    let n1 = fast1.read(&mut reply1).unwrap();
    assert!(
        n1 >= 1 && reply1[0] == b'B',
        "fast1 got {:?}",
        &reply1[..n1]
    );
    drop(fast1);

    // 3. Slow peer 2 occupies slot 1 so group (cap=2) is full, then peer 4 is refused & closed!
    let mut slow_peer2 = TcpStream::connect(&addr).unwrap();
    thread::sleep(Duration::from_millis(20));
    let mut refused_peer = TcpStream::connect(&addr).unwrap();
    refused_peer
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut eof_buf = [0u8; 4];
    let eof_n = refused_peer.read(&mut eof_buf).unwrap_or(0);
    assert_eq!(eof_n, 0, "refused peer should be closed immediately");
    drop(refused_peer);

    // Now unblock slow_peer2 so fast_done reaches 2, letting server cancel slow_peer!
    slow_peer2
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    slow_peer2.write_all(b"C").unwrap();
    let mut reply2 = [0u8; 16];
    let n2 = slow_peer2.read(&mut reply2).unwrap();
    assert!(
        n2 >= 1 && reply2[0] == b'D',
        "fast2 got {:?}",
        &reply2[..n2]
    );
    drop(slow_peer2);

    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    let status = child.wait().unwrap();
    drop(slow_peer);

    assert!(status.success(), "server exited {status:?}");
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "fast peers stalled behind slow peer"
    );
    // fast_done=2, refused_ok=1 => 21
    assert_eq!(rest.trim(), "21");

    let tel = parse_obj(&fs::read_to_string(&tel_path).unwrap());
    assert!(as_bool(&tel, "reconciled"), "{tel:?}");
    assert_eq!(
        as_int(&tel, "handles_live"),
        0,
        "no leaked TcpStream/listener handles"
    );
    assert_eq!(as_int(&tel, "live_tasks"), 0);
    assert_eq!(as_int(&tel, "live_scopes"), 0);
    assert_eq!(as_int(&tel, "threads_spawned"), 0);
}

#[test]
fn sim_test_determinism_and_telemetry_separation() {
    let src = r#"
use std::clock
use std::task

fn sim_worker(x: i64) -> Result[i64, i64] ! Async, Clock {
    clock::sleep_ms((x % 4) + 1).await
    Ok(x * 3)
}

@sim_test(42)
fn deterministic_dynamic_group() ! Async, Clock {
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(65536)
    let total: i64 = async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 4, sim_worker) {
            Ok(group) => group,
            Err(_) => return -1,
        }
        let mut sum: i64 = 0
        let mut i: i64 = 1
        while i <= 12 {
            match g.try_spawn(i) {
                Ok(_) => { i += 1 },
                Err(task::SpawnFull(_)) => {
                    match g.next().await {
                        Ok(Some(v)) => { sum += v },
                        _ => break,
                    }
                },
                Err(_) => break,
            }
        }
        let _ = g.close()
        let mut draining: bool = true
        while draining {
            match g.next().await {
                Ok(Some(v)) => { sum += v },
                _ => { draining = false },
            }
        }
        let _ = g.drain().await
        sum
    }
    assert_eq(total, 234)
}
"#;

    let dir = NativeScratch::create().unwrap();
    let file = dir.join("sim_group.tr");
    fs::write(&file, src).unwrap();

    let run_sim = |tel_path: Option<&Path>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_trout"));
        cmd.env("TROUT_CACHE_DIR", dir.join("cache"))
            .args([
                "test",
                "--json",
                "--trace",
                "--backend",
                "cranelift",
                "--seed",
                "42",
            ])
            .arg(&file);
        if let Some(p) = tel_path {
            cmd.env("TROUT_TELEMETRY_OUT", p);
        } else {
            cmd.env_remove("TROUT_TELEMETRY_OUT");
        }
        cmd.output().unwrap()
    };

    let run1 = run_sim(None);
    assert!(run1.status.success(), "{run1:?}");
    let tel_path = dir.join("sim_group_tel.json");
    let run2 = run_sim(Some(&tel_path));
    assert!(run2.status.success(), "{run2:?}");

    let r1 = parse_obj(std::str::from_utf8(&run1.stdout).unwrap());
    let r2 = parse_obj(std::str::from_utf8(&run2.stdout).unwrap());
    let extract = |r: &BTreeMap<String, JsonVal>| {
        let JsonVal::Array(tests) = &r["tests"] else {
            panic!("missing tests")
        };
        tests
            .iter()
            .map(|t| {
                let JsonVal::Object(m) = t else {
                    panic!("test obj")
                };
                (
                    as_str(m, "name").to_owned(),
                    as_str(m, "status").to_owned(),
                    as_int(m, "elapsed_virtual_ms"),
                    m["trace"].to_pretty_string(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        extract(&r1),
        extract(&r2),
        "same-seed sim trace must be identical"
    );

    let tel = parse_obj(&fs::read_to_string(&tel_path).unwrap());
    assert_eq!(as_str(&tel, "time_domain"), "sim");
    assert!(as_bool(&tel, "reconciled"), "{tel:?}");
    assert_eq!(as_int(&tel, "tasks_admitted"), 12);
    assert_eq!(as_int(&tel, "tasks_completed"), 12);
    assert_eq!(as_int(&tel, "slots_reclaimed"), 12);
    assert_eq!(as_int(&tel, "live_tasks"), 0);
    assert_eq!(as_int(&tel, "handles_live"), 0);
    let JsonVal::Object(wall) = &tel["wall_time"] else {
        panic!("missing wall_time")
    };
    assert_eq!(as_int(wall, "elapsed_ns"), 0);
    let JsonVal::Object(sim) = &tel["sim_time"] else {
        panic!("missing sim_time")
    };
    assert!(as_int(sim, "elapsed_ns") > 0);
}

#[test]
fn wasm_emits_valid_ir_for_dynamic_task_group() {
    let src = r#"
use std::task

fn worker(x: i64) -> Result[i64, i64] {
    Ok(x + 1)
}

fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(65536)
    async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 4, worker) {
            Ok(group) => group,
            Err(_) => return -1,
        }
        let _ = g.try_spawn(41)
        let res: i64 = match g.next().await {
            Ok(Some(v)) => v,
            _ => -2,
        }
        let _ = g.drain().await
        res
    }
}
"#;

    let dir = NativeScratch::create().unwrap();
    let file = dir.join("wasm_group.tr");
    fs::write(&file, src).unwrap();

    for target in ["wasm32-wasip1", "wasm32-unknown-unknown"] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .env("TROUT_CACHE_DIR", dir.join("cache"))
            .args(["build", "--target", target, "--emit-ir"])
            .arg(&file)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "wasm emit-ir ({target}) failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let ir = String::from_utf8(out.stdout).unwrap();
        assert!(ir.contains(&format!("target triple = \"{target}\"")));
        // Confirm ONE reusable poll function is emitted (no capacity unrolling)
        assert!(ir.contains("__trout_tg_poll_0"), "missing reusable poll fn");
        assert!(
            !ir.contains("__trout_tg_poll_1"),
            "unexpected unrolled poll fn"
        );
    }
}

#[test]
fn compile_fail_negative_ownership_linearity_and_effect_cases() {
    let dir = NativeScratch::create().unwrap();

    // 1. Escaping borrowed view (Str) in input
    assert_check_fails(
        &dir,
        "cf_escaping_str_input",
        r#"
use std::task

fn bad_worker(s: Str) -> Result[i64, i64] {
    Ok(0)
}

fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| {
        let _ = s.group(mut frames, 2, bad_worker)
        0
    }
}
"#,
        "borrowed view `Str`",
    );

    // 2. Escaping borrowed view (Bytes) in output
    assert_check_fails(
        &dir,
        "cf_escaping_bytes_output",
        r#"
use std::task

fn bad_out(x: i64) -> Result[Bytes, i64] {
    Err(x)
}

fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| {
        let _ = s.group(mut frames, 2, bad_out)
        0
    }
}
"#,
        "cannot contain pools, views, or handles",
    );

    // 3. Shared mutable @stack pool passed to worker
    assert_check_fails(
        &dir,
        "cf_shared_pool_param",
        r#"
use std::task

fn bad_pool(mut p: @stack) -> Result[i64, i64] {
    Ok(0)
}

fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| {
        let _ = s.group(mut frames, 2, bad_pool)
        0
    }
}
"#,
        "shared `@stack` pool",
    );

    // 4. Implicit outer variable capture in closure worker
    assert_check_fails(
        &dir,
        "cf_closure_capture",
        r#"
use std::task

fn main() -> i64 ! Async {
    let secret: i64 = 7
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| {
        let _ = s.group[i64](mut frames, 2, |x| Ok(x + secret))
        0
    }
}
"#,
        "cannot capture outer binding `secret`",
    );

    // 5. Listener capture (TcpListener) passed to worker
    assert_check_fails(
        &dir,
        "cf_listener_input",
        r#"
use std::net
use std::task

fn bad_listener(move l: net::TcpListener) -> Result[i64, i64] ! Net {
    let _ = l.close()
    Ok(0)
}

fn main() -> i64 ! Async, Net {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(4096)
    async scope(mut tasks) |s| {
        let _ = s.group(mut frames, 2, bad_listener)
        0
    }
}
"#,
        "cannot capture or receive listener/socket",
    );

    // 6. Repeated move of TcpStream
    assert_check_fails(
        &dir,
        "cf_repeated_move_stream",
        r#"
use std::net
use std::task

fn conn_worker(move st: net::TcpStream) -> Result[i64, i64] ! Net {
    let _ = net::close_stream(move st)
    Ok(0)
}

fn main() -> i64 ! Async, Net {
    pool lp = StackPool::fixed(2048)
    let mut l = match net::listen(mut lp, "127.0.0.1:0") {
        Ok(x) => x,
        Err(_) => return 1,
    }
    let st = match l.accept(mut lp, 1000).await {
        Ok(s) => s,
        Err(_) => {
            let _ = l.close()
            return 1
        },
    }
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(65536)
    let _ = async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 2, conn_worker) {
            Ok(gr) => gr,
            Err(_) => return 0,
        }
        let _ = g.try_spawn(move st)
        let _ = g.try_spawn(move st)
        let _ = g.drain().await
        0
    }
    let _ = l.close()
    0
}
"#,
        "use after move",
    );

    // 7. Missing host effect (worker uses ! Clock omitted from caller)
    assert_check_fails(
        &dir,
        "cf_missing_effect",
        r#"
use std::clock
use std::task

fn sleepy(x: i64) -> Result[i64, i64] ! Async, Clock {
    clock::sleep_ms(1).await
    Ok(x)
}

fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(65536)
    async scope(mut tasks) |s| {
        let _ = s.group(mut frames, 2, sleepy)
        0
    }
}
"#,
        "Clock",
    );

    // 8. Returning TaskGroup out of async scope (region escape)
    let escape_src = r#"
use std::task

fn worker(x: i64) -> Result[i64, i64] {
    Ok(x)
}

fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(2)
    pool frames = StackPool::fixed(65536)
    let escaped = async scope(mut tasks) |s| {
        s.group(mut frames, 2, worker)
    }
    match escaped {
        Ok(mut g) => {
            let _ = g.drain().await
            0
        },
        Err(_) => 1,
    }
}
"#;
    let escape_file = dir.join("cf_escape_group.tr");
    fs::write(&escape_file, escape_src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", dir.join("cache"))
        .args(["build", "--bin", "--backend", "cranelift", "-o"])
        .arg(dir.join("cf_escape_group_bin"))
        .arg(&escape_file)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "expected returning TaskGroup out of async scope to fail"
    );

    // 9. Mixing s.group with s.spawn in the same async scope
    let mix_src = r#"
use std::task

fn worker(x: i64) -> Result[i64, i64] {
    Ok(x)
}

fn plain() -> i64 {
    1
}

fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(65536)
    async scope(mut tasks) |s| {
        let _ = s.group(mut frames, 2, worker)
        let _ = s.spawn(plain())
        0
    }
}
"#;
    let mix_file = dir.join("cf_mix_group_spawn.tr");
    fs::write(&mix_file, mix_src).unwrap();
    let mix_out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", dir.join("cache"))
        .args(["build", "--bin", "--backend", "cranelift", "-o"])
        .arg(dir.join("cf_mix_bin"))
        .arg(&mix_file)
        .output()
        .unwrap();
    assert!(
        !mix_out.status.success(),
        "expected mixing s.group with s.spawn in same async scope to fail"
    );
}
