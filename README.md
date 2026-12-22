# Trout Programming Language (`troutc`)

**Trout** is an agentic-first, zero-GC systems programming language built around unforgeable formal contracts, explicit `@stack` bump pools + Mutable Value Semantics (MVS), deterministic execution, explicit side-effects, and machine-native semantic introspection.

See [docs/spec-v0.1.md](docs/spec-v0.1.md) for the frozen v0.1 Language Specification, [docs/conformance-v0.1.md](docs/conformance-v0.1.md) for the full Spec v0.1 conformance audit, and [CHANGELOG.md](CHANGELOG.md) for `v0.1.0` release notes.

## Workspace Crates (`v0.1.0`, Phases 1 – 8)

| Crate | Purpose |
| :--- | :--- |
| `trout-syntax` | Lexer (exact 40 reserved keywords), recursive-descent AST parser covering Spec §2.3 EBNF (including literal match patterns), and zero-config canonical `trout fmt`. |
| `trout-kernel` | Strictly zero-dependency Trusted Computing Base (3,037 LOC, `<5k` cap): FIPS 180-4 SHA-256, 3-valued verdict model (`proven` / `refuted` / `unknown(reason)`), hole-free Alethe certificate verifier (`cvc5` DAG sharing, rational clause/premise `la_generic`, `la_mult_pos`/`la_mult_neg`, `la_rw_eq`, exact polynomial `poly_norm`, `comp_simplify`, truth-table `bool_simplify`, verified `rare_rewrite`, `eq_resolve`, clausal equality, multi-clause `resolution`/`th_resolution`, `cong`, n-ary `trans`, `anchor`/`subproof`), and proof cache keying. |
| `trout-check` | MVS disjointness & concurrent cursor checker, `@stack` dominance/capacity checker (including `alloc_box`/`try_alloc_box`), per-instance path-dependent pool identity, sync-only effect checker, executable contract subset & transitive `@unverified` taint checker, transitive Merkle spec-lock hasher (`trout.lock.spec`), and zero-dep `trout.toml` manifest + multi-file module resolver (`E0150`/`E0151`) with `[trust]` policy enforcement. |
| `trout-db` | Incremental query engine with **separate proof vs. layout/`FutureFrame` invalidation graphs** and tamper-checked, SHA-256 content-addressed persistent disk caching (`proofs/` + `objects/`) keyed on `KERNEL_VERSION`. |
| `trout-mir` | Shared Typed Mid-Level IR with unified general AST-to-MIR lowering (`structs`, `impl` methods `self`/`mut self`, `@stack` bump pools, zero-GC pool-backed `Str`/`Bytes`/`fmt::concat`/`fmt::concat_u64`, fixed `ArenaPool`/`SlicePool`/`SlotPool` with generation & cross-pool handle isolation, scoped `dyn Spec` & `Box[dyn Spec] @p` static-vtable fat-pointer dispatch, quarantined `trusted extern "C"` executable `req`/`ens` FFI wrappers, `Slice[T]` indexing/mutation/freeze/array literals, `enums`, `Option`, `Result`, `match`, `?`, loops, recursion, checked/saturating/wrapping arithmetic, strict IEEE-754 `f64`, monomorphized generics, inline/higher-order closures, and `@test` `assert`/`assert_eq`), stackless `! Async` sequential & structured `async scope` `FutureFrame` compiler (`async_lower`), and pure-Rust MIR reference interpreter (`interp`). |
| `trout-lir` | Low-level Trout LIR + deterministic bounded stack-pool executor (used for execution tests, differential reference oracle, and independent counterexample validation). |
| `trout-runtime` | Zero-GC core stdlib, DST & OS async runtime: `StackPool` (`try_split` + LIFO linear cleanup), `ArenaPool`, `SlotPool` (`u32::MAX` generation retirement), `SlicePool` (`rollback_to`), executable `TaskGraph`, fixed-capacity `TaskPool` (completion-before-reclaim), `SimRuntime::seeded` DST + `drive_compiled_scope`, real non-blocking TCP `OsRuntime` + `drive_compiled_scope_os` sharing `TaskPool` I/O guard, and `FfiBoundaryGuard`. |
| `trout-verify` | Single-variable & relational (`V0201`) anti-vacuity gate, general AST-to-SMT symbolic path executor + exact rational Fourier-Motzkin Farkas prover (`vc_gen`, emitting hole-free Alethe certificates checked by `trout-kernel` and independently validated concrete counterexamples), IEEE-754 `moving_avg` probes, and Tier 1 monic SMT-LIB2 + `cvc5` Alethe bridge (`--proof-granularity=dsl-rewrite`). |
| `trout-cranelift` | Fast dev AOT backend lowering shared `trout-mir` (general programs, pools, stdlib, `dyn Spec`, FFI C imports, and stackless sequential/scoped async `FutureFrame`s) to native host machine code (`.o`) via Cranelift with zero `unsafe`. |
| `trout-llvm` | Release LLVM O3 backend emitting opaque-pointer LLVM IR (`.ll`) with justified `noalias`, proven `nsw`, strict IEEE-754 binary64, `@llvm.assume`, C FFI imports, LLVM ThinLTO bitcode (`--lto=thin`), and standalone native executable linking compiled via `clang -O3`, plus 3-way differential suites (`prefix_sums`, `moving_avg`, general AST/pools/methods/closures, pool stdlib + `dyn Spec` + real C-linked FFI guards, ThinLTO parity, and compiled stackless sequential & `async scope` state machines). |
| `trout-lsp` | Multi-file `trout.toml` Language Server (`trout lsp`: cross-file go-to-definition, position-aware hover with contracts/effects/proof verdicts, dot/`::`/workspace completion, document & workspace symbols, formatting, live diagnostics) and Agent MCP Server (`trout mcp`: `trout_surface`, `trout_verify`, `trout_effects`, `trout_layout`, `trout_trust_audit`, `trout_definition` supporting `manifest` or `files`). |
| `trout-cli` | `trout` CLI (`new`, `init`, `fmt`, `check`, `verify`, `build`, `run`, `test`, `sim`, `bench`, `spec lock`, `query`, `lsp`, `mcp`) with `--manifest trout.toml`, `--cache-dir`, `--bin`, and `--lto=thin`. |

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
cargo run -p trout-cli -- fmt --check examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr examples/runnable/fizzbuzz.tr examples/runnable/inventory.tr examples/runnable/generics_math.tr examples/runnable/pool_image_invert.tr examples/runnable/methods_and_pools.tr examples/runnable/verified_contracts.tr examples/runnable/stdlib_dyn_and_tests.tr examples/runnable/bench_matrix_pool.tr examples/project_demo/src/math.tr examples/project_demo/src/ledger.tr examples/project_demo/src/main.tr
cargo run -p trout-cli -- verify --json examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr
cargo run -p trout-cli -- verify --json examples/runnable/verified_contracts.tr
cargo run -p trout-cli -- verify --json --cache-dir /tmp/trout-cache --manifest examples/project_demo/trout.toml

