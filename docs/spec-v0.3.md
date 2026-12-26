# Trout Language Specification — v0.3 Additive Draft

This document specifies the additive language and toolchain extensions introduced in the **v0.3** series on top of the frozen [Spec v0.1](spec-v0.1.md) and additive [Spec v0.2](spec-v0.2.md) baselines. All v0.1/v0.2 programs, `trout-kernel` proof certificates (`KERNEL_VERSION = "trout-kernel-0.1.0"`), and transitive spec-lock contracts remain 100% compatible.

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

## 3. WebAssembly targets

`wasm32-wasip1` produces a WASI Preview 1 command. Its CRT exports `_start` and calls the entry stub for Trout's `fn main()`. `wasm32-unknown-unknown` produces a freestanding library with exported linear `memory`. The host calls its functions directly. Both targets use the LLVM backend.

Linear-memory pointers have size and alignment 4 (`p:32:32`). MIR indexes aggregate slots in **8-byte words**, including slots holding pointers. Stack alignment is 16 bytes. Trout `usize` and `i64` remain 64-bit, and `f64` retains strict IEEE-754 semantics. Both targets use the existing verifier arithmetic profile.

### Freestanding host ABI

A function's internal linkage symbol retains its `trout_` prefix. The compiler strips one leading `trout_` from its WebAssembly export name through LLVM's `wasm-export-name`. For example, `trout_add` exports as `add` and `trout_main` as `main`. A freestanding library may omit `main`. Wasm `i64` values cross the JavaScript boundary as `BigInt`.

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

---

## 5. Extended Numeric Primitives (`f32`, `i128`, `u128`) & Transcendental `std::math`

- **IEEE-754 binary32 (`f32`):** Full primitive type (`size = 4, align = 4` in layout; single-word slot in MIR aggregates) supporting arithmetic (`+`, `-`, `*`, `/`, unary `-`), IEEE-754 comparisons, explicit `as` casts (`f32 <-> f64`, `f32 <->` all integer types), `f32::MIN` / `f32::MAX`, bit reinterpretation (`core::bits_f32(x: f32) -> u32`, `core::from_bits_f32(bits: u32) -> f32`), `std::bytes` endian codecs (`read_f32_le/be`, `write_f32_le/be`), and `std::fmt` formatting/parsing (`parse_f32`, `format_f32`, `write_f32`).
- **128-bit integers (`i128`, `u128`):** Signed `[-2^127, 2^127 - 1]` and unsigned `[0, 2^128 - 1]` primitive types (`size = 16, align = 8`; two-word `[lo: i64, hi: i64]` aggregates in MIR with target-independent arithmetic helpers so MIR, Cranelift, LLVM native, WASI, and freestanding WebAssembly execute identically with zero compiler-rt libcalls). Supports checked/wrapping/saturating arithmetic, shifts (`0..128`), bitwise operators, bit intrinsics, `i128::MIN/MAX`, `u128::MIN/MAX`, explicit `as` casts, verifier overflow/range checking using 256-bit exact rationals in `trout-kernel` and `trout-verify`, `std::bytes` endian codecs (`read/write_u128/i128_le/be`), and `std::fmt` formatting/parsing (`parse/format/write_i128/u128`).
- **Deterministic transcendental `std::math`:** Pure-Trout fdlibm algorithms (≤ 1 ULP, bit-identical across MIR, Cranelift, LLVM, and WebAssembly, with canonical NaN outputs) providing constants (`PI`, `TAU`, `FRAC_PI_2`, `FRAC_PI_4`, `E`, `LN_2`, `LN_10`, `SQRT_2`, `INFINITY`, `NEG_INFINITY`, `NAN`, `EPSILON`), IEEE-754 helpers (`is_infinite`, `is_normal`, `is_subnormal`, `copysign`, `cbrt`, `hypot`), trigonometric and hyperbolic functions (`sin`, `cos`, `tan`, `asin`, `acos`, `atan`, `atan2`, `sinh`, `cosh`, `tanh`), and exponential/logarithmic/power functions (`exp`, `exp2`, `expm1`, `ln`, `log2`, `log10`, `ln_1p`, `powf`, `powi`).


