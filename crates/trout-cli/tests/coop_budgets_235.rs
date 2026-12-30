//! End-to-end integration, starvation prevention, bounded turn fairness, nested scope
//! budget inheritance, cancellation under load, deterministic `@sim_test`, `#234` persistent
//! executor coexistence, and Wasm32 conformance tests for cooperative execution budgets (#235).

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
    let mir = trout_mir::lower_to_mir("coop_budgets_235", &linked, &BTreeMap::new())
        .expect("lower to MIR");
    trout_mir::interp::run_mir_main(&mir, 10_000_000)
        .expect("MIR interp")
        .ret_i64
}

#[test]
fn always_ready_producer_never_starves_timer_channel_and_loopback_tcp() {
    let src = r#"
use std::task
use std::channel
use std::clock
use std::net

fn busy_producer(mut ch: channel::Channel[i64]) -> Result[i64, i64] ! Async {
    let mut i: i64 = 0
    let mut acc: i64 = 0
    while i < 4000 {
        acc += (i % 7)
        if i % 100 == 0 {
            match ch.send(i) {
                Ok(_) => {},
                Err(_) => return Err(20),
            }
        }
        i += 1
    }
    let _ = ch.close()
    Ok(acc)
}

fn sibling_timer_chan_tcp(mut ch: channel::Channel[i64]) -> Result[i64, i64] ! Async, Net, Clock {
    pool lp = StackPool::fixed(8192)
    let mut listener = match net::listen(mut lp, "127.0.0.1:0") {
        Ok(l) => l,
        Err(_) => return Err(1),
    }
    let mut abuf = match Bytes::try_alloc(mut lp, 64, 0) {
        Ok(b) => b,
        Err(_) => {
            let _ = net::close_listener(move listener)
            return Err(2)
        },
    }
    let an = match net::listener_addr(listener, mut abuf) {
        Ok(n) => n,
        Err(_) => {
            let _ = net::close_listener(move listener)
            return Err(2)
        },
    }
    let abytes = match core::view(abuf, 0, an) {
        Some(b) => b,
        None => {
            let _ = net::close_listener(move listener)
            return Err(2)
        },
    }
    let addr = match Str::from_bytes(mut lp, abytes) {
        Ok(a) => a,
        Err(_) => {
            let _ = net::close_listener(move listener)
            return Err(2)
        },
    }
    let mut client = match net::connect(mut lp, addr, 5000).await {
        Ok(c) => c,
        Err(_) => {
            let _ = net::close_listener(move listener)
            return Err(3)
        },
    }
    let mut server = match net::accept(mut lp, mut listener, 5000).await {
        Ok(s) => s,
        Err(_) => {
            let _ = net::close_stream(move client)
            let _ = net::close_listener(move listener)
            return Err(4)
        },
    }
    let payload = match Bytes::try_alloc(mut lp, 16, 65) {
        Ok(b) => b,
        Err(_) => {
            let _ = net::close_stream(move client)
            let _ = net::close_stream(move server)
            let _ = net::close_listener(move listener)
            return Err(5)
        },
    }
    let sent = match net::send(mut client, payload, 5000).await {
        Ok(k) => k,
        Err(_) => {
            let _ = net::close_stream(move client)
            let _ = net::close_stream(move server)
            let _ = net::close_listener(move listener)
            return Err(6)
        },
    }
    let mut rbuf = match Bytes::try_alloc(mut lp, 16, 0) {
        Ok(b) => b,
        Err(_) => {
            let _ = net::close_stream(move client)
            let _ = net::close_stream(move server)
            let _ = net::close_listener(move listener)
            return Err(7)
        },
    }
    let recvd = match net::receive(mut server, mut rbuf, 5000).await {
        Ok(k) => k,
        Err(_) => {
            let _ = net::close_stream(move client)
            let _ = net::close_stream(move server)
            let _ = net::close_listener(move listener)
            return Err(8)
        },
    }
    let _ = net::close_stream(move client)
    let _ = net::close_stream(move server)
    let _ = net::close_listener(move listener)

    let _ = clock::sleep_ms(1).await
    let mut received: i64 = 0
    while true {
        match ch.recv() {
            Ok(Some(_)) => {
                received += 1
            },
            Ok(None) => break,
            Err(_) => return Err(30),
        }
    }
    Ok(sent + recvd + received)
}

fn main() -> i64 ! Async, Net, Clock {
    match task::set_coop_config(task::CoopConfig {
        task_budget: 32,
        max_consecutive_polls: 16,
        reactor_cadence: 8,
    }) {
        Ok(true) => {},
        _ => return 1,
    }
    pool cp = StackPool::fixed(16384)
    let ch = match channel::bounded[i64](mut cp, 16) {
        Ok(c) => c,
        Err(_) => return 2,
    }
    let mut tasks = TaskPool::fixed(8)
    let res = async scope(mut tasks) |s| {
        let prod = s.spawn(busy_producer(ch))
        let sib = s.spawn(sibling_timer_chan_tcp(ch))
        s.try_join(prod, sib).await
    }
    match res {
        Ok((acc, total)) => {
            if acc > 0 && total == 72 { 0 } else { 5 }
        },
        Err(_) => 6,
    }
}
"#;
    let dir = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (_stdout, tel) =
            run_native_with_telemetry(&dir, "starvation_tcp_timer_chan", src, backend, &[]);
        assert!(
            as_bool(&tel, "reconciled"),
            "telemetry not reconciled ({backend}): {tel:?}"
        );
        assert_eq!(as_int(&tel, "handles_live"), 0);
        assert!(
            as_int(&tel, "coop_budget_yields") > 0,
            "expected coop_budget_yields > 0 ({backend}): {tel:?}"
        );
        assert!(
            as_int(&tel, "coop_max_checkpoint_gap") <= 32,
            "expected checkpoint gap <= 32 ({backend}): {tel:?}"
        );
    }
}

