//! Built-in offline language & toolchain guide (`trout guide [topic] [--json]`).

use std::collections::BTreeMap;
use std::process::ExitCode;
use trout_kernel::JsonVal;

struct GuideTopic {
    name: &'static str,
    title: &'static str,
    summary: &'static str,
    content: &'static str,
}

const TOPICS: &[GuideTopic] = &[
    GuideTopic {
        name: "quickstart",
        title: "Quick Start & Zero-Flag Project Workflow",
        summary: "Install, scaffold with --template, auto-discover trout.toml, verify, test, run, and build.",
        content: "\
# Trout Quick Start

Trout compiles to native code and WebAssembly and uses explicit memory pools.
You can write rules for your functions and check them before the program runs.

## 1. Check Your Environment
  trout doctor             # verify Clang, libtrout_rt.a, std/, lld, and cvc5
  trout setup cvc5         # optional solver for harder proofs (see trout guide contracts)

## 2. Scaffold a Project
  trout new hello_trout                        # default: req/ens + @test + @sim_test + main
  trout new my_cli --template cli              # std::env::args, std::fmt, std::io, verified exit codes
  trout new my_lib --template lib              # library manifest (src/lib.tr) + verified API + @test
  trout new my_net --template async-net        # async scope + try_split + std::net @sim_test

## 3. Zero-Flag Project Loop (auto-discovers nearest trout.toml upward from CWD)
  cd hello_trout
  trout fmt --check        # format-check all project .tr files (skips target/, .trout-cache/, vendor/)
  trout verify             # statically check & formally verify contracts
  trout test               # run @test unit tests and deterministic @sim_test simulations
  trout run                # compile and run fn main() (add --release for LLVM -O3)
  trout build --bin --release --lto=thin -o hello_trout

Explicit `--manifest <path>` and explicit `.tr` file paths remain supported on every command.
For WebAssembly targets, see `trout guide wasm`.
",
    },
    GuideTopic {
        name: "pools",
        title: "Stack Pools, Byte Overhead, layout_of[T](n), and Typed Pools",
        summary: "@stack pools, POOL_SLICE_OVERHEAD = 16 bytes, why a 9-byte Str needs >= 25 bytes, and typed pools.",
        content: "\
# Stack Pools, Byte Overhead & Regions

Dynamic allocation in Trout is always explicit, bounded, and region-scoped.
Functions never allocate on a hidden global heap.

## 1. Declaring & Passing `@stack` Pools
  pool p = StackPool::fixed(4096)
  pub fn build(mut p: @stack) -> Result[Str @p, PoolFull] ! Alloc(p) { ... }

- Functions allocating into a caller's pool take `mut p: @stack`, declare `! Alloc(p)`,
  and tag returned pool-backed values with `@p`.
- Local `StackPool::fixed(N)` requires no `! Mem` effect and rolls back in O(1) at scope exit.
- OS memory reservation (`StackPool::virtual`, `ArenaPool::try_reserve`, etc.) requires `! Mem`.

## 2. `@stack` Pool Byte Overhead (`POOL_SLICE_OVERHEAD = 16`)
Every slice, `Bytes`, or `Str` allocated inside a `@stack` bump pool reserves a
fixed 16-byte metadata header (`POOL_SLICE_OVERHEAD = 16`) plus worst-case
alignment padding before the element payload (Spec v0.1 §4.2):

  layout_of[T](n) = align_up(size_of[T] * n, align_of[T]) + (align_of[T] - 1) + POOL_SLICE_OVERHEAD

Concrete byte budgets:
- A 9-byte `Str` or `Bytes` (`T = u8`, `size_of[u8] = 1`, `align_of[u8] = 1`):
    9 * 1 + (1 - 1) + 16 = 25 bytes
  Therefore a 9-byte string needs at least 25 bytes of remaining pool space!
  A 16-byte or 24-byte pool returns `Err(PoolFull)` because the 16-byte slice
  header plus 9 payload bytes equals 25 bytes.
- An empty `Bytes` / `Str` (`n = 0`):
    0 + 0 + 16 = 16 bytes
- A `Slice[i64]` of length 4 (`size_of[i64] = 8`, `align_of[i64] = 8`):
    layout_of[i64](4) = 32 + 7 + 16 = 55 bytes
- Multi-step builders (e.g., `fmt::concat`, `std::json::serialize`) perform
  multiple allocations in the same pool, so budget headroom for each allocation's
  16-byte header plus payload.

## 3. Fallible vs. Proven-Infallible Allocation
- Fallible (preferred by default):
    let mut xs = p.try_alloc_slice[i64](n, 0)?   // returns Result[MutSlice[i64] @p, PoolFull]
- Proven infallible (zero runtime OOM trap):
    pub fn fill(n: i64, mut p: @stack) -> Slice[i64] @p ! Alloc(p)
      req n >= 0 && n <= 1024
      req p.remaining() >= layout_of[i64](n)
    {
        let mut xs = p.alloc_slice[i64](n, 0)
        xs.freeze()
    }

## 4. Splitting Pools for Concurrent Tasks (`E0305`)
Sibling tasks in `async scope` cannot share one mutable `@stack` cursor.
Split the pool first:
  let (mut left, mut right) = p.try_split(128, 128)?

## 5. Long-Lived Typed Pools
- `ArenaPool::fixed(cap)`  — monotonic indexable storage (`try_push`, `get`, `reset`)
- `SlicePool::fixed(cap)`  — transactional slices (`mark`, `try_push`, `rollback_to`)
- `SlotPool::fixed(cap)`   — generational handles preventing ABA stale-handle reuse (`E0215`)
",
    },
    GuideTopic {
        name: "contracts",
        title: "Contracts, specs, and Alethe proofs",
        summary: "Write a spec, verify an implementation, read results, and share Alethe proofs.",
        content: "\
# Contracts, specs, and Alethe proofs

A contract says what a function requires and what it promises in return.
Save this example as budget.tr and run `trout verify budget.tr`.

spec Budget {
    pub fn spend(left: i64) -> i64
      req left >= 1
      ens ret >= 0
}

impl Budget {
    pub fn spend(left: i64) -> i64 {
        left - 1
    }
}

The `spec` declares the rules. The `impl` supplies the code.
- `req` means the caller must start with at least one credit.
- `ens` means the returned balance (`ret`) must be zero or more.

A test can check a balance of 10. Trout proves this rule for every allowed
balance. Change `left - 1` to `left - 2` and verify again. Trout finds that
a starting balance of 1 would leave -1. Restore `left - 1` to fix it.

## Read the result
Each claim Trout needs to prove is an obligation.
- proven                  Trout proved the claims.
- refuted                 A concrete example breaks a rule. Add --json for details.
- unknown                 Trout could not decide. Check the reason it reports.
- checked (0 obligations) Trout generated no claims to prove for this function.

Verification fails on `refuted` or `unknown`.

## Write more precise rules
You can also place `req` and `ens` directly on a function before its body.
- Add `ens ret == left - 1` to guarantee the exact amount spent.
- Use `old(expr)` in `ens` to refer to a value on entry.
- Use `inv` for a fact that stays true and `dec` for a value that decreases in a loop.
- Check for contradictory requirements (V0201) and integer overflow (V0108).

## Check and share proofs
Alethe is a format for recording proof steps. You write the contract.
Trout looks for a proof and `trout-kernel` checks the steps locally.
The built-in verifier handles this example. For harder problems you can
install the optional cvc5 solver with `trout setup cvc5`.

In a package directory, `trout verify --emit-proofs proofs/` exports available
proofs. When you verify a dependency, Trout checks its .alethe files against
the local source and rejects invalid or mismatched proofs.

## Protect a spec during a refactor
Save the approved rules once with `trout spec lock budget.tr -o trout.lock.spec`.
After editing the code, run `trout verify --lock-baseline trout.lock.spec budget.tr`.
In CI, use the approved revision's lock so changes to the rules are visible.
",
    },
    GuideTopic {
        name: "effects",
        title: "Explicit Side-Effects, MVS Disjointness, and Capabilities",
        summary: "Pure-by-default signatures, ! IO/Net/FS/Env/Process/Clock/Rand/Mem/Async/FFI/Alloc(p), and allow_effects.",
        content: "\
# Explicit Effects, MVS & Capability Sandboxing

Functions with no `! ...` clause are statically guaranteed pure and deterministic.

## 1. Standard Effect Set
- `! Alloc(p)` — allocates in caller-supplied stack pool `p` (`E0311`)
- `! IO`       — stdin / stdout / stderr (`std::io`, `println`)
- `! Env`      — process arguments, environment variables, CWD (`std::env`)
- `! FS`       — filesystem handles and file I/O (`std::fs`)
- `! Net`      — TCP / UDP sockets (`std::net`) and TLS listeners and streams (`std::tls`)
- `! Process`  — subprocesses and signal handling, granted to the package by the root `[capabilities]` table
- `! Clock`    — monotonic and UTC time on native hosts, virtual time in simulation (`std::clock`, `std::time`)
- `! Rand`     — seeded or host random bytes (`std::rand`) and live cryptographic randomness (`std::crypto`)
- `! Mem`      — OS memory reservation (`StackPool::virtual`, `::try_reserve`, `E0312`)
- `! Async`    — `.await`, `async scope`, stackless `FutureFrame`s (`E0315`)
- `! FFI`      — quarantined `trusted extern \"C\"` calls (`E0314`, requires `[trust]`)

## 2. Mutable Value Semantics (MVS)
- Default (`in`): read-only value; no borrow-checker lifetimes or GC.
- `mut`: exclusive mutable projection; callers must write `mut` at call sites.
  Overlapping mutable paths at a call site fail statically with `E0304`.
- `move`: transfers ownership of linear handles (e.g. `fs::close(move f)`).

## 3. Effect Polymorphism (`[!E]`)
Higher-order functions can abstract over caller effects with `[!E]` (or sync-only `[!E: Sync]`).

## 4. Capability-Safe Dependencies (`trout.toml`)
Dependencies are pure (+ `Alloc`) by default. Any ambient effect in a dependency
triggers `E0317` unless the root manifest explicitly grants `allow_effects = [...]`.
Arbitrary build scripts (`E0163`) and floating git branches (`E0160`) are forbidden.
",
    },
    GuideTopic {
        name: "stdlib",
        title: "Standard Library Modules",
        summary: "Overview of std::str, bytes, fmt, math, slice, collections, json, io, env, fs, process, signal, clock, time, rand, net.",
        content: "\
# Trout Standard Library

Import shipped modules with `use std::<name>` (or `use std::<name> as <alias>`).
The CLI embeds `std/` and also discovers `share/trout/std/`, `./std/`, or `TROUT_STD_PATH`.

## Pure & Pool-Backed Core Modules
- `std::str`         — UTF-8 `slice`, `find`, `split`, `starts_with`, `ends_with`, `trim`, `next_codepoint`
- `std::bytes`       — byte-slice equivalents plus `is_utf8`
- `std::fmt`         — bounded `writer`/`write_str`/`finish`, `concat`, `concat_u64`, `format_i64`/`u64`/`hex`/`f64`/`bool`, `join`, checked `parse_*`
- `std::math`        — deterministic IEEE-754 `f64` (`abs`, `min`, `max`, `sqrt`, `mul_add`, `canonical`)
- `std::slice`       — `split_mut`, `swap`, `sort`, `binary_search`, `map_slice`, `filter_slice`
- `std::collections` — fixed-capacity pool-backed `vector`, `ring_buf`, `hash_map`, `hash_set`
- `std::json`        — RFC 8259 `parse`, `child`, `field`, `serialize` inside caller `@stack` pools

## Effectful System Modules (Real OS & Deterministic Simulator)
- `std::io`          — `stdin`, `stdout`, `stderr`, `stdout_text`, `stderr_text`, `reader`, `buffered_writer` (`! IO`)
- `std::env`         — arguments, variables, current directory and system paths (`! Env`), plus verified pure `exit_code`
- `std::process`     — `command`, `spawn`, linear child pipes, bounded `output`, `id`, and `exit` (`! Process`)
- `std::signal`      — register and asynchronously wait for interrupt, termination, or hangup
- `std::fs`          — `open`, `create`, `read`, `write`, `read_file`, `write_file`, `close` (`! FS`)
- `std::clock`       — monotonic `Instant`, nanosecond `Duration`, `elapsed`, and `sleep`
- `std::time`        — UTC `system_now` (`! Clock`), civil date arithmetic, and RFC 3339
- `std::rand`        — `next_u64`, `below`, `fill` (`! Rand`)
- `std::crypto`      — `sha256_init`, `sha256_update`, and `sha256_finalize` hash binary chunks into a 32-byte digest. `chacha20_poly1305_seal` and `chacha20_poly1305_open` encrypt and authenticate binary records. Supply a unique 12-byte nonce for each seal under the same 32-byte key. `hmac_sha256` and `hmac_sha256_verify` authenticate binary messages. `hkdf_sha256` derives up to 8160 bytes, with separate extract and expand functions. `secure_fill` uses host entropy on native and WASI targets (`! Rand`).
- `std::net`         — `listen`, `connect`, `accept`, `send`, `receive`, `udp_bind`, `send_to`, `recv_from`, `fail_next` (`! Net`, `! Async`)
- `std::tls`         — native TLS 1.3 with preferred or required hybrid key exchange. Clients use `connect` with platform roots or `connect_with_root` with one DER CA. Servers use `listen` with credential bytes or `listen_from_files` with a certificate chain and private key, then call `accept`. For mutual TLS, `connect_mutual` presents a client identity and `listen_mutual` verifies it against the supplied client CAs. Use `listen_mutual_authorized` with `RequireSpiffeUri(uri)` or `RequireAnySpiffeUri(uris)` to match the verified client leaf against one or more exact URI SAN values. These mutual TLS constructors also have `_from_files` forms. Call `peer_identity` on a connected stream for the verified DER chain and the leaf's typed subject alternative names.

Generate browsable API docs with contracts and proof badges:
  trout doc --format html -o target/doc
",
    },
    GuideTopic {
        name: "sim",
        title: "Structured Async & Deterministic Simulation Testing (@sim_test)",
        summary: "async scope, TaskPool, try_split, virtual clock/net/fs/rand replay, and --trace.",
        content: "\
# Structured Async & Deterministic Simulation (`@sim_test`)

Trout compiles `! Async` functions into fixed-size stackless `FutureFrame`s
scheduled on an explicit `TaskPool` — zero hidden background executors and zero
detached fire-and-forget tasks.

## 1. Structured Concurrency Pattern
  pool p = StackPool::fixed(512)
  let (mut left, mut right) = p.try_split(128, 128)?
  let mut tasks = TaskPool::fixed(2)
  let (a_res, b_res) = async scope(mut tasks) |s| {
      let a = s.spawn(task_a(mut left))
      let b = s.spawn(task_b(mut right))
      s.try_join(a, b).await
  }?

On failure of either child, `try_join` cancels the sibling and awaits
cancellation acknowledgement before reclaiming any borrowed pool storage.

## 2. Deterministic Simulation Testing (`@sim_test`)
The same compiled native binary runs against epoll/kqueue in production and
against a seeded virtual-time simulator inside `@sim_test`:
- Every `@sim_test` runs TWICE with the same `--seed` and asserts bit-identical
  event traces, zero leaked handles, and zero unacknowledged cancellations.
- `std::clock::sleep` advances virtual time instantaneously.
- `std::rand` draws from the seeded PRNG.
- `std::crypto::secure_fill` clears its destination and returns `EntropyUnavailable`. Creating a TLS connection or listener returns `tls::Unavailable`.
- `std::fs` uses an isolated in-memory filesystem.
- `std::net` simulates loopback TCP/UDP plus one-shot fault injection (`net::fail_next(addr)`).

## 3. Running & Tracing Simulations
  trout test --seed 0xA1B2_C3D4 --trace
  trout test --release --seed 42
  trout test --target wasm32-wasip1 --seed 42 --trace
  trout sim --seed 0xA1B2_C3D4 --json
",
    },
    GuideTopic {
        name: "wasm",
        title: "WebAssembly modules and WASI commands",
        summary: "Call Trout from JavaScript, run a WASI command, or replay a simulation in Wasm.",
        content: "\
# WebAssembly

Use a Clang with wasm32 in `clang --print-targets` and a WebAssembly linker.
Run `trout doctor --json` to see the linker, runners and installed bundles.
Both targets select LLVM automatically.

## Call an exported function
From a Trout checkout with Node.js on PATH, run
  trout build --bin --target wasm32-unknown-unknown -o numbers.wasm examples/wasm/numbers.tr
  node examples/wasm/host.mjs numbers.wasm

The host passes JavaScript BigInt values to add and prints 7. Calling main
prints 42 through the trout.print_i64 import. This example needs no sysroot.

## Run a WASI Preview 1 command
Install the WASI bundle once from the root of the checkout with stable Rust.
  rustup target add wasm32-wasip1
  bash ci/package-wasm-sysroot.sh wasm32-wasip1 target/wasi-bundle
  trout setup sysroot wasm32-wasip1 --bundle target/wasi-bundle

Use Wasmtime, Wasmer or Node.js with WASI support to run the same program.
  trout run --target wasm32-wasip1 examples/wasm/numbers.tr

To pass guest arguments, build a command and call the runner directly.
From examples/apps/tjson, expose the sample directory and filter by log level.
  trout build --bin --target wasm32-wasip1 -o /tmp/tjson.wasm
  wasmtime run --dir=sample /tmp/tjson.wasm --file sample/events.jsonl --level error

From examples/apps/sim_client, replay the network tests using virtual sockets.
  trout test --target wasm32-wasip1 --seed 42 --trace
",
    },
    GuideTopic {
        name: "agents",
        title: "Coding Agents, Machine-Readable JSON, LSP, and MCP",
        summary: "--json everywhere, trout query, 12-tool trout mcp server, trout lsp, and SKILL.md.",
        content: "\
# Building & Auditing Trout with Coding Agents

Trout is designed so AI coding agents can inspect semantic structure directly
instead of grepping raw text.

## 1. Structured JSON on Every CLI Command
Pass `--json` to `check`, `verify`, `test`, `run`, `build`, `sim`, `bench`,
`doc`, `doctor`, `guide`, `new`, `init`, and `query`:
  trout query surface --json       # token-minimal public signatures, contracts, pools, effects
  trout query proof --json         # 3-valued verdicts, cert hashes, counterexamples
  trout query effects --json       # per-symbol effect map
  trout query layout --json        # struct sizes/alignments and async FutureFrame sizes
  trout query trust-audit --json   # FFI, @unverified, [trust], and transitive taint

## 2. 12-Tool Agent MCP Server (`trout mcp`) & LSP (`trout lsp`)
- `trout mcp` serves 12 stdio JSON-RPC 2.0 tools:
    Introspection: trout_surface, trout_verify, trout_effects, trout_layout,
                   trout_trust_audit, trout_definition
    Edit-Verify:   trout_check, trout_test, trout_run, trout_sim,
                   trout_fmt, trout_spec_lock
- `trout lsp` provides multi-file diagnostics, semantic tokens, inlay hints
  (inferred types, `@p` regions, `FutureFrame` sizes, inline proof badges),
  go-to-definition, references, rename, and quick fixes.
- Shipped agent skill: `skills/trout/SKILL.md` (installed under `share/trout/skills/trout/`).

## 3. Recommended Agent Verification Checklist
  1. trout fmt --check
  2. trout check --strict --json
  3. trout verify --strict --json
  4. trout test --json
  5. trout spec lock / --lock-baseline (when a spec baseline exists)
",
    },
];

