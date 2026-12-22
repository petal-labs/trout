# Trout Programming Language (`troutc`)

**Trout** is an agentic-first, zero-GC systems programming language built around unforgeable formal contracts, explicit `@stack` bump pools + Mutable Value Semantics (MVS), deterministic execution, explicit side-effects, and machine-native semantic introspection.

See [docs/spec-v0.1.md](docs/spec-v0.1.md) for the frozen v0.1 Language Specification.

## Workspace Crates (Phase 1 – Phase 4)

| Crate | Purpose |
| :--- | :--- |
| `trout-syntax` | Lexer (exact 40 reserved keywords), recursive-descent AST parser covering Spec §2.3 EBNF (including literal match patterns), and zero-config canonical `trout fmt`. |
| `trout-kernel` | Strictly zero-dependency Trusted Computing Base (~2.1k LOC, `<5k` cap): FIPS 180-4 SHA-256, 3-valued verdict model (`proven` / `refuted` / `unknown(reason)`), hole-free Alethe certificate verifier (`cvc5` DAG sharing, rational clause/premise `la_generic`, multi-clause `resolution`/`th_resolution`, `cong`, n-ary `trans`, `anchor`/`subproof`), and proof cache keying. |
| `trout-check` | MVS disjointness & concurrent cursor checker, `@stack` dominance/capacity checker, per-instance path-dependent pool identity, sync-only effect checker, executable contract subset & transitive `@unverified` taint checker, and transitive Merkle spec-lock hasher (`trout.lock.spec`). |
| `trout-db` | Incremental query engine with **separate proof vs. layout/`FutureFrame` invalidation graphs**. |
| `trout-mir` | Shared Typed Mid-Level IR with both specialized slice+pool kernels (`prefix_sums`, `moving_avg`) and general AST-to-MIR lowering (`structs`, `enums`, `Option`, `Result`, `match`, `?`, loops, recursion, checked/saturating/wrapping arithmetic, strict IEEE-754 `f64`, and monomorphized generics) plus pure-Rust MIR reference interpreter (`interp`). |
| `trout-lir` | Low-level Trout LIR + deterministic bounded stack-pool executor (used for execution tests, differential reference oracle, and independent counterexample validation). |
| `trout-runtime` | Zero-GC core stdlib, DST & OS async runtime: `StackPool` (`try_split` + LIFO linear cleanup), `ArenaPool`, `SlotPool` (`u32::MAX` generation retirement), `SlicePool` (`rollback_to`), executable `TaskGraph`, fixed-capacity `TaskPool` (completion-before-reclaim), `SimRuntime::seeded` DST, real non-blocking TCP `OsRuntime` sharing `TaskPool` I/O guard, and `FfiBoundaryGuard`. |
| `trout-verify` | Anti-vacuity & totality gate, Tier 0 deterministic Rust solver, independent counterexample validator (including IEEE-754 `moving_avg` probes), and Tier 1 SMT-LIB2 + `cvc5` Alethe subprocess bridge. |
| `trout-cranelift` | Fast dev AOT backend lowering shared `trout-mir` (specialized kernels & general programs) to native host machine code (`.o`) via Cranelift with zero `unsafe`. |
| `trout-llvm` | Release LLVM O3 backend emitting opaque-pointer LLVM IR (`.ll`) with justified `noalias`, proven `nsw`, strict IEEE-754 binary64, and `@llvm.assume` compiled via `clang -O3`, plus 3-way differential suites (`prefix_sums`, `moving_avg`, and general AST/structs/enums/generics). |
| `trout-lsp` | Stdio JSON-RPC 2.0 Language Server (`trout lsp`: live diagnostics, hover, formatting) and Agent MCP Server (`trout mcp`: `trout_surface`, `trout_verify`, `trout_effects`, `trout_layout`, `trout_trust_audit`). |
| `trout-cli` | `trout` CLI (`fmt`, `check`, `verify`, `build`, `run`, `sim`, `bench`, `spec lock`, `query`, `lsp`, `mcp`). |

## Required Verification Checks

Run all checks before committing:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## CLI Smoke Checks

```bash
# Format round-trip & formal verification gate (Milestone 1 + runnable examples)
cargo run -p trout-cli -- fmt --check examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr examples/runnable/fizzbuzz.tr examples/runnable/inventory.tr examples/runnable/generics_math.tr
cargo run -p trout-cli -- verify --json examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr

# Native compile & execute (Cranelift dev + LLVM O3 release)
cargo run -p trout-cli -- run --backend cranelift examples/runnable/fizzbuzz.tr
cargo run -p trout-cli -- run --release examples/runnable/inventory.tr
cargo run -p trout-cli -- run --release --json examples/runnable/generics_math.tr

# Dual backend compilation & compile-time benchmark (Cranelift dev vs LLVM O3 release)
cargo run -p trout-cli -- build --backend llvm --emit-ir examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr
cargo run -p trout-cli -- bench --iters 3 --json examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr

# Deterministic Simulation Testing (Benchmark 4: fetch_context retry + eager cancel ack)
cargo run -p trout-cli -- sim --seed 0xA1B2C3D4 --json
```