#[test]
fn dynamic_task_group_turn_bounds_for_2_64_and_1024_children_and_budget_sweep() {
    let make_src = |n: i64, budget: i64, iters: i64| {
        format!(
            r#"
use std::task

fn worker(id: i64) -> Result[i64, i64] ! Async {{
    let mut i: i64 = 0
    let mut sum: i64 = id
    while i < {iters} {{
        sum += 1
        i += 1
    }}
    Ok(sum)
}}

fn main() -> i64 ! Async {{
    match task::set_coop_config(task::CoopConfig {{
        task_budget: {budget},
        max_consecutive_polls: 32,
        reactor_cadence: 16,
    }}) {{
        Ok(true) => {{}},
        _ => return 1,
    }}
    let n: i64 = {n}
    let mut tasks = TaskPool::fixed(1024)
    pool frames = StackPool::fixed(524288)
    let total = async scope(mut tasks) |s| {{
        let mut g = match s.group(mut frames, n, worker) {{
            Ok(gr) => gr,
            Err(_) => return -1,
        }}
        let mut i: i64 = 0
        while i < n {{
            match g.try_spawn(i) {{
                Ok(_) => {{}},
                Err(_) => {{
                    let _ = g.drain().await
                    return -2
                }},
            }}
            i += 1
        }}
        let _ = g.close()
        let mut acc: i64 = 0
        while true {{
            match g.next().await {{
                Ok(Some(v)) => {{
                    acc += v
                }},
                Ok(None) => break,
                Err(_) => {{
                    let _ = g.drain().await
                    return -3
                }},
            }}
        }}
        let _ = g.drain().await
        acc
    }}
    let expected = (n * (n - 1)) / 2 + n * {iters}
    if total == expected {{ 0 }} else {{ 2 }}
}}
"#
        )
    };

    let dir = NativeScratch::create().unwrap();
    // Sweep 3 budgets and 2 / 64 / 1024 runnable children across Cranelift + LLVM.
    for (n, budget, iters) in [(2, 8, 64), (64, 64, 200), (1024, 256, 600)] {
        let src = make_src(n, budget, iters);
        for backend in ["cranelift", "llvm"] {
            let name = format!("tg_fair_{n}_b{budget}");
            let (_stdout, tel) = run_native_with_telemetry(&dir, &name, &src, backend, &[]);
            assert!(
                as_bool(&tel, "reconciled"),
                "unreconciled ({backend}, n={n}, b={budget}): {tel:?}"
            );
            assert!(
                as_int(&tel, "coop_budget_yields") >= n as i128,
                "expected >= {n} budget yields ({backend}, n={n}, b={budget}): {tel:?}"
            );
            assert!(
                as_int(&tel, "coop_ready_turns_max") <= n as i128,
                "ready turn delay exceeded N={n} ({backend}): {tel:?}"
            );
            assert!(
                as_int(&tel, "coop_max_checkpoint_gap") <= budget as i128,
                "checkpoint gap exceeded budget={budget} ({backend}): {tel:?}"
            );
        }
    }

    // Verify MIR interpreter parity on N=2 and N=64.
    assert_eq!(run_mir_interp(&make_src(2, 8, 32)), 0);
    assert_eq!(run_mir_interp(&make_src(64, 16, 40)), 0);
}

