# Trout v0.1.0 Specification Conformance Audit

This document maps every frozen requirement of [docs/spec-v0.1.md](spec-v0.1.md) to its concrete implementation crate, diagnostic/exit contract, and automated verification coverage in the Trout `v0.1.0` toolchain.

## Workspace Security & TCB Invariants

| Invariant | Requirement | Verified Status |
| :--- | :--- | :--- |
| Zero Garbage Collector | No GC runtime anywhere in compiler or emitted binaries | Verified (all memory via `@stack` bump pools, fixed stack pools, or caller-owned MVS slots) |
| Memory-Safe Toolchain | `#![forbid(unsafe_code)]` workspace-wide | Enforced via `[workspace.lints.rust] unsafe_code = "forbid"` across all 12 crates |
| Minimal Proof Kernel TCB | Zero external dependencies, `< 5,000` LOC, zero hole/trust/oracle acceptance | `crates/trout-kernel`: **3,037 LOC**, **0 external dependencies**, rejects `hole`/`trust`/`trust_f`/`oracle`/`sorry`/`admit` |

## Section-by-Section Traceability Matrix (§1–§10)

| Spec Section | Requirement | Implementation | Automated Verification |
| :--- | :--- | :--- | :--- |
| **§2 Lexical & Grammar** | Exact 40 reserved keywords, Spec §2.3 EBNF, unambiguous `[T]` vs `[expr]` (`E0118`), zero-config canonical `trout fmt` | `trout-syntax` (`lexer.rs`, `parser.rs`, `fmt.rs`), `trout-check` (`checker.rs`) | `trout-syntax` unit tests (`exact_40_unique_reserved_keywords`, 5-benchmark round-trip); CI `trout fmt --check` across all 13 `.tr` examples |
| **§3 Types, Arithmetic & Errors** | Overflow-checked default integer ops (`V0108`), explicit `+%`/`+\|`/`+?` families, strict IEEE-754 binary64 (no `fast` math), `Option`/`Result`/`?`, monomorphized generics | `trout-mir` (`lower.rs`), `trout-verify` (`lib.rs`, `vc_gen.rs`), `trout-cranelift`, `trout-llvm` | `differential_f64.rs` (bit-exact `moving_avg`), `differential_general.rs`, `phase4_cli.rs`, `phase5_cli.rs` |
| **§4 Zero-GC Memory Model** | MVS disjointness (`E0304`), `@stack` pool mutability (`E0310`) & `! Alloc(p)` (`E0311`), `! Mem` (`E0312`), per-instance pool identity (`E0215`), `StackPool`/`ArenaPool`/`SlicePool` (`rollback_to`)/`SlotPool` (`u32::MAX` retirement & cross-pool `pool_id`), pool-backed `Str`/`Bytes`/`fmt` | `trout-check` (`checker.rs`, `layout.rs`), `trout-mir` (`lower.rs`), `trout-runtime` (`lib.rs`) | `trout-check` unit tests, `trout-runtime` 11/11 tests, `differential_phase7.rs` (3-way parity on `stdlib_dyn_and_tests.tr`) |
| **§5 Formal Contracts & Anti-LLM-Cheating** | 3-valued verdicts (`proven` / `refuted` / `unknown`), anti-vacuity (`V0201` single-var + relational), hole-free Alethe kernel (`Tier0Builtin`; the live `cvc5 1.3.2` `Tier1AletheKernel` path was removed in v0.3), general AST-to-SMT symbolic prover (`vc_gen.rs`), independently validated counterexamples, executable subset on `@unverified`/FFI (`V0302`), strict taint (`V0301`), transitive Merkle `trout.lock.spec` (`L0101`–`L0103`) | `trout-kernel` (`alethe.rs`, `verdict.rs`, `sha256.rs`), `trout-verify` (`lib.rs`, `smt.rs` (removed in v0.3), `vc_gen.rs`), `trout-check` (`lock.rs`, `manifest.rs`) | `trout-kernel` 9/9 tests, `trout-verify` 13/13 tests (the 12 live `cvc5 1.3.2` VCs were Tier 1 and were removed in v0.3), `milestone1_cli.rs`, `phase6_cli.rs` |
| **§6 Side-Effects & Determinism** | Explicit `! IO`, `! Net`, `! Alloc(p)`, `! Mem`, `! Async`, `! FFI` (`E0314`–`E0315`), sync-only effect polymorphism (`E0313`), seeded DST (`SimRuntime::seeded`) | `trout-check` (`checker.rs`), `trout-runtime` (`lib.rs`), `trout-cli` (`sim`, `test`) | `trout-check` unit tests, `trout-runtime` DST tests, `phase3_cli.rs`, `phase7_cli.rs` |
| **§7 Structured Stackless Async** | Stackless `FutureFrame` compilation (`async_lower.rs`), `async scope` + `p.try_split` + `s.try_join`, concurrent cursor check (`E0305`), completion-before-reclaim `TaskPool` shared by `SimRuntime` and real non-blocking loopback TCP `OsRuntime` | `trout-mir` (`async_lower.rs`), `trout-check` (`checker.rs`, `layout.rs`), `trout-runtime` (`lib.rs`) | `differential_async.rs` (3-way sequential + `async scope`), `trout-runtime` 4 real loopback TCP tests |
| **§8 Components, `dyn Spec` & FFI** | `spec`/`impl`, scoped `dyn Spec` & `Box[dyn Spec] @p` static-vtable fat pointers (`[tag, data_ptr]`), `trout.toml` manifests (`E0150`/`E0151`) + `[trust]` enforcement, quarantined `trusted extern "C"` with compiler-synthesized executable `req` (`trap 101`) / `ens` (`trap 102`) wrappers | `trout-check` (`manifest.rs`, `checker.rs`), `trout-mir` (`lower.rs`), `trout-cranelift`, `trout-llvm` | `phase5_cli.rs`, `differential_phase7.rs` (real `clang -c` C library linked against both Cranelift & LLVM `-O3`) |
| **§9 `trout-db`, Dual Backends, LSP/MCP & CLI** | Dual Proof vs. Layout invalidation graphs + tamper-checked persistent disk proof/object cache, Cranelift dev + LLVM `-O3` / ThinLTO (`--lto=thin`) + standalone `--bin` executables, multi-file `trout lsp` & `trout mcp`, `trout new`/`init`/`fmt`/`check`/`verify`/`build`/`run`/`test`/`sim`/`bench`/`spec lock`/`query` | `trout-db`, `trout-cranelift`, `trout-llvm`, `trout-lsp`, `trout-cli` | `trout-db` disk-cache & tamper tests, `trout-lsp` 4/4 tests, `differential_phase8.rs`, `phase2_cli.rs`–`phase8_cli.rs` |
| **§10 Reference Benchmarks & Mutants** | Benchmark 1 (`prefix_sums`), Benchmark 2 (`moving_avg`), Benchmark 3 (`task_graph`), Benchmark 4 (`fetch_context`), plus general-pipeline `bench_matrix_pool.tr` and broken mutant refutation suite | `examples/`, `trout-verify`, `trout-llvm/tests/` | CI verification, mutant refutation, DST, 3-way differential, and compile+runtime `trout bench` gates |

## Interpreting the §10.2 and §10.5 verdicts

Run both reference checks from the repository root.

```sh
trout verify --strict examples/moving_avg/*.tr
trout verify --strict examples/spec_lock_tamper/*.tr
```

**Moving average.** Tier 0 checks the direct summation loop, the exact ghost recurrence and both result arms. It bounds the rounding error of each addition and the final division. The kernel checks the resulting linear inequalities. A different algorithm needs its own proof or a validated counterexample.

The absolute tolerance in §10.2 is `window * 1e-12 * 1e100`. At window size two, the error must exceed `2e88` to violate that bound. The two short examples in the frozen text have much smaller errors. The regression tests use `[1e100, 1e100, -1e100]` with window two for zero output, and `[5e99, 1e100, 6e99]` repeated 3,000 times with window one for accumulated drift. With window one, each exact average is the input element itself.

**Token predicate.** Trout expands the imported ghost helper with its actual arguments and checks equality with the returned expression. The proof treats `hmac_eq` as an opaque pure predicate on two byte strings. It establishes agreement with the helper and makes no claim about the predicate's implementation. The transitive spec lock still checks for changes to the helper.
