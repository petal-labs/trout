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

## Sharing state between tasks and requests

Each task, and each HTTP connection, works on its own copy of the values it gets. To share one value, put it in a `State`. Every copy of the state refers to the same value:

```trout
use std::clock

use std::http

use std::state

pub struct Counter {
    pub started: i64,
    pub finished: i64,
}

pub struct App @p {
    counter: state::State[Counter],
}

impl http::Handler for App {
    pub fn handle(self, mut p: @stack, request: http::Request) -> Result[http::Response, http::HttpError] @p ! Alloc(p), Async, Clock {
        self.counter.with(|mut c| {
            c.started += 1
        })
        let _ = clock::sleep_ms(10).await
        let waiting = self.counter.with(|mut c| {
            c.finished += 1
            c.started - c.finished
        })
        if waiting == 0 {
            http::response_text(mut p, http::status_ok(), "done, and nobody is waiting")
        } else {
            http::response_text(mut p, http::status_ok(), "done")
        }
    }
}

@test
fn test_copies_share_one_value() {
    pool p = StackPool::fixed(256)
    match state::new(mut p, Counter { started: 0, finished: 0 }) {
        Ok(counter) => {
            let copy = counter
            copy.with(|mut c| {
                c.started += 1
            })
            assert_eq(counter.get().started, 1)
        },
        Err(_) => assert(false),
    }
}
```

`with` lends the value to one function at a time, and that function can't use `.await`. Nobody sees a half-finished change, so you don't need a lock. Between two calls of `with`, other requests can change the value.

Three rules keep this safe, and the compiler checks the first two:

- Anything you store in the state must live as long as the state. To keep text from a request, copy it into a longer-lived pool first.
- A state stays on the scheduler that made it. It can't go to another thread. Use `std::thread::Mutex` there.
- Don't use a state inside its own `with`. That stops the program.

A slice that you take out of `with` still points to the shared memory, so another request can change its elements while you wait.

`handle` takes `self`, not `mut self`, because a change to a plain field would be lost when the connection closes. The same state works with `serve_tcp` and `serve_tcp_concurrent`. The [snip example](https://github.com/petal-labs/trout/tree/main/examples/apps/snip) keeps its links this way.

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
