//! End-to-end integration, multicore overlap, 100k bounded reuse, backpressure/fail-fast,
//! mixed timer+TCP+executor reactor wakeup, deterministic `@sim_test`, Wasm32 IR, and
//! dead-stripping conformance tests for the opt-in persistent multithreaded executor (#234).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use trout_core::JsonVal;
use trout_llvm::NativeScratch;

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

#[test]
fn lazy_startup_config_validation_and_repeated_lifecycle() {
    let src = r#"
use std::task

fn main() -> i64 ! Thread, IO {
    pool ep = StackPool::fixed(16384)
    // Invalid configs must fail cleanly before spawning any threads.
    let bad1 = match task::executor_start(mut ep, task::ExecutorConfig { workers: 0, queue_capacity: 8 }) {
        Err(task::ExecInvalidConfig) => 1,
        _ => 0,
    }
    let bad2 = match task::executor_start(mut ep, task::ExecutorConfig { workers: 257, queue_capacity: 8 }) {
        Err(task::ExecInvalidConfig) => 1,
        _ => 0,
    }
    let bad3 = match task::executor_start(mut ep, task::ExecutorConfig { workers: 2, queue_capacity: 0 }) {
        Err(task::ExecInvalidConfig) => 1,
        _ => 0,
    }
    let bad4 = match task::executor_start(mut ep, task::ExecutorConfig { workers: 2, queue_capacity: 65537 }) {
        Err(task::ExecInvalidConfig) => 1,
        _ => 0,
    }
    if bad1 + bad2 + bad3 + bad4 != 4 {
        return 1
    }

    // Repeated lazy startup / warm_up / shutdown lifecycle must join every worker cleanly.
    let mut round: i64 = 0
    while round < 6 {
        let exec = match task::executor_start(mut ep, task::ExecutorConfig { workers: 2, queue_capacity: 16 }) {
            Ok(e) => e,
            Err(_) => return 2,
        }
        // Strictly lazy: 0 active workers before warm_up or first submission.
        if exec.active_workers() != 0 || exec.workers() != 2 || exec.queue_capacity() != 16 {
            let _ = exec.shutdown()
            return 3
        }
        if round % 2 == 0 {
            match exec.warm_up() {
                Ok(true) => {},
                _ => {
                    let _ = exec.shutdown()
                    return 4
                },
            }
            if exec.active_workers() != 2 {
                let _ = exec.shutdown()
                return 5
            }
        }
        match exec.shutdown() {
            Ok(true) => {},
            _ => return 6,
        }
        round = round + 1
    }
    println(1234)
    0
}
"#;
    let scratch = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (stdout, tel) = run_native_with_telemetry(&scratch, "lifecycle", src, backend);
        assert_eq!(stdout.trim(), "1234", "{backend}");
        // Only the 3 even rounds called warm_up() (2 workers each = 6 total); odd rounds spawned 0!
        assert_eq!(as_int(&tel, "threads_spawned"), 6, "{backend}: {tel:?}");
        assert_eq!(as_int(&tel, "threads_live"), 0, "{backend}: {tel:?}");
        assert_eq!(as_int(&tel, "threads_peak"), 2, "{backend}: {tel:?}");
    }
}