#[test]
fn explicit_yield_and_cancellation_under_load_reclaim_cleanly() {
    let src = r#"
use std::task
use std::clock
use std::channel

fn explicit_yield_worker(id: i64) -> Result[i64, i64] ! Async {
    let mut k: i64 = 0
    while k < 4 {
        let _ = task::yield_now()
        k += 1
    }
    Ok(id + 10)
}

fn heavy_busy_loop() -> Result[i64, i64] ! Async {
    pool local_p = StackPool::fixed(1024)
    let _buf = Bytes::try_alloc(mut local_p, 64, 7)
    let mut i: i64 = 0
    while i < 100000000 {
        i += 1
    }
    Ok(i)
}

fn short_timer_winner() -> Result[i64, i64] ! Async, Clock {
    let _ = clock::sleep_ms(5).await
    Ok(777)
}

fn main() -> i64 ! Async, Clock {
    match task::set_coop_config(task::CoopConfig {
        task_budget: 32,
        max_consecutive_polls: 16,
        reactor_cadence: 8,
    }) {
        Ok(true) => {},
        _ => return 1,
    }

    // 1. Explicit yield_now() across TaskGroup children.
    let mut tasks = TaskPool::fixed(16)
    pool frames = StackPool::fixed(32768)
    let sum = async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 4, explicit_yield_worker) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let mut i: i64 = 0
        while i < 4 {
            let _ = g.try_spawn(i)
            i += 1
        }
        let _ = g.close()
        let mut total: i64 = 0
        while true {
            match g.next().await {
                Ok(Some(v)) => {
                    total += v
                },
                Ok(None) => break,
                Err(_) => return -2,
            }
        }
        let _ = g.drain().await
        total
    }
    if sum != 46 {
        return 2
    }

    // 2. s.race cancels heavy compute loop promptly when 5ms timer fires.
    let mut race_tasks = TaskPool::fixed(4)
    let winner = async scope(mut race_tasks) |s| {
        let busy = s.spawn(heavy_busy_loop())
        let timer = s.spawn(short_timer_winner())
        s.race(busy, timer).await
    }
    match winner {
        Ok(v) => {
            if v == 777 { 0 } else { 3 }
        },
        Err(_) => 4,
    }
}
"#;
    let dir = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (_stdout, tel) =
            run_native_with_telemetry(&dir, "yield_and_cancel_under_load", src, backend, &[]);
        assert!(as_bool(&tel, "reconciled"), "{backend}: {tel:?}");
        assert_eq!(as_int(&tel, "handles_live"), 0);
        assert_eq!(as_int(&tel, "premature_reclaim_rejections"), 0);
        assert!(
            as_int(&tel, "coop_explicit_yields") >= 16,
            "expected >= 16 explicit yields ({backend}): {tel:?}"
        );
        assert!(
            as_int(&tel, "coop_budget_yields") > 0,
            "expected busy loop to hit budget yields before cancellation ({backend}): {tel:?}"
        );
        assert!(
            as_int(&tel, "cancellations_acked") >= 1,
            "expected busy loop cancellation acked ({backend}): {tel:?}"
        );
    }
}

