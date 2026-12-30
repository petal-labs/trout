//! End-to-end integration, isolation, saturation, byte-budget, cancellation/late-discard,
//! `net::resolve` + `fs::read_bytes_async`, `#234` persistent executor coexistence,
//! deterministic `@sim_test`, MIR interpreter, and Wasm32 conformance tests for the
//! bounded native blocking worker pool (#236).

mod wasm_support;

use std::collections::BTreeMap;
use std::fs;
use std::process::Command;
use trout_check::TargetProfile;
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
    dir: &NativeScratch,
    name: &str,
    src: &str,
    backend: &str,
    extra_env: &[(&str, &str)],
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
    let mut run = Command::new(&exe);
    run.env("TROUT_TELEMETRY_OUT", &tel_path);
    for (k, v) in extra_env {
        run.env(k, v);
    }
    let out = run.output().unwrap();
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

fn run_mir_interp(src: &str) -> i64 {
    let main_ast = trout_syntax::parse_source(src).expect("parse main.tr");
    let linked: Vec<_> = trout_check::stdlib::link(vec![("main.tr".into(), src.into(), main_ast)])
        .expect("link stdlib")
        .into_iter()
        .map(|(_, _, f)| f)
        .collect();
    let mir = trout_mir::lower_to_mir("blocking_pool_236", &linked, &BTreeMap::new())
        .expect("lower to MIR");
    trout_mir::interp::run_mir_main(&mir, 10_000_000)
        .expect("MIR interp")
        .ret_i64
}

