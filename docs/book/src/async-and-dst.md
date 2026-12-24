# Structured Async & Deterministic Simulation

Trout compiles `! Async` functions into fixed-size stackless `FutureFrame` state machines inside explicit per-scope `TaskPool`s. There is no global background executor and no detached fire-and-forget task spawning.

## Deterministic Simulation Testing (`@sim_test`)

The same compiled code runs against real OS sockets/files (`OsRuntime`, epoll/kqueue) in production and against a seeded virtual-clock simulator (`SimRuntime`) inside `@sim_test`. Every `@sim_test` runs twice with the same seed and asserts bit-identical event traces, zero leaked handles, and zero unacknowledged cancellations:

```trout
use std::clock

use std::fs

use std::rand

@sim_test
fn sim_virtual_fs_clock_and_rand() ! FS, Clock, Rand {
    pool p = StackPool::fixed(4096)
    let mut f = match fs::create(mut p, "/sim/state.txt") {
        Ok(v) => v,
        Err(_) => {
            assert(false)
            return
        },
    }
    assert_eq(fs::write_text(mut f, "ready"), 5)
    assert(fs::close(move f))
    let content = match fs::read_file(mut p, "/sim/state.txt") {
        Ok(b) => b,
        Err(_) => {
            assert(false)
            return
        },
    }
    assert_eq(content, "ready")
    let t0 = clock::now_ms()
    let r1 = match rand::below(1000) {
        Ok(v) => v,
        Err(_) => {
            assert(false)
            return
        },
    }
    assert(t0 >= 0)
    assert(r1 < 1000)
}
```

Run deterministic simulations with an explicit seed and optional event trace:

```bash
trout test --seed 0xA1B2_C3D4 --trace my_sim.tr
trout sim --seed 0xA1B2_C3D4 --json
```

With the WASI Preview 1 runtime bundle, `trout test --target wasm32-wasip1 --seed 42 --trace my_sim.tr` replays a simulation inside WebAssembly. The simulator supplies its own clock, randomness, files and sockets. [Run the sim_client example](https://github.com/petal-labs/trout/tree/main/examples/apps/sim_client#replay-with-wasi)

## Disjoint Subpools Across `async scope` (`E0305`)

Concurrent sibling tasks spawned inside `async scope(mut tasks) |s|` cannot share a single mutable `@stack` cursor. Split the pool first via `p.try_split(...)`:

```trout,compile-fail
fn bad_concurrent_pool(mut tasks: TaskPool, mut p: @stack) ! Async, Alloc(p) {
    async scope(mut tasks) |s| {
        let a = s.spawn(fetch_a(mut p))
        let b = s.spawn(fetch_b(mut p))
        s.try_join(a, b).await
    }
}
```
