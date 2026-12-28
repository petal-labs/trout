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

## Run the checks

From the repository root, run the workspace checks before opening a pull request.

```sh
trout doctor
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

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

For the [PR checks](.github/workflows/ci.yml), install Python 3.11+, `cargo-deny`, `cargo-llvm-cov` and Rust's `llvm-tools-preview` component.

```sh
python3 ci/quality.py
cargo deny --locked check advisories bans licenses
cargo llvm-cov --workspace --locked --json --summary-only --output-path target/coverage.json
python3 ci/quality.py --coverage target/coverage.json
cargo build -p trout-cli
python3 ci/test_cli.py
bash ci/spec-baseline.sh origin/main
```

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
