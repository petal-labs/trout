# Trout CLI reference

Run `trout --help` to see the flags supported by your version. This page describes the development branch. For offline examples, run `trout guide` or select a topic with `trout guide contracts`.

## Start a project

```sh
trout doctor
trout new hello_trout
cd hello_trout
trout fmt --check
trout verify
trout test
trout run
trout build --bin --release --lto=thin -o hello_trout
./hello_trout
```

`trout new` creates a directory. Use `trout init` inside an existing directory. Both accept `--template` with `default`, `cli`, `lib`, or `async-net`. The library template has tests and no `main` function.

Project commands look for `trout.toml` in the current directory and its parents. Pass `--manifest path/to/trout.toml` to choose a project explicitly. On v0.2.0, pass the manifest to project commands and the source paths to `trout fmt`.

## Check code and contracts

| Command | What it does |
| --- | --- |
| `trout fmt [--check]` | Format source files, or report differences without writing them. |
| `trout check [--strict]` | Check types, mutation, memory pools, effects and permissions. |
| `trout verify [--json]` | Check the code and prove its contracts. JSON output includes individual checks and counterexamples. |
| `trout verify --cache-dir DIR` | Reuse proof results on disk. Trout still checks bundled proofs locally. |
| `trout verify --emit-proofs proofs/` | Export available Alethe proofs for a package. Run this from a project with a manifest. |
| `trout spec lock -o trout.lock.spec` | Record named specs, their dependencies, trust settings and verifier policy. Omit `-o` to print the lock. |
| `trout verify --lock-baseline FILE` | Compare the current rules and local lock against an approved lock file. |
| `trout setup cvc5` | Install the optional cvc5 1.3.2 solver under `~/.trout/bin` after checking its SHA-256 digest. Confirm with `trout doctor --require-cvc5`. |

Read [Contracts, specs, and Alethe proofs](book/src/formal-verification.md) for a worked example. Set the solver's resource budget with `--rlimit N` or `[verify]` in `trout.toml`.

## Test, run and build

| Command | What it does |
| --- | --- |
| `trout test [--release] [--seed U64] [--trace]` | Run `@test` and `@sim_test` functions. Set a seed to reproduce a simulation and add `--trace` to inspect the events. |
| `trout sim --seed 42` | Replay Trout's built-in planner simulation. Use `trout test` for a project's simulations. |
| `trout run [--release]` | Compile and run `main`. Development builds use Cranelift. Release builds use LLVM with `-O3`. |
| `trout build [-o OUT]` | Emit an object file. Use `--bin` for an executable or `--emit-ir` for the compiler's intermediate representation. |
| `trout bench --iters 3` | Compare compile time, execution time and results across the two backends. |

Use `--backend cranelift` or `--backend llvm` to select a backend explicitly for `test`, `run` or `build`. For ThinLTO on Linux, install `lld` and pass `--release --lto=thin` when building.

Each `@sim_test` runs twice with the same seed. Trout compares event order and checks that all scopes and handles were released. Virtual time advances to the next deadline. Use `net::fail_next(addr)` to trigger a one-time endpoint failure. See the [simulation guide](book/src/async-and-dst.md), [native and simulated scopes](../crates/trout-cli/tests/fixtures/scope.tr), and [socket APIs](../std/net.tr).

### Cross-compilation

Both backends can produce objects for Linux x86-64 and macOS Apple Silicon.

```sh
trout build --target aarch64-apple-darwin -o app.o
trout build --release --target x86_64-unknown-linux-gnu --emit-ir > app.ll
```

To link an executable for another target, install `lld` and use `trout setup sysroot` to supply the target libraries and runtime. You can also pass `--sysroot` and `--runtime-archive` to `trout build --bin --target TRIPLE`. See the [cross-linking guide](spec-v0.3.md).

## Packages and workspaces

| Command | What it does |
| --- | --- |
| `trout add NAME --path DIR` | Add a local dependency. Use `--dev` for test dependencies. |
| `trout add NAME --git URL --rev SHA` | Pin a Git dependency. You can also select a tag or version. |
| `trout remove NAME [--dev]` | Remove a dependency and prune `trout.lock`. |
| `trout update [PKG...]` | Advance compatible dependency pins and refresh the lock file. |
| `trout fetch [--locked] [--offline]` | Resolve dependencies. Use `--locked` to require the existing lock and `--offline` to use local copies. |
| `trout vendor -o DIR` | Copy dependencies into the project for offline builds. |
| `trout publish --dry-run` | Check a release before publishing. `trout publish --init-workflow` creates a signing workflow. |

Use `--package PKG` to select a workspace member. Dependencies need explicit permission to use effects such as file or network access. Use `--allow-effect` with `trout add` or configure `allow_effects` in the manifest. Foreign functions and `@unverified` code require approval in the root project's `[trust]` section.

A version-only dependency resolves from the signed `trout:public` registry. The optional `registry` key may only name `trout:public`. Trout accepts a registry package only after checking it locally, comparing it with its release record and verifying it, and reports problems as `E0170`–`E0179`. See [consuming packages](registry-v0.3.md#10-consuming-packages).

`trout add` and `trout update` take the trust grants a dependency needs: `--allow-effect EFF` (on `add`), `--allow PKG:EFFECT`, `--trust-ffi PKG` and `--trust-unverified PKG`. With `--offline`, they use only verified local copies of registry metadata (see [offline use](registry-v0.3.md#7-freshness-rollback-and-offline-use)). Run `trout` with no arguments for the full usage.

See the [manifest example](book/src/packages-and-workspaces.md) and [registry protocol](registry-v0.3.md) for package authors and index operators. For a v0.1 project, rename `[verifier]` to `[verify]` and replace `timeout_ms` with a resource budget in `rlimit` units.

## Inspect a project

- `trout doc --format html -o target/doc` generates API documentation. Use `--format markdown` for Markdown.
- `trout query surface --json` lists public signatures and contracts. Other queries include `proof`, `effects`, `layout` and `trust-audit`.
- `trout lsp` and `trout mcp` start the [editor and coding agent servers](book/src/editor-and-agents.md) over standard input and output.

## Try the examples

From the repository root, pass a file or a manifest directly.

```sh
trout verify examples/runnable/verified_contracts.tr
trout verify --manifest examples/prefix_sums/trout.toml
trout test examples/runnable/stdlib_dyn_and_tests.tr
trout run --manifest examples/project_demo/trout.toml
trout bench --iters 3 examples/runnable/bench_matrix_pool.tr
```

For more examples, see [pool allocation](../examples/runnable/pool_image_invert.tr), [generics and arithmetic](../examples/runnable/generics_math.tr), and the [starter apps](../examples/apps/).
