# Trout Programming Language (`troutc`)

**Trout** is an agentic-first, zero-GC systems programming language built around unforgeable formal contracts, explicit `@stack` bump pools + Mutable Value Semantics (MVS), deterministic execution, explicit side-effects, and machine-native semantic introspection.

See [docs/spec-v0.1.md](docs/spec-v0.1.md) for the frozen v0.1 Language Specification.

## Workspace Crates (Phase 1 + Phase 2)

| Crate | Purpose |
| :--- | :--- |
| `trout-syntax` | Lexer (exact 40 reserved keywords), recursive-descent AST parser covering Spec §2.3 EBNF, and zero-config canonical `trout fmt`. |
| `trout-kernel` | Strictly zero-dependency Trusted Computing Base (<1k LOC): FIPS 180-4 SHA-256, 3-valued verdict model (`proven` / `refuted` / `unknown(reason)`), hole-free Alethe certificate verifier, and proof cache keying. |
| `trout-check` | MVS disjointness & concurrent cursor checker, `@stack` dominance/capacity checker, per-instance path-dependent pool identity, sync-only effect checker, executable contract subset & transitive `@unverified` taint checker, and transitive Merkle spec-lock hasher (`trout.lock.spec`). |
| `trout-db` | Incremental query engine with **separate proof vs. layout/`FutureFrame` invalidation graphs**. |
| `trout-mir` | Shared Typed Mid-Level IR carrying justified LLVM `noalias` metadata, proven `nsw` overflow flags, and `ProvenAssume` nodes lowered to both Cranelift and LLVM O3. |
| `trout-lir` | Low-level Trout LIR + deterministic bounded stack-pool executor (used for execution tests, differential reference oracle, and independent counterexample validation). |
| `trout-verify` | Anti-vacuity & totality gate, Tier 0 deterministic Rust solver, independent counterexample validator (including IEEE-754 `moving_avg` probes), and Tier 1 SMT-LIB2 + `cvc5` Alethe subprocess bridge. |
| `trout-cranelift` | Fast dev AOT backend lowering shared `trout-mir` to native host machine code (`.o`) via Cranelift with zero `unsafe`. |
| `trout-llvm` | Release LLVM O3 backend emitting opaque-pointer LLVM IR (`.ll`) with justified `noalias`, proven `nsw`, and `@llvm.assume` compiled via `clang -O3`, plus 3-way differential conformance suite (`trout-lir` == `trout-cranelift` == `trout-llvm`). |
| `trout-lsp` | Stdio JSON-RPC 2.0 Language Server (`trout lsp`: live diagnostics, hover, formatting) and Agent MCP Server (`trout mcp`: `trout_surface`, `trout_verify`, `trout_effects`, `trout_layout`, `trout_trust_audit`). |
| `trout-cli` | `trout` CLI (`fmt`, `check`, `verify`, `build`, `spec lock`, `query`, `lsp`, `mcp`). |

## Required Verification Checks

Run all checks before committing:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## CLI Smoke Checks

```bash
# Format round-trip & formal verification gate (Milestone 1)
cargo run -p trout-cli -- fmt --check examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr
cargo run -p trout-cli -- verify --json examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr

# Dual backend compilation (Cranelift dev + LLVM O3 release with @llvm.assume / noalias / nsw)
cargo run -p trout-cli -- build --backend cranelift --emit-ir examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr
cargo run -p trout-cli -- build --backend llvm --emit-ir examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr

# Semantic introspection & spec locking
cargo run -p trout-cli -- query surface --json examples/prefix_sums/prefix.spec.tr
cargo run -p trout-cli -- spec lock examples/prefix_sums/prefix.spec.tr
```