#[test]
fn barrier_held_workers_never_block_timers_channels_loopback_tcp_or_executor() {
    let src = r#"
use std::task
use std::clock
use std::channel
use std::net

fn gate_worker(gate_id: i64, idx: i64) -> Result[i64, i64] ! Async {
    match task::blocking_gate_wait(gate_id, 5000).await {
        Ok(v) => Ok(v + idx),
        Err(_) => Err(1),
    }
}

fn exec_worker(x: i64) -> Result[i64, i64] {
    let mut acc: i64 = 0
    for i in 0..64 {
        acc += (x + i) % 13
    }
    Ok(acc)
}

fn run_blocking_group(gate_id: i64) -> Result[i64, i64] ! Async {
    let mut gtasks = TaskPool::fixed(8)
    pool frames = StackPool::fixed(32768)
    async scope(mut gtasks) |s| {
        let mut bg = match s.group_with(mut frames, 2, gate_id, gate_worker) {
            Ok(g) => g,
            Err(_) => return Err(-1),
        }
        let mut ok_spawn = true
        match bg.try_spawn(10) {
            Ok(true) => {},
            _ => {
                ok_spawn = false
            },
        }
        if ok_spawn {
            match bg.try_spawn(20) {
                Ok(true) => {},
                _ => {
                    ok_spawn = false
                },
            }
        }
        let _ = bg.close()
        let mut sum: i64 = 0
        if ok_spawn {
            while true {
                match bg.next().await {
                    Ok(Some(v)) => {
                        sum += v
                    },
                    Ok(None) => break,
                    Err(_) => {
                        sum = -2
                        break
                    },
                }
            }
        } else {
            let _ = bg.cancel_all()
            sum = -3
        }
        let _ = bg.drain().await
        if sum < 0 { Err(sum) } else { Ok(sum) }
    }
}

fn sibling_unrelated_work(gate_id: i64) -> Result[i64, i64] ! Async, Clock, Net, Thread {
    // Wait deterministically until both blocking workers (W=2) are held at the barrier.
    let mut spins: i64 = 0
    while task::blocking_gate_waiters(gate_id) < 2 && spins < 500 {
        let _ = clock::sleep_ms(1).await
        spins += 1
    }
    if task::blocking_gate_waiters(gate_id) != 2 {
        let _ = task::blocking_gate_release(gate_id)
        return Err(-10)
    }

    // 1. Short timer ticks complete while all W=2 blocking workers are held.
    let mut timer_ticks: i64 = 0
    for _ in 0..4 {
        let _ = clock::sleep_ms(1).await
        timer_ticks += 1
    }

    // 2. Channel ping-pong completes while blocking workers are held.
    pool chp = StackPool::fixed(4096)
    let mut ch = match channel::bounded[i64](mut chp, 4) {
        Ok(c) => c,
        Err(_) => {
            let _ = task::blocking_gate_release(gate_id)
            return Err(-11)
        },
    }
    let mut chan_sum: i64 = 0
    for k in 1..9 {
        let _ = ch.send(k)
        match ch.recv() {
            Ok(Some(v)) => {
                chan_sum += v
            },
            _ => {
                let _ = ch.close()
                let _ = task::blocking_gate_release(gate_id)
                return Err(-12)
            },
        }
    }
    let _ = ch.close()

    // 3. Loopback TCP echo completes while blocking workers are held.
    pool lp = StackPool::fixed(8192)
    let mut listener = match net::listen(mut lp, "127.0.0.1:0") {
        Ok(l) => l,
        Err(_) => {
            let _ = task::blocking_gate_release(gate_id)
            return Err(-13)
        },
    }
    let mut abuf = match Bytes::try_alloc(mut lp, 64, 0) {
        Ok(b) => b,
        Err(_) => {
            let _ = net::close_listener(move listener)
            let _ = task::blocking_gate_release(gate_id)
            return Err(-14)
        },
    }
    let an = match net::listener_addr(listener, mut abuf) {
        Ok(n) => n,
        Err(_) => {
            let _ = net::close_listener(move listener)
            let _ = task::blocking_gate_release(gate_id)
            return Err(-14)
        },
    }
    let abytes = match core::view(abuf, 0, an) {
        Some(b) => b,
        None => {
            let _ = net::close_listener(move listener)
            let _ = task::blocking_gate_release(gate_id)
            return Err(-14)
        },
    }
    let addr = match Str::from_bytes(mut lp, abytes) {
        Ok(a) => a,
        Err(_) => {
            let _ = net::close_listener(move listener)
            let _ = task::blocking_gate_release(gate_id)
            return Err(-14)
        },
    }
    let mut client = match net::connect(mut lp, addr, 5000).await {
        Ok(c) => c,
        Err(_) => {
            let _ = net::close_listener(move listener)
            let _ = task::blocking_gate_release(gate_id)
            return Err(-15)
        },
    }
    let mut server = match net::accept(mut lp, mut listener, 5000).await {
        Ok(s) => s,
        Err(_) => {
            let _ = net::close_stream(move client)
            let _ = net::close_listener(move listener)
            let _ = task::blocking_gate_release(gate_id)
            return Err(-16)
        },
    }
    let sent = match net::send_text(mut client, "ping", 5000).await {
        Ok(n) => n,
        Err(_) => {
            let _ = net::close_stream(move server)
            let _ = net::close_stream(move client)
            let _ = net::close_listener(move listener)
            let _ = task::blocking_gate_release(gate_id)
            return Err(-17)
        },
    }
    let mut rbuf = match Bytes::try_alloc(mut lp, 16, 0) {
        Ok(b) => b,
        Err(_) => {
            let _ = net::close_stream(move server)
            let _ = net::close_stream(move client)
            let _ = net::close_listener(move listener)
            let _ = task::blocking_gate_release(gate_id)
            return Err(-18)
        },
    }
    let recvd = match net::receive(mut server, mut rbuf, 5000).await {
        Ok(n) => n,
        Err(_) => {
            let _ = net::close_stream(move server)
            let _ = net::close_stream(move client)
            let _ = net::close_listener(move listener)
            let _ = task::blocking_gate_release(gate_id)
            return Err(-19)
        },
    }
    let _ = net::close_stream(move server)
    let _ = net::close_stream(move client)
    let _ = net::close_listener(move listener)

    // 4. Coexistence with #234 persistent multithreaded executor while blocking workers are held.
    pool ep = StackPool::fixed(4096)
    let exec = match task::executor_start(mut ep, task::ExecutorConfig { workers: 2, queue_capacity: 16 }) {
        Ok(e) => e,
        Err(_) => {
            let _ = task::blocking_gate_release(gate_id)
            return Err(-20)
        },
    }
    let mut exec_sum: i64 = 0
    let mut etasks = TaskPool::fixed(8)
    pool eframes = StackPool::fixed(16384)
    let exec_ok = async scope(mut etasks) |es| {
        let mut eg = match es.group_on(mut eframes, 4, exec, exec_worker) {
            Ok(g) => g,
            Err(_) => return false,
        }
        let mut ok_e = true
        for i in 1..5 {
            match eg.try_spawn(i) {
                Ok(true) => {},
                _ => {
                    ok_e = false
                    break
                },
            }
        }
        let _ = eg.close()
        if ok_e {
            while true {
                match eg.next().await {
                    Ok(Some(v)) => {
                        exec_sum += v
                    },
                    Ok(None) => break,
                    Err(_) => {
                        ok_e = false
                        break
                    },
                }
            }
        } else {
            let _ = eg.cancel_all()
        }
        let _ = eg.drain().await
        ok_e
    }
    let _ = exec.shutdown()
    if !exec_ok {
        let _ = task::blocking_gate_release(gate_id)
        return Err(-21)
    }

    // Confirm both blocking workers are STILL held at the barrier until we release them!
    let still_held = task::blocking_gate_waiters(gate_id)
    let released = task::blocking_gate_release(gate_id)
    if still_held != 2 || released != 2 {
        return Err(-22)
    }

    if sent != 4 || recvd != 4 || timer_ticks != 4 || chan_sum != 36 || exec_sum <= 0 {
        return Err(-24)
    }
    Ok(timer_ticks + chan_sum + sent + recvd)
}

fn main() -> i64 ! Async, Clock, Net, Thread, IO {
    let cfg = task::BlockingConfig {
        max_workers: 2,
        max_queue: 4,
        max_owned_bytes: 1048576,
        idle_timeout_ms: 5000,
    }
    match task::set_blocking_config(cfg) {
        Ok(true) => {},
        _ => {
            println("err:config")
            return 1
        },
    }
    let gate_id = task::blocking_gate_create()
    if gate_id <= 0 {
        println("err:gate")
        return 2
    }

    let mut outer = TaskPool::fixed(4)
    let joined = async scope(mut outer) |os| {
        let t1 = os.spawn(run_blocking_group(gate_id))
        let t2 = os.spawn(sibling_unrelated_work(gate_id))
        os.try_join(t1, t2).await
    }
    let mut blocking_sum: i64 = 0
    let mut unrelated_res: i64 = 0
    match joined {
        Ok((a, b)) => {
            blocking_sum = a
            unrelated_res = b
        },
        Err(e) => {
            println("err:join")
            println(e)
            return 3
        },
    }

    let peak = task::blocking_peak_workers()
    let live_bytes = task::blocking_outstanding_bytes()
    let detached = match task::blocking_shutdown(2000) {
        Ok(n) => n,
        Err(_) => {
            println("err:shutdown")
            return 4
        },
    }
    if blocking_sum != 32 || unrelated_res != 48 || peak < 1 || peak > 2 || live_bytes != 0 || detached != 0 {
        println(blocking_sum)
        println(unrelated_res)
        println(peak)
        println(live_bytes)
        println(detached)
        return 5
    }
    println("ok")
    0
}
"#;

    let dir = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (stdout, tel) = run_native_with_telemetry(&dir, "isolation", src, backend, &[]);
        assert_eq!(stdout.trim(), "ok", "backend={backend} stdout={stdout}");
        assert!(as_bool(&tel, "reconciled"), "backend={backend} tel={tel:?}");
        assert_eq!(as_int(&tel, "blocking_submitted"), 2, "backend={backend}");
        assert_eq!(as_int(&tel, "blocking_completed"), 2, "backend={backend}");
        assert!(
            as_int(&tel, "blocking_workers_peak") >= 1
                && as_int(&tel, "blocking_workers_peak") <= 2,
            "backend={backend} tel={tel:?}"
        );
        assert_eq!(
            as_int(&tel, "blocking_outstanding_bytes_live"),
            0,
            "backend={backend}"
        );
    }
}

