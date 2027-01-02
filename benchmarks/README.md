# Trout vs. Rust vs. Blood Benchmark Suite

Reproducible performance, binary size, peak RSS, and compile-latency benchmarks comparing:

- **Trout** (`trout build --bin --backend cranelift`, `--release`, `--release --lto=thin`, plus an ISA-normalized `x86-64-v3` LLVM probe on x86-64 hosts)
- **Rust** (`rustc -C opt-level=3`, `-C target-cpu=x86-64-v3`, lean `lto=fat`/`panic=abort`/`strip=symbols`, and `-C opt-level=z`)
- **Blood** (`blood build` default target CPU, `BLOOD_CPU=generic`, and `blood build --opt z`)

## Windows x64 MSVC

Run these commands from the repository root in x64 Developer PowerShell 7 with
the Windows SDK, MSVC tools, Python 3.10+, NASM, LLVM (Clang and `lld-link`)
and the stable x64 MSVC Rust toolchain. No Unix shell or Python `resource`
module is required.

```powershell
$PSNativeCommandUseErrorActionPreference = $true
$env:PYTHONUTF8 = '1'
cargo build --release --locked -p trout-cli
cargo build --profile runtime --locked -p trout-rt-abi
$env:TROUT_BIN = (Resolve-Path target/release/trout.exe).Path
$env:TROUT_RT_ARCHIVE = (Resolve-Path target/runtime/trout_rt.lib).Path
python -m unittest -v benchmarks/test_measurement.py benchmarks/test_concurrency.py
python benchmarks/run.py --langs trout --only noop,hello,sieve,matmul_f64,json_parse --out target/benchmarks/controls.json
python ci/nightly.py bench target/benchmarks/nightly.json
python benchmarks/concurrency.py run --profile thin --suite smoke --runs 1 --warmup 0 --strict-toolchain --out target/benchmarks/async.json
python benchmarks/windows_baseline.py --out target/benchmarks/smoke.json
```

The CLI and archive overrides pin the paths and SHA-256 digests in reports.
Without overrides, the workload tools prefer the newest local build. Nightly
defaults to the release CLI and runtime profile. Set `TROUT_CC` and
`TROUT_LINKER` to full paths to select a different Clang or `lld-link`.
The target-specific linker override takes precedence. Use a developer shell
so SDK and VC tool versions are available for comparison.
On a Build Tools-only install, locate the shell setup with
`vswhere -latest -products * -property installationPath`; without `-products *`
the developer environment is empty and controlled captures are refused.

The **Windows code generation** workflow uploads `win64-benchmarks` with a
single same-revision pair on a hosted runner. It checks counters, exit codes,
timeouts, cache transitions, backend selection, checksums and loopback errors.
Timing on a hosted runner does not determine pass or fail.

### Capturing a controlled baseline

Use a dedicated, idle, native x64 Windows machine on AC power. Pin the
revision, toolchain, SDK, CPU configuration and power mode. Build fresh release
artifacts as above, then run the full capture and archive the JSON with the
revision. Recheck the power plan before accepting a run.

```powershell
$rev = git rev-parse HEAD
powercfg /getactivescheme
python benchmarks/windows_baseline.py --controlled --out "target/benchmarks/windows-$rev.json"
powercfg /getactivescheme
Compress-Archive -Path "target/benchmarks/windows-$rev.json" -DestinationPath "target/windows-$rev.zip"
```

For each of Cranelift, LLVM O3 and ThinLTO, two warmup pairs precede 30
measured pairs, alternating AB and BA. Both lanes use the **same** compiler
and runtime with separate fresh caches. Each lane builds and executes
`noop`, `hello`, `sieve`, `matmul_f64` and `json_parse` from cold, unchanged,
then edited source. The expected object-cache sequence is miss, hit, miss.
The harness checks each output against fixed values and verifies matching
spawn/join, channel, timer, idle socket and mixed-peer HTTP results across
lanes and profiles. The full capture uses the standard concurrency tier.

The JSON contains raw pairs, compiler reports, Windows link arguments and
times, exit codes, sizes, samples, medians, p95, p99 and paired 95% bootstrap
intervals for timings. A full run estimates same-revision noise. Repeat
inconclusive measurements. Do not infer a speedup from this check or compare
timings across operating systems. `run.py --compare` and
`concurrency.py compare` check platform and Windows metadata on their own
report formats. Keep these reports separate from the paired capture.

| Measurement | Scope and units |
| --- | --- |
| `maxrss_kib` | Child peak working set from `GetProcessMemoryInfo`, in KiB. This includes resident shared pages and differs from private committed memory. |
| CPU | Child user and kernel time from `GetProcessTimes`, in ms. Short tasks can finish within one accounting tick. |
| Elapsed | `QueryPerformanceCounter` across process creation through exit, in ms. HTTP uses the client batch duration and retains request latencies in µs. |
| Size | Raw PE file bytes and bytes without COFF symbols. A symbol-free PE already has its stripped size. External PDBs are excluded. |