#[test]
fn multicore_overlap_barrier_and_atomic_sync_on_cranelift_and_llvm() {
    let src = r#"
use std::task
use std::thread

struct SyncCtx {
    gate: thread::Barrier,
    hits: thread::AtomicI64,
}

fn parallel_worker(ctx: SyncCtx, x: i64) -> Result[i64, i64] ! Thread {
    // Both jobs must arrive at the 2-party barrier simultaneously — impossible on 1 thread!
    let _ = ctx.gate.wait()
    let _ = ctx.hits.fetch_add(1)
    Ok(x * x + 1)
}

fn main() -> i64 ! Async, Thread, IO {
    pool ep = StackPool::fixed(8192)
    let exec = match task::executor_start(mut ep, task::ExecutorConfig { workers: 2, queue_capacity: 16 }) {
        Ok(e) => e,
        Err(_) => return 1,
    }
    let gate = match thread::barrier(mut ep, 2) {
        Ok(b) => b,
        Err(_) => {
            let _ = exec.shutdown()
            return 2
        }
    }
    let hits = match thread::atomic_i64(mut ep, 0) {
        Ok(a) => a,
        Err(_) => {
            let _ = exec.shutdown()
            return 3
        }
    }
    let ctx = SyncCtx { gate: gate, hits: hits }
    let mut tasks = TaskPool::fixed(8)
    pool frames = StackPool::fixed(16384)
    let sum = async scope(mut tasks) |s| {
        let mut g = match s.group_with_on(mut frames, 4, exec, ctx, parallel_worker) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let _ = g.try_spawn(3)
        let _ = g.try_spawn(5)
        let _ = g.close()
        let mut total: i64 = 0
        while true {
            match g.next().await {
                Ok(Some(v)) => { total = total + v },
                Ok(None) => break,
                Err(_) => return -2,
            }
        }
        total
    }
    let count = match hits.load() {
        Ok(v) => v,
        Err(_) => -1,
    }
    let _ = exec.shutdown()
    if sum != 36 || count != 2 {
        return 4
    }
    println(sum)
    0
}
"#;
    let scratch = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (stdout, tel) = run_native_with_telemetry(&scratch, "overlap", src, backend);
        assert_eq!(stdout.trim(), "36", "{backend}");
        assert_eq!(as_int(&tel, "threads_spawned"), 2, "{backend}: {tel:?}");
        assert_eq!(as_int(&tel, "threads_peak"), 2, "{backend}: {tel:?}");
        assert_eq!(as_int(&tel, "threads_live"), 0, "{backend}: {tel:?}");
        assert_eq!(
            as_int(&tel, "executor_jobs_submitted"),
            2,
            "{backend}: {tel:?}"
        );
        assert_eq!(
            as_int(&tel, "executor_jobs_completed"),
            2,
            "{backend}: {tel:?}"
        );
        assert!(as_bool(&tel, "reconciled"), "{backend}: {tel:?}");
    }
}

#[test]
fn hundred_thousand_bounded_submissions_reuse_two_persistent_workers() {
    let src = r#"
use std::task

fn mix(x: i64) -> Result[i64, i64] {
    Ok(x * 3 + 1)
}

fn main() -> i64 ! Async, Thread, IO {
    pool ep = StackPool::fixed(8192)
    let exec = match task::executor_start(mut ep, task::ExecutorConfig { workers: 2, queue_capacity: 256 }) {
        Ok(e) => e,
        Err(_) => return 1,
    }
    let mut tasks = TaskPool::fixed(128)
    pool frames = StackPool::fixed(65536)
    let total = async scope(mut tasks) |s| {
        let mut g = match s.group_on(mut frames, 64, exec, mix) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let n: i64 = 100000
        let mut sent: i64 = 0
        let mut sum: i64 = 0
        while sent < n {
            match g.try_spawn(sent) {
                Ok(_) => { sent = sent + 1 },
                Err(task::SpawnFull(_)) => {
                    match g.next().await {
                        Ok(Some(v)) => { sum = sum + v },
                        Ok(None) => {},
                        Err(_) => return -2,
                    }
                },
                Err(task::SpawnDrainRequired(_)) => {
                    match g.next().await {
                        Ok(Some(v)) => { sum = sum + v },
                        Ok(None) => {},
                        Err(_) => return -2,
                    }
                },
                Err(_) => return -3,
            }
        }
        let _ = g.close()
        while true {
            match g.next().await {
                Ok(Some(v)) => { sum = sum + v },
                Ok(None) => break,
                Err(_) => return -4,
            }
        }
        sum
    }
    let done = exec.completed()
    let _ = exec.shutdown()
    // sum_{i=0}^{99999} (3*i + 1) = 3 * 99999 * 100000 / 2 + 100000 = 14999950000
    if total != 14999950000 || done != 100000 {
        return 2
    }
    println(total)
    0
}
"#;
    let scratch = NativeScratch::create().unwrap();
    let (stdout, tel) = run_native_with_telemetry(&scratch, "scale100k", src, "llvm");
    assert_eq!(stdout.trim(), "14999950000");
    // Proves persistent worker reuse: 100,000 tasks ran on EXACTLY 2 OS threads!
    assert_eq!(as_int(&tel, "threads_spawned"), 2, "{tel:?}");
    assert_eq!(as_int(&tel, "threads_peak"), 2, "{tel:?}");
    assert_eq!(as_int(&tel, "threads_live"), 0, "{tel:?}");
    assert_eq!(as_int(&tel, "tasks_admitted"), 100_000, "{tel:?}");
    assert_eq!(as_int(&tel, "tasks_completed"), 100_000, "{tel:?}");
    assert_eq!(as_int(&tel, "executor_jobs_submitted"), 100_000, "{tel:?}");
    assert_eq!(as_int(&tel, "executor_jobs_completed"), 100_000, "{tel:?}");
    assert!(as_bool(&tel, "reconciled"), "{tel:?}");
}