#[test]
fn saturation_bounds_queue_full_byte_budget_timeout_and_invalid_config() {
    let src = r#"
use std::task

fn gate_worker(gate_id: i64, idx: i64) -> Result[i64, i64] ! Async {
    match task::blocking_gate_wait(gate_id, 5000).await {
        Ok(v) => Ok(v + idx),
        Err(task::BlockingQueueFull) => Err(5),
        Err(task::BlockingTimedOut) => Err(3),
        Err(_) => Err(9),
    }
}

fn main() -> i64 ! Async, IO {
    // 1. Invalid configurations must fail without mutating active config.
    let good = task::BlockingConfig {
        max_workers: 2,
        max_queue: 2,
        max_owned_bytes: 4096,
        idle_timeout_ms: 5000,
    }
    match task::set_blocking_config(good) {
        Ok(true) => {},
        _ => {
            println("err:1")
            return 1
        },
    }
    let bad_w = task::BlockingConfig { max_workers: 0, max_queue: 2, max_owned_bytes: 4096, idle_timeout_ms: 5000 }
    match task::set_blocking_config(bad_w) {
        Err(task::BlockingInvalidConfig) => {},
        _ => {
            println("err:2")
            return 2
        },
    }
    let bad_b = task::BlockingConfig { max_workers: 2, max_queue: 2, max_owned_bytes: 64, idle_timeout_ms: 5000 }
    match task::set_blocking_config(bad_b) {
        Err(task::BlockingInvalidConfig) => {},
        _ => {
            println("err:3")
            return 3
        },
    }
    let cur = task::blocking_config()
    if cur.max_workers != 2 || cur.max_queue != 2 || cur.max_owned_bytes != 4096 {
        println("err:4")
        return 4
    }

    // 2. Byte budget rejection (> 4096 bytes) must return BlockingBudgetExceeded.
    match task::blocking_echo(8192, 1000).await {
        Err(task::BlockingBudgetExceeded) => {},
        _ => {
            println("err:5")
            return 5
        },
    }
    match task::blocking_echo(512, 1000).await {
        Ok(512) => {},
        _ => {
            println("err:6")
            return 6
        },
    }

    // 3. Saturation test: W=2 running + Q=2 queued succeed; (W+Q+1)th fails with BlockingQueueFull.
    let gate_id = task::blocking_gate_create()
    let mut tasks = TaskPool::fixed(16)
    pool frames = StackPool::fixed(32768)
    let mut ok_count: i64 = 0
    let mut full_rejected = false

    let sat_ok = async scope(mut tasks) |s| {
        let mut g = match s.group_with(mut frames, 4, gate_id, gate_worker) {
            Ok(gr) => gr,
            Err(_) => return false,
        }
        // Spawn W=2 + Q=2 = 4 jobs.
        let mut ok_spawn = true
        for i in 0..4 {
            match g.try_spawn(i) {
                Ok(true) => {},
                _ => {
                    ok_spawn = false
                    break
                },
            }
        }
        let _ = g.close()

        let mut phase_ok = ok_spawn
        if phase_ok {
            // Pump the group via next_timeout(1) until W=2 workers are held at the gate and Q=2 are queued.
            let mut spins: i64 = 0
            while (task::blocking_gate_waiters(gate_id) < 2 || task::blocking_queued() < 2) && spins < 500 {
                let _ = g.next_timeout(1).await
                spins += 1
            }
            if task::blocking_gate_waiters(gate_id) != 2 || task::blocking_queued() != 2 {
                println(task::blocking_gate_waiters(gate_id))
                println(task::blocking_queued())
                println(task::blocking_active_workers())
                println(task::blocking_inflight())
                phase_ok = false
            }
        }

        if phase_ok {
            // The (W+Q+1)th submission must immediately fail with BlockingQueueFull (no overflow thread!).
            match task::blocking_echo(64, 1000).await {
                Err(task::BlockingQueueFull) => {
                    full_rejected = true
                },
                _ => {
                    full_rejected = false
                },
            }
            if task::blocking_peak_workers() > 2 {
                phase_ok = false
            }
        }

        // Release gate -> all 4 jobs finish!
        let _ = task::blocking_gate_release(gate_id)
        if phase_ok {
            while true {
                match g.next().await {
                    Ok(Some(_)) => {
                        ok_count += 1
                    },
                    Ok(None) => break,
                    Err(_) => {
                        phase_ok = false
                        break
                    },
                }
            }
        } else {
            let _ = g.cancel_all()
        }
        let _ = g.drain().await
        phase_ok
    }
    if !sat_ok || !full_rejected || ok_count != 4 {
        println("err:7")
        println(ok_count)
        return 7
    }

    // 4. Repeated shutdown + reconfigure + reuse cycles.
    for round in 0..3 {
        match task::blocking_shutdown(2000) {
            Ok(0) => {},
            _ => {
                println("err:8")
                return 8
            },
        }
        match task::blocking_echo(128 + round, 1000).await {
            Ok(v) => {
                if v != 128 + round {
                    println("err:9")
                    return 9
                }
            },
            _ => {
                println("err:9b")
                return 9
            },
        }
    }
    match task::blocking_shutdown(2000) {
        Ok(0) => {},
        _ => {
            println("err:10")
            return 10
        },
    }
    println("ok")
    0
}
"#;

    let dir = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (stdout, tel) = run_native_with_telemetry(&dir, "saturation", src, backend, &[]);
        assert_eq!(stdout.trim(), "ok", "backend={backend} stdout={stdout}");
        assert!(as_bool(&tel, "reconciled"), "backend={backend}");
        assert_eq!(as_int(&tel, "blocking_queue_full"), 1, "backend={backend}");
        assert_eq!(
            as_int(&tel, "blocking_budget_rejected"),
            1,
            "backend={backend}"
        );
        assert!(
            as_int(&tel, "blocking_workers_peak") <= 2,
            "backend={backend} tel={tel:?}"
        );
        assert_eq!(
            as_int(&tel, "blocking_outstanding_bytes_live"),
            0,
            "backend={backend}"
        );
    }

    // Also verify the MIR interpreter runs blocking pool config/echo/shutdown cleanly!
    let mir_src = r#"
