# Trout Programming Language (`troutc`)

**Trout** is an agentic-first, zero-GC systems programming language built around unforgeable formal contracts, explicit `@stack` bump pools + Mutable Value Semantics (MVS), deterministic execution, explicit side-effects, and machine-native semantic introspection.

See [docs/spec-v0.1.md](docs/spec-v0.1.md) for the frozen v0.1 Language Specification.

## Workspace Crates (Phase 1 — Milestone 1)

| Crate | Purpose |
| :--- | :--- |
| `trout-syntax` | Lexer (exact 40 reserved keywords), recursive-descent AST parser covering Spec §2.3 EBNF, casing checker, and zero-config canonical `trout fmt`. |
| `trout-kernel` | Zero-dependency Trusted Computing Base (<5k LOC): deterministic SHA-256, 3-valued verdict model (`proven` / `refuted` / `unknown(reason)`), hole-free Alethe certificate verifier, and proof cache keying. |
| `trout-check` | Name resolution & `BracketSuffix` disambiguation, MVS disjointness & concurrent cursor checker, `@stack` dominance/capacity checker, per-instance path-dependent pool identity, sync-only effect checker, executable contract subset & transitive `@unverified` taint checker, and transitive Merkle spec-lock hasher (`trout.lock.spec`). |
| `trout-db` | Incremental query engine with **separate proof vs. layout/`FutureFrame` invalidation graphs**. |
| `trout-lir` | Low-level Trout LIR + deterministic bounded stack-pool executor (used for execution tests and independent counterexample validation). |
| `trout-verify` | Anti-vacuity & totality gate, Tier 0 deterministic Rust solver (interval/linear bounds, pool capacity, overflow, recurrence induction, atomic rollback), Tier 1 `rlimit`-bounded cvc5 bridge, and independent counterexample validator. |
| `trout-cli` | `trout` CLI (`fmt`, `check`, `verify`, `spec lock`, `query`, `run`). |

## Required Verification Checks

Run all checks before committing:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Milestone 1 CLI Smoke Checks

```bash
# Format round-trip check across all 5 Phase-0 reference benchmarks
cargo run -p trout-cli -- fmt --check examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr

# Verify Milestone 1 (prefix_sums + try_prefix_sums) with JSON diagnostics
cargo run -p trout-cli -- verify --json examples/prefix_sums/prefix.spec.tr examples/prefix_sums/prefix.tr

# Semantic introspection surface query
cargo run -p trout-cli -- query surface --json examples/prefix_sums/prefix.spec.tr

# Generate and check transitive spec lock
cargo run -p trout-cli -- spec lock examples/prefix_sums/prefix.spec.tr
```