# Scaffold a new verified Trout project
cargo run -p trout-cli -- new /tmp/my_trout_app

# Native compile, ThinLTO standalone binary packaging & execute
cargo run -p trout-cli -- run --backend cranelift examples/runnable/fizzbuzz.tr
cargo run -p trout-cli -- run --release examples/runnable/stdlib_dyn_and_tests.tr
cargo run -p trout-cli -- build --bin --release --lto=thin --cache-dir /tmp/trout-cache -o /tmp/project_demo --manifest examples/project_demo/trout.toml

# Native test runner (@test & @sim_test on Cranelift dev + LLVM O3 release)
cargo run -p trout-cli -- test --json examples/runnable/stdlib_dyn_and_tests.tr
cargo run -p trout-cli -- test --release --seed 0xA1B2C3D4 --json examples/runnable/stdlib_dyn_and_tests.tr

# Dual backend compile-latency & runtime throughput benchmark (Cranelift dev vs LLVM O3 release)
cargo run -p trout-cli -- bench --iters 3 --json examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr
cargo run -p trout-cli -- bench --iters 3 --json examples/runnable/bench_matrix_pool.tr

# Deterministic Simulation Testing (Benchmark 4: fetch_context retry + eager cancel ack)
cargo run -p trout-cli -- sim --seed 0xA1B2C3D4 --json
```