#[test]
fn nested_async_calls_and_nested_scopes_inherit_budget_and_preserve_order() {
    let src = r#"
use std::task
use std::channel

fn inner_step(x: i64) -> i64 ! Async {
    let mut i: i64 = 0
    let mut acc: i64 = x
    while i < 8 {
        acc += 1
        i += 1
    }
    acc
}

fn nested_scope_child(a: i64) -> Result[i64, i64] ! Async {
    let mut inner_tasks = TaskPool::fixed(4)
    let mut rounds: i64 = 0
    let mut acc: i64 = 0
    while rounds < 12 {
        let pair = async scope(mut inner_tasks) |s| {
            let x = s.spawn(Ok(inner_step(a + rounds)))
            let y = s.spawn(Ok(inner_step(a + rounds + 1)))
            s.try_join(x, y).await
        }
        match pair {
            Ok((u, v)) => {
                acc += u + v
            },
            Err(e) => return Err(e),
        }
        rounds += 1
    }
    Ok(acc)
}

fn fifo_sender(mut ch: channel::Channel[i64]) -> Result[i64, i64] ! Async {
    let mut i: i64 = 1
    while i <= 20 {
        match ch.send(i) {
            Ok(_) => {},
            Err(_) => return Err(1),
        }
        i += 1
    }
    let _ = ch.close()
    Ok(20)
}

fn fifo_receiver(mut ch: channel::Channel[i64]) -> Result[i64, i64] ! Async {
    let mut expected: i64 = 1
    while true {
        match ch.recv() {
            Ok(Some(v)) => {
                if v != expected {
                    return Err(2)
                }
                expected += 1
            },
            Ok(None) => break,
            Err(_) => return Err(3),
        }
    }
    if expected == 21 { Ok(20) } else { Err(4) }
}

fn main() -> i64 ! Async {
    match task::set_coop_config(task::CoopConfig {
        task_budget: 16,
        max_consecutive_polls: 16,
        reactor_cadence: 8,
    }) {
        Ok(true) => {},
        _ => return 1,
    }

    // 1. Nested scopes + nested async calls run alongside sibling without starvation.
    let mut tasks = TaskPool::fixed(8)
    let r1 = async scope(mut tasks) |s| {
        let a = s.spawn(nested_scope_child(10))
        let b = s.spawn(nested_scope_child(20))
        s.try_join(a, b).await
    }
    match r1 {
        Ok((u, v)) => {
            if u <= 0 || v <= 0 {
                return 2
            }
        },
        Err(_) => return 3,
    }

    // 2. Preserve #116 FIFO channel ordering under aggressive cooperative budgeting.
    pool cp = StackPool::fixed(8192)
    let ch = match channel::bounded[i64](mut cp, 4) {
        Ok(c) => c,
        Err(_) => return 4,
    }
    let r2 = async scope(mut tasks) |s| {
        let tx = s.spawn(fifo_sender(ch))
        let rx = s.spawn(fifo_receiver(ch))
        s.try_join(tx, rx).await
    }
    match r2 {
        Ok((sent, recvd)) => {
            if sent != 20 || recvd != 20 {
                return 5
            }
        },
        _ => return 5,
    }

    // 3. Preserve ordered first-ready s.race tie-breaking (first ready candidate wins).
    let winner = async scope(mut tasks) |s| {
        let first = s.spawn(Ok(111))
        let second = s.spawn(Ok(222))
        s.race(first, second).await
    }
    match winner {
        Ok(w) => {
            if w == 111 { 0 } else { 6 }
        },
        _ => 6,
    }
}
"#;
    let dir = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (_stdout, tel) = run_native_with_telemetry(&dir, "nested_and_order", src, backend, &[]);
        assert!(as_bool(&tel, "reconciled"), "{backend}: {tel:?}");
        assert!(
            as_int(&tel, "coop_budget_yields") >= 10,
            "expected nested scopes/calls to trigger multiple budget yields ({backend}): {tel:?}"
        );
    }
    assert_eq!(run_mir_interp(src), 0);
}

