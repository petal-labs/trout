# Contributing Guide for AI Agents

This file summarizes the architecture, invariants, and verification commands for AI coding agents working on `petal-labs/trout`. Human contributors should also read [CONTRIBUTING.md](CONTRIBUTING.md).

## Specifications & Architecture

Follow the language and protocol specifications before changing compiler, verifier, runtime, or registry behavior:

- Language specs: [docs/spec-v0.1.md](docs/spec-v0.1.md) (frozen v0.1 baseline), [docs/spec-v0.2.md](docs/spec-v0.2.md), [docs/spec-v0.3.md](docs/spec-v0.3.md)
- Registry protocol: [docs/registry-v0.3.md](docs/registry-v0.3.md)
- Architecture design docs: [docs/design/](docs/design/)
- CLI & stdlib docs: [docs/cli.md](docs/cli.md), [docs/standard-library.md](docs/standard-library.md), [docs/book/src/SUMMARY.md](docs/book/src/SUMMARY.md)

## Hard Invariants (Enforced in CI)

Do not violate any of the following constraints—CI (`ci/quality.py` and `cargo deny`) rejects PRs that break them:

1. **Trusted proof kernel (`crates/trout-kernel`):**
   - Strictly **zero external dependencies** (both declared in `Cargo.toml` and locked in `Cargo.lock`).
   - `#![forbid(unsafe_code)]` via workspace lints.
   - Strictly **fewer than 5,000 lines** of Rust source.
2. **Memory safety (`unsafe_code`):**
   - The workspace forbids `unsafe` code (`[workspace.lints.rust] unsafe_code = "forbid"`).
   - Every crate must inherit `[lints] workspace = true` **except** `crates/trout-rt-abi`, which may depend only on `trout-runtime`, must build `libtrout_rt.a` (`staticlib`), and enforces `unsafe_op_in_unsafe_fn = "deny"` and `clippy::undocumented_unsafe_blocks = "deny"`.
3. **Core crate line coverage:**
   - `trout-kernel`, `trout-core`, `trout-check`, `trout-verify`, `trout-mir`, and `trout-registry` must each maintain **≥ 85%** measured line coverage (`ci/quality.py --coverage`).
4. **Dependency hygiene (`deny.toml`):**
   - `multiple-versions = "deny"` across the workspace; keep dependencies minimal (the workspace uses hand-rolled TOML/JSON parsers rather than `serde` or an async runtime).
   - Only approved licenses listed in [deny.toml](deny.toml) are allowed.
5. **Trust & capability boundaries:**
   - Package signatures authenticate bytes only; they never grant ambient effects, FFI privileges, `@unverified` status, or proof verdicts. Only the root `trout.toml` grants capabilities.
   - Local verification is authoritative; never downgrade `unknown` or `refuted` verdicts or bypass local obligation checks.
6. **Stable interfaces & baselines:**
   - Preserve CLI `--json` schemas tested by `ci/test_cli.py` and `ci/snapshots/cli.json`.
   - Preserve the transitive spec-lock baseline verified by `ci/spec-baseline.sh`.

## Workspace Crate Map

| Crate | Responsibility |
| --- | --- |
| `crates/trout-syntax` | Lexer, parser, AST, and canonical formatter (`trout fmt`) |
| `crates/trout-kernel` | Zero-dependency Alethe proof checker, sort checker and 3-valued verdict types |
| `crates/trout-core` | SHA-256 and JSON value builder shared by the toolchain |
| `crates/trout-check` | Type, mutation, pool, effect, capability, manifest, MVS, and lockfile checker |
| `crates/trout-verify` | Contract VC generation, built-in prover, and counterexample validation |
| `crates/trout-db` | Incremental proof-vs-layout dependency graph and disk cache |
| `crates/trout-mir` | Shared MIR lowering, async frame lowering, and reference interpreter |
| `crates/trout-lir` | Low-level IR interpreter for independent counterexample validation |
| `crates/trout-cranelift` | Fast native dev backend |
| `crates/trout-llvm` | Optimized native (`-O3`, ThinLTO) and WebAssembly (`wasm32-unknown-unknown`, `wasm32-wasip1`) backend |
| `crates/trout-runtime` | Pools, async reactor/DST (`OsRuntime`, `SimRuntime`), networking, TLS/SPIFFE, crypto, FFI guards |
| `crates/trout-rt-abi` | Minimal audited C ABI archive (`libtrout_rt.a`) |
| `crates/trout-registry` | Signed sparse HTTPS registry client, Sigstore/Rekor verification, publishing, and operator tooling |
| `crates/trout-lsp` | LSP server and MCP server (`trout lsp`, `trout mcp`) |
| `crates/trout-cli` | User-facing `trout` binary |

## Verification Commands

Run the relevant subset locally before opening a pull request:

```sh
# Core Rust formatting, linting, and tests
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# TCB invariants & dependency audit
python3 -B ci/test_quality.py
python3 ci/quality.py
cargo deny --locked check advisories bans licenses

# CLI JSON schemas, negative lock/verifier checks, and mdBook examples
cargo build --locked -p trout-cli
python3 ci/test_cli.py
python3 ci/verify_book.py
```

When modifying `std/*.tr`, also run:

```sh
target/debug/trout fmt --check std/*.tr
target/debug/trout verify --strict std/*.tr
target/debug/trout test --backend cranelift std/*.tr
target/debug/trout test --release std/*.tr
```

## Pull Request Hygiene

- For observable language changes, use the [language design checklist](docs/design/language-design.md#review-checklist) and include the relevant evidence in the PR.
- Update [CHANGELOG.md](CHANGELOG.md) under `## Unreleased` for user-visible changes.
- Keep code listings in `docs/book/src/` standalone and valid Trout (mark intentionally failing listings with `trout,compile-fail`).
- Keep commits focused and avoid committing temporary scratchpads, local agent plans, or build artifacts.
- For security-sensitive bugs, do not disclose details publicly—see [SECURITY.md](SECURITY.md).