`measure_windows.c` starts a suspended child and assigns it to a kill-on-close
job before resuming it. The child inherits the two captured streams. A timeout
ends the process tree. A missing CPU or memory counter fails the measurement.
The counters exclude Python, the launcher and descendants such as the linker.
Private commit, peak OS handles and internal compiler phase breakdowns beyond
the CLI and link traces are unavailable here. A null power overlay indicates
that Windows did not expose an overlay GUID. The active plan is recorded
separately. Linux and macOS retain the `wait4` RSS and CPU methodology.

Optional Rust and Blood cases require native compilers. Missing compilers are
skipped with a diagnostic. The Unix x86-64-v3 IR relink and corresponding Rust
probe are skipped on Windows. The optional Go and Tokio fixtures record a
skip if the toolchain is missing or their build fails. TLS fixtures require
OpenSSL to issue a temporary localhost certificate.

## Workloads

### Size Ladder (Startup & Runtime Floor)
- `noop` — minimal `main` returning `0` (zero I/O, zero pools)
- `hello` — single `println("hello world")`

### Matched-Algorithm Compute & Memory Kernels (Zero External Crates)
- `fib_rec` — recursive Fibonacci `fib(42)`
- `sieve` — Sieve of Eratosthenes up to `2,000,000` × 5 rounds
- `matmul_f64` — dense `256 × 256` IEEE-754 `f64` matrix multiply (`i-k-j` order) × 4 rounds
- `prefix_dot` — `1,000,000`-element `i64` prefix sum + dot product × 25 rounds
- `fnv1a_64` — FNV-1a 64-bit hash over a deterministic 4 MiB buffer × 16 rounds (64 MiB)

### Idiomatic Standard Library Workloads
- `sort_i64` — stdlib sort on `500,000` pseudo-random `i64` values × 3 rounds
- `hashmap_i64` — stdlib HashMap `100,000` inserts + `200,000` lookups × 3 rounds
- `hashmap_rand_i64` — stdlib HashMap `100,000` inserts of full-entropy keys + `200,000` random lookups alternating hits and misses × 3 rounds
- `crc32_4mb` — stdlib CRC-32 IEEE over 4 MiB × 8 rounds (32 MiB)
- `sha256_4mb` — stdlib SHA-256 over 2 MiB × 4 rounds (8 MiB), testing both pure-Trout `std::hash::sha256` and runtime-backed `std::crypto::sha256` (`sha256_rt_4mb.tr`)
- `json_parse` — single-pass parsing of `40,000` structured NDJSON records
- `json_array` (not part of `run.py`) — milliseconds to walk JSON arrays of `10,000` to `80,000` numbers with `std::json::next_element`; doubling the array should double the time. Run it with `trout run --release benchmarks/trout/json_array.tr`

## Running

```sh
# 1. Build Trout in release mode
cargo build --release --locked -p trout-cli && cargo build --profile runtime --locked -p trout-rt-abi

# 2. Run all available toolchains (auto-discovers trout, rustc, and blood;
#    skips Blood automatically if not installed)
python3 benchmarks/run.py --runs 7 --warmup 2

# 3. Run only Trout and Rust, or a subset of workloads
python3 benchmarks/run.py --langs trout,rust --only matmul_f64,sieve --runs 5

# 4. Save a baseline and compare after an optimization PR
python3 benchmarks/run.py --out benchmarks/out/before.json
python3 benchmarks/run.py --out benchmarks/out/after.json
python3 benchmarks/run.py --compare benchmarks/out/before.json benchmarks/out/after.json
```

`--compare` warns on stderr when the two reports measured RSS differently (for example, a report from before the C launcher) or used different `trout` binaries.

Environment overrides: `TROUT_BIN`, `TROUT_RT_ARCHIVE`, `RUSTC_BIN`, `BLOOD_BIN`, `TROUT_CC`.

When `TROUT_BIN` or `TROUT_RT_ARCHIVE` is unset, `benchmarks/run.py` selects the newest binary/archive by mtime (preventing a stale `target/release/trout` from shadowing a fresh build), prints the chosen path and build time, warns if it is older than sources under `crates/` or `std/`, and records path + SHA-256 digests in `meta`.

Every benchmark enforces **exact stdout checksum parity** across all enabled toolchains and profiles before timing is recorded. Build outputs and JSON reports in `benchmarks/out/` are gitignored. Tracked release baseline snapshots live under `benchmarks/baselines/`.

Peak RSS (`maxrss_kib`) and CPU time (`--rusage`) are measured by a small C launcher, `benchmarks/measure_rss.c`, which `run.py` compiles into `benchmarks/out/` with the system C compiler and uses to `wait4` each benchmark process. Measuring from Python would report Python's own ~18 MB high-water mark for every benchmark on Linux, because a forked child inherits it. If no compiler is available, `run.py` warns and falls back to Python's `wait4`; `meta.rss_source` records which was used (`launcher` or `python-wait4`).

## Concurrency Suite & Opt-In Scheduler Telemetry (#230)

`benchmarks/concurrency.py` provides a reproducible concurrency baseline, versioned JSON (`schema_version = 1`), raw samples, paired comparisons with deterministic 95% bootstrap confidence intervals, and an opt-in runtime telemetry verification path.