#[test]
fn invalid_config_rejected_disable_mode_and_direct_core_guard() {
    let src = r#"
use std::task

fn spin(n: i64) -> Result[i64, i64] ! Async {
    let mut i: i64 = 0
    while i < n {
        i += 1
    }
    Ok(i)
}

fn main() -> i64 ! Async {
    // Reject invalid/zero/oversized configs without mutating active settings.
    let before = task::coop_config()
    if before.task_budget != task::DEFAULT_COOP_BUDGET {
        return 1
    }
    let bad1 = match task::set_coop_config(task::CoopConfig { task_budget: 0, max_consecutive_polls: 16, reactor_cadence: 16 }) {
        Err(task::CoopInvalidConfig) => 1,
        _ => 0,
    }
    let bad2 = match task::set_coop_config(task::CoopConfig { task_budget: -5, max_consecutive_polls: 16, reactor_cadence: 16 }) {
        Err(task::CoopInvalidConfig) => 1,
        _ => 0,
    }
    let bad3 = match task::set_coop_config(task::CoopConfig { task_budget: task::MAX_COOP_BUDGET + 1, max_consecutive_polls: 16, reactor_cadence: 16 }) {
        Err(task::CoopInvalidConfig) => 1,
        _ => 0,
    }
    let bad4 = match task::set_coop_config(task::CoopConfig { task_budget: 16, max_consecutive_polls: 0, reactor_cadence: 16 }) {
        Err(task::CoopInvalidConfig) => 1,
        _ => 0,
    }
    let bad5 = match task::set_coop_config(task::CoopConfig { task_budget: 16, max_consecutive_polls: 16, reactor_cadence: 0 }) {
        Err(task::CoopInvalidConfig) => 1,
        _ => 0,
    }
    if bad1 + bad2 + bad3 + bad4 + bad5 != 5 {
        return 2
    }
    let still = task::coop_config()
    if still.task_budget != before.task_budget {
        return 3
    }

    // Explicitly disable budgets -> zero budget yields even on large loops.
    if !task::disable_coop_budget() {
        return 4
    }
    if task::coop_config().task_budget != 0 {
        return 5
    }
    let mut tasks = TaskPool::fixed(4)
    let r = async scope(mut tasks) |s| {
        let a = s.spawn(spin(1000))
        let b = s.spawn(spin(1000))
        s.try_join(a, b).await
    }
    match r {
        Ok((a, b)) => {
            if a == 1000 && b == 1000 { 0 } else { 6 }
        },
        _ => 6,
    }
}
"#;
    let dir = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (_stdout, tel) =
            run_native_with_telemetry(&dir, "invalid_and_disable", src, backend, &[]);
        assert!(as_bool(&tel, "reconciled"));
        assert_eq!(
            as_int(&tel, "coop_budget_yields"),
            0,
            "disabled mode must record 0 budget yields ({backend}): {tel:?}"
        );
    }
    assert_eq!(run_mir_interp(src), 0);

    // Direct core::coop_* calls outside std::task must fail typechecking.
    let bad_direct = r#"
fn main() -> i64 ! Async {
    core::coop_yield("", 0)
}
"#;
    let bad_file = dir.join("direct_coop_fail.tr");
    fs::write(&bad_file, bad_direct).unwrap();
    let check = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", dir.join("cache"))
        .args(["check"])
        .arg(&bad_file)
        .output()
        .unwrap();
    assert!(
        !check.status.success(),
        "direct core::coop_yield outside std::task must be rejected"
    );
}

