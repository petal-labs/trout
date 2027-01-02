# Trout Language Specification — v0.3 Additive Draft

This document specifies the additive language and toolchain extensions introduced in the **v0.3** series on top of the frozen [Spec v0.1](spec-v0.1.md) and additive [Spec v0.2](spec-v0.2.md) baselines. The alpha [module namespace addendum](spec-module-namespaces.md#visibility-and-exports-p1) defines file ownership and visibility. Earlier programs that used private declarations across modules must declare the required visibility. Tier 1 (cvc5) is removed in v0.3: the verifier is Tier 0 only, and `trout-kernel` (`KERNEL_VERSION = "trout-kernel-0.1.0"`) accepts only the Alethe rules Tier 0 emits (`assume` and `step` with `la_generic`, `resolution`, `refl`, `bounds_elim`). Packages' `proofs/` folders are ignored.

---

## 1. Async Effect Polymorphism (`[!E]` + `! Async`)

Spec v0.1 §6.1 restricted effect polymorphism (`[!E]`) to synchronous effects only (`E0313`). Spec v0.3 lifts this restriction so higher-order combinators (such as `std::slice::map_slice`, `std::slice::filter_slice`, retry wrappers, and nested combinators) can abstract cleanly over both pure/synchronous callbacks and `! Async` callbacks while preserving zero-GC stackless `FutureFrame` determinism and Proof-vs-Layout incremental separation.

### 1.1 Effect Variable Bounds & Authority

- **Unbounded effect variable `[!E]`**: May be instantiated with the empty effect set, any synchronous effects (`! IO`, `! Alloc(p)`, etc.), or `! Async` (including combinations such as `! Async, Clock`).
  - Inside the body of a function declaring `[!E]` without an `Async` bound, calling a callback parameter whose type carries `! E` is permitted; executing `.await` or `async scope` directly inside the body still requires `! Async` or an explicit `[!E: Async]` bound (`E0315`).
- **Async-bounded effect variable `[!E: Async]`**: Guarantees `Async` authority inside the function body (`.await` and `async scope` are valid when `! E` is declared in the function's effect list) and requires callers to hold `! Async` authority (`E0315`/`E0316`).
- **Sync-bounded effect variable `[!E: Sync]`**: Explicitly restricts instantiations to non-`Async` effects. Instantiating `[!E: Sync]` with `[!Async]` or passing a suspending callback emits **`E0313`**. Combining contradictory `Sync` and `Async` bounds on the same effect variable (`[!E: Sync + Async]`) also emits **`E0313`**.

### 1.2 Callback Suspension & Call-Site Propagation

- Passing an inline suspending closure (`|x| op(x).await`), a local suspending closure binding, or a named `! Async` function reference to:
  - a callback parameter whose type declares `! Async` or an eligible polymorphic `! E` is **permitted** when the enclosing caller holds `! Async` authority; otherwise the checker emits **`E0315`/`E0316`**.
  - a strictly synchronous callback parameter (`fn(T) -> U` without `Async` or non-`Sync` `! E`) is **rejected** with **`E0316`** (`synchronous callback cannot suspend or call an Async function`).
  - a `[!E: Sync]` callback parameter is **rejected** with **`E0313`**.
- Instantiating `[!Async]` explicitly at a call site (`combinator[!Async](...)`) requires `! Async` (or `[!E: Async]`) in the enclosing function (`E0315`).
- **Disjoint subpool enforcement (`E0305`)**: Within `async scope(mut tasks) |s| { ... }`, concurrent `s.spawn(...)` tasks are checked recursively through closure arguments passed to effect-polymorphic combinators so overlapping mutable pool accesses remain statically rejected.

### 1.3 Monomorphization, Stackless `FutureFrame` Sizing & Incremental Separation

- **Zero-overhead pure/sync specialization**: Instantiating a `[!E]` combinator with pure or synchronous callbacks lowers to a standard synchronous MIR function with no `FutureFrame` allocation or layout entry.
- **Static async specialization**: Instantiating a `[!E]` combinator with `! Async` callbacks (both sequentially and inside `async scope` `s.spawn(...)` tasks) specializes the combinator into the caller's fixed-size stackless state machine, preserving eager sibling cancellation and `TaskPool` completion-before-reclaim ordering (`async.cancel` -> `async.ack` -> `async.reclaim`).
- **Proof-vs-Layout graph separation (`trout-db`)**:
  - Async-instantiated combinators receive a deterministic `AsyncFrameLayout` keyed as `<fn>[!Async]` in `CheckOutput::async_frames` (and visible via `trout query layout --json`), incorporating locals live across polymorphic callback suspension points and embedded callee subframes.
  - Editing the body of an async callback callee or a polymorphic combinator behind unchanged `spec` contracts rebuilds the affected `FutureFrame` layouts in `trout-db::query_async_frame_layout` **without** invalidating cached caller proof certificates in `trout-db::query_proof`.

### 1.4 Scoped races, channels and timers

An async scope can end with `s.race(a, b, ...).await`. Each operand names a distinct child spawned in that scope. All spawned children participate and return the same type. The first child to complete supplies its value, including an `Err` value. When several children are ready, their spawn order determines which runs first. A waiting child retains its fixed-size future frame while its siblings run. Cancellation propagates into nested scopes. Each losing child acknowledges cancellation and releases its live resources before the enclosing scope reclaims its task slots.

`std::clock::race(left, right)` takes two zero-argument callbacks. `select(left, right)` accepts different result types and wraps the winner in `First` or `Second`. Both operations require `Async` and the effects of their callbacks. Concurrent callbacks follow the disjoint mutable pool rule in §1.2. `timeout(duration, f)` also requires `Clock`. It measures its deadline from entry, returns `Ok(value)` when the callback wins, and reports `Elapsed` when the timer wins. `interval(period)` sets the first tick one positive period from creation. Each successful `tick().await` advances one period from the previous scheduled tick, including when the caller missed one or more ticks.

`std::channel::bounded[T](mut p, capacity)` reserves the queue and its positive number of message slots in the caller's pool. `oneshot[T](mut p)` reserves one slot and closes after its first successful send. Copies of either handle share queue state and retain its pool lifetime. Messages are received in FIFO order. A full open channel returns `Ok(false)` from `try_send`. An empty open channel returns `Err(Empty)` from `try_recv`. Closing rejects subsequent sends with `Closed`, wakes blocked senders and receivers, and permits previously queued values to drain before receivers observe `Ok(None)`.

A message can contain numbers, booleans, tuples, records and variants with copyable payloads. Static string literals can travel in a channel. When a payload contains a string or byte view, the sender must supply a literal whose backing storage is static. The compiler checks the concrete type on specialization and rejects linear handles, pools and slices inside messages. These rules apply to oneshots as well as bounded channels.

`send` and `recv` require `Async`. A send to a full channel or a receive from an empty open channel parks the current child. Each successful transfer wakes the oldest eligible peer across the enclosing and nested scopes. A call that must park outside a scheduled child reports `Unavailable`. Cancellation removes the child's pending wait before its task slot can be reused. The simulated and host schedulers use the same wake order.

### 1.5 Bounded Dynamic Task Groups (`std::task`)

Inside `async scope(mut tasks) |s|`, a caller may create at most one homogeneous fixed-capacity dynamic task group using:
- `s.group(mut frames, capacity, worker)` / `s.group_budgeted(mut frames, capacity, budget_bytes, worker)` for `worker: fn(In) -> Result[Out, E] ! ...`
- `s.group_with(mut frames, capacity, ctx, worker)` / `s.group_with_budget(mut frames, capacity, budget_bytes, ctx, worker)` for `worker: fn(Ctx, In) -> Result[Out, E] ! ...`

Dynamic task groups cannot be mixed with static `s.spawn`/`try_join`/`race` in the same `async scope`, though a dynamic group may appear inside an outer `async scope` (such as `s.race`) and cancels cleanly if the enclosing scope cancels the producer.

- **Single reusable child frame & fixed capacity bounds:** Each specialization lowers to **one** reusable stackless coroutine poll function without unrolling `capacity` into the program. At creation, the runtime validates `1 <= capacity <= tasks.capacity` and `capacity <= std::task::MAX_GROUP_CAPACITY` (`65_536`), checks every alignment, multiplication, and addition for overflow before allocating, and reserves `capacity` disjoint frames once from `mut frames: @stack`. Invalid or overflowing capacities return `Err(GroupError::InvalidCapacity)`; insufficient backing storage returns `Err(GroupError::PoolExhausted)`; a byte budget too small for even one slot returns `Err(GroupError::BudgetExceeded)`. If runtime group initialization fails for any reason after frame-pool allocation, the compiler-emitted rollback restores `frames.used` atomically without consuming backing pool space.
- **Per-task, shared, and external memory accounting (`TaskMemoryBudget`):**
  - *Per-task (`slot_bytes = frame_bytes + runtime_slot_bytes`)*: Each live slot reserves its target-aligned compiler coroutine frame (`frame_bytes`, including parameters, locals live across `.await`, nested async subframes, specialized `[!Async]` callbacks, and disjoint child `StackPool::fixed(N)` arenas lifted into the frame) plus fixed per-slot runtime bookkeeping (`runtime_slot_bytes`: 404 B on 64-bit native LP64/LLP64 targets; 240 B on 32-bit `wasm32` targets).
  - *Shared per-group (`shared_bytes`)*: Fixed `TaskGroupRuntime` header, producer task slot, and ring-queue headers independent of `capacity` (864 B on 64-bit native targets; 528 B on 32-bit `wasm32`).
  - *Separately bounded external host resources*: OS socket send/receive kernel buffers (reference bound: 64 KiB/connection), TLS 1.3 session/record state (`rustls`, reference bound: 48 KiB/connection), and native OS worker thread stacks (`0` in single-threaded async mode; 2 MiB/thread when using `! Thread`) live outside Trout's coroutine frames and are accounted separately via `ExternalResourceBudgets` rather than silently omitted or conflated with `frames`.
  - *Live queries & telemetry*: `g.frame_bytes()`, `g.slot_bytes()`, `g.shared_bytes()`, `g.reserved_bytes()`, and `g.budget_bytes()` expose exact runtime accounting; `task::checked_group_budget(capacity, frame_bytes, runtime_slot_bytes, shared_bytes)` provides overflow-checked sizing in Trout; `TroutDb::query_task_group_budget(fn_name, capacity)` exposes target-aware compiler sizing and invalidates cached layouts (`trout-layout-graph-v3`) and objects (`trout-object-cache-v5`) when frame or child-pool layouts change without invalidating unrelated verified specs. Opt-in `TROUT_TELEMETRY_OUT` reports `budget_rejections`, `transfer_failures`, `reserved_frame_bytes_{live,peak}`, and `reserved_runtime_bytes_{live,peak}` with zero overhead when disabled.
- **Admission, backpressure, budget vs full separation, and non-deadlocking progress:**
  - `try_reserve() -> Result[Permit, GroupError]` and `reserve().await -> Result[Permit, GroupError] ! Async` reserve a slot and its per-slot byte budget atomically via a linear `Permit @p` that must be consumed by `spawn_reserved(move permit, input)` or released by `release_permit(move permit)`.
  - `try_spawn(input)` and `spawn(input).await` return `Result[bool, SpawnError[In]]`, returning `input` untouched inside `SpawnFull(input)`, `SpawnBudgetExceeded(input)`, `SpawnDrainRequired(input)`, `SpawnClosed(input)`, `SpawnFailed(input)`, or `SpawnCancelled(input)` on refusal so linear connection handles are never lost or leaked.
  - **Budget vs Full separation:** When free slot capacity remains (`live < capacity`) but admitting another slot would exceed `budget_bytes`, reservation fails with `GroupError::BudgetExceeded` / `SpawnError::SpawnBudgetExceeded(input)` (and increments `budget_rejections`) without mutating slot counts or reserved bytes. When `live == capacity`, refusal returns `GroupError::Full` / `SpawnError::SpawnFull(input)` (or `DrainRequired` / `SpawnDrainRequired(input)` when completions sit undrained so single-owner producer/consumer loops never deadlock).
- **Completion ordering, fail-fast errors, and structured cancellation:**
  - `try_next() -> Result[Option[Out], NextError[E]]`, `next().await -> Result[Option[Out], E] ! Async`, and `next_timeout(timeout_ms).await -> Result[Option[Out], E] ! Async` dequeue completions in **FIFO completion order** (each slot and its reserved bytes are reclaimed only after its result is consumed or drained). `next_timeout(timeout_ms)` wakes immediately when any child finishes or returns `Ok(None)` if `timeout_ms` elapses while children remain in flight.
  - The first child returning `Err(e)` records the **first causal error**, closes admission (`is_failed() == true`), discards undrained `Ok` completions, cancels all active siblings, and delivers `Err(e)` once via `next().await`, `next_timeout(timeout_ms).await`, `try_next()`, or `drain().await`. Subsequent admission attempts return `Failed`/`SpawnFailed(input)`.
  - `close()` rejects new admission with `Closed`/`SpawnClosed(input)` while allowing in-flight children to finish and drain. `cancel_all()` closes admission, cancels active children, acknowledges in-flight I/O, closes child-owned handles, and discards undrained completions (`Cancelled`/`SpawnCancelled(input)` on new admission).
  - `drain().await -> Result[i64, E] ! Async` closes admission, drives remaining children to completion, reclaims every slot, and returns the count of drained `Ok` results or the undelivered first causal `Err`. Exiting the enclosing `async scope` (normally or via early `return`/`?`) automatically cancels, acknowledges, and reclaims any remaining slots so no child or handle can escape.
- **Generation-checked slots & stale-wake rejection:** Every slot carries a packed `(generation, index)` `SlotId`. Reclaimed slots increment their generation only after cleanup and I/O acknowledgements finish (`E0412` enforces completion-before-reclaim); any late event or stale ready-queue entry referencing a previous generation is rejected without affecting the replacement task and counted in telemetry (`stale_wakes_rejected`).
- **Permitted ownership transfer matrix & diagnostics (`E0321`, `E0320`, `E0305`, `E0412`):**

  | Transfer Class | Examples | `Ctx` | `In` | `Out` / `E` | Diagnostic if Violated |
  | --- | --- | --- | --- | --- | --- |
  | Copied pure value | Scalars (`i64`, `bool`, `f64`, `u128`), tuples, `[T; N]`, records/enums with copyable fields, `std::thread` sync handles | Allowed | Allowed | Allowed | — |
  | Exclusive connection move | `net::TcpStream`, `tls::TlsStream`, `net::UnixStream` (top-level `move` parameter) | Rejected | Allowed (`move` required) | Rejected | `E0321` (missing `move`, in `Ctx`/`Out`/`E`, or nested inside struct/enum/tuple/array); `E0320` (duplicate move / use-after-move) |
  | Disjoint subpool | Local `pool scratch = StackPool::fixed(N)` allocated inside the worker | N/A | N/A | N/A | Allowed inside worker; passing `Chunk[T]` or external `@stack` pool parameter is rejected (`E0321` / `E0305`) |
  | Borrowed frame/pool view | `Str`, `Bytes`, `Slice`, `MutSlice`, `dyn Spec`, `@p`-pinned structs, `[Str; N]`, `Detached*` | Rejected | Rejected | Rejected | `E0321` |
  | Scheduler-pinned resource | `TcpListener`, `TlsListener`, `UnixListener`, `UdpSocket`, `File`, `Mmap`, `Channel`, `Oneshot`, `StackPool`, `TaskPool`, `TaskGroup`, `Permit` | Rejected | Rejected | Rejected | `E0321` (compile-time); `GROUP_ERR_TRANSFER_FAILED` (runtime defense-in-depth on `reown`) |
  | Outer lexical capture | Direct or nested closure referencing an outer local or `self` | N/A | N/A | N/A | `E0321` |

  Passing vs failing transfer examples:
  ```trout
  // PASS: exclusive `move` connection handoff + worker-local disjoint pool
  fn handle_conn(move stream: net::TcpStream) -> Result[i64, i64] ! Async, Net {
      pool scratch = StackPool::fixed(4096)
      let _ = net::close_stream(move stream)
      Ok(1)
  }

  // FAIL [E0321]: borrowed view (`Str`), scheduler-pinned listener, or nested outer capture
  // fn bad_view(s: Str) -> Result[i64, i64] { Ok(0) }                  // E0321
  // fn bad_listener(move l: net::TcpListener) -> Result[i64, i64] ...  // E0321
  // s.group[i64, i64, i64](mut frames, 2, |x| { let f = |y| y + outer; Ok(f(x)) }) // E0321
  ```

  - **Single-owner handle transfer (`reown`) and cleanup matrix:** Admitting a `TcpStream`/`TlsStream`/`UnixStream` validates slot readiness and transfers runtime ownership (`Network::reown`, rejecting non-stream handles such as listeners or UDP sockets atomically with `GROUP_ERR_TRANSFER_FAILED` and releasing the slot permit on failure) before the child runs:
    1. *Refused admission (`try_spawn`/`spawn` returns `Err(Spawn*(stream))`)*: ownership never transfers; caller retains and closes `stream`.
    2. *Normal child exit / child error*: child closes `stream` (or slot reclaim closes any handle still attached to the slot if the child returned without closing it).
    3. *Sibling fail-fast / `cancel_all()` / scope exit / outer cancellation*: child cancellation acknowledges pending I/O (`E0412` invariant) and closes every handle attached to the slot exactly once before slot reclaim (`handles_live == 0`).
- **Worked sizing example — 256-connection concurrent HTTP/TLS server (64-bit Linux/macOS/Windows):**
  - Target: `capacity = 256` concurrent connections, single scheduler thread (`worker_threads = 0`), HTTP/1.1 + TLS 1.3 handler using `per_connection_bytes = 131_072` (128 KiB coroutine frame including lifted request/response `StackPool`s):
    - *Task-owned coroutine frames (`frames` pool)*: `256 * 131_072 = 33_554_432` B (**32.00 MiB** virtual reservation via `StackPool::virtual`; demand-paged so idle slots consume 0 physical RSS).
    - *Task-owned runtime bookkeeping*: `shared_bytes (864 B) + 256 * runtime_slot_bytes (404 B) = 104_288` B (**101.8 KiB**).
    - *Total Trout task-owned budget (`checked_group_budget`)*: **33,658,720 B (~32.10 MiB)**.
    - *Separately bounded external host resources (`ExternalResourceBudgets::STANDARD_SERVER`)*:
      - OS socket kernel buffers: `256 * 64 KiB = 16.00 MiB`
      - TLS 1.3 session/record state (`rustls`): `256 * 48 KiB = 12.00 MiB`
      - Worker OS thread stacks: `0 B` (single-threaded reactor; `+ 2.00 MiB` per worker thread if `! Thread` workers are added)
      - Total external host budget: **28.00 MiB** (TLS) or **16.00 MiB** (plain TCP).
    - *Combined worst-case host footprint at 256 active TLS connections*: **~60.10 MiB** (32.10 MiB task-owned + 28.00 MiB external), strictly bounded before accepting connection #1.
- **Portability & determinism:** Native (`OsRuntime`), deterministic simulation (`SimRuntime` / `@sim_test`), the MIR reference interpreter, and WebAssembly (`wasm32-wasip1`, `wasm32-unknown-unknown`) share the same stackless lowering, target-aware layout checks, and scheduler invariants. Non-threaded programs execute entirely on the caller's single scheduler thread (`threads_spawned == 0`).

### 1.6 Concurrent HTTP/1.1 TCP & TLS Serving (`std::http`, `std::tls`)

`std::http` provides opt-in bounded concurrent serving on a single scheduler thread via `Server::serve_tcp_concurrent`, `Server::serve_tcp_concurrent_stats`, `Server::serve_tls_concurrent`, and `Server::serve_tls_concurrent_stats`, configured by `ConcurrentServerConfig` (leaving existing `ServerConfig`, serial `serve_tcp*`/`serve_tls*`, `serve_conn`/`serve_tls_conn`, and `Handler` unchanged):

- **Split TLS transport accept & suspendable handshake:** `tls::accept_raw(mut p, mut listener, timeout_ms)` (`Op::TlsAcceptRaw`) performs TCP acceptance and creates an unhandshaked `TlsStream`, while `tls::handshake(mut stream, timeout_ms)` / `TlsStream::handshake(timeout_ms)` (`Op::TlsHandshake`) advances TLS 1.3 negotiation, mTLS client-certificate verification, and SPIFFE URI authorization independently inside each connection's bounded task slot. Pending handshakes count against `max_connections`; stalled or unauthorized handshakes time out or fail locally and release their slot without invoking `Handler::handle` or disrupting sibling connections. Existing `tls::accept` preserves its combined deadline and behavior.
- **Reserve-before-accept admission & ownership:** The server owns the listener in its enclosing scope, reserves a slot via `g.try_reserve()` before accepting, transfers each accepted stream into the reserved slot via `g.spawn_reserved(move permit, move stream)`, and calls `g.release_permit(move permit)` on accept timeout or transient error. Each slot runs `serve_conn` or `serve_tls_conn` with its own handler value and disjoint local request/response buffers. Per-connection HTTP/TLS errors (`400`/`408`/`413`/`431`/`501`, disconnects, failed handshakes) are tallied in `ConcurrentStats` without failing sibling slots; fatal listener errors (`InvalidInput`, `Unsupported`, `PermissionDenied`, `Unavailable`, `InvalidConfiguration`, pool exhaustion) terminate serving and return `Err(HttpError)`.
- **Memory sizing:** Concurrent servers validate `max_connections >= 1` and `per_connection_bytes >= 1` via `task::checked_frame_bytes(max_connections, per_connection_bytes)` (returning `Err(HttpError::InvalidConfig)` and closing the listener on invalid or overflowing budgets) and allocate the slot backing pool via `StackPool::virtual(total_bytes)` (`! Mem`). `default_concurrent_config()` sets `max_connections = 64` and `per_connection_bytes = 131_072` (128 KiB per slot, covering the ~85–95 KiB lifted `serve_conn`/`serve_tls_conn` frame plus local buffers; demand-paged so untouched slots consume zero RSS). Applications whose `Handler` lifts larger stack pools should raise `per_connection_bytes` accordingly.
- **Overload policies (`OverloadPolicy`):**
  - `Backpressure` (default): stops calling `accept` while `live == max_connections` and waits on `g.next_timeout(accept_poll_ms)` so completions and shutdown signals still make immediate progress.
  - `Reject503`: while full, accepts up to `max_reject_burst` waiting connections per turn; on TCP writes a bounded `HTTP/1.1 503 Service Unavailable` response with `Connection: close` and closes the stream, and on TLS closes the unhandshaked stream immediately without spending CPU on a TLS handshake.
- **Graceful shutdown:** Signaling `shutdown: channel::Channel[bool]` (latched on first receipt or close) stops new admission, calls `g.close()`, drains in-flight connections up to `shutdown_grace_ms`, cancels any remaining slots via `g.cancel_all()`, awaits `g.drain()` to acknowledge in-flight I/O and close every stream, and closes the listener exactly once (`handles_live == 0`, `live_tasks == 0`, `threads_spawned == 0`).
- **Target availability:** Concurrent TCP HTTP serving works on native targets (`OsRuntime`) and deterministic `@sim_test` (`SimRuntime`). TLS listeners and handshakes are native-only and return `tls::Unavailable` in `SimRuntime` and on WebAssembly (`wasm32-unknown-unknown`, `wasm32-wasip1`); live TCP listening is unsupported on WebAssembly targets.

### 1.7 Opt-in Persistent Multithreaded Executor (`std::task`)

Applications that need multi-core CPU parallelism across dynamic task groups without spawning OS threads per task or per round can opt into a bounded, persistent worker pool via `std::task` (`! Thread` required):

- **Explicit configuration & lazy worker lifecycle:**
  - `task::executor_start(mut p, ExecutorConfig { workers, queue_capacity })` validates `1 <= workers <= MAX_EXECUTOR_WORKERS` (`256`) and `1 <= queue_capacity <= MAX_EXECUTOR_QUEUE` (`65_536`) (returning `Err(ExecInvalidConfig)` on invalid bounds) and returns a linear `task::Executor @p`.
  - **Lazy startup & zero default overhead:** Starting an executor spawns **0 OS threads** until `exec.warm_up()` or the first task submission. Programs that do not call `executor_start` remain strictly single-threaded (`threads_spawned == 0`) and dead-strip the `Subsystem::Thread` executor implementation via per-subsystem runtime dispatch.
  - **Fixed worker stack cost & rollback:** Each native worker thread is spawned with a fixed 2 MiB OS stack (`EXECUTOR_WORKER_STACK_BYTES = 2_097_152`, matching `ExternalResourceBudgets`). If spawning worker `k` fails partway through startup, workers `0..k` are shut down and joined before returning `Err(ExecSpawnFailed)`.
  - **Orderly shutdown:** `exec.shutdown()` (consuming `move self`) stops new admissions, drains/cancels pending queued jobs, signals every worker thread, joins all spawned OS threads (`threads_live == 0`), and releases the handle. Live inspection methods expose `workers()`, `active_workers()`, `queue_capacity()`, `queued()`, `inflight()`, `completed()`, `queue_full_count()`, and `is_closed()`.
- **Executor-backed scoped task groups:**
  - Inside `async scope(mut tasks) |s|`, `s.group_on(mut frames, capacity, exec, worker)`, `s.group_with_on(mut frames, capacity, exec, ctx, worker)`, `s.group_budgeted_on(mut frames, capacity, budget_bytes, exec, worker)`, and `s.group_with_budget_on(mut frames, capacity, budget_bytes, exec, ctx, worker)` attach a bounded dynamic task group to a borrowed `exec: Executor` (requiring `! Thread` on the enclosing function, `E0316`).
  - **Supported task classes & owner-thread isolation:** Executor workers are restricted to independently owned, non-suspending CPU/sync functions whose effects are a subset of `{Mem, Alloc, Thread}` and whose `Ctx`, `In`, `Out`, and `E` types are `CopiedValue` (scalars, tuples, copyable records/enums, fixed arrays, and `std::thread` sync handles `Atomic*`, `Mutex`, `RwLock`, `Semaphore`, `Barrier` backed by the owner's shared `Registry`). Workers may allocate disjoint local `StackPool`s (`! Mem`). Thread-local `PROCESS`/`FileTable`, OS sockets, TLS streams, files, channels, timers, and pending I/O remain strictly pinned to their owner scheduler thread; attempting to offload suspending async tasks, I/O effects (`Net`, `Fs`, `IO`, `Clock`, `Process`, `Async`), borrowed views, or owner-thread linear handles is rejected statically with `E0321`.
- **Bounded per-worker queues, atomic state transitions & owner wakeups:**
  - Jobs are placed deterministically across bounded per-worker queues (round-robin with bounded work-stealing across sibling queues, with no global lock held during task execution). When total queued jobs reach `queue_capacity`, submission returns `Err(SpawnFull(input))` / `EXEC_ERR_QUEUE_FULL` immediately without spawning threads, while atomically rolling back the reserved group permit.
  - Each submitted job uses an atomic state machine (`QUEUED -> RUNNING -> COMPLETED`, or `QUEUED -> CANCELLED` on cancellation) so a job is executed at most once, never double-polled, and never reclaimed while a worker is still executing its frame.
  - Worker completion notifies the owner thread through an owner-directed `WakeSink` (`mio::Waker` armed on the OS network reactor when the owner parks in I/O/timer waits + `Condvar` when parked in pure compute waits), interrupting an idle owner reactor immediately without polling loops or lost wakeups.
  - On sibling fail-fast (`Err`), `g.cancel_all()`, or enclosing `async scope` exit, queued jobs are cancelled atomically and the owner waits for any currently `RUNNING` worker jobs to finish before reclaiming or releasing `frames`.
- **Determinism & target support matrix:**
  - **Native (`OsRuntime`, Linux/macOS/Windows):** Full multi-core parallel execution across `1..=256` persistent worker threads; opt-in `TROUT_TELEMETRY_OUT` reports `executor_jobs_submitted`, `executor_jobs_completed`, `executor_queue_full`, and `executor_wakeups`.
  - **Deterministic simulation (`@sim_test` / `SimRuntime`) & MIR interpreter:** Spawns **0 OS threads** (`active_workers() == 0`, `threads_spawned == 0`) and runs submitted jobs inline through the identical validation, queue-bound, completion-bridge, and cancellation state machine for repeatable replay.
  - **WebAssembly (`wasm32-unknown-unknown`, `wasm32-wasip1`):** `task::executor_start` returns `Err(ExecUnsupported)` (`-4`) deterministically without trapping or linking native thread code.

### 1.8 Cooperative Execution Budgets & Starvation Prevention (`std::task`)

To prevent runnable async tasks (always-ready channel/I/O loops, tight compute loops inside `async scope`, or large dynamic `TaskGroup`s) from starving sibling tasks, timers, I/O readiness, or cancellation, Trout enforces deterministic cooperative execution budgets on single-threaded async schedulers (`OsRuntime`, `SimRuntime`, MIR interpreter, and WebAssembly):

- **Work unit, checkpoints, and zero-cost synchronous boundary:**
  - **1 work unit** is charged at each compiler-inserted safe cooperative checkpoint inside an active async task: immediately-ready `await`/I/O/timer completions (placed *after* completion so completed I/O or channel operations are never re-executed on resume), `while` and `for` loop backedges inside async tasks (including inlined `! Async` helpers such as `std::channel::send`/`recv`), and explicit `task::yield_now()` (`! Async`).
  - **Safe-point invariant:** Checkpoints are never inserted inside unsafe lifetimes, cleanup/cancellation transitions, or multi-step staged runtime calls. Ordinary synchronous functions (`self.task.is_none()`) and `#234` persistent multithreaded executor workers (`s.group_on` / `s.group_with_on`) emit **zero** cooperative budget checks.
  - **Opaque callbacks / uninstrumented regions:** Cooperative budgeting only preempts at compiler-inserted Trout checkpoints and explicit `task::yield_now()`; opaque FFI callbacks or straight-line non-looping synchronous calls without checkpoints are not preempted mid-call.
- **Budget configuration, bounds, and explicit disable mode:**
  - `task::CoopConfig { task_budget, max_consecutive_polls, reactor_cadence }` configures per-turn work units (`DEFAULT_COOP_BUDGET = 256`, `1..=MAX_COOP_BUDGET` = `1_048_576`), maximum consecutive runnable child polls per `TaskGroup` drain batch (`DEFAULT_MAX_CONSECUTIVE_POLLS = 64`, `1..=65_536`), and non-blocking reactor/timer service cadence in polls (`DEFAULT_REACTOR_CADENCE = 64`, `1..=65_536`).
  - `task::set_coop_config(cfg)` (`! Async`) validates all three fields and returns `Err(task::CoopInvalidConfig)` without mutating active settings if any field is `<= 0` or exceeds its maximum.
  - `task::disable_coop_budget()` (`! Async`) explicitly disables automatic budget yields (`task::coop_config().task_budget == 0`), while keeping explicit `task::yield_now()` active. On native `OsRuntime`, `TROUT_COOP_BUDGET=off|0|<N>` may override the initial startup budget; seeded `@sim_test` (`SimRuntime`) strictly ignores host environment variables for bit-reproducible replay.
- **Exhaustion semantics, FIFO fairness, nested inheritance & reactor cadence:**
  - When a task's turn budget reaches `0`, its continuation is saved once, the task is suspended on `Op::CoopYield` (deadline `Duration::ZERO`), and it is requeued at the **FIFO tail** of the ready queue (preserving `#116` FIFO channel notification order and ordered first-ready `s.race` tie-breaking).
  - **Bounded ready-turn fairness:** Across `N` runnable tasks in a `TaskGroup`, a ready task waits at most `N - 1` sibling turns before its next poll (bounded by `max_consecutive_polls` per drain pass before servicing pending reactor/timer readiness and returning control to the producer or outer scope).
  - **Reactor/timer service:** Every `reactor_cadence` polls (or on `Op::ScopeWait` while runnable tasks remain), the scheduler performs a non-blocking readiness check for armed OS sockets/signals and expired timers (O(1) no-op with zero allocations or syscalls when `in_flight_io() == 0`) without blocking or advancing simulated `virtual_time`.
  - **Cancellation & nested scopes:** Yielded tasks observe sibling/outer cancellation immediately at their checkpoint and run lexical scope cleanup before frame reclaim. Inlined `! Async` calls share the caller's budget local directly, and nested `async scope` / nested `TaskGroup` entries inherit the parent's remaining budget (`Op::CoopBudgetSync`) so nested calls or scopes never grant a fresh unlimited budget.
- **Determinism, trace compatibility & opt-in telemetry:**
  - All scheduling decisions use deterministic integer counters (never wall-clock timestamps in simulated execution). Simulation traces without cooperative yields remain bit-identical to `SIM_TRACE_VERSION` (`trout-sim-sched-0.1.0`); traces containing `async.coop.yield` events follow `COOP_TRACE_VERSION = "trout-coop-trace-1"`.
  - Opt-in `TROUT_TELEMETRY_OUT` adds `coop_budget_yields`, `coop_explicit_yields`, `coop_reactor_services`, `coop_ready_turns_max`, and `coop_max_checkpoint_gap` with zero overhead when telemetry is disabled.

### 1.9 Bounded Native Blocking Worker Pool (`std::task`, `std::net`, `std::fs`)

To prevent inherently blocking host calls (such as `getaddrinfo` hostname resolution or blocking filesystem I/O) from stalling single-threaded async schedulers or spawning unbounded threads per request, native `OsRuntime` isolates eligible blocking host operations behind a lazy, bounded worker pool (`BlockingPool`, separate from both the async scheduler thread and `#234` persistent compute executors):

- **Bounded resources, lazy startup, and explicit failure semantics:**
  - `task::BlockingConfig { max_workers, max_queue, max_owned_bytes, idle_timeout_ms }` bounds concurrent native worker threads (`DEFAULT_BLOCKING_WORKERS = 4`, `1..=MAX_BLOCKING_WORKERS` = `64`, each with a fixed `2 MiB` stack `BLOCKING_WORKER_STACK_BYTES`), queued jobs (`DEFAULT_BLOCKING_QUEUE = 64`, `1..=MAX_BLOCKING_QUEUE` = `4096`), total owned payload bytes in flight (`DEFAULT_BLOCKING_MAX_BYTES = 16 MiB`, `1 KiB..=256 MiB`), and idle worker teardown timeout (`DEFAULT_BLOCKING_IDLE_MS = 30_000`, `10..=600_000 ms`).
  - Workers start lazily on the first blocking submission that needs a thread (`0` threads spawned when unused or when only numeric IP literals are resolved). Invalid configurations return `Err(task::BlockingInvalidConfig)` without mutating active settings.
  - Saturated pools (`running + detached + queued == max_workers + max_queue`) reject immediately with `Err(task::BlockingQueueFull)` (mapped to `NetPoolFull`/`FsPoolFull` on `net::resolve`/`fs::read_bytes_async`) and **never** spawn overflow threads per request. Payload reservations exceeding `max_owned_bytes` return `Err(task::BlockingBudgetExceeded)`. OS thread creation failure rolls back admission cleanly and returns `Err(task::BlockingSpawnFailed)` when no workers exist to service the job.
  - Native startup defaults may be overridden via `TROUT_BLOCKING_WORKERS`, `TROUT_BLOCKING_QUEUE`, `TROUT_BLOCKING_MAX_BYTES`, or disabled for A/B baselines via `TROUT_BLOCKING_POOL=off`; seeded `@sim_test` (`SimRuntime`) strictly ignores host environment variables.
- **Non-blocking DNS (`net::resolve`) & second blocking adapter (`fs::read_bytes_async`):**
  - Numeric IP literals (`127.0.0.1`, `::1`, zone-qualified IPv6) continue to parse synchronously on the calling thread with **0** worker threads spawned.
  - Potentially blocking hostname lookups (`Op::NetResolve`) and async file reads (`fs::read_bytes_async`, `Op::FileReadAsync`, `! Async, FS, Alloc(p)`) submit job-owned values (`String`/`PathBuf`/owned result `Vec`) to `BlockingPool`, suspend the calling async task (`IO_PENDING`), wake the owning scheduler reactor via `WakeSink` (`mio::Waker` + `Condvar`, composing cleanly with `#234` executor wakeups with zero polling loops), and resume the waiting task once while preserving IPv6-before-IPv4 ordering, deduplication, deadlines, capabilities, and error codes.
- **Ownership, cancellation, generation tokens, and shutdown latency limits:**
  - Blocking workers accept only owned `Send + 'static` inputs and return owned outputs; they **never** borrow caller `StackPool` memory, `&mut [u8]` output slices, or thread-local `FileTable` handles.
  - Every submission receives a generation-checked `BlockingToken` (`index | (generation << 32)`) indexing the fixed `W + Q` slot table.
  - Cancelling a `Queued` job removes it before execution and reclaims its slot and owned byte budget immediately (`blocking_cancelled_queued`).
  - Cancelling or timing out a `Running` uninterruptible OS call (e.g. an active `getaddrinfo` syscall) detaches the slot (`DetachedCancelled`, `blocking_cancelled_running`): the caller resumes/cleans up immediately without blocking, while the worker slot and owned byte reservation stay accounted until the OS call actually finishes and its late result is safely discarded (`blocking_late_discards`), preventing double-resume, stale slot writes, or over-admission.
  - **Shutdown latency limits:** `task::blocking_shutdown(timeout_ms)` stops new admissions, cancels all queued work immediately, wakes idle workers, and joins running workers up to `timeout_ms` (`0` = wait indefinitely), returning the count of workers still detached in uninterruptible host syscalls if `timeout_ms` expires. Because POSIX/Win32 `getaddrinfo` and synchronous disk syscalls cannot be safely force-killed without corrupting process libc state, bounded shutdown guarantees an upper bound of `timeout_ms` on caller wait while detached workers exit cleanly once the underlying OS call returns.
- **Platform parity & telemetry:**
  - **Deterministic `@sim_test` (`SimRuntime`):** Seeded DNS (`net::sim_dns_*`), virtual filesystem reads (`fs::read_bytes_async`), and controlled blocking ops run virtually with **0 OS threads** (`blocking_peak_workers() == 0`) and bit-identical replay.
  - **WebAssembly (`wasm32-unknown-unknown`, `wasm32-wasip1`):** Controlled blocking ops return `Err(task::BlockingUnsupported)` (`-4`); `net::resolve` returns `Err(NetError::Unsupported)`; `fs::read_bytes_async` uses synchronous WASI file read on `wasm32-wasip1` and returns `Unsupported` on freestanding `wasm32-unknown-unknown`. Binary dead-stripping (`runtime_split_169`) is preserved because `blocking.rs` links zero `mio`/TLS/crypto/compression code.
  - Opt-in `TROUT_TELEMETRY_OUT` adds `blocking_submitted`, `blocking_completed`, `blocking_queue_full`, `blocking_budget_rejected`, `blocking_cancelled_queued`, `blocking_cancelled_running`, `blocking_late_discards`, `blocking_workers_peak`, `blocking_outstanding_bytes_live`, and `blocking_outstanding_bytes_peak`.
- **Inventory of host operations and blocking isolation status:**

  | Host Operation Family | Current Behavior in Trout | Blocking-Pool Status |
  | --- | --- | --- |
  | Hostname DNS resolution (`net::resolve`, `Op::NetResolve`) | Numeric IP literals synchronous (0 threads); hostname `getaddrinfo` isolated on `BlockingPool` (`IO_PENDING` + `WakeSink`) | **Isolated** (#236) |
  | Async file read (`fs::read_bytes_async`, `Op::FileReadAsync`) | Isolated on `BlockingPool` with job-owned `PathBuf`/`Vec<u8>` (`IO_PENDING` + `WakeSink`); virtual in `@sim_test` | **Isolated** (#236) |
  | Synchronous filesystem ops (`std::fs::open`, `read`, `write`, `metadata`, `read_dir`, `rename`, `copy_file`, `sync_*`, `mmap_readonly`, `File::lock`) | Explicit synchronous `! FS` APIs executed directly on the calling thread; non-`! Async` by signature so callers opt into async isolation via `fs::read_bytes_async` | Synchronous by design; future async `std::fs` variants reuse `BlockingPool` |
  | TCP/UDP/Unix sockets & TLS (`std::net`, `std::tls`) | Non-blocking OS sockets driven by persistent `mio` reactor (`kqueue`/`epoll`/`IOCP`) | Already non-blocking on reactor |
  | Child processes (`std::process::run`, `spawn`, `wait`) | Explicit synchronous `! Process` APIs; `wait` blocks calling thread | Synchronous by design; candidate for future `! Async, Process` adapter on `BlockingPool` |
  | Terminal / stdio (`println`, `std::io::read_stdin`, `write_stdout`) | Synchronous `! IO` calls (`write(2)`/`read(2)`) | Synchronous by design |
  | OS signals (`std::signal::wait`) | Non-blocking self-pipe / reactor fd integrated with `mio` | Already non-blocking on reactor |

---

### 1.10 String escapes and argument lifetimes

A string literal accepts these escapes. Any other character after a backslash is `E0002`.

| Escape | Character |
| --- | --- |
| `\n`, `\r`, `\t` | Line feed, carriage return, tab |
| `\\`, `\"` | Backslash, double quote |
| `\xNN` | The character with this two-digit hexadecimal code, from `00` to `7F` |
| `\u{H...}` | The Unicode scalar value with one to six hexadecimal digits: at most `10FFFF`, and not a surrogate |

`\x` stops at `7F` so that a `Str` is always valid UTF-8. `trout fmt` keeps `\x` and `\u` as they are written.

A call extends the required lifetime of an argument only if its callee retains that argument. The compiler infers this from the callee's body after specialization, through helpers, recursion and callbacks. A `dyn` call retains what any implementation retains. Three things count as retaining: returning the value, storing it in a `mut` parameter or a captured variable, and writing it to memory that another parameter points to. Copying it into a pool does not.

### 1.11 Dynamic calls in tasks and exhaustive matches

An async method called through `dyn` inside a spawned task suspends that task, as a direct call does. The task's frame has room for every implementation, so it needs no declared maximum. An implementation therefore can't wait on a `dyn` call that could reach itself again. The compiler rejects that with `E0325`.

The arms of a `match` must cover every value of the matched type, at any nesting depth (`E0326`). Number patterns never cover every number, so such a match needs `_` or a name.

### 1.12 Function values and functions of a type parameter

A value of type `fn(T) -> U` can be a parameter, and a caller can pass a named function, a closure or another function parameter. A `let` can name a closure. A function can't be stored: not in a field, an enum payload, a collection, a constant or a type alias, and not as a return value (`E0327`). Store a `Box[dyn Spec]` instead.

A spec can declare functions without `self`. In a function with the type parameter `A: Spec`, `A::f(x)` calls the `f` of the type that `A` stands for. If two bounds of `A` declare `f`, the call is ambiguous and rejected (`E0216`). Outside generic code, `Type::f(x)` names one implementation. `Spec::f(x)` also works as long as only one type implements it. Inside an `impl`, `Self` is the implementing type.

A call to a method proves the method's `req` and can then use its `ens`, including for the fields of a `mut self` receiver. When the method that runs isn't known, in a call through a type parameter or `dyn`, the contract is the one that the spec declares. It counts only if every implementation is verified.

### 1.13 Recursion in verified functions

A call is recursive if it can lead back to the function that makes it: directly, through other functions, through a method or `dyn` call, or through a function passed as an argument. A function with an `ens` clause needs a `dec` clause to make such a call:

```
fn steps(n: i64) -> i64
  req n >= 0
  ens ret == 0
  dec n
```

`dec` is an integer expression over the parameters. At every recursive call, the callee's `dec` must be at least 0 and smaller than the caller's own `dec` on entry. Every function in the cycle with a contract needs one, and their values are compared with each other. The proof can then use the callee's `ens`. Without `dec` the result is `unknown`.

A `dec` in a `spec` applies to every implementation, and takes the place of one on the implementation. A function with `dec` but no `ens` must still show that its recursion ends. A recursive function with neither promises nothing, and needs no `dec`.

### 1.14 `mut` parameters of callbacks, and read-only `self`

A callback type can take a parameter as `mut`, as in `fn(mut T) -> U`. The callback then works on the caller's own variable. `mut` has to appear in all three places: in the type, in the closure (`|mut x| ...`), and at the call (`f(mut value)`). A named function can be passed if its parameters have the same modes. A callback can't capture the variable it is given as `mut`.

A type parameter that appears only in a callback's result is inferred from the callback's body. A body that uses `return` or `?` needs the type argument written out.

`return` and `?` in a closure leave the closure, not the function that calls it.

A method that takes `self` can't assign to a field of `self` or call a `mut self` method on one (`E0328`). Elements behind a slice are shared memory and can still be changed. An implementation can't take `mut self` if its `spec` declares `self`.

### 1.15 Shared state

`std::state::State[T]` refers to one value in a pool, and copies of it refer to the same value. `with(f)` passes the value to `f: fn(mut T) -> R ! E` with `[!E: Sync]`, so `f` can't suspend (`E0313`) and no other task sees a half-finished change. Using the same state inside `f` traps.

A value kept in a state must live at least as long as the state's pool (`E0323`). A task group accepts a state in its context if the state's pool outlives the group. Groups on a persistent `Executor` and OS threads don't accept it (`E0321`).

---

## 2. Cross-OS Standalone Binary Linking (`trout build --bin --target`)

Spec v0.2 supported cross-target object and LLVM IR emission (`trout build --target <triple>`). Spec v0.3 extends `trout build --bin --target <triple>` to full cross-OS standalone executable linking using `lld` (`ld.lld` / `ld64.lld`), freestanding target entry-stub compilation, and managed target sysroots + prebuilt `libtrout_rt.a`.

### 2.1 CLI & Sysroot Resolution

```text
trout build --bin --target <TRIPLE> [--sysroot DIR] [--runtime-archive PATH] [--linker PATH] [--release] [--lto thin|off] -o <OUT> <SOURCES>
trout setup sysroot <TRIPLE> [--bundle DIR | --sysroot DIR --runtime-archive PATH] [--link-libs FLAGS] [--dir DIR] [--force] [--json]
```

Target sysroot and runtime archive discovery follows deterministic precedence:

1. Explicit CLI flags: `--sysroot <DIR>`, `--runtime-archive <PATH>`, `--linker <PATH>`.
2. Environment variables: `TROUT_SYSROOT_<TRIPLE>` / `TROUT_SYSROOT`, `TROUT_RUNTIME_ARCHIVE_<TRIPLE>` / `TROUT_RUNTIME_ARCHIVE`, `TROUT_LINKER_<TRIPLE>` / `TROUT_LINKER` (where `<TRIPLE>` is upper-cased with non-alphanumerics replaced by `_`, e.g. `TROUT_SYSROOT_X86_64_UNKNOWN_LINUX_GNU`).
3. Managed Trout sysroot directory: `$TROUT_HOME/sysroots/<triple>/` (defaulting to `~/.trout/sysroots/<triple>/`) with layout:
   - `lib/libtrout_rt.a` — target-specific prebuilt Trout runtime archive
   - `sysroot/` — target OS CRT objects and system libraries
   - `link-libs.txt` *(optional)* — whitespace-separated linker library flags captured from `rustc --print native-static-libs`

### 2.2 Linker Execution & Diagnostics

- Misconfigured cross-OS binary links (missing sysroot, missing `libtrout_rt.a`, or missing `lld`) fail **before object emission** with actionable diagnostics.
- The compiler cross-compiles its embedded `entry.c` stub using freestanding `clang -target <triple> -ffreestanding [-fPIC] -c` (requiring no target C headers on the host) and invokes `clang --target=<triple> --ld-path=<lld>` with `--sysroot` + `--gcc-toolchain` (Linux ELF) or `-isysroot` (Darwin Mach-O).
- When `--lto=thin` bitcode cannot be consumed directly by a mismatched host `clang` / cross `lld` pair, `trout-llvm` lowers the bitcode to a target native object (`clang -O3 -target <triple> -x ir -c`) and completes the `lld` link transparently.
- `trout doctor [--json]` reports `lld` (`ld.lld` / `ld64.lld`) availability and all installed `~/.trout/sysroots/<triple>` bundles under `cross_linking`.

### 2.3 Runtime linking

`libtrout_rt.a` exposes one input/output pair per runtime subsystem: core, files, network, TLS, compression, hashing, AEAD, signatures, subprocesses and threads (see `trout_rt.h`). A program calls only the pairs it uses, and each subsystem creates its state on its first operation. So the linker keeps only the subsystems a program calls. A file-only program links no TLS, compression or signature code. On macOS, ld64 still keeps about 450 KB of aws-lc in every program that calls a host-op pair, because it loads any archive member that a loaded member names, even from dead code. Programs that make no host call link none of it. That is tracked in #216.

## 3. WebAssembly targets

`wasm32-wasip1` produces a WASI Preview 1 command. Its CRT exports `_start` and calls the entry stub for Trout's `fn main()`. `wasm32-unknown-unknown` produces a freestanding library with exported linear `memory`. The host calls its functions directly. Both targets use the LLVM backend.

Linear-memory pointers have size and alignment 4 (`p:32:32`). MIR indexes aggregate slots in **8-byte words**, including slots holding pointers. Stack alignment is 16 bytes. Trout `usize` and `i64` remain 64-bit, and `f64` retains strict IEEE-754 semantics. Both targets use the existing verifier arithmetic profile.

### Freestanding host ABI

A function's internal linkage symbol retains its `trout_` prefix. The compiler strips one leading `trout_` from its WebAssembly export name through LLVM's `wasm-export-name`. For example, `trout_add` exports as `add` and `trout_main` as `main`. A freestanding library may omit `main`. The module exports `main`, every `pub fn` outside the standard library and, in test builds, every `@test` function; all other functions are internal and not exported. Public declarations in sibling files use owner-qualified exports. See the [module export policy](spec-module-namespaces.md#code-generation-and-exports) for collisions and receiver methods. Wasm `i64` values cross the JavaScript boundary as `BigInt`.

Printing imports functions from module `trout`. Each import returns void and writes a line. A pure compute module can have an empty import table. An assertion failure executes Wasm `unreachable` and traps in the caller.

| Import | Arguments | Value |
| --- | --- | --- |
| `print_i64` | `i64` | Signed 64-bit integer |
| `print_f64` | `f64` | IEEE-754 binary64. The Trout runner prints six significant digits with C `%.6g` conventions. |
| `print_str` | `i32` | Offset of a NUL-terminated UTF-8 string in exported memory |
| `print_bytes` | `i32, i64` | Linear-memory offset and byte count. Embedded zero bytes are data. |

### Runtime capabilities

| Capability | Native Linux / macOS | WASI Preview 1 | Freestanding |
| --- | --- | --- | --- |
| LZ4 block/frame, Deflate, zlib, gzip, Adler-32, CRC-32C and xxHash | Pure Trout | Pure Trout | Pure Trout |
| Zstandard and Brotli | Runtime archive | WASI runtime archive | Freestanding runtime archive |
| JSON, CSV, TOML | Pure Trout | Pure Trout | Pure Trout |
| Integers, strict floats, fixed stack pools and slices | Yes | Yes | Yes |
| UTF-8 helpers, typed pools, virtual pool allocation, float runtime helpers | Native runtime | WASI runtime archive | Freestanding runtime archive |
| Stdio and files | OS streams and full `std::fs` (`OpenOptions`, `seek`/`read_at`/`write_at`, `sync_*`, `set_len`, metadata, symlinks/hard links, `canonicalize`, `copy_file`, `remove_dir_all`, streaming `Dir`) | WASI streams and `std::fs` under preopened directories (`symlink` and `canonicalize` return `FsError::Unsupported`) | Host print imports. `std::fs` returns `FsError::Unsupported`. |
| Monotonic and UTC clocks outside simulation | Native nanosecond reads and waits | Monotonic and UTC reads through `clock_time_get`. Live waits report failure. | Monotonic reads return -1 and `system_now` returns `TimeUnavailable`. |
| `std::rand` outside simulation | OS entropy | Reports failure | Unavailable |
| Process control | Spawn, pipe, wait, kill, ID, exit | Normalized process exit. Child operations return `Unsupported`. | Process operations return `Unsupported`. |
| Signals | SIGINT, SIGTERM and SIGHUP wake the reactor. Writes to closed pipes return `BrokenPipe`. | `signal::Unsupported` | `signal::Unsupported` |
| Environment extensions | Enumerate, set/remove variables, change directory, read executable/temp/home paths | Enumerate the environment supplied by the WASI host. Other extensions return `EnvError::Unsupported`. | `EnvError::Unsupported` |
| TTY probes | Per-file-descriptor terminal status | Per-descriptor terminal status where available | `false` |
| `crypto::secure_fill` outside simulation | OS cryptographic random source | Host entropy through `random_get` | `EntropyUnavailable` |
| Seeded virtual time, RNG, filesystem and sockets in `@sim_test` | Yes | Yes | Use WASI for the CLI simulation harness |
| Live TCP/UDP and the OS reactor | Yes | Unsupported | Unsupported |
| TLS 1.3 client with platform or explicit roots and hybrid key exchange | Yes | `tls::Unavailable` | `tls::Unavailable` |
| TLS 1.3 server with a certificate chain, private key, and hybrid key exchange | Yes | `tls::Unavailable` | `tls::Unavailable` |
| Mutual TLS with explicit CAs, either hybrid policy, inspection of the verified peer chain and leaf SANs, and optional exact client SPIFFE URI allowlists | Yes | `tls::Unavailable` | `tls::Unavailable` |

Native clock instants use a monotonic origin. A wall-clock `SystemTime` stores floor Unix seconds and a nonnegative nanosecond part below one billion. Duration accessors truncate fractional units and saturate at `i64::MAX` when the result exceeds the return type. In a seeded simulation, the wall clock starts at the Unix epoch and shares the nanosecond virtual timeline with monotonic reads and timer waits. Calendar conversions and RFC 3339 operate on values without reading a host clock or timezone database.

The root `[capabilities]` table must grant `"Process"` to each package that declares that effect, including the entry package. Spawning, managing child handles, exiting, and installing signal handlers require `! Process`. Waiting for signals also requires `Async`. Child and pipe handles are linear and belong to the spawning pool. Native environment edits are maintained by the Trout runtime and applied to spawned children before command-specific overrides. Host libraries embedding Trout retain their own environment storage.

In simulation, spawning, exiting, and waiting for signals return `Unsupported`, and the numeric process ID reports the runtime’s unsupported status (-4). The environment extensions return `EnvError::Unsupported`. TTY probes return `false`. Simulation permits direct calls to these environment and terminal probes with their declared effects. Other host environment and stream calls require a simulator mock. [System interfaces](standard-library.md#paths-programs-and-system-interfaces)

In simulation, `crypto::secure_fill` clears its destination and returns `EntropyUnavailable`. Creating a TLS connection or listener returns `tls::Unavailable`. [Public APIs](standard-library.md#secure-randomness-and-tls)

Compression also runs under MIR and deterministic simulation. One-shot decoding requires an explicit output limit. Pool-owned streams process bytes through the same APIs on each target. The Zstandard and Brotli providers use the existing multiplexed input/output ABI and require no host I/O, entropy, filesystem, or clock. Zstandard accepts concatenated and skippable frames and supports windows through 8 MiB. Larger windows and external dictionaries return `Unsupported`. Brotli accepts RFC 7932 streams with the standard window range. LZ4 frames support linked and independent blocks, content size, block and content checksums, and skippable frames. LZ4 and zlib report `Unsupported` for external dictionary streams. [Compression API](standard-library.md#compression)

Wasm virtual pools use zeroed linear-memory allocations with scope-based cleanup. The compiler can link freestanding compute and print modules without a C sysroot or Trout runtime archive. WASI commands link the target archive, command CRT and libc. The CLI reference describes installation and the runner selection order. [WebAssembly CLI workflow](cli.md#webassembly)

---

## 4. Bitwise Operators & Integer Bit Intrinsics

All fixed-width integer types (`i8`, `i16`, `i32`, `i64`, `i128`, `isize`, `u8`, `u16`, `u32`, `u64`, `u128`, `usize`) support total, non-trapping bitwise operators and hardware-lowered bit intrinsics across MIR, Cranelift, LLVM native, and WebAssembly targets:

- **Operators:** binary `&` (AND), `|` (OR), `^` (XOR), and unary `~` (bitwise complement). On narrow unsigned types (`u8`, `u16`, `u32`), `~x` flips only the type's width bits (`0xFF`, `0xFFFF`, `0xFFFF_FFFF`). Non-integer operands (`bool`, `f32`, `f64`, `Str`, `Bytes`, structs) are rejected (`E0216`).
- **Precedence (lowest to highest):** `||` < `&&` < comparisons (`==`, `!=`, `<`, `<=`, `>`, `>=`) < `..` < `|` < `^` < `&` < additive (`+`, `-`, …) < multiplicative & shifts (`*`, `/`, `%`, `<<`, `>>`, …) < `as` < unary (`-`, `!`, `~`). Comparisons bind looser than bitwise operators, so `x & 1 == 0` parses as `(x & 1) == 0`.
- **Integer bit intrinsics:** Available both as methods on integer values and under `core::`:
  - `x.leading_zeros()` / `core::leading_zeros(x) -> i64` (`0..=W`, where `W` is the type's bit width)
  - `x.trailing_zeros()` / `core::trailing_zeros(x) -> i64` (`0..=W`)
  - `x.count_ones()` / `core::count_ones(x) -> i64` (`0..=W`)
  - `x.swap_bytes()` / `core::swap_bytes(x)` (preserves integer type; identity on 8-bit)
  - `x.rotate_left(n)` / `core::rotate_left(x, n)` and `x.rotate_right(n)` / `core::rotate_right(x, n)` (preserves integer type; rotates modulo `W`)

## 5. Scoped threads and synchronization

On native Linux and macOS, `std::thread::scope(left, a, right, b)` runs two synchronous workers concurrently and joins both before returning `Result[(i64, i64), ThreadError]`. The first result belongs to the left worker. `scope_into(left, a, mut left_out, right, b, mut right_out)` accepts distinct typed destinations for fixed-size results, including records. It publishes the results after both workers join. Both operations require the `Thread` effect. A nested worker scope returns `Deadlock`. A native thread creation failure returns `SpawnFailed` with both result destinations intact.

A worker is a named function or a closure that takes its captures through its argument. Each worker owns a separate copy of its input and result slot. Supported inputs and results are integers, Boolean values, binary64 values, synchronization handles, tuples, and nonempty records composed of these types. A pool, byte or string view, slice, channel, dynamic interface, or linear file or socket handle cannot cross this boundary, including inside a record. Workers may create local pools. They may use `Thread` and worker-local memory effects. The checker rejects implicit outer captures, suspending workers, and ambient host effects. The runtime keeps a synchronization object's identity private and releases its state when its owning pool leaves scope.

`atomic_i64`, `atomic_u64`, and `atomic_bool` create sequentially consistent atomic values. `load`, `store`, `swap`, and `compare_exchange` operate on one value. Integer `fetch_add` returns the previous value and wraps at the type's bit width. `mutex` and `rwlock` protect flat values of the same types that workers may receive. `read` returns a snapshot and `write` replaces the protected value. `with_read` runs its callback while holding a read lock. `update` runs its transformation under an exclusive lock and returns the new value. A mutex admits one holder. An `RwLock` additionally admits concurrent readers. No callback receives the address of the stored value.

`semaphore(mut p, permits)` supports `acquire`, `try_acquire`, and `release`. A failed `try_acquire` returns `WouldBlock`. `barrier(mut p, parties)` is reusable. Exactly one arrival per generation receives `true` from `wait`. Negative permit counts and nonpositive party counts return `Invalid`. Creation charges a 16-byte header plus the stored value’s byte size to the owning stack pool. Atomics, semaphores, and barriers each consume 24 bytes. Creation returns `ThreadPoolFull` on exhaustion. All synchronization operations carry `Thread`.

Compiled simulation and the MIR interpreter schedule two worker stacks in one process. The left worker runs first. Blocking and explicit `yield_now()` transfer execution, and the runtime wakes a blocked worker when its operation can proceed. A wait with no runnable peer returns `Deadlock`. Scope, handoff, and completion events appear in the replay trace. On WASI and freestanding Wasm, `supported()` is false and scope and synchronization operations return `Unsupported` before running a worker or reserving a pool token.

## 6. Local I/O and mapped memory

Unix-domain sockets use the same pool ownership and half-close rules as TCP streams. Virtual endpoints are keyed by socket path. Scatter/gather writes may refer to the same source bytes more than once. Reads require disjoint destination ranges and leave bytes beyond a short read untouched. Partial progress is measured across buffers in order. These operations use `FS` on files and `Async, Net` on streams.

A file lock belongs to an open file description. Independently opened handles to the same inode contend, including through hard links. Shared locks coexist and an exclusive lock excludes every other holder. Explicit unlock, close, and pool reclamation release the lock.

`mmap_readonly` requires `FS, Mem, Alloc(p)`. It creates a linear `Mmap @p` for a bounded, immutable snapshot. A callback passed directly to `with_mapped_bytes` borrows its `Bytes` for the duration of the call. Only length and checked byte reads can observe the borrowed buffer. The checker rejects captures, mutation, and escapes. Mapping reads require `Mem`. Close consumes the handle and pool exit releases outstanding mappings. External writes, truncation, and closing the original file cannot invalidate the borrowed memory.

Interface enumeration returns typed addresses grouped by interface index. IPv6 membership and outgoing interface selection use this index. The simulator supplies deterministic multicast delivery and loopback addresses. Live Unix sockets, host interface enumeration, file locking, mapping, and vectored I/O report `Unsupported` on targets lacking the corresponding facilities.

## 7. Extended Numeric Primitives (`f32`, `i128`, `u128`) & Transcendental `std::math`

- **IEEE-754 binary32 (`f32`):** Full primitive type (`size = 4, align = 4` in layout; single-word slot in MIR aggregates) supporting arithmetic (`+`, `-`, `*`, `/`, unary `-`), IEEE-754 comparisons, explicit `as` casts (`f32 <-> f64`, `f32 <->` all integer types), `f32::MIN` / `f32::MAX`, bit reinterpretation (`core::bits_f32(x: f32) -> u32`, `core::from_bits_f32(bits: u32) -> f32`), `std::bytes` endian codecs (`read_f32_le/be`, `write_f32_le/be`), and `std::fmt` formatting/parsing (`parse_f32`, `format_f32`, `write_f32`).
- **128-bit integers (`i128`, `u128`):** Signed `[-2^127, 2^127 - 1]` and unsigned `[0, 2^128 - 1]` primitive types (`size = 16, align = 8`; two-word `[lo: i64, hi: i64]` aggregates in MIR with target-independent arithmetic helpers so MIR, Cranelift, LLVM native, WASI, and freestanding WebAssembly execute identically with zero compiler-rt libcalls). Supports checked/wrapping/saturating arithmetic, shifts (`0..128`), bitwise operators, bit intrinsics, `i128::MIN/MAX`, `u128::MIN/MAX`, explicit `as` casts, verifier overflow/range checking using 256-bit exact rationals in `trout-kernel` and `trout-verify`, `std::bytes` endian codecs (`read/write_u128/i128_le/be`), and `std::fmt` formatting/parsing (`parse/format/write_i128/u128`).
- **Deterministic transcendental `std::math`:** Pure-Trout fdlibm algorithms (≤ 1 ULP, bit-identical across MIR, Cranelift, LLVM, and WebAssembly, with canonical NaN outputs) providing constants (`PI`, `TAU`, `FRAC_PI_2`, `FRAC_PI_4`, `E`, `LN_2`, `LN_10`, `SQRT_2`, `INFINITY`, `NEG_INFINITY`, `NAN`, `EPSILON`), IEEE-754 helpers (`is_infinite`, `is_normal`, `is_subnormal`, `copysign`, `cbrt`, `hypot`), trigonometric and hyperbolic functions (`sin`, `cos`, `tan`, `asin`, `acos`, `atan`, `atan2`, `sinh`, `cosh`, `tanh`), and exponential/logarithmic/power functions (`exp`, `exp2`, `expm1`, `ln`, `log2`, `log10`, `ln_1p`, `powf`, `powi`).

## 8. `trusted extern` signatures and `@link_name`

- A `trusted extern` block names the ABI `"C"` (no other ABI is accepted) and declares non-generic, receiverless functions whose parameters (passed by value) and return type are C scalars: `bool`, `i8`–`i64`, `u8`–`u64`, `usize`, `f32`, `f64`. Violations are `E0329`; wrong call arity, argument types or passing modes are `E0216`. `pub` is not allowed inside the block, and `trusted extern` is rejected on WebAssembly targets.
- By default a function binds the C symbol of its own name. `@link_name("c_symbol")` before a declaration binds that C symbol under the declared Trout name instead. The argument is one string literal naming a C identifier; no other attribute is accepted. Calls, duplicate detection (`E0319`) and effects use the Trout name; the linker sees the C symbol.
- C symbols starting with `trout_` or `pkg__` are reserved. Packages may bind one C symbol, under the same or different Trout names, if they agree on its C signature; one Trout name may bind only one C symbol. `trout query trust-audit` reports the bound C symbol when it differs from the Trout name.
- Only externs a program calls are imported. The compiler's guarded wrapper for a Trout name is exported as `trout.ffi.<name>`, which no Trout identifier can produce.

### 8.1 Exact scalar widths and normalization

- Each scalar maps to its exact C type (`i8`→`int8_t`, `u16`→`uint16_t`, `isize`→`intptr_t`, `bool`→`_Bool`, …). Narrow arguments are narrowed before the call, and narrow returns are sign- or zero-extended per the Trout type before any `ens` guard runs, so a C callee cannot leak garbage upper bits into Trout values. `isize` is accepted alongside `usize`.

### 8.2 Trust boundary (callers, audit, lock)

- Every `trusted extern` binding is a trust root. A function that calls one, directly or transitively, must be `@unverified` (or the diagnostic `V0301` fires under `--strict`); `verify --strict`, `trust_exempt` and `describe features ffi` use the same set.
- `trout query trust-audit` lists a `reverse_caller` entry for every caller that transitively reaches a trusted or `@unverified` root (for example `c_sum` → `wrap` → `main`).
- The spec lock hashes each extern block (`extern:<first fn>`), so changing a signature, `@link_name` or guard fails `spec lock --check` (`L0101` for a new block absent from the baseline). Workspaces without externs keep their existing lock hash.
- Effects declared on an extern propagate to callers; a missing non-`FFI` effect is `E0316`. `FFI` is rejected in const and contract expressions.
- Extern `req`/`ens` guards are runtime-checked (`req` traps 101 before the call, `ens` traps 102 after). They may use parameters, `ret` (in `ens` of a value-returning function), consts and ghost names; `old(..)` and quantifiers are `V0302`, and unknown names or other clause kinds are `E0329`.

### 8.3 Runtime-checked contracts on `@unverified` functions

- `req` and `ens` on an `@unverified` function are enforced at run time like extern guards: a failing `req` traps 101 on entry, a failing `ens` traps 102 at every return (`ret` names the result). `ens` needs a scalar or unit return.
- This narrows the v0.1 executable subset: `old(..)` and **all** quantifiers (bounded or not) are `V0302` in runtime-checked contracts, since neither can be evaluated at run time. Ghost calls and `int`/`real` casts remain `V0302`.
- Call-site `req` obligations of a `trusted extern` are not discharged by `trout verify`; the guard is checked at run time only, and the caller is already `@unverified`.

### 8.4 Qualification

- A C callee is never trusted to extend a narrow return: the caller zero- or sign-extends `i8/i16/i32/u8/u16/u32/bool` from the declared width, so dirty upper register bits are harmless. Both native backends omit return-side `signext`/`zeroext` for this reason; argument extension is still applied by the caller.
- `req` traps 101 before the C function runs; `ens` traps 102 after it returns.
- Invalid externs (unknown ABI, non-C types, arity/type mismatches) and WebAssembly targets are rejected before any object is emitted, on both backends and every native target.
- `crates/trout-cli/tests/ffi_scalar_qualification.rs` runs real C on the host for Cranelift and LLVM `-O3` (dirty bits, void, `-0.0`/NaN/subnormals, `i64`/`u64` extremes, 12-argument int/float stack calls) and emits objects for Linux x86-64/ARM64, macOS ARM64 and Windows x64. `ci/win64/host.c` adds the narrow-scalar cases for Windows x64 CI.

### 8.5 Headers and opaque handles

- `trout build --emit-header PATH` writes a C header derived from the lowered module: exact prototypes for every `trusted extern` import, and prototypes for exported `trout_*` functions whose parameters and result are scalars (integers as `int64_t`). Other exports are listed as omitted. The output is independent of the backend and deterministic.
- `@linear` on a struct declares a user-defined foreign handle with the same ownership rules as standard linear handles: one owner, `move` to transfer, no use after move, and a `let`-bound handle must be moved before its block ends (`E0320`). The struct must be declared in the same file as the code that builds or unwraps it.

### 8.6 FFI in `! Async` frames and blocking offload

- **Async frames.** A `! Async, FFI` function may call a `trusted extern` whose parameters and result are integer-class C scalars (`i8`–`i64`, `u8`–`u64`, `bool`). The call lowers to the same guarded `trout.ffi.<name>` wrapper the synchronous path uses, so exact C widths and extension rules apply, `req` traps `101` before C runs and `ens` traps `102` after it returns. The call executes inside `poll`, is never a suspension point, and leaves the frame layout unchanged. A call to a unit-returning extern is allowed as an expression statement. Floating-point and aggregate externs are rejected in frames (frame slots are 64-bit integer words; by-value aggregates have no portable C ABI, so pass scalars or pointers instead).
- **Blocking offload.** A foreign call that may block must not run on the scheduler thread. A host registers a C function `int64_t f(int64_t)` with `trout_rt_blocking_register_ffi(id, f)` (`id` in `0..=255`), and `core::blocking_run(1024 + id, arg, timeout_ms)` (reachable through `std::task`) runs `f(arg)` on the bounded blocking pool (#236): admission is capped by workers, queue and owned bytes, and siblings keep running while a worker is blocked. Cancelling or timing out a running call detaches it: the caller is released immediately, the worker and its byte budget stay accounted until C returns, and the late result is discarded without touching a reused slot. A raw registered function skips `req`/`ens`; use `@blocking` (below) to keep the guards.
- **`@blocking` externs.** `@blocking` on a `trusted extern` function (one integer or `bool` parameter, integer or `bool` result; otherwise `E0329`) makes the compiler export `int64_t trout_ffi_blocking_<name>(int64_t)`, the guarded wrapper under a C-callable name, and list it in the `--emit-header` output with `#define TROUT_BLOCKING_<NAME> <id>` (ids are the name-sorted ranks, at most 256). Registering that symbol with `trout_rt_blocking_register_ffi(id, fn)` runs the `req` (`101`) and `ens` (`102`) guards on the worker. In a `! Async, FFI` function, `let x = f(arg)` on a `@blocking` extern is a suspension point: `poll` returns `Pending(op = 1024 + id, arg)` and the host resumes the frame with the result. Calling a `@blocking` extern anywhere else in a frame is a lowering error, since it would block the executor.
- **Fallbacks and costs.** A guard trap on a worker reaches `trout_rt_trap` on that thread, so the host's trap handler must fail closed (abort); it cannot unwind into the scheduler. Offload is limited to one integer argument; wider signatures pack arguments behind a pointer in host code, which loses the typed guards. Under `@sim_test` offload is unsupported, so tests mock the call.
- `@sim_test` never runs foreign code: unmocked `FFI` remains `E0316`, and a simulated `blocking_run` of an FFI mode reports unsupported.
