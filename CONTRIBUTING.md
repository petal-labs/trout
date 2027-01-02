# Contributing to Trout

## Build from source

Install [stable Rust](https://rustup.rs/) and Clang. For ThinLTO on Linux, install `lld` too.

```sh
git clone https://github.com/petal-labs/trout.git
cd trout
cargo install --locked --path crates/trout-cli
trout doctor
```

To work from a checkout without installing Trout, use `cargo run -p trout-cli -- <command>`. The CLI bundles the matching native runtime and standard library.

## Propose a language change

If a change affects observable Trout behavior, use the [language design checklist](docs/design/language-design.md#review-checklist) in the issue or pull request. Link the rule and the tests that demonstrate it. Internal refactors that preserve behavior need no language proposal.

## Run the checks

From the repository root, run the workspace checks before opening a pull request.

```sh
trout doctor
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

`cargo test` runs one test program at a time. [cargo-nextest](https://nexte.st) runs them in parallel, as CI does. Most tests run the `trout` binary, so a lightly optimized build also helps when you run the whole suite:

```sh
CARGO_PROFILE_DEV_OPT_LEVEL=1 cargo nextest run --workspace
```

Development builds keep line numbers in backtraces but leave out variable information to save disk space. Set `CARGO_PROFILE_DEV_DEBUG=full` to inspect variables in a debugger.

### Documentation and examples

The [language guide](docs/book/src/SUMMARY.md) uses mdBook. Each `trout` code block is a standalone program. The verifier script checks formatting, verifies contracts, runs tests, and runs programs that define `main`. Mark an example that should fail with `trout,compile-fail`.

```sh
cargo build --locked -p trout-cli
python3 ci/verify_book.py
mdbook build docs/book
```

To reproduce the contract, pool capacity and async demos, run `python3 ci/generate-demo-artifacts.py --check --out target/trout-demos.json`.

The [WebAssembly examples](examples/wasm/) run with Node.js for freestanding modules and Wasmtime for WASI commands. CI builds them with LLVM and checks their output. To run them locally, use a Clang that lists `wasm32` in `clang --print-targets`, a WebAssembly linker, and the runtime bundle for the examples that need one. [WebAssembly toolchain setup](docs/cli.md#webassembly)

### Additional CI checks

For the [PR checks](.github/workflows/ci.yml), install Python 3.11+, `cargo-deny`, `cargo-llvm-cov`, `cargo-nextest` and Rust's `llvm-tools-preview` component.

```sh
python3 ci/quality.py
cargo deny --locked check advisories bans licenses
cargo llvm-cov nextest --workspace --locked --json --summary-only --output-path target/coverage.json
python3 ci/quality.py --coverage target/coverage.json
cargo build -p trout-cli
python3 ci/test_cli.py
bash ci/spec-baseline.sh origin/main
```

A pull request that changes only `docs/` or Markdown files in the repository root skips the build and test jobs. Changes under `docs/book/` still check the book's listings. [`ci/change_scope.py`](ci/change_scope.py) makes that decision, and the `CI gate` check reports the overall result.

The coverage check enforces an 85% line minimum separately for the kernel, core, checker, verifier, MIR and registry crates. The [spec lock check](ci/spec-baseline.sh) compares the prefix sums sources and committed lock against the approved base revision.

[Nightly verification](.github/workflows/nightly.yml) tests the parser, proof checker and native backends, replays simulations, and saves the `trout-bench` artifact. To replay a failing generated case, use the reported seed with `TROUT_FUZZ_SEED=<seed> TROUT_FUZZ_CASES=1 cargo test --workspace fuzz_`.

## Compiler architecture

| Crate | Responsibility |
| --- | --- |
| [trout-syntax](crates/trout-syntax/) | Lex, parse and format Trout source. |
| [trout-check](crates/trout-check/) | Check mutation, pools, effects and permissions. Resolve projects and compute spec locks. |
| [trout-verify](crates/trout-verify/) | Turn contracts into proof obligations, find proofs and validate counterexamples. |
| [trout-kernel](crates/trout-kernel/) | Check the Alethe proof steps the built-in prover emits, without external dependencies or unsafe code. |
| [trout-core](crates/trout-core/) | Provide the SHA-256 and JSON value builder shared by the toolchain. |
| [trout-db](crates/trout-db/) | Track proof and layout dependencies separately and cache proofs and object files. |
| [trout-mir](crates/trout-mir/) | Lower source to a shared intermediate representation, build async frames and run the reference interpreter. |
| [trout-lir](crates/trout-lir/) | Execute low-level instructions to validate counterexamples independently. |
| [trout-cranelift](crates/trout-cranelift/) and [trout-llvm](crates/trout-llvm/) | Generate native code for development and optimized releases. LLVM also targets freestanding WebAssembly and WASI Preview 1. |
| [trout-runtime](crates/trout-runtime/) | Implement pools, async tasks, networking, simulation and foreign function guards. |
| [trout-rt-abi](crates/trout-rt-abi/) | Provide the C entry points for compiled programs. |
| [trout-registry](crates/trout-registry/) | Implement the signed package registry protocol. |
| [trout-lsp](crates/trout-lsp/) | Serve the Language Server Protocol and Model Context Protocol over standard input and output. |
| [trout-cli](crates/trout-cli/) | Implement the [command-line interface](docs/cli.md). |

The workspace forbids unsafe Rust except in the reviewed `trout-rt-abi` crate, where CI enforces `unsafe_op_in_unsafe_fn = "deny"`, `clippy::undocumented_unsafe_blocks = "deny"`, and `trout-runtime`-only dependency isolation. See the [v0.1 conformance audit](docs/conformance-v0.1.md) and [v0.2 conformance audit](docs/conformance-v0.2.md) for implementation details.

### Link a C host

Use `cargo build --profile runtime -p trout-rt-abi` to build `target/runtime/libtrout_rt.a`. Link the archive with the compiled Trout objects and include [trout_rt.h](crates/trout-rt-abi/include/trout_rt.h). Run `cargo rustc --profile runtime -p trout-rt-abi -- --print native-static-libs` to list the system libraries required by the target.

### Windows x64 bring-up (#244)

Windows is still experimental. From a fresh x64 PowerShell 7.2+ on x64 Windows,
install Visual Studio Build Tools with **Desktop development with C++**, x64
MSVC and a Windows SDK. Install Rustup, LLVM (Clang and lld-link), NASM and
CMake on PATH. The locked `aws-lc-sys` build uses a native assembler. From
the repository root run the same checks as the Windows CI job.

```powershell
rustup toolchain install stable-x86_64-pc-windows-msvc --profile minimal --no-self-update
pwsh -NoProfile -File ./ci/test-windows-blockers.ps1
pwsh -NoProfile -File ./ci/windows.ps1
```

The script locates Visual Studio using vswhere and enters its x64 developer
shell. It compiles and links C and Rust in a path containing spaces, checks
the COFF machine types, and runs the PE file. If a tool is missing, follow
the diagnostic and restart PowerShell after updating PATH. Check
`target/windows-diagnostics/` (CI artifact `windows-x64-msvc-diagnostics`)
for the tool inventory, first and warm timings, full Cargo logs and
per-crate blocker reports. Timings are diagnostic only. Each invocation
uses a fresh build directory keyed by the complete target triple, verbose
Rust version and Cargo.lock hash. Only that invocation reuses it.

The [first successful native probe](https://github.com/petal-labs/trout/actions/runs/52455283114/job/162270872784)
ran on Windows Server 2025 x64 (build 26100), PowerShell 7.6.11, MSVC
14.52.37025, SDK 10.0.26100.0, Rust 1.101.0, Clang and LLD 20.1.8, NASM
2.16.01 and CMake 4.5.0. This is the earliest tested configuration for
the probe. The moving `windows-latest` label is recorded separately.
Qualify minimum versions for the full toolchain in #255.

The full locked MSVC workspace must pass both the first and warm Cargo
checks. The former descriptor and ABI exceptions are retired. The
`-RequireFullWorkspace` switch remains accepted for compatibility.
The native runtime and ABI have separate executable tests, described in
[host services](docs/windows-host.md) and [guarded mappings and console
output](docs/windows-abi.md). Native Trout object emission and executable
linking remain in development under #250 and #251.