#[test]
fn sim_test_deterministic_replay_and_env_isolation() {
    let sim_src = r#"
use std::task
use std::channel

fn sim_worker(id: i64) -> Result[i64, i64] ! Async {
    let mut i: i64 = 0
    let mut acc: i64 = id
    while i < 60 {
        acc += 1
        if i == 30 {
            let _ = task::yield_now()
        }
        i += 1
    }
    Ok(acc)
}

@sim_test
fn deterministic_coop_fairness() ! Async {
    // Seeded simulation must ignore host TROUT_COOP_BUDGET env and start with default budget.
    let initial = task::coop_config()
    assert(initial.task_budget == task::DEFAULT_COOP_BUDGET)

    assert(match task::set_coop_config(task::CoopConfig {
        task_budget: 16,
        max_consecutive_polls: 4,
        reactor_cadence: 4,
    }) {
        Ok(true) => true,
        _ => false,
    })

    let mut tasks = TaskPool::fixed(32)
    pool frames = StackPool::fixed(65536)
    let sum = async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 8, sim_worker) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let mut i: i64 = 0
        while i < 8 {
            let _ = g.try_spawn(i)
            i += 1
        }
        let _ = g.close()
        let mut acc: i64 = 0
        while true {
            match g.next().await {
                Ok(Some(v)) => {
                    acc += v
                },
                Ok(None) => break,
                Err(_) => return -2,
            }
        }
        let _ = g.drain().await
        acc
    }
    assert(sum == 28 + 8 * 60)
}
"#;
    let dir = NativeScratch::create().unwrap();
    let sim_file = dir.join("sim_coop.tr");
    fs::write(&sim_file, sim_src).unwrap();

    // Run twice with different host TROUT_COOP_BUDGET env values; both must pass identically.
    for env_val in ["off", "8"] {
        let out = Command::new(env!("CARGO_BIN_EXE_trout"))
            .env("TROUT_CACHE_DIR", dir.join("cache"))
            .env("TROUT_COOP_BUDGET", env_val)
            .args(["test", "--seed", "42"])
            .arg(&sim_file)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "sim test failed with TROUT_COOP_BUDGET={env_val}:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("test deterministic_coop_fairness ... ok")
                && stdout.contains("1 passed; 0 failed"),
            "unexpected sim test output: {stdout}"
        );
    }
}

