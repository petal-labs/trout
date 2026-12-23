<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/leaping-trout-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/leaping-trout.png">
    <img src="docs/assets/leaping-trout.png" alt="Leaping Trout logo" width="240">
  </picture>
</p>

# Trout

[![CI](https://github.com/petal-labs/trout/actions/workflows/ci.yml/badge.svg)](https://github.com/petal-labs/trout/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/petal-labs/trout)](https://github.com/petal-labs/trout/releases/tag/v0.2.0)
[![License](https://img.shields.io/badge/license-Apache--2.0%20OR%20MIT-blue.svg)](Cargo.toml)

**Trout** is an agentic-first, zero-GC systems programming language designed for both humans and AI coding agents. It combines **unforgeable formal contracts**, **explicit stack pools with Mutable Value Semantics (MVS)**, **explicit side-effects**, **deterministic execution**, and **dual Cranelift / LLVM `-O3` native code generation** in a small, consistent, token-efficient syntax.

---

## A Taste of Trout

```trout
struct Vault {
    balance: i64,
    ops: i64,
}

impl Vault {
    // Formal contracts are statically proved before code generation
    pub fn credit(mut self, amt: i64) -> i64
      req self.balance >= 0 && amt >= 1
      ens self.balance == old(self.balance) + amt
      ens self.ops == old(self.ops) + 1
      ens ret == self.balance && ret > old(self.balance)
    {
        self.balance += amt
        self.ops += 1
        self.balance
    }
}

// Caller-supplied @stack pool: zero GC, zero hidden heap allocations
pub fn format_balance(mut p: @stack, bal: i64) -> Result[Str @p, PoolFull] ! Alloc(p) {
    fmt::concat_u64(mut p, "balance=", bal)
}

@test
fn test_vault_credit() {
    let mut v = Vault { balance: 50, ops: 0 }
    assert_eq(v.credit(25), 75)
    assert_eq(v.ops, 1)
}

pub fn main() -> i64 ! IO {
    pool p = StackPool::fixed(4096)
    let mut v = Vault { balance: 50, ops: 0 }
    let bal = v.credit(25)
    let msg = match format_balance(mut p, bal) {
        Ok(s) => s,
        Err(_) => "pool full",
    }
    println(msg)
    0
}
```

---

## Why Trout?

### Unforgeable Formal Contracts
- **Proof before codegen:** Functions declare `req` (preconditions), `ens` (postconditions with `old(...)`), and `inv` (invariants) that are verified statically against a strict 3-valued verdict model: `proven`, `refuted` (backed by an independently executed concrete counterexample), or `unknown` (e.g., solver budget exhausted—never silently accepted).
- **Minimal, zero-dependency proof kernel:** All proof certificates are checked by `trout-kernel` (~3k LOC, 0 external dependencies), which strictly rejects proof holes, `sorry`, or unverified oracles.
- **Anti-tampering spec locks:** `trout spec lock` hashes the full transitive closure of specs, ghost helpers, `[trust]` permissions, and verifier policy into `trout.lock.spec` so contracts cannot be quietly weakened.
- **Anti-vacuity checks:** Contradictory preconditions (`req x > 10 && x < 5`) are rejected automatically rather than vacuously proved.

### Zero-GC Memory Safety Without Borrow-Checker Friction
- **Mutable Value Semantics (MVS):** Values have clean copy semantics and exclusive `mut` parameters checked for path disjointness—eliminating reference lifetimes, dangling pointers, and garbage-collector pauses.
- **Explicit stack and fixed pools:** Functions that allocate take an explicit `mut p: @stack` pool and declare `! Alloc(p)`. Trout ships with zero-GC pool-backed `Str`, `Bytes`, `Slice[T]`, monotonic `ArenaPool`, transactionally rollback-capable `SlicePool` (`mark` / `rollback_to`), and generational `SlotPool` (with per-instance handle isolation and `u32::MAX` slot retirement).
- **Scoped `dyn Spec` & `Box[dyn Spec] @p`:** Polymorphic dispatch uses zero-GC 2-word static-vtable fat pointers (`[type_tag, data_ptr]`)—either scoped on the stack or allocated inside a caller's `@stack` pool.

### Explicit Side-Effects & Deterministic Execution

The toolchain ships Trout modules for text, numeric formatting, slices, collections, math, JSON, streams, files, and the process environment. See the [standard library guide](docs/standard-library.md).

- **Capabilities in the type signature:** Side effects (`! IO`, `! Net`, `! Alloc(p)`, `! Mem`, `! Async`, `! FFI`) are explicit and statically checked. Pure functions are guaranteed side-effect-free.
- **Predictable arithmetic:** Default integer operations are overflow-checked, with explicit wrapping (`+%`, `-%`, `*%`), saturating (`+|`, `-|`, `*|`), and checked (`+?`, `-?`, `*?`) operators plus strict deterministic IEEE-754 `f64` (no `-ffast-math`).
- **Built-in Deterministic Simulation Testing (DST):** Structured stackless `! Async` (`async scope`, `p.try_split`, `s.try_join`) shares the same `TaskPool` completion-before-reclaim engine across both real OS networking and seeded virtual-time simulation (`@sim_test` / `trout sim --seed`), making concurrency bugs deterministically reproducible.

### Quarantined C FFI
- Foreign `trusted extern "C"` declarations require explicit module approval in `trout.toml` (`[trust]`), `! FFI` effect tracking, and compiler-synthesized executable `req`/`ens` runtime guards that trap before entering C on precondition failures and after returning from C on postcondition violations.

### Fast Dev Builds, Optimized Native Releases & Cross-OS Linking
- **Dual AOT backends from one shared MIR:** Compile rapidly during development with **Cranelift**, or ship standalone optimized native binaries with **LLVM `-O3` and ThinLTO** (`trout build --bin --release --lto=thin`)—with 3-way differential parity verified across the MIR interpreter, Cranelift, and LLVM `-O3`.
- **Cross-OS standalone binaries:** Build native executables for another OS/architecture (`trout build --bin --release --target x86_64-unknown-linux-gnu`) using `lld` and managed target sysroots (`trout setup sysroot`, `--sysroot`, `--runtime-archive`).
- **Async effect polymorphism (`[!E]` + `! Async`):** Higher-order combinators (`std::slice::map_slice`, retry wrappers, nested combinators) work across both pure/sync callbacks and `! Async` callbacks with static `FutureFrame` sizing (see [docs/spec-v0.3.md](docs/spec-v0.3.md)).
- **Incremental, tamper-checked disk cache:** `trout-db` separates proof invalidation from layout/`FutureFrame` invalidation and persists SHA-256-authenticated proof and object artifacts via `--cache-dir`.

### Built for Humans and Coding Agents
- **One canonical syntax:** Exact 40 reserved keywords, zero-config `trout fmt`, unambiguous bracket syntax, and an official Tree-sitter grammar ([`editors/tree-sitter-trout/`](editors/tree-sitter-trout/)).
- **Rich IDE intelligence (`trout lsp` & VS Code / Cursor):** Multi-file `trout.toml` Language Server with semantic tokens, inlay hints (inferred types, `@p` regions, `FutureFrame` sizes, inline `proven`/`refuted`/`unknown` badges), go-to-definition, find references, workspace rename, quick-fix code actions, and a packaged VS Code / Cursor extension ([`editors/vscode/`](editors/vscode/)).
- **12-tool Agent MCP Server (`trout mcp`) & Official Skill:** Every CLI command supports structured `--json` output, `trout mcp` exposes 12 introspection and edit-verify-test tools (`trout_surface`, `trout_verify`, `trout_effects`, `trout_layout`, `trout_trust_audit`, `trout_definition`, `trout_check`, `trout_test`, `trout_run`, `trout_sim`, `trout_fmt`, `trout_spec_lock`), and [`skills/trout/SKILL.md`](skills/trout/SKILL.md) teaches coding agents idiomatic MVS, `@stack` pools, provable contracts, and capability-safe packages.

---

## Quick Start

### Prerequisites

- **Clang** (for native linking, LLVM `-O3`, and ThinLTO — preinstalled with Xcode Command Line Tools on macOS; `sudo apt-get install clang` on Linux)
- *Optional:* **`cvc5`** (enables live Tier 1 SMT Alethe proof certificates — installed in one command via `trout setup cvc5`) and **`lld`** (recommended for ThinLTO linking on Linux)

*(No Rust toolchain is required to install and use Trout.)*

### Install `trout`

**Homebrew (macOS Apple Silicon & Linux x86_64):**

```bash
brew install petal-labs/tap/trout
trout doctor
trout guide
```

To enable live Tier 1 SMT proof certificates for richer theories, optionally install the pinned `cvc5 1.3.2` solver into `~/.trout/bin`:

```bash
trout setup cvc5
```

*(Alternatively, download a self-contained zero-Rust release archive for `x86_64-unknown-linux-gnu` or `aarch64-apple-darwin` from [GitHub Releases](https://github.com/petal-labs/trout/releases).)*

### Create, Verify, Test, Run, and Package a Project

```bash
# 1. Scaffold a new verified Trout project (--template default|cli|lib|async-net)
trout new hello_trout
cd hello_trout

# 2. Check canonical formatting (auto-discovers trout.toml)
trout fmt --check

# 3. Formally verify contracts (add --cache-dir .trout-cache for warm disk reuse)
trout verify

# 4. Run native @test unit tests and deterministic @sim_test simulations
trout test

# 5. Compile and run (Cranelift dev by default; add --release for LLVM -O3)
trout run

# 6. Build a standalone zero-GC native executable with LLVM -O3 + ThinLTO
trout build --bin --release --lto=thin -o hello_trout
./hello_trout
```

### Building from Source

Building `trout` from source requires **Rust** (stable toolchain via [rustup](https://rustup.rs/)) and **Clang**:

```bash
git clone https://github.com/petal-labs/trout.git
cd trout
cargo install --path crates/trout-cli
trout doctor
trout setup cvc5
```

*(Or run directly from a checkout with `cargo run -p trout-cli -- <command>`.)*

---

## CLI Reference

| Command | Description |
| :--- | :--- |
| `trout new <name> [--template default\|cli\|lib\|async-net]` / `trout init [dir] [--template ...]` | Scaffold a Trout project (`default`, `cli`, `lib`, or `async-net`) with `trout.toml`, starter source, and tests. |
| `trout add <name> [--path DIR \| --git URL (--rev SHA \| --tag TAG \| --version VER)] [--allow-effect EFF] [--dev] [--json]` | Add a `path` or commit/tag-pinned `git` dependency to `trout.toml` and update `trout.lock` via Minimal Version Selection. |
| `trout remove <name> [--dev] [--json]` | Remove a dependency from `trout.toml` and prune `trout.lock`. |
| `trout update [pkg...] [--offline] [--json]` | Explicitly advance compatible SemVer dependency pins and refresh `trout.lock`. |
| `trout fetch [--locked] [--offline] [--cache-dir DIR] [--json]` | Resolve workspace dependencies via MVS into `~/.trout/cache` and write or verify `trout.lock`. |
| `trout vendor [-o DIR] [--locked] [--offline] [--json]` | Vendor all external dependencies with verified SHA-256 Merkle hashes for 100% offline reproducible builds. |
| `trout fmt [--check] [files...]` | Zero-config canonical formatter and formatting check (auto-discovers project `.tr` files from `trout.toml` when no paths are passed). |
| `trout check [--strict] [--locked] [--offline] [--package PKG] [--json]` | Run static MVS, `@stack` pool, effect, capability-sandbox, and `[trust]` checks. |
| `trout verify [--cache-dir DIR] [--emit-proofs DIR] [--locked] [--offline] [--lock-baseline FILE] [--json]` | Formally verify contracts, zero-trust re-check bundled Alethe certificates in `trout-kernel`, and check transitive spec locks. |
| `trout test [--release] [--seed U64] [--trace] [--json]` | Run native `@test` unit tests and deterministic `@sim_test` suites. |
| `trout run [--backend cranelift\|llvm] [--release] [--json]` | Compile and execute `fn main()`. |
| `trout build [--target TRIPLE] [--bin] [--release] [--lto=thin] [--cache-dir DIR] [-o OUT]` | Emit native object files, LLVM/Cranelift IR (`--emit-ir`), or standalone executables (`--bin`). |
| `trout sim [--seed U64] [--json]` | Run deterministic virtual-time async simulation checks. |
| `trout bench [--iters N] [--json]` | Benchmark Cranelift vs. LLVM `-O3` compile latency and runtime throughput with parity verification. |
| `trout doc [--format html\|markdown] [-o DIR] [--json]` | Generate self-contained Markdown or HTML API documentation with contracts, pools, effects, and proof badges. |
| `trout doctor [--require-cvc5] [--json]` | Verify host target, `std/`, `libtrout_rt.a`, C compiler (`TROUT_CC`/`clang`), ThinLTO linker, and `cvc5` setup. |
| `trout setup cvc5 [--dir DIR] [--force] [--json]` | Download, SHA-256-verify, and install the pinned official `cvc5 1.3.2` binary into `~/.trout/bin/cvc5`. |
| `trout guide [topic] [--json]` | Built-in offline language & tooling guide (`quickstart`, `pools`, `contracts`, `effects`, `stdlib`, `sim`, `agents`). |
| `trout spec lock [-o trout.lock.spec]` | Generate a transitive Merkle lockfile of all specs, ghost helpers, and trust policy. |
| `trout query <surface\|proof\|effects\|layout\|trust-audit> [--json]` | Machine-readable semantic introspection queries. |
| `trout lsp` / `trout mcp` | Start the multi-file Language Server (LSP) or Model Context Protocol (MCP) server over stdio. |

The native runtime drives two-child `s.try_join(a, b).await` scopes with epoll on Linux and kqueue on macOS. TCP and UDP accept numeric IPv4 or IPv6 socket addresses. Port zero requests an ephemeral port. The caller supplies byte buffers and millisecond timeouts. Stream operations return the number of bytes transferred, and a zero-byte read on a nonempty buffer means EOF. [Socket APIs](std/net.tr)

A compiled `@sim_test` runs twice with the same seed. The test runner compares the ordered events and checks that all handles and scopes have been released. `--trace` prints the events and includes them in each simulation's JSON result. Virtual timers advance to the next deadline, random bytes come from the seeded generator, and `net::fail_next(addr)` injects a one-shot endpoint failure. [Native and simulated scope example](crates/trout-cli/tests/fixtures/scope.tr)

Both backends emit objects for `x86_64-unknown-linux-gnu` and `aarch64-apple-darwin` from either host. Pass `--target` to select an object format. LLVM IR includes the target triple and data layout. Standalone binary linking uses the host toolchain.

```bash
trout build --target aarch64-apple-darwin -o app.o
trout build --release --target x86_64-unknown-linux-gnu --emit-ir > app.ll
```

All workspace commands automatically walk upward from the current directory to discover the nearest `trout.toml` when no explicit `.tr` files or `--manifest` flag are supplied (explicit `--manifest <path>` and `.tr` file paths remain supported). The manifest accepts `[package]` (`name`, `version`, `entry`), `[workspace]` (`members`, `[workspace.dependencies]`), `[dependencies]`, `[dev-dependencies]`, `[capabilities]`, `[verify]` (`rlimit`, `strict`), `[trust]` (`modules`, `packages`, `unverified`, `ffi`), and declarative `[ffi.<name>]` library descriptors. Arbitrary build scripts (`E0163`) and floating git branches (`E0160`) are forbidden. Dependencies are limited to pure computation and `Alloc` by default unless granted ambient effects via root `allow_effects` or `[capabilities]` (`E0317`), and transitive `trusted extern "C"`, `[ffi]`, or `@unverified` dependencies require explicit root `[trust]` approval (`L0102`, surfaced in `trout query trust-audit` and locked in `trout.lock.spec`). An unknown section or key produces `E0149` with the source line. For projects created by the v0.1 scaffold, rename `[verifier]` to `[verify]` and remove `timeout_ms`. The verifier measures its budget in `rlimit` units.

The v0.3 package registry is a static, signed, sparse HTTPS feed. Package identity is a logical registry ID plus a canonical name, so hosting can move without changing lockfiles. Version lists are signed by registry index keys, releases are signed with Sigstore by authorized publishing workflows, and a root key set controls publishers, key rotation and revocations. Authors publish with `trout publish` (`--dry-run` to check a release, `--init-workflow` to add the signing workflow) and by pushing a tag; the index operator runs `trout registry`. [Registry protocol](docs/registry-v0.3.md)

---

## Examples

Explore runnable and formally verified Trout programs in [`examples/`](examples/):

| Example | Demonstrates |
| :--- | :--- |
| [`examples/runnable/verified_contracts.tr`](examples/runnable/verified_contracts.tr) | Formally verified `req`/`ens` contracts with `old(...)`, structs, and `impl` methods |
| [`examples/runnable/stdlib_dyn_and_tests.tr`](examples/runnable/stdlib_dyn_and_tests.tr) | Pool-backed `Str`/`Bytes`/`fmt`, `ArenaPool`, `SlicePool`, `SlotPool`, scoped `dyn Spec`, `Box[dyn Spec] @p`, `@test`, and `@sim_test` |
| [`examples/runnable/pool_image_invert.tr`](examples/runnable/pool_image_invert.tr) | Explicit `@stack` bump pool slice allocation, mutation, and MVS `.freeze()` |
| [`examples/runnable/generics_math.tr`](examples/runnable/generics_math.tr) | Statically monomorphized generics, `Option`/`Result`, `?`, and wrapping/saturating/checked arithmetic |
| [`examples/runnable/bench_matrix_pool.tr`](examples/runnable/bench_matrix_pool.tr) | Zero-GC pool compute benchmark comparing Cranelift dev vs. LLVM `-O3` compile and runtime performance |
| [`examples/project_demo/`](examples/project_demo/) | Multi-file `trout.toml` project with cross-module imports, verification, and ThinLTO binary packaging |
| [`examples/prefix_sums/`](examples/prefix_sums/) | Separate `spec` / `impl` formal verification with pool-capacity and overflow proofs |

Try any example directly:

```bash
cargo run -p trout-cli -- verify examples/runnable/verified_contracts.tr
cargo run -p trout-cli -- test examples/runnable/stdlib_dyn_and_tests.tr
cargo run -p trout-cli -- bench --iters 3 examples/runnable/bench_matrix_pool.tr
```

### Starter Apps

Complete, multi-file verified applications live under [`examples/apps/`](examples/apps/):

| Starter App | Description |
| :--- | :--- |
| [`examples/apps/tgrep/`](examples/apps/tgrep/) | Bounded recursive file search CLI |
| [`examples/apps/tjson/`](examples/apps/tjson/) | Bounded JSON log filter & aggregator |
| [`examples/apps/imgfilter/`](examples/apps/imgfilter/) | Verified PPM image filter CLI |
| [`examples/apps/sim_client/`](examples/apps/sim_client/) | Deterministic fault-injected async client |

To regenerate or verify the deterministic JSON artifacts powering Trout's interactive contract, `@stack` pool-capacity, and virtual-time `async scope` demos, run:

```bash
python3 ci/generate-demo-artifacts.py --check --out /tmp/trout-demos.json
```

### Try Trout with an AI Coding Agent

Point your MCP-capable coding agent (Claude Code, Cursor, Windsurf, or Antigravity) at `trout mcp` and load [`skills/trout/SKILL.md`](skills/trout/SKILL.md), or inspect the offline agent reference with `trout guide agents`:

```json
{
  "mcpServers": {
    "trout": {
      "command": "trout",
      "args": ["mcp"]
    }
  }
}
```

```text
Follow skills/trout/SKILL.md (or run `trout guide agents`).
Use the `trout mcp` tools (`trout_surface`, `trout_fmt`, `trout_check`, `trout_verify`, `trout_test`, `trout_run`, `trout_sim`) to inspect, edit, formally verify, and test this Trout project without grepping raw files.
```

---

## Architecture

The 12 compiler and runtime crates inherit the workspace `forbid(unsafe_code)` lint. Native C entry points live in `trout-rt-abi`, which CI caps at 350 lines of Rust, C, headers, and assembly.

```text
Source (.tr / trout.toml)
   │
   ▼
trout-syntax ──▶ trout-check ──▶ trout-verify ──▶ trout-kernel (TCB, 0 deps)
                      │
                      ▼
                  trout-db (incremental Proof vs. Layout graphs + disk cache)
                      │
                      ▼
                  trout-mir (shared typed MIR + reference interpreter)
                   ├──▶ trout-cranelift (fast dev AOT)
                   └──▶ trout-llvm      (LLVM -O3, ThinLTO, standalone binaries)
```

| Crate | Role |
| :--- | :--- |
| `trout-syntax` | Lexer, EBNF AST parser, and canonical `trout fmt`. |
| `trout-kernel` | Zero-dependency verification kernel (SHA-256, 3-valued verdicts, hole-free Alethe proof checker). |
| `trout-check` | MVS disjointness, `@stack` pool & effect checker, spec-lock hasher, and `trout.toml` module resolver. |
| `trout-db` | Content-addressed incremental query engine with persistent disk proof and object caching. |
| `trout-verify` | Anti-vacuity checks, general AST-to-SMT symbolic verifier, Farkas prover, counterexample validator, and `cvc5` bridge. |
| `trout-mir` | Shared mid-level IR, general AST lowering, stackless async `FutureFrame` lowering, and reference interpreter. |
| `trout-lir` | Low-level IR and bounded stack-pool executor used for independent counterexample validation. |
| `trout-runtime` | Zero-GC pools, `TaskPool`, deterministic `SimRuntime`, non-blocking loopback TCP `OsRuntime`, and FFI guards. |
| `trout-rt-abi` | Static C ABI for output, traps, and compiled poll callbacks into the OS and simulation runtimes. |
| `trout-cranelift` | Fast development AOT compiler backend powered by Cranelift. |
| `trout-llvm` | Release LLVM `-O3` / ThinLTO backend and standalone executable linker. |
| `trout-lsp` | Multi-file Language Server (`trout lsp`) and Agent MCP server (`trout mcp`). |
| `trout-cli` | Unified `trout` command-line interface. |

---

## Documentation

- [Trout by Example & Language Guide (CI-Verified mdBook)](docs/book/src/SUMMARY.md)
- [Standard Library Guide](docs/standard-library.md)
- [Trout v0.1 Language Specification](docs/spec-v0.1.md)
- [Additive Trout v0.2 Specification](docs/spec-v0.2.md)
- [Specification v0.2 Conformance Audit](docs/conformance-v0.2.md)
- [Specification v0.1 Conformance Audit](docs/conformance-v0.1.md)
- [Official Coding Agent Skill](skills/trout/SKILL.md)
- [Changelog](CHANGELOG.md)

---

## Contributing & Verification

Before opening a pull request, run the workspace checks:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The CLI bundles its matching prebuilt runtime when installed with Cargo. To link a C host against compiled Trout objects, build the standalone archive with `cargo build --release -p trout-rt-abi` and use `target/release/libtrout_rt.a` with the declarations in [trout_rt.h](crates/trout-rt-abi/include/trout_rt.h). Run `cargo rustc --release -p trout-rt-abi -- --print native-static-libs` for the system libraries required by that target.

PR CI runs the CLI contracts on Linux x86_64 and macOS ARM64 with cvc5 1.3.2. To reproduce the CI gates locally, install Python 3.11+, `cargo-deny`, `cargo-llvm-cov`, and the Rust `llvm-tools-preview` component. Use cvc5 1.3.2 on `PATH` for the coverage run.

```bash
python3 ci/quality.py
cargo deny --locked check advisories bans licenses
cargo llvm-cov --workspace --locked --json --summary-only --output-path target/coverage.json
python3 ci/quality.py --coverage target/coverage.json
cargo build -p trout-cli
python3 ci/test_cli.py
bash ci/spec-baseline.sh origin/main
```

The coverage gate checks the 85% line floor separately for the kernel, checker, verifier, and MIR. The spec-lock gate compares the prefix-sums project and its committed lock with the PR base. During the first run it derives the approved lock from the base commit's compiler and sources.

Nightly verification runs seeded parser, proof, and native-backend tests, 128 simulation replays, and a benchmark with a 100 ms Cranelift compile p50 limit. Each failing generated case prints a seed for local replay with `TROUT_FUZZ_SEED=<seed> TROUT_FUZZ_CASES=1 cargo test --workspace fuzz_`. The workflow saves the benchmark JSON as the `trout-bench` artifact.

---

## License

Trout is dual-licensed under either the [Apache License, Version 2.0](https://www.apache.org/licenses/LICENSE-2.0) or the [MIT License](https://opensource.org/licenses/MIT), at your option.