#[test]
fn queue_full_backpressure_and_fail_fast_cancellation_preserve_safety() {
    let src = r#"
use std::task
use std::thread

struct FailCtx {
    ready_count: thread::AtomicI64,
    gate: thread::Semaphore,
    done_flag: thread::AtomicI64,
}

fn gated_or_fail(ctx: FailCtx, x: i64) -> Result[i64, i64] ! Thread {
    if x < 0 {
        return Err(0 - x)
    }
    if x <= 2 {
        let _ = ctx.ready_count.fetch_add(1)
        let _ = ctx.gate.acquire()
    }
    let mut acc: i64 = x
    let mut i: i64 = 0
    while i < 4000 {
        acc = (acc * 1664525 + 1013904223) % 2147483647
        i = i + 1
    }
    let _ = ctx.done_flag.fetch_add(1)
    Ok(acc)
}

fn main() -> i64 ! Async, Thread, IO {
    pool ep = StackPool::fixed(8192)
    // Tiny bounded queue_capacity = 2 with 2 workers to test queue-full backpressure + fail-fast.
    let exec = match task::executor_start(mut ep, task::ExecutorConfig { workers: 2, queue_capacity: 2 }) {
        Ok(e) => e,
        Err(_) => return 1,
    }
    let ready_count = match thread::atomic_i64(mut ep, 0) {
        Ok(a) => a,
        Err(_) => {
            let _ = exec.shutdown()
            return 2
        }
    }
    let gate = match thread::semaphore(mut ep, 0) {
        Ok(s) => s,
        Err(_) => {
            let _ = exec.shutdown()
            return 2
        }
    }
    let done_flag = match thread::atomic_i64(mut ep, 0) {
        Ok(a) => a,
        Err(_) => {
            let _ = exec.shutdown()
            return 2
        }
    }
    let ctx = FailCtx { ready_count: ready_count, gate: gate, done_flag: done_flag }
    let mut tasks = TaskPool::fixed(16)
    pool frames = StackPool::fixed(32768)

    // 1. Deterministically saturate both workers and queue_capacity = 2 so the 5th try_spawn
    //    must return Err(SpawnFull(5)), then release the gate and trigger fail-fast with -77.
    let err_seen = async scope(mut tasks) |s| {
        let mut g = match s.group_with_on(mut frames, 8, exec, ctx, gated_or_fail) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        if match g.try_spawn(1) { Ok(_) => false, Err(_) => true } {
            return -2
        }
        if match g.try_spawn(2) { Ok(_) => false, Err(_) => true } {
            return -3
        }
        // Wait until both workers have dequeued jobs 1 & 2 and are blocked on `gate`.
        while true {
            match ready_count.load() {
                Ok(n) => if n >= 2 { break },
                Err(_) => break,
            }
            let _ = thread::yield_now()
        }
        // Fill the bounded queue (queue_capacity = 2).
        if match g.try_spawn(3) { Ok(_) => false, Err(_) => true } {
            let _ = gate.release()
            let _ = gate.release()
            return -4
        }
        if match g.try_spawn(4) { Ok(_) => false, Err(_) => true } {
            let _ = gate.release()
            let _ = gate.release()
            return -5
        }
        // 5th submission MUST be rejected with SpawnFull(5) without spawning threads.
        let rejected_returned_val: i64 = match g.try_spawn(5) {
            Err(task::SpawnFull(v)) => if v == 5 { 1 } else { 0 },
            _ => 0,
        }
        // Release the 2 running workers so the queue drains and fail-fast can complete cleanly.
        let _ = gate.release()
        let _ = gate.release()
        // Group capacity is 8 with only 4 slots occupied, so blocking spawn(-77).await waits
        // for queue space if needed and must succeed.
        match g.spawn(-77).await {
            Ok(_) => {},
            Err(_) => return -6,
        }
        let _ = g.close()
        let mut got_err: i64 = 0
        while true {
            match g.next().await {
                Ok(Some(_)) => {},
                Ok(None) => break,
                Err(e) => {
                    got_err = e
                    break
                },
            }
        }
        got_err * 100 + rejected_returned_val
    }
    let _ = exec.shutdown()
    // First causal error MUST be 77 and SpawnFull(5) MUST have been observed (7701).
    if err_seen != 7701 {
        return 3
    }
    println(77)
    0
}
"#;
    let scratch = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (stdout, tel) = run_native_with_telemetry(&scratch, "failfast", src, backend);
        assert_eq!(stdout.trim(), "77", "{backend}");
        assert_eq!(as_int(&tel, "threads_spawned"), 2, "{backend}: {tel:?}");
        assert_eq!(as_int(&tel, "threads_live"), 0, "{backend}: {tel:?}");
        assert!(
            as_int(&tel, "executor_queue_full") >= 1,
            "{backend}: {tel:?}"
        );
        assert_eq!(
            as_int(&tel, "premature_reclaim_rejections"),
            0,
            "{backend}: {tel:?}"
        );
        assert!(as_bool(&tel, "reconciled"), "{backend}: {tel:?}");
    }
}

