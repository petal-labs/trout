# Windows x64 MSVC networking and concurrency

The runtime drives native TCP, UDP and TLS through Mio. Each network table
lazily creates one selector. It registers the actual listener or stream, merges
read and write interests by handle and rearms a delivered edge on the next wait.
Idle sockets stay registered while their interests are unchanged. A cancelled
operation can leave its socket open, so the next wait retires registrations
outside its wait set before polling. Dropping a socket retires its Mio source.
Closing the last handle releases the selector.

Resource IDs increase monotonically. Readiness tokens identify these IDs, never
raw Winsock values or reusable task slots. A stale token cannot wake a different
socket. The scheduler retains the original absolute deadline on retries. Group
completion still checks the slot generation. Cancellation must be acknowledged
before task storage can be reclaimed.

| Operation | Windows host | Seeded execution |
| --- | --- | --- |
| TCP and UDP | IPv4 and IPv6, partial I/O, shutdown, deadlines, interface enumeration and multicast socket options | Process-local virtual sockets and loopback interfaces |
| DNS | Numeric addresses and the OS resolver. A caller can time out while an OS lookup finishes on its worker. Completed lookups join before returning. | Configured simulator answers only |
| TLS | TLS 1.3 with the existing authenticated rustls provider and certificate checks | Unsupported |
| Unix sockets | Unsupported, status -4 | Virtual local sockets |
| Unix signals | Unsupported, status -4 | Unsupported |
| Scheduling | Monotonic host deadlines and scoped workers | Virtual time and deterministic synchronization |

The Windows job runs named native runtime tests and a second pass through
the MIR interpreter. The interpreter executes the starter app, join, channel,
race and bounded group entry points against real host services. It runs each
selected simulation twice for seeds 42 and 91, matching output, service trace
and virtual time and checking cleanup. The scoped thread fixture runs under
deterministic scheduling. Native worker tests cover shared reads, atomics,
mutexes, barriers, semaphores and repeated teardown.

## Reproduce

Use x64 MSVC Rust, Visual Studio C++ tools, a Windows SDK, NASM and CMake.
Run these commands in PowerShell from the repository root.

```powershell
$env:CARGO_PROFILE_DEV_DEBUG = '0'
$env:RUST_MIN_STACK = '16777216'
cargo test --locked -p trout-runtime --lib --test native_network --no-fail-fast
cargo run --locked -p trout-mir --example network_replay
./ci/windows-network.ps1
```

The script runs the checked-in #230 workloads with the debug MIR interpreter
and the native runtime. Durations exclude parsing and lowering. Timings include
interpreter overhead. The idle case measures 128 loopback pairs (256 sockets
plus the listener) against one pair on the same machine. Sampled private bytes
per extra pair include both endpoints and runtime state. Peak process handles
are sampled at 100 ms intervals. The job prints the host TCP dynamic port
range, tool versions and executable hash. These samples are diagnostics.
Controlled native compiler comparisons follow #244 once both Windows
backends can produce linked executables.
