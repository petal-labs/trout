# `sim_client`

A standalone Trout starter application demonstrating deterministic network fault injection, structured concurrency with eager sibling cancellation, virtual-time replay, formally verified retry/frame policies, and zero leaked socket handles.

## Structure

- `trout.toml` — strict verification (`strict = true`, `rlimit = 500_000`) and zero trusted modules (`modules = []`).
- `src/policy.tr` — formally verified pure retry, exponential backoff cap, timeout clamping, and frame-bound contracts (`RetryBudget`, `clamp_timeout_ms`, `next_backoff_ms`, `remaining_attempts`, `bounded_frame_len`), all proved on Tier 0 without `cvc5`.
- `src/main.tr` — framed TCP loopback client/server (`std::net::send_all`, `std::net::read_until`, `std::net::fail_next`), virtual-clock backoff (`std::clock`), disjoint subpool concurrency (`async scope`, `p.try_split`, `s.try_join`), seeded property tests (`std::testing`), and a runnable `main()` that executes a live loopback RPC exchange on the host OS.

## Key Patterns

### Deterministic Fault Injection & Virtual-Time Replay

In `@sim_test`, `std::net::fail_next(addr)` injects a one-shot connection or datagram fault against a loopback endpoint under `SimRuntime`. Virtual time advances solely via deterministic runtime events (`clock::sleep_ms` / socket timeouts), producing identical traces across Cranelift and LLVM backends for a given seed:

```sh
trout test --seed 42 --trace
trout test --release --seed 42 --trace
trout test --seed 42 --trace --json
```

### Structured Cancellation & Pool Reclaim

Every concurrent exchange carves disjoint child subpools with `p.try_split(...)` and runs sibling tasks inside `async scope(mut tasks) |s| { ... s.try_join(a, b).await }`. In `sim_structured_cancellation_and_reclaim`:

- Task `0` waits on `net::recv_from` with a `500ms` timeout.
- Task `1` sleeps `15ms` and hits an injected `net::fail_next` fault on `net::send_to`.
- `s.try_join` eagerly cancels task `0` (`async.cancel 0` -> `async.ack 0` -> `async.reclaim`) at `t = 15ms`, rather than waiting `500ms`.

### Zero Leaked Handles

Linear socket handles (`TcpListener`, `TcpStream`, `UdpSocket`) are borrowed by inner async helpers and explicitly closed with `net::close_listener(move ...)`, `net::close_stream(move ...)`, or `net::close_udp(move ...)` at a single exit point in their owning scope—even on error paths—ensuring zero leaked handles in both `SimRuntime` and host runs.

## Commands

Run from `examples/apps/sim_client/`:

```sh
trout fmt --check
trout verify --strict
trout test --seed 42 --trace
trout test --release --seed 42 --trace
trout run
trout build --bin --release -o /tmp/sim_client && /tmp/sim_client
```

## Replay with WASI

Install the [WASI runtime bundle](../../../docs/cli.md#wasm-runtime-setup), then run the suite from `examples/apps/sim_client`.

```sh
trout test --target wasm32-wasip1 --seed 42 --trace
```

The simulator supplies the sockets, clock and randomness for the three `@sim_test` cases. The command also runs the ordinary `@test`. Use a native build for the live TCP exchange in `main`.