#[test]
fn mixed_workload_executor_with_owner_timers_and_loopback_tcp_io() {
    let src = r#"
use std::clock
use std::net
use std::task

fn cpu_work(x: i64) -> Result[i64, i64] {
    let mut acc: i64 = x
    let mut i: i64 = 0
    while i < 8000 {
        acc = (acc * 1103515245 + 12345) % 2147483647
        i = i + 1
    }
    Ok(acc % 1000)
}

fn tcp_roundtrip() -> Result[i64, i64] ! Async, Net, Clock {
    pool np = StackPool::fixed(8192)
    let mut listener = match net::listen(mut np, "127.0.0.1:0") {
        Ok(l) => l,
        Err(_) => return Err(-10),
    }
    let mut abuf = match Bytes::try_alloc(mut np, 64, 0) {
        Ok(b) => b,
        Err(_) => {
            let _ = net::close_listener(move listener)
            return Err(-11)
        }
    }
    let an = match net::listener_addr(listener, mut abuf) {
        Ok(n) => n,
        Err(_) => {
            let _ = net::close_listener(move listener)
            return Err(-12)
        }
    }
    let abytes = match core::view(abuf, 0, an) {
        Some(b) => b,
        None => {
            let _ = net::close_listener(move listener)
            return Err(-13)
        }
    }
    let addr = match Str::from_bytes(mut np, abytes) {
        Ok(a) => a,
        Err(_) => {
            let _ = net::close_listener(move listener)
            return Err(-14)
        }
    }
    let _ = clock::sleep_ms(5).await
    let mut client = match net::connect(mut np, addr, 2000).await {
        Ok(c) => c,
        Err(_) => {
            let _ = net::close_listener(move listener)
            return Err(-15)
        }
    }
    let mut server = match net::accept(mut np, mut listener, 2000).await {
        Ok(s) => s,
        Err(_) => {
            let _ = net::close_stream(move client)
            let _ = net::close_listener(move listener)
            return Err(-16)
        }
    }
    let payload = match Bytes::try_alloc(mut np, 4, 65) {
        Ok(b) => b,
        Err(_) => {
            let _ = net::close_stream(move client)
            let _ = net::close_stream(move server)
            let _ = net::close_listener(move listener)
            return Err(-17)
        }
    }
    let sent = match net::send(mut client, payload, 2000).await {
        Ok(k) => k,
        Err(_) => {
            let _ = net::close_stream(move client)
            let _ = net::close_stream(move server)
            let _ = net::close_listener(move listener)
            return Err(-18)
        }
    }
    let mut rbuf = match Bytes::try_alloc(mut np, 16, 0) {
        Ok(b) => b,
        Err(_) => {
            let _ = net::close_stream(move client)
            let _ = net::close_stream(move server)
            let _ = net::close_listener(move listener)
            return Err(-19)
        }
    }
    let recvd = match net::receive(mut server, mut rbuf, 2000).await {
        Ok(k) => k,
        Err(_) => {
            let _ = net::close_stream(move client)
            let _ = net::close_stream(move server)
            let _ = net::close_listener(move listener)
            return Err(-20)
        }
    }
    let _ = net::close_stream(move client)
    let _ = net::close_stream(move server)
    let _ = net::close_listener(move listener)
    Ok(sent + recvd)
}

fn cpu_batch(exec: task::Executor) -> Result[i64, i64] ! Async, Thread {
    let mut inner_tasks = TaskPool::fixed(16)
    pool frames = StackPool::fixed(32768)
    async scope(mut inner_tasks) |gs| {
        let mut g = match gs.group_on(mut frames, 8, exec, cpu_work) {
            Ok(gr) => gr,
            Err(_) => return Err(-100),
        }
        let mut i: i64 = 1
        let mut count: i64 = 0
        while i <= 16 {
            match g.try_spawn(i) {
                Ok(_) => { i = i + 1 },
                Err(_) => {
                    match g.next().await {
                        Ok(Some(_)) => { count = count + 1 },
                        _ => return Err(-101),
                    }
                },
            }
        }
        let _ = g.close()
        while true {
            match g.next().await {
                Ok(Some(_)) => { count = count + 1 },
                Ok(None) => break,
                Err(_) => return Err(-102),
            }
        }
        Ok(count)
    }
}

fn main() -> i64 ! Async, Net, Clock, Thread, IO {
    pool ep = StackPool::fixed(8192)
    let exec = match task::executor_start(mut ep, task::ExecutorConfig { workers: 2, queue_capacity: 64 }) {
        Ok(e) => e,
        Err(_) => return 1,
    }
    let mut outer = TaskPool::fixed(4)
    let joined = async scope(mut outer) |s| {
        let io_branch = s.spawn(tcp_roundtrip())
        let cpu_branch = s.spawn(cpu_batch(exec))
        s.try_join(io_branch, cpu_branch).await
    }
    let combined = match joined {
        Ok((io_n, cpu_n)) => io_n * 100 + cpu_n,
        Err(e) => e,
    }
    let _ = exec.shutdown()
    // io_n = 4 + 4 = 8; cpu_n = 16 -> 816
    if combined != 816 {
        return 2
    }
    println(combined)
    0
}
"#;
    let scratch = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (stdout, tel) = run_native_with_telemetry(&scratch, "mixed_io", src, backend);
        assert_eq!(stdout.trim(), "816", "{backend}");
        assert_eq!(as_int(&tel, "threads_spawned"), 2, "{backend}: {tel:?}");
        assert_eq!(as_int(&tel, "threads_live"), 0, "{backend}: {tel:?}");
        assert_eq!(
            as_int(&tel, "executor_jobs_completed"),
            16,
            "{backend}: {tel:?}"
        );
        assert!(as_bool(&tel, "reconciled"), "{backend}: {tel:?}");
    }
}

