# Trout Programming Language (`troutc`)

**Trout** is an agentic-first, zero-GC systems programming language built around unforgeable formal contracts, explicit `@stack` bump pools + Mutable Value Semantics (MVS), deterministic execution, explicit side-effects, and machine-native semantic introspection.

See [docs/spec-v0.1.md](docs/spec-v0.1.md) for the frozen v0.1 Language Specification.

## Workspace Crates (Phase 1 – Phase 6)

| Crate | Purpose |
| :--- | :--- |
| `trout-syntax` | Lexer (exact 40 reserved keywords), recursive-descent AST parser covering Spec §2.3 EBNF (including literal match patterns), and zero-config canonical `trout fmt`. |
| `trout-kernel` | Strictly zero-dependency Trusted Computing Base (~3.0k LOC, `<5k` cap): FIPS 180-4 SHA-256, 3-valued verdict model (`proven` / `refuted` / `unknown(reason)`), hole-free Alethe certificate verifier (`cvc5` DAG sharing, rational clause/premise `la_generic`, `la_mult_pos`/`la_mult_neg`, `la_rw_eq`, exact polynomial `poly_norm`, `comp_simplify`, truth-table `bool_simplify`, verified `rare_rewrite`, `eq_resolve`, clausal equality, multi-clause `resolution`/`th_resolution`, `cong`, n-ary `trans`, `anchor`/`subproof`), and proof cache keying. |
| `trout-check` | MVS disjointness & concurrent cursor checker, `@stack` dominance/capacity checker, per-instance path-dependent pool identity, sync-only effect checker, executable contract subset & transitive `@unverified` taint checker, transitive Merkle spec-lock hasher (`trout.lock.spec`), and zero-dep `trout.toml` manifest + multi-file module resolver (`E0150`/`E0151`) with `[trust]` policy enforcement. |
| `trout-db` | Incremental query engine with **separate proof vs. layout/`FutureFrame` invalidation graphs**. |
| `trout-mir` | Shared Typed Mid-Level IR with unified general AST-to-MIR lowering (`structs`, `impl` methods `self`/`mut self`, `@stack` bump pools, `Slice[T]` indexing/mutation/freeze/array literals, `enums`, `Option`, `Result`, `match`, `?`, loops, recursion, checked/saturating/wrapping arithmetic, strict IEEE-754 `f64`, monomorphized generics, and zero-alloc inline/higher-order closures), stackless `! Async` sequential & structured `async scope` / `p.try_split` / `s.try_join` `FutureFrame` state-machine compiler (`async_lower`), and pure-Rust MIR reference interpreter (`interp` + `run_mir_frame_*`). |
| `trout-lir` | Low-level Trout LIR + deterministic bounded stack-pool executor (used for execution tests, differential reference oracle, and independent counterexample validation). |
| `trout-runtime` | Zero-GC core stdlib, DST & OS async runtime: `StackPool` (`try_split` + LIFO linear cleanup), `ArenaPool`, `SlotPool` (`u32::MAX` generation retirement), `SlicePool` (`rollback_to`), executable `TaskGraph`, fixed-capacity `TaskPool` (completion-before-reclaim), `SimRuntime::seeded` DST + `drive_compiled_scope`, real non-blocking TCP `OsRuntime` + `drive_compiled_scope_os` sharing `TaskPool` I/O guard, and `FfiBoundaryGuard`. |
| `trout-verify` | Single-variable & relational (`V0201`) anti-vacuity gate, general AST-to-SMT symbolic path executor + exact rational Fourier-Motzkin Farkas prover (`vc_gen`, emitting hole-free Alethe certificates checked by `trout-kernel` and independently validated concrete counterexamples), IEEE-754 `moving_avg` probes, and Tier 1 monic SMT-LIB2 + `cvc5` Alethe bridge (`--proof-granularity=dsl-rewrite`). |
| `trout-cranelift` | Fast dev AOT backend lowering shared `trout-mir` (general programs, pools, slices, methods, closures & stackless sequential/scoped async `FutureFrame`s) to native host machine code (`.o`) via Cranelift with zero `unsafe`. |
| `trout-llvm` | Release LLVM O3 backend emitting opaque-pointer LLVM IR (`.ll`) with justified `noalias`, proven `nsw`, strict IEEE-754 binary64, and `@llvm.assume` compiled via `clang -O3`, plus 3-way differential suites (`prefix_sums`, `moving_avg`, general AST/pools/methods/closures, and compiled stackless sequential & `async scope` state machines). |
| `trout-lsp` | Multi-file `trout.toml` Language Server (`trout lsp`: cross-file go-to-definition, position-aware hover with contracts/effects/proof verdicts, dot/`::`/workspace completion, document & workspace symbols, formatting, live diagnostics) and Agent MCP Server (`trout mcp`: `trout_surface`, `trout_verify`, `trout_effects`, `trout_layout`, `trout_trust_audit`, `trout_definition` supporting `manifest` or `files`). |
| `trout-cli` | `trout` CLI (`fmt`, `check`, `verify`, `build`, `run`, `sim`, `bench`, `spec lock`, `query`, `lsp`, `mcp`) with `--manifest trout.toml` multi-file workspace support. |

## Required Verification Checks

Run all checks before committing:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## CLI Smoke Checks

```bash
# Format round-trip & formal verification gate (Milestone 1 + general AST-to-SMT contracts + multi-file project)
cargo run -p trout-cli -- fmt --check examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr examples/runnable/fizzbuzz.tr examples/runnable/inventory.tr examples/runnable/generics_math.tr examples/runnable/pool_image_invert.tr examples/runnable/methods_and_pools.tr examples/runnable/verified_contracts.tr examples/project_demo/src/math.tr examples/project_demo/src/ledger.tr examples/project_demo/src/main.tr
cargo run -p trout-cli -- verify --json examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr
cargo run -p trout-cli -- verify --json examples/runnable/verified_contracts.tr
cargo run -p trout-cli -- verify --json --manifest examples/project_demo/trout.toml

# Native compile & execute (Cranelift dev + LLVM O3 release + multi-file manifest)
cargo run -p trout-cli -- run --backend cranelift examples/runnable/fizzbuzz.tr
cargo run -p trout-cli -- run --release examples/runnable/pool_image_invert.tr
cargo run -p trout-cli -- run --release examples/runnable/methods_and_pools.tr
cargo run -p trout-cli -- run --release examples/runnable/verified_contracts.tr
cargo run -p trout-cli -- run --release --manifest examples/project_demo/trout.toml

# Dual backend compilation & compile-time benchmark (Cranelift dev vs LLVM O3 release)
cargo run -p trout-cli -- build --backend llvm --emit-ir examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr
cargo run -p trout-cli -- bench --iters 3 --json examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr

# Deterministic Simulation Testing (Benchmark 4: fetch_context retry + eager cancel ack)
cargo run -p trout-cli -- sim --seed 0xA1B2C3D4 --json
```