### Concurrency Workloads (`benchmarks/concurrency/`)

| Workload | Matrix Target | Baseline Implementation |
| --- | --- | --- |
| `spawn_completions` | 100,000 cumulative child completions with bounded in-flight work | Repeated fixed `async scope` `try_join` pairs (`peak_slots = 2`, 50,000 × 2 completions) |
| `dynamic_task_group_completions` | 100,000 dynamic `std::task` completions across capacity sweep | `s.group` sliding-window completion throughput, capacity sweep (1/2/64/1024), cancellation rounds, and `@sim_test` (#231) |
| `task_memory_budgets` | Per-task memory budgets & ownership-transfer enforcement | `s.group_budgeted` throughput, large-frame & nested-group budgets, boundary rejection/rollback, and `@sim_test` (#233) |
| `channel_pingpong_cap1`, `channel_pingpong_cap64`, `channel_oneshot` | Channel ping-pong (capacities 1 & 64) + oneshot | `std::channel::bounded` and `std::channel::oneshot` with strict FIFO order and RTT p50/p95/p99 |
| `timers_loop` | 10,000 timers | Native timer deadline accuracy + 10,000-timer deterministic `@sim_test` |
| `idle_loopback_sockets` | Up to 10,000 idle loopback sockets | Loopback TCP pairs held idle to measure RSS/conn, idle CPU, and handle cleanup; explicitly skipped with reason if `RLIMIT_NOFILE` is insufficient (never a synthetic zero) |
| `http_loopback_serial` | HTTP/1.1 slow peers mixed with fast clients | Serial `std::http::Server::serve_tcp_once` baseline driven by mixed fast + slow clients |
| `tls_loopback_serial` | TLS 1.3 slow peers mixed with fast clients | Serial `std::http::Server::serve_tls_once` baseline driven by mixed fast + slow clients |
| `http_concurrent_mixed_peers` | Concurrent HTTP/1.1 TCP serving under mixed fast + slow peers | Opt-in `Server::serve_tcp_concurrent_stats` with keep-alive, capacity sweep, and fast-client p99 isolation (#232) |
| `tls_concurrent_mixed_peers` | Concurrent TLS 1.3 serving under mixed fast + slow + stalled-handshake peers | Opt-in `Server::serve_tls_concurrent_stats` with split accept/handshake and fast-client p99 isolation (#232) |
| `cancel_teardown_exhaustion` | Cancellation, pool exhaustion, repeated teardown | `StackPool` exhaustion + eager `try_join` UDP cleanup + 3-way `race` teardown + `@sim_test` |
| `scoped_cpu_matmul` | Scoped CPU work + serial matrix multiplication | Serial vs 2-worker `std::thread::scope` matmul with exact checksum parity, speedup, and CPU time |
| `multithreaded_executor_matmul` | Opt-in persistent multithreaded executor scaling matrix | Single-thread `s.group_with` vs 1/2/N persistent workers (`s.group_with_on`) vs `thread::scope` matmul, short jobs, uneven jobs, repeated startup/shutdown lifecycle, and zero-thread `@sim_test` (#234) |
| `coop_fairness` | Cooperative execution budgets & starvation fairness matrix | Always-ready producer beside timer/channel/TCP loopback, 2/64/1024 runnable children sweeping budgets (`16`, `64`, `256`, `disabled`), nested scopes, cancellation under load, single uncontended overhead, and `@sim_test` (#235) |
| `blocking_isolation` | Bounded native blocking worker pool isolation & saturation matrix | Controlled blocking delays & barrier-held workers beside short timers, channel traffic, and loopback TCP (enabled vs `TROUT_BLOCKING_POOL=off`), `1`/`W`/`W+Q`/`W+Q+1` saturation + late-discard reuse sweep, concurrent `fs::read_bytes_async`, and zero-thread `@sim_test` (#236) |
| `multifile_build` | Multi-file build control | Cold and incremental builds of `examples/project_demo/trout.toml` |

All planned P0/P1 concurrency workloads (#230–#236) are now active in `ACTIVE_WORKLOAD_ORDER`.

### Reproducible Commands

```sh
# 1. Build and pin the exact CLI and runtime archive
cargo build --locked --release -p trout-cli
cargo build --locked --profile runtime -p trout-rt-abi
export TROUT_BIN="$PWD/target/release/trout"
export TROUT_RT_ARCHIVE="$PWD/target/runtime/libtrout_rt.a"

# 2. Capture release and dev baselines (including synchronous controls and telemetry off/on overhead)
python3 benchmarks/concurrency.py run --profile release --suite standard --runs 7 --warmup 2 \
  --telemetry both --include-controls --out benchmarks/out/release-baseline.json
python3 benchmarks/concurrency.py run --profile dev --suite standard --runs 7 --warmup 2 \
  --telemetry both --out benchmarks/out/dev-baseline.json

# 3. Release-gate paired A/B comparison (30 trials, independent caches, 2 warmups)
python3 benchmarks/concurrency.py ab \
  --base-trout "$BASE_TROUT" --base-rt "$BASE_RT" \
  --cand-trout "$CAND_TROUT" --cand-rt "$CAND_RT" \
  --profile release --suite standard --runs 30 --warmup 2 --strict-toolchain --strict-gate \
  --out-dir benchmarks/out/ab

# 4. Compare two saved reports (rejects incompatible host/profile/seed/load/rss_source/stale toolchains)
python3 benchmarks/concurrency.py compare base.json cand.json --strict-gate

# 5. Optional Go and Tokio reference comparisons (kept separate from Trout's regression gate)
python3 benchmarks/concurrency.py run --profile release --suite standard --runs 7 --warmup 2 \
  --reference go,tokio --out benchmarks/out/with-references.json

# 6. Run fixture tests + deterministic PR smoke correctness suite
python3 -m unittest -v benchmarks/test_concurrency.py
```

Exit codes for `compare` and `ab`: `0` = pass, `1` = regression or incompatible/invalid report, `2` = inconclusive noise under `--strict-gate` (95% CI exceeds the 2% median / 5% p95 precision target).

### Opt-In Scheduler Telemetry

Runtime counters in `crates/trout-runtime/src/{telemetry,scheduler,task_pool,reactor,services,threads}.rs` are **off by default** (zero global lock, zero per-event allocation, zero observable trace or stdout changes). To collect a reconciled JSON snapshot from any compiled Trout binary or `@sim_test`, set:

```sh
TROUT_TELEMETRY_OUT=/tmp/telemetry.json ./my_trout_binary
```

Logical simulation time (`sim_time`) and native monotonic wall time (`wall_time`) are recorded in strictly separate JSON objects. On clean exit, `reconciled` verifies `tasks_admitted == tasks_completed + tasks_failed + tasks_cancelled + live_tasks` and zero residual tasks, scopes, handles, threads, or in-flight I/O.

### Adding Workloads in Later Issues (#231–#236) Without Breaking Older Baselines

`benchmarks/concurrency.py compare` is designed to stay forward-compatible as Epic #229 lands:

1. **Promoting a `pending` workload**: When #231 implements dynamic task groups (or #232 adds concurrent HTTP/TLS, or #234 adds the multithreaded executor), replace the `"status": "pending"` placeholder with an active `"status": "ok"` entry under the same key. Comparing a new report against an older `#230` baseline automatically records the workload under `promoted_workloads` without breaking compatibility for all existing protected workloads.
2. **Adding a brand-new workload**: Register the new workload key in `ACTIVE_WORKLOAD_ORDER` and `TIER_PRESETS`. Comparing against older reports records it under `added_workloads` while continuing to gate all shared workloads.
3. **Changing existing workload parameters or semantics**: Never silently mutate an existing workload's `config` (capacities, rounds, payload, or checksum) under the same key—`compare` intentionally rejects config mismatches. Add a new workload key or bump `SCHEMA_VERSION` only for structural schema changes.

## Describe Self-Description Suite (#269)

`benchmarks/describe_bench.py` measures `trout describe` latency, peak RSS, output bytes, stripped CLI size, and protected compiler/verification/executable controls under the shared performance gate from Epic #269.

### Reproducible Commands

```sh
# 1. Build and pin release CLI + runtime archive
cargo build --locked --release -p trout-cli
cargo build --locked --profile runtime -p trout-rt-abi

# 2. Fast smoke capture on one binary
python3 benchmarks/describe_bench.py capture \
  --trout-bin target/release/trout --trout-rt target/runtime/libtrout_rt.a \
  --suite smoke --out benchmarks/out/describe-smoke.json

# 3. Same-binary noise run (controlled: 100 fresh describe runs, 30 alternating control pairs, 2 warm-ups)
python3 benchmarks/describe_bench.py ab \
  --base-trout target/release/trout --base-rt target/runtime/libtrout_rt.a \
  --cand-trout target/release/trout --cand-rt target/runtime/libtrout_rt.a \
  --suite controlled --out-dir benchmarks/out/describe-noise

# 4. Paired A/B comparison against a pinned pre-D01 baseline binary
python3 benchmarks/describe_bench.py ab \
  --base-trout "$PRE_D01_TROUT" --base-rt "$PRE_D01_RT" \
  --cand-trout target/release/trout --cand-rt target/runtime/libtrout_rt.a \
  --base-is-pre-d01 --suite controlled --strict-gate \
  --out-dir benchmarks/out/describe-ab

# 5. Compare two saved reports and run fixture/gate unit tests
python3 benchmarks/describe_bench.py compare base.json cand.json --strict-gate
python3 -m unittest -v benchmarks/test_describe_bench.py
```

Exit codes match `concurrency.py`: `0` = pass, `1` = regression / budget breach / invalid or incompatible provenance, `2` = inconclusive precision under `--strict-gate` (95% CI exceeds the 2% median / 5% p95 precision target).

## Math f64 Suite (#280 / #282)

`benchmarks/math_f64.py` measures `std::math` workloads with paired, alternating AB/BA trials and reuses the statistics and gate from `concurrency.py` (median ≤ 2%, p95 ≤ 5% precision targets). Workloads cover `powi` and `powf` variants (small, negative, large, extreme, fractional, subnormal, exceptional), representative trig/log/exp/hypot/sqrt/mul_add/rounding paths, an empty-loop control, and the protected controls `noop`, `sieve`, `matmul_f64`, `json_parse`. Each is built for Cranelift, LLVM release and ThinLTO, as a dependent `latency` chain and an independent `throughput` stream. Results are folded into a digest; `sqrt`, `mul_add`, `floor`, `ceil` and the control are checked against an exact Python model.

Each side takes its own std tree (`TROUT_STD_PATH`); a probe overlay proves the compiler loads it and reports record the tree digest. A comparison is **invalid** on mixed host/config, missing std binding, missing or short sample sets, source-digest mismatch, or an output change not covered by `--allow-output-change <family,...>`. `--expect-std-change` rejects sides with identical std trees; `--aa` requires identical artifacts and downgrades "regression" to inconclusive noise.

```sh
cargo build --locked --release -p trout-cli && cargo build --locked --profile runtime -p trout-rt-abi
TROUT_BIN=target/release/trout python3 -m unittest -v benchmarks/test_math_f64.py
python3 benchmarks/math_f64.py smoke --trout-bin target/release/trout --rt target/runtime/libtrout_rt.a --std std
python3 benchmarks/math_f64.py ab --aa --trout-bin target/release/trout --rt target/runtime/libtrout_rt.a \
  --std std --out-dir target/benchmarks/math-aa
python3 benchmarks/math_f64.py ab --base-trout /pre/trout --base-rt /pre/libtrout_rt.a --base-std /pre/std \
  --cand-trout target/release/trout --cand-rt target/runtime/libtrout_rt.a --cand-std std \
  --expect-std-change --allow-output-change powi,powf --out-dir target/benchmarks/math-ab
python3 benchmarks/math_f64.py compare base.json cand.json
```

Exit codes: `0` pass, `1` regression, `2` invalid, `3` inconclusive. Reports (`base.json`, `cand.json`, `comparison.json`) record host, SHAs, std digests, commands, build times, stripped size, peak RSS, ns/op and raw samples; `check`/`verify --strict` of `std/math.tr` are timed as `tool/*` cases. Hosted CI runs only unit tests and the smoke run (no timing assertions). Wasm timing and allocation counts are not measured. Paired A/B runs on the same host are the gate; a separate quiet-system baseline or A/A capture is optional and never required. Run A/B on Linux x86-64 (Docker), Apple Silicon and Windows x64 (`trout-win-bench` VM); missing hosts must stay visible as open.



## Module namespace fixtures

The [file-based module addendum](../docs/spec-module-namespaces.md) gives the expected bindings. The corpus starts the correctness baseline for [#391](https://github.com/petal-labs/trout/issues/391), [#393](https://github.com/petal-labs/trout/issues/393) and the [edit-to-test benchmark](https://github.com/petal-labs/trout/issues/224).

Generate into an empty directory. Each project's entry arguments, lane, expected stdout or checker diagnostic, and SHA-256 of every input are in `index.json`. Inputs use UTF-8 and LF on all hosts.

```sh
python3 benchmarks/namespaces.py generate target/namespace-corpus
python3 benchmarks/namespaces.py generate target/namespace-1000-d16 --modules 1000 --depth 16 --seed 391
python3 -m unittest -v benchmarks/test_namespaces.py
cargo build --locked -p trout-cli -p trout-rt-abi
python3 benchmarks/namespaces.py smoke --trout-bin target/debug/trout --rt target/debug/libtrout_rt.a --std std
```

| Cases | Source transformation | Oracle |
| --- | --- | --- |
| `flat-*` → `app-*`, `loose-*`, `workspace-*` | Move the two encoders and client types from one file into JSON and HTML modules. Remove their disambiguating name prefixes and import the modules. Repeat with reversed declarations, import lines and loose-file input order. The workspace consumer imports a nested path dependency. | Both encoders, both static constructors and both receiver methods execute. Output lines are 42, 43, 7, 11. |
| `qualifier-*` | Add a misspelled qualifier to an otherwise valid free call. | The control prints 41. The new checker must diagnose `jsno`. |
| `box-*` | Rename the record from `Crate` to `Box` everywhere, including a return type. | Both print 42. |
| `sibling-*`, `missing` | Omit the sibling CLI argument, then omit the file. | The sibling prints 5. The missing import must diagnose `view`. |
| `diamond`, `cycle` | Two imports share a leaf. Add one back edge. | Diamond prints 6. Cycle fails during checking. |
| `fanout-*` | Give each leaf ten functions. Flatten a copy using unique names. Generate 1/10/100/1000 leaf modules at depths 1/4/16. | Sum one invocation of every declaration. Both layouts have the same expected output. |

The default smoke lane runs check, strict verify and Cranelift execution on the small controls. Use `--lane conformance` to exercise the target semantics during compiler development. Add `--case qualifier-conformance`, for example, to exercise just the wrong-prefix diagnostic. A failed command or incorrect output fails the run. Hosted CI gates on the controls. The JSON is a correctness report. For paired timing and edit workloads use the driver below.

The [Linux x86-64 control report](baselines/issue-393-linux-x86_64-controls.json) was captured at `9d8b5a1bb41280a8e48c3bcc547cedaf6eb12eeb` with the debug build command above, rustc 1.101.0 and Clang 19.1.7. All five controls passed. Both flat orders proved the two encoder and two reader contracts and produced identical output. At that revision, `check` rejects both repeated-name manifest orders with E0319 and accepts the misspelled qualifier and missing loose import. Those observations explain why the control lane is used for pre-cutover comparisons.

### Paired namespace measurements

Build both checkouts with `cargo build --locked --release -p trout-cli` and `cargo build --locked --profile runtime -p trout-rt-abi`. Use two worktrees for a merge-base or cumulative comparison. The driver checks the CLI's embedded commit against each checkout and pins its CLI, archive, std tree and lockfile by digest.

```sh
python3 benchmarks/namespace_bench.py ab --aa --base-root "$BASE" --candidate-root "$BASE" --out target/ns-aa.json
python3 benchmarks/namespace_bench.py ab --base-root "$BASE" --candidate-root . --out target/ns-ab.json
python3 benchmarks/namespace_bench.py ab --matrix --base-root "$BASE" --candidate-root . --out target/ns-scale.json
python3 benchmarks/namespace_bench.py compare target/ns-ab.json
```

The native workflow starts each lane in a fresh directory and alternates AB/BA across two warmups and 30 measured pairs. A cold check includes discovery, parsing and checking. The next fresh process checks the same files against a warm filesystem. The OS page cache is never flushed. Strict verification measures cold and warm proof caches. Clean build and unchanged rebuild share a separate object cache. The report records actual cache outcomes, proof reads and writes, RSS per process, object-file exports where `nm` is available, stripped size and ELF sections where supported. Runtime throughput in executions per second is `1000 / runtime.wall_ms`. The separate load-only run records loader time and loaded source-unit counts. Internal lookup and exact invalidation counters await compiler instrumentation.

For isolated loose-file loading, build the same `namespace_load` example in both checkouts. For a pre-series checkout, first copy `crates/trout-db/examples/namespace_load.rs` into the same directory in that checkout. The driver verifies that both probes have identical source and records each binary digest. The probe reads the explicit inputs, parses and links them, and constructs the database through the same APIs used by the CLI. It stops the timer before counting loaded units. The fresh-process wall time and peak RSS are separate measurements. Each run must load exactly the requested modules and entry.

```sh
cargo build --locked --release -p trout-db --example namespace_load
cargo build --locked --release --manifest-path "$BASE/Cargo.toml" -p trout-db --example namespace_load
python3 benchmarks/namespace_bench.py ab --load-only --base-root "$BASE" --candidate-root . --out target/ns-load.json
```

Each edit changes a leaf body, an import and its target, a contract, or an unreferenced file. Each test prints its UTC timestamp on entry and the selected value. Elapsed time starts after the changed source is written. The driver checks the timestamp against the parent clock, verifies the test actually ran, restores the source, and measures edited proofs from a copy of the same primed cache. `first_test_ms` is edit-to-first-test on this fixture. The 100 ms objective is reported independently from the relative regression gate.

The matrix runs 1/10/100/1,000 modules at depths 1/4/16 with ten functions per module. Its default control loads separate files with unique names and explicit input paths. With `--base-layout flat --repeated` the baseline uses a flat project with unique names and the candidate uses scoped names and module discovery. Both must execute and return the same independently generated checksum. Run the repeated layout only on a compiler supporting it. A failed check or incorrect program output invalidates a capture.

For a quick smoke use `--pairs 1 --warmups 0`, optionally with `--matrix --modules 1 --depths 4`. Controlled runs compare per-workload medians and p95 with paired bootstrap intervals. A positive lower bound is a regression. Precision limits are 2% median latency and 5% p95 or RSS. Same-binary differences are noise. Exit 1 flags a regression or invalid capture. Exit 2 flags noise, insufficient precision or an unavailable measurement in a full run. Keep each OS/architecture and backend in its own report. The [initial Linux x86-64 paired smoke capture](baselines/issue-393-linux-x86_64-paired-smoke.json) exercises the driver on a shared development host with a debug compiler. Release qualification requires controlled Linux x86-64 and macOS ARM64 runs.

The pre-series release capture at `9d8b5a1` includes a [30-pair workflow A/A run](baselines/issue-393-linux-x86_64-aa.json.gz) and [one correctness pair at every matrix size and depth](baselines/issue-393-linux-x86_64-matrix-smoke.json.gz). Pass either file to `namespace_bench.py compare`. The A/A run on the shared Linux host yielded 16 metrics within the precision bounds and 19 inconclusive metrics. Median edit-to-first-test ranged from 622 to 647 ms on the base lane. The unchanged rebuild reused proofs but its authenticated object cache reported a miss. These captures establish reproducible workloads and observations for the series. Controlled cross-host release evidence is still outstanding.

### Declaration index construction and lookup

Build the index workload from the same checkout as the compiler.

```sh
cargo build --locked --release -p trout-check --example namespace_index
python3 benchmarks/namespace_index.py --binary target/release/examples/namespace_index --out target/index.json
```

The default run generates ten declarations in each of 1,000 modules at depth 16 and one entry function. Each process reads the shuffled file list from a fresh directory. Parsing finishes before the construction timer starts. The unique-name workload also times the existing package binder for root units in alternating order. The repeated-name workload exercises the new index independently. The verifier for this benchmark decodes every persistent ID and compares a digest of the sorted encodings across relocations and input orders. It measures 20 full lookup passes per process using the module handle, owner, declaration space and name and reports process peak RSS separately from construction time. On glibc Linux, add `--glibc-memusage /usr/lib/x86_64-linux-gnu/libmemusage.so` for an untimed allocation run. The report includes total malloc/calloc/realloc calls for setup, binder and index-only processes and their differences from the common parse/setup control.

The [Linux x86-64 index report](baselines/issue-394-linux-x86_64-index.json) contains the 30 raw pairs from a shared machine. The 10,001-declaration unique-name fixture took a median 99.1 ms to index and 8.24 ms to bind. Process peak RSS was 29.6 MiB and 24.4 MiB respectively. Glibc counted 63,268 additional allocation calls for construction and 63,006 for the binder. Unique-name lookups ran at 7.53 million/s and repeated-name lookups at 16.27 million/s. Index construction is opt-in through the database query. Use `--compare-identities` with an earlier index capture to compare a second host byte-for-byte by digest. CI checks the 10-module, depth-four fixture against a common [reference](baselines/issue-394-ci-identities.json).

### End-to-end control results

The initial comparison of `9d8b5a1` with `c193a4f` ran on shared Linux x86-64. The [30-pair scale matrix](baselines/issue-394-linux-x86_64-matrix.json.gz) passed the output oracle at all twelve points. Of its 48 time and RSS measurements, 24 met the precision criterion, 23 were inconclusive, and cold check at one module and depth one was flagged. The [workflow with unavailable cache-key storage](baselines/issue-394-linux-x86_64-workflow.json.gz) had 16 passes and 19 inconclusive results. With writable key storage, every unchanged rebuild hit the cache in both lanes. That [A/B capture](baselines/issue-394-linux-x86_64-warm-cache.json.gz) flagged the p95 body-edit times and post-edit verification. The corresponding [same-compiler A/A capture](baselines/issue-393-linux-x86_64-warm-cache-aa.json.gz) flagged noise in five metrics. Earlier captures record the system `ld` version. The warm-cache runs record the native Linux linker's `ld.lld` version.

After deferring loose-file index setup, the [one-module rerun](baselines/issue-394-linux-x86_64-small-recheck.json.gz) had two passes, two inconclusive measurements and no regression flag. The [30-pair workflow at `e2cf218`](baselines/issue-394-linux-x86_64-final-workflow.json.gz) had 16 passes, 14 inconclusive measurements and five flags. Cold check moved from 2.19 to 2.61 ms and warm check from 1.86 to 2.01 ms at the median. Verification after a body edit was slower in both authenticated-cache comparisons. The rerun also flagged p95 verification after import and unrelated edits. Median edit-to-first-test ranged from 408 to 442 ms on the candidate.

The [isolated loader comparison](baselines/issue-394-linux-x86_64-isolated-load.json.gz) loaded the expected number of units at every size and depth. Loading 1,001 files at depth 16 took 104.7 ms on the base and 103.5 ms on the candidate at the median. The gate flagged process RSS in eight workloads. The [A/A calibration](baselines/issue-393-linux-x86_64-load-aa.json.gz) flagged three timing metrics as noise. The [second A/B run](baselines/issue-394-linux-x86_64-load-repeat.json.gz) reproduced higher process RSS in five workloads. Median increases were 58–88 KiB across those workloads. The native control capture separately measures stripped Trout program sizes. Controlled Linux x86-64 and macOS ARM64 qualification remains open.

The [#394 follow-up](namespace-394-followup.md) profiles verification after a leaf edit, separates peak heap from process RSS, and compares the fixes with both the original #394 compiler and the pre-series baseline.

The [plain check phase profile](namespace-394-check.md) times loading and semantic checking in the CLI, checks the two remaining small-loader memory cases, and repeats the pre-series comparison.

The [#395 import-resolution comparison](namespace-395-resolution.md) measures discovery, declaration indexing, binding, and peak compiler RSS before and after retargeting an import. It compares the same library as a workspace member and as a dependency.

The [#396 proof-cache comparison](namespace-396-proof-bindings.md) measures cold, warm and post-edit strict verification across 100 module owners, including the verdict after an import selects a different contract. The [follow-up comparison](namespace-396-proof-reads.md) records which functions are rechecked after each edit.

The [protected native control capture](baselines/issue-394-linux-x86_64-native-controls.json.gz) compares `9d8b5a1` and `c193a4f`. Run `python3 benchmarks/run.py --langs trout --warmup 0 --runs 1 --out result.json` with each checkout's `TROUT_BIN`, `TROUT_RT_ARCHIVE` and `TROUT_STD_PATH`. Output checksums and stripped sizes matched for noop, hello, sieve, matmul_f64 and json_parse on Cranelift, LLVM, LLVM ThinLTO and the x86-64-v3 probe. This one-run check measures correctness and size.

Generate the small corpus with `namespaces.py generate` as above. Run the single-file cases through `cargo run --locked -p trout-mir --example parity_reference -- PATH/main.tr`. Both collision orders, the valid qualifier and the renamed record passed. For cross-compilation, build the flat JSON-first input with `trout build --backend BACKEND --target TRIPLE -o flat.o main.tr` and inspect `llvm-nm -g --defined-only flat.o`. Cranelift and LLVM produced matching export lists and object sizes before and after the index change on Linux ARM64, macOS ARM64 and Windows x64. [MIR outputs](baselines/issue-394-linux-x86_64-mir.json) · [Cross-target object comparisons](baselines/issue-394-cross-objects.json)

To reproduce the Wasm checks, build each runtime with `ci/package-wasm-sysroot.sh "$triple" "$bundle"`. Run `python3 benchmarks/namespaces.py smoke --target "$triple" --trout-bin target/release/trout --rt "$bundle/lib/libtrout_rt.a" --std std` with Node on the path. For WASI set `TROUT_SYSROOT_WASM32_WASIP1` to the bundle directory. Both compilers passed all five controls on both targets. [Wasm reports](baselines/issue-394-wasm-controls.json.gz)


The [#398 visibility comparison](namespace-398-visibility.md) measures binding, checking and public surface generation across 10,000 declarations, including a dependent rebuild after a visibility edit.

## Internationalization Suite (#292 / #294)

`benchmarks/i18n_bench.py` measures the completed portable (`#292`: `#295`–`#300`) and opt-in native (`#294`: `#301`–`#306`) internationalization series under the shared `#224` / `#292` / `#294` performance gate. It reuses `benchmarks/run.py` (`measure_rss.c` `wait4` launcher), `benchmarks/describe_bench.py` (`measure_command`), and `benchmarks/concurrency.py` (`paired_delta_ci95`, `classify_gate` with 2% median / 5% p95 precision targets).

Workloads cover:
- **7 protected controls** (`noop`, `sieve`, `json_parse`, `unicode_case_fold_control`, `str_cmp_hash_control`, `time_rfc3339_control`, `fmt_ascii_control`) run across Cranelift and LLVM `--release` with alternating AB/BA pairs and independent caches.
- **16 series workloads** spanning `#295` BCP 47 parsing/lookup, `#296` UAX #15 normalization (ASCII fast path + mixed NFC/NFD), `#297` HTTP `Accept-Language` negotiation, `#298` catalog rendering (stub + native), `#299` web hydration JSON, `#301`/`#303` cold `TRLD1`/`TRTZ1` bundle load & checksum validation, `#302` decimal/currency/plural formatting, `#303` tzdb instant/local resolution, `#304` uncached vs `DatePatternCache(8)` date formatting, and `#305` locale casing + direct vs `SortKey` Turkish collation.
- **6-rung cumulative footprint ladder** (`zero_providers` → `native_disabled_control` → `portable_292_only` → `native_1loc_decimals` → `native_6loc_numbers` → `native_6loc_full_10zone`), offline CLDR/tzdb generator checks, and matched Node 22 ICU 78.3 reference comparisons.

```sh
# 1. Build release CLI and runtime archive
cargo build --locked --release -p trout-cli && cargo build --locked --profile runtime -p trout-rt-abi

# 2. Run harness unit tests and fast smoke verification
python3 -m unittest -v benchmarks/test_i18n_bench.py
python3 benchmarks/i18n_bench.py smoke \
  --cand-trout target/release/trout --cand-rt target/runtime/libtrout_rt.a

# 3. Controlled single-toolchain capture or paired AB/BA comparison against a pre-series worktree
python3 benchmarks/i18n_bench.py capture \
  --suite controlled --trials 30 --warmup 2 \
  --cand-trout target/release/trout --cand-rt target/runtime/libtrout_rt.a \
  --out benchmarks/out/i18n-capture.json.gz

python3 benchmarks/i18n_bench.py ab \
  --suite controlled --trials 30 --warmup 2 \
  --base-trout "$BASE_TROUT" --base-rt "$BASE_RT" --base-repo "$BASE_REPO" \
  --cand-trout target/release/trout --cand-rt target/runtime/libtrout_rt.a \
  --out benchmarks/out/i18n-ab.json.gz

# 4. Re-evaluate two saved captures
python3 benchmarks/i18n_bench.py compare base.json.gz cand.json.gz --strict-gate
```

See the [v1 controlled benchmarks report](../docs/design/i18n-benchmarks-report-v1.md) and archived Linux x86-64 baseline ([`baselines/i18n-292-294-linux-x86_64.json.gz`](baselines/i18n-292-294-linux-x86_64.json.gz)) for provenance, paired 95% confidence intervals, series baselines, Node ICU 78.3 comparisons, and explicit open hardware targets (Apple Silicon macOS and Windows x64).