use std::task

fn main() -> i64 ! Async {
    let cfg = task::BlockingConfig {
        max_workers: 2,
        max_queue: 4,
        max_owned_bytes: 4096,
        idle_timeout_ms: 5000,
    }
    match task::set_blocking_config(cfg) {
        Ok(true) => {},
        _ => return 1,
    }
    match task::blocking_echo(8192, 1000).await {
        Err(task::BlockingBudgetExceeded) => {},
        _ => return 2,
    }
    let v = match task::blocking_echo(256, 1000).await {
        Ok(n) => n,
        Err(_) => return 3,
    }
    match task::blocking_shutdown(2000) {
        Ok(0) => {},
        _ => return 4,
    }
    v
}
"#;
    assert_eq!(run_mir_interp(mir_src), 256);
}

#[test]
fn cancellation_and_late_stale_completion_after_slot_reuse() {
    let src = r#"
use std::task
use std::clock

fn gate_worker(gate_id: i64, idx: i64) -> Result[i64, i64] ! Async {
    match task::blocking_gate_wait(gate_id, 5000).await {
        Ok(v) => Ok(v + idx),
        Err(_) => Err(1),
    }
}

fn main() -> i64 ! Async, Clock, IO {
    let cfg = task::BlockingConfig {
        max_workers: 2,
        max_queue: 2,
        max_owned_bytes: 65536,
        idle_timeout_ms: 5000,
    }
    match task::set_blocking_config(cfg) {
        Ok(true) => {},
        _ => {
            println("err:1")
            return 1
        },
    }
    let gate1 = task::blocking_gate_create()

    let mut tasks = TaskPool::fixed(12)
    pool frames = StackPool::fixed(32768)
    let cancelled_ok = async scope(mut tasks) |s| {
        let mut g = match s.group_with(mut frames, 4, gate1, gate_worker) {
            Ok(gr) => gr,
            Err(_) => return false,
        }
        // Spawn 3 jobs: 2 enter the barrier (RUNNING), 1 waits in the queue (QUEUED).
        let mut ok_spawn = true
        for i in 1..4 {
            match g.try_spawn(i) {
                Ok(true) => {},
                _ => {
                    ok_spawn = false
                    break
                },
            }
        }
        let mut ready = ok_spawn
        if ready {
            let mut spins: i64 = 0
            while (task::blocking_gate_waiters(gate1) < 2 || task::blocking_queued() < 1) && spins < 500 {
                let _ = g.next_timeout(1).await
                spins += 1
            }
            if task::blocking_gate_waiters(gate1) != 2 || task::blocking_queued() != 1 {
                ready = false
            }
        }
        // Cancel all 3 jobs: 1 queued job cancelled before run, 2 running jobs detached!
        let _ = g.cancel_all()
        let _ = g.drain().await
        ready
    }
    if !cancelled_ok {
        let _ = task::blocking_gate_release(gate1)
        println("err:2")
        return 2
    }
    // Queued job must already be gone before gate1 releases!
    if task::blocking_queued() != 0 {
        let _ = task::blocking_gate_release(gate1)
        println("err:3")
        return 3
    }

    // Release gate1 -> both detached workers finish and their late results are discarded!
    let _ = task::blocking_gate_release(gate1)
    let mut spins: i64 = 0
    while task::blocking_late_discards() < 2 && spins < 500 {
        let _ = clock::sleep_ms(2).await
        spins += 1
    }
    if task::blocking_late_discards() < 2 {
        println("err:4")
        return 4
    }

    // Immediately reuse the slots for fresh work -> must succeed cleanly with zero stale writes!
    for i in 1..6 {
        match task::blocking_echo(100 + i, 2000).await {
            Ok(v) => {
                if v != 100 + i {
                    println("err:5")
                    return 5
                }
            },
            Err(_) => {
                println("err:5b")
                return 5
            },
        }
    }
    if task::blocking_outstanding_bytes() != 0 {
        println("err:6")
        return 6
    }
    match task::blocking_shutdown(2000) {
        Ok(0) => {},
        _ => {
            println("err:7")
            return 7
        },
    }
    println("ok")
    0
}
"#;

    let dir = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (stdout, tel) = run_native_with_telemetry(&dir, "cancel", src, backend, &[]);
        assert_eq!(stdout.trim(), "ok", "backend={backend} stdout={stdout}");
        assert!(as_bool(&tel, "reconciled"), "backend={backend}");
        assert_eq!(
            as_int(&tel, "blocking_cancelled_queued"),
            1,
            "backend={backend}"
        );
        assert_eq!(
            as_int(&tel, "blocking_cancelled_running"),
            2,
            "backend={backend}"
        );
        assert!(
            as_int(&tel, "blocking_late_discards") >= 2,
            "backend={backend} tel={tel:?}"
        );
        assert_eq!(
            as_int(&tel, "blocking_outstanding_bytes_live"),
            0,
            "backend={backend}"
        );
    }
}