#[test]
fn sim_test_spawns_zero_os_threads_and_replays_deterministically() {
    let src = r#"
use std::task

fn square(x: i64) -> Result[i64, i64] {
    Ok(x * x)
}

@sim_test
fn executor_sim_deterministic() ! Async, Thread {
    pool ep = StackPool::fixed(4096)
    let exec = match task::executor_start(mut ep, task::ExecutorConfig { workers: 4, queue_capacity: 16 }) {
        Ok(e) => e,
        Err(_) => {
            assert(false)
            return ()
        }
    }
    let _ = exec.warm_up()
    // In simulation mode, 0 OS threads are ever spawned!
    assert(exec.active_workers() == 0)
    let mut tasks = TaskPool::fixed(8)
    pool frames = StackPool::fixed(16384)
    let sum = async scope(mut tasks) |s| {
        let mut g = match s.group_on(mut frames, 4, exec, square) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let _ = g.try_spawn(2)
        let _ = g.try_spawn(3)
        let _ = g.try_spawn(4)
        let _ = g.close()
        let mut acc: i64 = 0
        while true {
            match g.next().await {
                Ok(Some(v)) => { acc = acc + v },
                Ok(None) => break,
                Err(_) => return -2,
            }
        }
        acc
    }
    assert(sum == 29)
    assert(exec.active_workers() == 0)
    let _ = exec.shutdown()
}
"#;
    let scratch = NativeScratch::create().unwrap();
    let file = scratch.join("sim_exec.tr");
    fs::write(&file, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", scratch.join("cache"))
        .args(["test", "--seed", "42"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "trout test --seed 42 failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn wasm32_executor_ir_returns_unsupported_and_single_thread_dead_strips_executor() {
    let exec_src = r#"
use std::task

fn work(x: i64) -> Result[i64, i64] {
    Ok(x + 1)
}

fn main() -> i64 ! Async, Thread {
    pool ep = StackPool::fixed(4096)
    let exec = match task::executor_start(mut ep, task::default_executor_config()) {
        Ok(e) => e,
        Err(task::ExecUnsupported) => return 42,
        Err(_) => return 1,
    }
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(8192)
    let r = async scope(mut tasks) |s| {
        let mut g = match s.group_on(mut frames, 2, exec, work) {
            Ok(gr) => gr,
            Err(_) => return 2,
        }
        let _ = g.try_spawn(10)
        let _ = g.drain().await
        0
    }
    let _ = exec.shutdown()
    r
}
"#;
    let single_src = r#"
use std::task

fn work(x: i64) -> Result[i64, i64] {
    Ok(x + 1)
}

fn main() -> i64 ! Async {
    let mut tasks = TaskPool::fixed(4)
    pool frames = StackPool::fixed(8192)
    async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 2, work) {
            Ok(gr) => gr,
            Err(_) => return 1,
        }
        let _ = g.try_spawn(10)
        let _ = g.drain().await
        0
    }
}
"#;
    let scratch = NativeScratch::create().unwrap();
    let exec_file = scratch.join("wasm_exec.tr");
    let single_file = scratch.join("single_group.tr");
    fs::write(&exec_file, exec_src).unwrap();
    fs::write(&single_file, single_src).unwrap();

    // 1. Wasm32 IR must lower all Subsystem::Thread / ExecutorSubmit ops to -4 (Unsupported).
    for triple in ["wasm32-wasip1", "wasm32-unknown-unknown"] {
        let ir = Command::new(env!("CARGO_BIN_EXE_trout"))
            .env("TROUT_CACHE_DIR", scratch.join("cache"))
            .args(["build", "--emit-ir", "--target", triple])
            .arg(&exec_file)
            .output()
            .unwrap();
        assert!(
            ir.status.success(),
            "wasm32 --emit-ir ({triple}) failed:\nstderr: {}",
            String::from_utf8_lossy(&ir.stderr)
        );
        let ir_text = String::from_utf8_lossy(&ir.stdout);
        assert!(
            ir_text.contains("store i64 -4"),
            "wasm32 IR ({triple}) must lower executor ops to -4 (Unsupported)"
        );
        assert!(
            !ir_text.contains("call i64 @trout_rt_executor_submit"),
            "wasm32 IR ({triple}) must not emit native trout_rt_executor_submit calls"
        );
    }

    // Also verify Wasm object emission on hosts whose clang supports wasm32 (skip on Xcode clang).
    let wasm_out = scratch.join("wasm_exec.wasm");
    let wasm_build = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", scratch.join("cache"))
        .args(["build", "--target", "wasm32-wasip1", "-o"])
        .arg(&wasm_out)
        .arg(&exec_file)
        .output()
        .unwrap();
    if wasm_build.status.success() {
        assert!(
            fs::metadata(&wasm_out).map_or(0, |m| m.len()) > 0,
            "expected non-empty wasm output"
        );
    } else {
        let stderr = String::from_utf8_lossy(&wasm_build.stderr);
        assert!(
            stderr.contains("No available targets are compatible with triple")
                || stderr.contains("wasm-ld")
                || stderr.contains("unable to create target"),
            "unexpected wasm32-wasip1 build failure:\n{stderr}"
        );
    }

    // 2. Single-threaded TaskGroup IR must NEVER reference executor or thread runtime symbols.
    let single_ir = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", scratch.join("cache"))
        .args(["build", "--emit-ir", "--release"])
        .arg(&single_file)
        .output()
        .unwrap();
    assert!(
        single_ir.status.success(),
        "single-thread --emit-ir failed:\nstderr: {}",
        String::from_utf8_lossy(&single_ir.stderr)
    );
    let single_text = String::from_utf8_lossy(&single_ir.stdout);
    assert!(
        !single_text.contains("trout_rt_executor_submit"),
        "single-thread program must dead-strip trout_rt_executor_submit"
    );
    assert!(
        !single_text.contains("trout_rt_thread_input"),
        "single-thread program must dead-strip trout_rt_thread_input"
    );
}