#[test]
fn persistent_executor_coexistence_sync_zero_overhead_and_wasm32_conformance() {
    // 1. Mixed workload: #234 persistent executor workers (0 budget checks) + budgeted owning
    //    scheduler compute task + short timer.
    let mixed_src = r#"
use std::task
use std::clock

fn exec_cpu(x: i64) -> Result[i64, i64] {
    let mut i: i64 = 0
    let mut acc: i64 = x
    while i < 5000 {
        acc += (i % 5)
        i += 1
    }
    Ok(acc)
}

fn budgeted_owner_loop() -> Result[i64, i64] ! Async {
    let mut i: i64 = 0
    let mut acc: i64 = 0
    while i < 1000 {
        acc += 1
        i += 1
    }
    Ok(acc)
}

fn main() -> i64 ! Async, Thread, Clock {
    match task::set_coop_config(task::CoopConfig {
        task_budget: 32,
        max_consecutive_polls: 16,
        reactor_cadence: 8,
    }) {
        Ok(true) => {},
        _ => return 1,
    }
    pool ep = StackPool::fixed(8192)
    let exec = match task::executor_start(mut ep, task::ExecutorConfig { workers: 2, queue_capacity: 32 }) {
        Ok(e) => e,
        Err(_) => return 2,
    }
    let mut tasks = TaskPool::fixed(16)
    pool frames = StackPool::fixed(32768)
    let group_sum = async scope(mut tasks) |s| {
        let mut g = match s.group_on(mut frames, 4, exec, exec_cpu) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let mut i: i64 = 0
        while i < 4 {
            let _ = g.try_spawn(i)
            i += 1
        }
        let _ = g.close()
        let mut acc: i64 = 0
        while true {
            match g.next().await {
                Ok(Some(v)) => {
                    acc += v
                },
                Ok(None) => break,
                Err(_) => return -2,
            }
        }
        let _ = g.drain().await
        acc
    }
    let _ = exec.shutdown()

    let mut st_tasks = TaskPool::fixed(4)
    let st_res = async scope(mut st_tasks) |s| {
        let a = s.spawn(budgeted_owner_loop())
        let b = s.spawn(Ok(if clock::sleep_ms(1).await { 1 } else { 0 }))
        s.try_join(a, b).await
    }
    match st_res {
        Ok((cnt, woke)) => {
            if cnt == 1000 && woke == 1 && group_sum > 0 { 0 } else { 3 }
        },
        _ => 4,
    }
}
"#;
    let dir = NativeScratch::create().unwrap();
    for backend in ["cranelift", "llvm"] {
        let (_stdout, tel) =
            run_native_with_telemetry(&dir, "mixed_exec_and_coop", mixed_src, backend, &[]);
        assert!(as_bool(&tel, "reconciled"), "{backend}: {tel:?}");
        assert!(
            as_int(&tel, "coop_budget_yields") > 0,
            "expected budgeted owner loop to yield ({backend}): {tel:?}"
        );
    }

    // 2. Ordinary synchronous loop must emit ZERO coop/runtime calls in LLVM IR.
    let sync_src = r#"
fn sync_sum(n: i64) -> i64 {
    let mut i: i64 = 0
    let mut s: i64 = 0
    while i < n {
        s += i
        i += 1
    }
    s
}

fn main() -> i64 {
    sync_sum(100)
}
"#;
    let sync_file = dir.join("sync_only.tr");
    fs::write(&sync_file, sync_src).unwrap();
    let sync_ir = Command::new(env!("CARGO_BIN_EXE_trout"))
        .env("TROUT_CACHE_DIR", dir.join("cache"))
        .args(["build", "--emit-ir", "--release"])
        .arg(&sync_file)
        .output()
        .unwrap();
    assert!(sync_ir.status.success());
    let sync_ir_text = String::from_utf8_lossy(&sync_ir.stdout);
    assert!(
        !sync_ir_text.contains("trout_rt_io"),
        "synchronous loop must emit zero cooperative budget runtime calls"
    );

    // 3. Wasm32 IR emission + execution when Wasm runtime is available.
    let wasm_src = r#"
use std::task

fn worker(x: i64) -> Result[i64, i64] ! Async {
    let mut i: i64 = 0
    let mut acc: i64 = x
    while i < 40 {
        acc += 1
        if i == 20 {
            let _ = task::yield_now()
        }
        i += 1
    }
    Ok(acc)
}

fn main() -> i64 ! Async {
    let _ = task::set_coop_config(task::CoopConfig {
        task_budget: 8,
        max_consecutive_polls: 4,
        reactor_cadence: 4,
    })
    let mut tasks = TaskPool::fixed(8)
    pool frames = StackPool::fixed(16384)
    let sum = async scope(mut tasks) |s| {
        let mut g = match s.group(mut frames, 4, worker) {
            Ok(gr) => gr,
            Err(_) => return -1,
        }
        let mut i: i64 = 0
        while i < 4 {
            let _ = g.try_spawn(i)
            i += 1
        }
        let _ = g.close()
        let mut acc: i64 = 0
        while true {
            match g.next().await {
                Ok(Some(v)) => {
                    acc += v
                },
                Ok(None) => break,
                Err(_) => return -2,
            }
        }
        let _ = g.drain().await
        acc
    }
    if sum == 6 + 160 { 0 } else { 1 }
}
"#;
    let wasm_file = dir.join("wasm_coop.tr");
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