#[test]
fn net_resolve_numeric_fast_path_localhost_and_fs_read_bytes_async() {
    let dir = NativeScratch::create().unwrap();
    let sample_path = dir.join("sample_async_read.txt");
    fs::write(&sample_path, b"trout-isolated-blocking-file-payload").unwrap();
    let sample_str = sample_path.to_string_lossy().replace('\\', "\\\\");

    let src = format!(
        r#"
use std::task
use std::net
use std::fs

fn read_worker(idx: i64) -> Result[i64, i64] ! Async, FS {{
    pool p = StackPool::fixed(1024)
    match fs::read_bytes_async(mut p, "{sample_str}", 256, 2000).await {{
        Ok(data) => Ok(data.len + idx),
        Err(_) => Err(1),
    }}
}}

fn main() -> i64 ! Async, Net, FS, IO {{
    // 1. Numeric IP literal MUST stay synchronous with 0 blocking pool workers spawned.
    pool np = StackPool::fixed(4096)
    let ip_addrs = match net::resolve(mut np, "127.0.0.1", 8080 as u16, 1000).await {{
        Ok(a) => a,
        Err(_) => {{
            println("err:1")
            return 1
        }},
    }}
    if ip_addrs.len != 1 || task::blocking_peak_workers() != 0 {{
        println("err:2")
        return 2
    }}

    // 2. Hostname lookup ("localhost") runs on the bounded native blocking pool.
    let host_addrs = match net::resolve(mut np, "localhost", 8080 as u16, 2000).await {{
        Ok(a) => a,
        Err(_) => {{
            println("err:3")
            return 3
        }},
    }}
    if host_addrs.len < 1 {{
        println("err:4")
        return 4
    }}

    // 3. Second representative blocking adapter: concurrent fs::read_bytes_async in TaskGroup.
    let mut tasks = TaskPool::fixed(8)
    pool frames = StackPool::fixed(16384)
    let mut total: i64 = 0
    let ok = async scope(mut tasks) |s| {{
        let mut g = match s.group(mut frames, 4, read_worker) {{
            Ok(gr) => gr,
            Err(_) => return false,
        }}
        let mut ok_spawn = true
        for i in 0..4 {{
            match g.try_spawn(i) {{
                Ok(true) => {{}},
                _ => {{
                    ok_spawn = false
                    break
                }},
            }}
        }}
        let _ = g.close()
        let mut ok_all = ok_spawn
        if ok_all {{
            while true {{
                match g.next().await {{
                    Ok(Some(v)) => {{
                        total += v
                    }},
                    Ok(None) => break,
                    Err(_) => {{
                        ok_all = false
                        break
                    }},
                }}
            }}
        }} else {{
            let _ = g.cancel_all()
        }}
        let _ = g.drain().await
        ok_all
    }}
    if !ok || total != (36 * 4 + 6) {{
        println("err:5")
        return 5
    }}

    // Missing file returns typed FsError::NotFound.
    pool mp = StackPool::fixed(512)
    match fs::read_bytes_async(mut mp, "{sample_str}.missing", 64, 1000).await {{
        Err(fs::NotFound) => {{}},
        _ => {{
            println("err:6")
            return 6
        }},
    }}

    let _ = task::blocking_shutdown(2000)
    println("ok")
    0
}}
"#
    );

    // Enabled blocking pool on Cranelift and LLVM.
    for backend in ["cranelift", "llvm"] {
        let (stdout, tel) = run_native_with_telemetry(&dir, "dns_fs", &src, backend, &[]);
        assert_eq!(stdout.trim(), "ok", "backend={backend} stdout={stdout}");
        assert!(as_bool(&tel, "reconciled"), "backend={backend}");
        assert!(
            as_int(&tel, "blocking_submitted") >= 6,
            "expected localhost + 4 reads + missing read via blocking pool, got {tel:?}"
        );
        assert!(as_int(&tel, "blocking_workers_peak") >= 1);
        assert_eq!(as_int(&tel, "blocking_outstanding_bytes_live"), 0);
    }

    // Disabled baseline (`TROUT_BLOCKING_POOL=off`) still passes with 0 blocking pool submissions.
    let (stdout_off, tel_off) = run_native_with_telemetry(
        &dir,
        "dns_fs_off",
        &src,
        "cranelift",
        &[("TROUT_BLOCKING_POOL", "off")],
    );
    assert_eq!(stdout_off.trim(), "ok");
    assert_eq!(as_int(&tel_off, "blocking_submitted"), 0);
    assert_eq!(as_int(&tel_off, "blocking_workers_peak"), 0);
}

