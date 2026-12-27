# Trout v0.2.0 Specification Conformance Audit

This document maps every additive requirement of [docs/spec-v0.2.md](spec-v0.2.md) and Phases 9–16 onto its implementation crate, CLI/LSP/MCP contract, and automated CI verification in the Trout `v0.2.0` toolchain.

All frozen requirements of [docs/spec-v0.1.md](spec-v0.1.md) audited in [docs/conformance-v0.1.md](conformance-v0.1.md) remain strictly preserved.

## Workspace Security & TCB Invariants

| Invariant | Requirement | Verified Status |
| :--- | :--- | :--- |
| Zero Garbage Collector | All dynamic memory via `@stack`, typed pools, or MVS values | Verified across compiler, self-hosted `std/`, and emitted native binaries |
| Memory-Safe Compiler & Runtime | `#![forbid(unsafe_code)]` on all 12 compiler & runtime crates | Enforced by workspace lints + `ci/quality.py` on every PR |
| Audited C ABI Staticlib | Single isolated `trout-rt-abi` (`libtrout_rt.a`) capped at `<= 350` lines *(line cap removed in v0.3)* | Enforced by `ci/quality.py` (`deny(unsafe_op_in_unsafe_fn)` + `undocumented_unsafe_blocks` + `trout-runtime`-only deps; 350-line cap removed in v0.3) |
| Minimal Proof Kernel TCB | Zero external dependencies, `< 5,000` LOC, zero holes/trust/oracles | Enforced by `ci/quality.py` (`~3.3k` LOC, 0 declared & locked deps) |
| Core Crate Line Coverage | `>= 85%` line coverage separately on kernel, check, verify, MIR | Enforced by `cargo-llvm-cov` + `ci/quality.py --coverage` |
| Supply-Chain Security | Zero dependency vulnerabilities, banned/unlicensed crates | Enforced by `cargo deny --locked check advisories bans licenses` |

## Phase-by-Phase Traceability Matrix (Phases 9–16)

| Phase | Deliverable | Implementation | Automated Verification |
| :--- | :--- | :--- | :--- |
| **Phase 9** | Two-tier CI hardening, TCB guards, coverage floors (`>= 85%`), CLI `--json` golden snapshots, `trout.toml` strict key rejection (`E0149`), nightly fuzzing & DST soak | `ci/quality.py`, `ci/test_cli.py`, `ci/spec-baseline.sh`, `ci/nightly.py`, `.github/workflows/ci.yml` | PR CI (`Conformance`, `Trusted kernel, supply chain and coverage`) + Nightly CI |
| **Phase 10** | Native Apple Silicon (`aarch64-apple-darwin`) & Linux (`x86_64-unknown-linux-gnu`; `aarch64-unknown-linux-gnu` since v0.3) compilation, explicit LLVM target triples & datalayouts, `--target` IR/object emission, portable LSP URIs | `trout-check` (`target.rs`, `paths.rs`), `trout-cranelift`, `trout-llvm`, `trout-cli` | Matrix CI on `ubuntu-latest` + `macos-15` (+ `ubuntu-24.04-arm` since v0.3) both with live `cvc5 1.3.2` (removed in v0.3); `native_targets.rs` |
| **Phase 11** | Audited `trout-rt-abi` (`libtrout_rt.a`) staticlib, epoll/kqueue `OsRuntime`, native compiled `@sim_test` replay with `--trace` and deterministic seed checks | `crates/trout-rt-abi/`, `trout-runtime`, `trout-cli` (`build.rs`, `native.rs`) | `runtime_abi.rs`, `reactor.rs`, `ci/quality.py` ABI line & lint audit |
| **Phase 12** | Additive Spec v0.2, packed UTF-8 `Str @p` / `Bytes @p`, generic `ArenaPool[T]` / `SlotPool[T]` / `SlicePool[T]` + `SharedPool`, self-hosted verified `std/` (`str`, `bytes`, `fmt`, `slice`, `collections`, `math`, `json`, `io`, `env`, `fs`, `text`) | `std/*.tr`, `trout-check` (`stdlib.rs`, `linear.rs`, `system_effects.rs`), `trout-verify` | CI `trout fmt --check std/*.tr`, `trout verify --strict std/*.tr`, `trout test` on Cranelift & LLVM `-O3`; `core_std.rs`, `stdlib_foundations.rs` |
| **Phase 13** | Self-hosted `std::clock`, `std::rand`, `std::net` (TCP/UDP on epoll/kqueue + virtual `SimRuntime` networking with `net::fail_next` fault injection) | `std/clock.tr`, `std/rand.tr`, `std/net.tr`, `trout-runtime` | `reactor.rs`, `core_std.rs`, `trout test` on `std/*.tr` |
| **Phase 14** | Capability-gated package manager: `[workspace]`, `path` & commit/tag-pinned `git` deps, Go-style MVS, zero build scripts (`E0163`), declarative `[ffi]` + root `[trust]` quarantine (`L0102`), default-deny `allow_effects` (`E0317`), unified `trout.lock`, zero-trust bundled Alethe certificates (`--emit-proofs`; removed in v0.3), `trout add`/`remove`/`update`/`fetch`/`vendor` | `trout-check/src/pkg/`, `trout-verify/src/bundle.rs` (removed in v0.3), `trout-cli/src/pkg_cmd.rs` | `package_manager.rs`, `phase14_pkg.rs`, `trout-verify` bundle tamper tests (removed in v0.3) |
| **Phase 15** | Tree-sitter grammar (`editors/tree-sitter-trout/`), upgraded `trout lsp` (semantic tokens, inlay hints, references, rename, quick-fix code actions, `trout/proofStatus`), VS Code extension (`editors/vscode/`), 12-tool `trout mcp`, official `skills/trout/SKILL.md` | `editors/tree-sitter-trout/`, `editors/vscode/`, `crates/trout-lsp/`, `skills/trout/SKILL.md` | `Tree-sitter grammar and VS Code extension` CI job, `lsp_v02_features.rs`, `mcp_tools.rs`, `phase15_ecosystem.rs` |
| **Phase 16** | `trout doc` (Markdown/HTML with contracts, pools, effects, proof badges), CI-verified mdBook (`docs/book/`), `trout doctor` & SHA-256-verified `trout setup cvc5` (removed in v0.3), Linux x86_64 & macOS ARM64 release archives + clean-runner smoke tests + Homebrew tap automation | `crates/trout-cli/src/doc_cmd.rs`, `setup_cmd.rs`, `docs/book/`, `ci/verify_book.py`, `ci/package-release.sh`, `ci/smoke-release-archive.sh`, `ci/generate-homebrew-formula.py`, `.github/workflows/release.yml` | `phase16_docs_and_setup.rs`, CI `verify_book.py`, CI `trout doc` + `trout doctor` + clean-runner archive smoke test + `ruby -c` Homebrew formula validation |