fn valid_topic_names() -> String {
    TOPICS.iter().map(|t| t.name).collect::<Vec<_>>().join(", ")
}

fn find_topic(name: &str) -> Option<&'static GuideTopic> {
    TOPICS.iter().find(|t| t.name == name)
}

fn print_index(json: bool) {
    if json {
        let mut root = BTreeMap::new();
        let arr: Vec<JsonVal> = TOPICS
            .iter()
            .map(|t| {
                let mut o = BTreeMap::new();
                o.insert("name".into(), JsonVal::Str(t.name.into()));
                o.insert("title".into(), JsonVal::Str(t.title.into()));
                o.insert("summary".into(), JsonVal::Str(t.summary.into()));
                JsonVal::Object(o)
            })
            .collect();
        root.insert("topics".into(), JsonVal::Array(arr));
        println!("{}", JsonVal::Object(root).to_pretty_string());
    } else {
        println!(
            "trout {} — Built-in Offline Language & Tooling Guide\n",
            env!("CARGO_PKG_VERSION")
        );
        println!("TOPICS:");
        for t in TOPICS {
            println!("  {:<12} {}", t.name, t.summary);
        }
        println!("\nRun `trout guide <topic>` (or add `--json` for structured output).");
    }
}

fn print_topic(topic: &GuideTopic, json: bool) {
    if json {
        let mut root = BTreeMap::new();
        root.insert("topic".into(), JsonVal::Str(topic.name.into()));
        root.insert("title".into(), JsonVal::Str(topic.title.into()));
        root.insert("summary".into(), JsonVal::Str(topic.summary.into()));
        root.insert("content".into(), JsonVal::Str(topic.content.into()));
        println!("{}", JsonVal::Object(root).to_pretty_string());
    } else {
        print!("{}", topic.content);
    }
}

pub(crate) fn cmd_guide(args: &[String]) -> ExitCode {
    let mut json = false;
    let mut topic_arg: Option<&str> = None;
    for a in args {
        match a.as_str() {
            "--json" => json = true,
            "-h" | "--help" | "list" => {
                print_index(json);
                return ExitCode::SUCCESS;
            }
            other if other.starts_with('-') => {
                eprintln!("error: unknown flag `{other}` for `trout guide`");
                eprintln!("usage: trout guide [topic] [--json]");
                return ExitCode::FAILURE;
            }
            other => {
                if topic_arg.is_some() {
                    eprintln!("error: unexpected argument `{other}` for `trout guide`");
                    eprintln!("usage: trout guide [topic] [--json]");
                    return ExitCode::FAILURE;
                }
                topic_arg = Some(other);
            }
        }
    }

    let Some(name) = topic_arg else {
        print_index(json);
        return ExitCode::SUCCESS;
    };

    match find_topic(name) {
        Some(topic) => {
            print_topic(topic, json);
            ExitCode::SUCCESS
        }
        None => {
            eprintln!(
                "error: unknown guide topic `{name}` (available topics: {})",
                valid_topic_names()
            );
            ExitCode::FAILURE
        }
    }
}