#[test]
fn sim_test_deterministic_replay_zero_os_threads_and_wasm32_unsupported() {
    let dir = NativeScratch::create().unwrap();

    // 1. @sim_test: deterministic, 0 OS threads, bit-identical replay.
    let sim_src = r#"
use std::task
use std::net
use std::fs
use std::clock

@sim_test
fn blocking_ops_are_virtual_and_deterministic() ! Async, Net, FS, Clock {
    let _ = net::sim_dns_set("service.internal", net::IpV4(net::ipv4(10, 0, 0, 7)))
    pool p = StackPool::fixed(4096)
    let addrs = match net::resolve(mut p, "service.internal", 443 as u16, 500).await {
        Ok(a) => a,
        Err(_) => {
            assert(false)
            return
        },
    }
    assert(addrs.len == 1)

    assert(match fs::write_str_file(mut p, "sim.txt", "virtual-bytes") {
        Ok(13) => true,
        _ => false,
    })
    let data = match fs::read_bytes_async(mut p, "sim.txt", 64, 500).await {
        Ok(d) => d,
        Err(_) => {
            assert(false)
            return
        },
    }
    assert(data.len == 13)

    assert(match task::blocking_sleep_ms(10, 100).await {
        Ok(10) => true,
        _ => false,
    })
    assert(match task::blocking_sleep_ms(50, 10).await {
        Err(task::BlockingTimedOut) => true,
        _ => false,
    })
    assert(match task::blocking_echo(256, 100).await {
        Ok(256) => true,
        _ => false,
    })
    assert(task::blocking_peak_workers() == 0)
    assert(clock::now_ms() >= 20)
}
"#;
    let sim_file = dir.join("sim_blocking.tr");
    fs::write(&sim_file, sim_src).unwrap();
    for backend in ["cranelift", "llvm"] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_trout"));
        cmd.env("TROUT_CACHE_DIR", dir.join("cache"));
        if backend == "llvm" {
            cmd.args(["test", "--release", "--seed", "0x236"]);
        } else {
            cmd.args(["test", "--backend", "cranelift", "--seed", "0x236"]);
        }
        let out = cmd.arg(&sim_file).output().unwrap();
        assert!(
            out.status.success(),
            "sim_test ({backend}) failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    // 2. Wasm32 lowering & execution: blocking ops return typed BlockingUnsupported cleanly!
    let wasm_src = r#"
use std::task

fn main() -> i64 ! Async {
    let cfg = task::default_blocking_config()
    if cfg.max_workers != 4 {
        return 1
    }
    match task::blocking_sleep_ms(1, 100).await {
        Err(task::BlockingUnsupported) => 0,
        _ => 2,
    }
}
"#;
    let wasm_file = dir.join("wasm_blocking.tr");
    fs::write(&wasm_file, wasm_src).unwrap();
    for triple in ["wasm32-wasip1", "wasm32-unknown-unknown"] {
        let ir = Command::new(env!("CARGO_BIN_EXE_trout"))
            .env("TROUT_CACHE_DIR", dir.join("cache"))
            .args(["build", "--emit-ir", "--target", triple])
            .arg(&wasm_file)
            .output()
            .unwrap();
        assert!(
            ir.status.success(),
            "wasm32 --emit-ir ({triple}) failed:\nstderr: {}",
            String::from_utf8_lossy(&ir.stderr)
        );
    }
    for target in [TargetProfile::WASM32_WASIP1, TargetProfile::WASM32_UNKNOWN] {
        if wasm_support::available(target) && wasm_support::runtime_available(target) {
            let run = Command::new(env!("CARGO_BIN_EXE_trout"))
                .env("TROUT_CACHE_DIR", dir.join("cache"))
                .args(["run", "--target", target.triple])
                .arg(&wasm_file)
                .output()
                .unwrap();
            assert!(
                run.status.success(),
                "wasm32 run ({}) failed:\nstdout: {}\nstderr: {}",
                target.triple,
                String::from_utf8_lossy(&run.stdout),
                String::from_utf8_lossy(&run.stderr)
            );
        }
    }
}
