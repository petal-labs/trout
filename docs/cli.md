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
| `trout verify --cache-dir DIR` | Reuse proof results on disk. |
| `trout spec lock -o trout.lock.spec` | Record named specs, their dependencies, trust settings and verifier policy. Omit `-o` to print the lock. |
| `trout verify --lock-baseline FILE` | Compare the current rules and local lock against an approved lock file. |

Read [Contracts, specs, and Alethe proofs](book/src/formal-verification.md) for a worked example. Set the solver's resource budget with `--rlimit N` or `[verify]` in `trout.toml`.

## Test, run and build

| Command | What it does |
| --- | --- |
| `trout test [--release] [--seed U64] [--trace]` | Run `@test` and `@sim_test` functions. Set a seed to reproduce a simulation and add `--trace` to inspect the events. |
| `trout sim --seed 42` | Replay Trout's built-in planner simulation. Use `trout test` for a project's simulations. |
| `trout run [--release]` | Compile and run `main`. Native development builds use Cranelift. Release builds use LLVM with `-O3`. Both WebAssembly targets use LLVM. |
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

To link an executable for the other native platform, install `lld` and use `trout setup sysroot` to supply the target libraries and runtime. You can also pass `--sysroot` and `--runtime-archive` to `trout build --bin --target TRIPLE`. See the [cross-linking guide](spec-v0.3.md).

### WebAssembly

Use the development CLI and a Clang that lists `wasm32` in `clang --print-targets`. Both targets select LLVM automatically and link with `wasm-ld` or the Rust toolchain's `rust-lld`. Run `trout doctor --json` to see the detected linker, runners and installed bundles under `cross_linking`. [Build from source](../CONTRIBUTING.md#build-from-source)

| Target | Entry point | Runtime requirements |
| --- | --- | --- |
| `wasm32-unknown-unknown` | The host calls an exported function. A library can omit `main`. | Pure computation, assertions, fixed stack pools and `println` can link without a sysroot. UTF-8 helpers, typed pools and virtual pools need the freestanding runtime archive. |
| `wasm32-wasip1` | The WASI Preview 1 command calls Trout's `main`. | The bundle supplies the command startup object, libc and the Trout runtime. WASI provides standard streams and access to preopened directories. |

With `--bin`, the default output is `a.wasm`. Use `--emit-ir` to inspect LLVM IR, or omit `--bin` and pass `-o app.o` to write a relocatable object. From the repository root, try the freestanding FizzBuzz program with Node.js on your `PATH`.

```sh
trout build --bin --lto=thin --target wasm32-unknown-unknown -o fizzbuzz.wasm examples/runnable/fizzbuzz.tr
trout run --target wasm32-unknown-unknown examples/runnable/fizzbuzz.tr
```

#### Wasm runtime setup

To build and install the WASI bundle, run the following commands from the root of a Trout checkout with stable Rust.

```sh
rustup target add wasm32-wasip1
bash ci/package-wasm-sysroot.sh wasm32-wasip1 target/wasi-bundle
trout setup sysroot wasm32-wasip1 --bundle target/wasi-bundle
```

If a freestanding module uses runtime helpers, install its archive separately.

```sh
rustup target add wasm32-unknown-unknown
bash ci/package-wasm-sysroot.sh wasm32-unknown-unknown target/freestanding-bundle
trout setup sysroot wasm32-unknown-unknown --runtime-archive target/freestanding-bundle/lib/libtrout_rt.a
```

`build`, `run` and `test` accept `--linker PATH`, `--runtime-archive PATH` and `--sysroot DIR`. Each explicit flag takes precedence over its target-specific environment variable and the managed installation under `$TROUT_HOME/sysroots/<triple>` (default `~/.trout/sysroots/<triple>`). For instance, set `TROUT_RUNTIME_ARCHIVE_WASM32_WASIP1`, `TROUT_SYSROOT_WASM32_WASIP1`, or `TROUT_LINKER_WASM32_UNKNOWN_UNKNOWN`. With an explicit WASI archive, Trout can also discover the CRT and libc in the installed Rust WASI target.

#### Run and test

`trout run --target` executes `main`. `trout test --target` runs annotated tests. Both targets support `@test`. Use WASI for `@sim_test`, `--seed` and `--trace`.

```sh
trout run --target wasm32-wasip1 examples/wasm/numbers.tr
trout test --target wasm32-wasip1 --seed 77 --trace examples/runnable/async_effect_poly.tr
```

Freestanding execution uses Node.js. WASI searches for Wasmtime, Wasmer and then Node.js with Preview 1 support. `TROUT_WASM_RUNNER` selects an executable before this search. For freestanding execution it must accept Node's command line. A custom WASI wrapper receives the module path followed by guest arguments.

To pass command-line arguments to your program, build a WASI command and invoke the runner directly. For example, from `examples/apps/tjson`, run the commands below. Wasmtime gives the guest access to `sample` and passes it the file and level options.

```sh
trout build --bin --target wasm32-wasip1 -o /tmp/tjson.wasm
wasmtime run --dir=sample /tmp/tjson.wasm --file sample/events.jsonl --level error
```

Run `trout guide wasm` for an offline walkthrough. [Runnable WebAssembly examples](../examples/wasm/) · [Calling Trout from JavaScript](book/src/webassembly.md)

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

## External subcommands and MCP plugins

Any subcommand not built into `trout` (such as `trout ui`) searches for an executable named `trout-<subcmd>` in priority order:

1. Directories listed in `TROUT_PLUGIN_PATH`
2. `<project_root>/.trout/bin` (nearest ancestor containing `trout.toml`) and `<cwd>/.trout/bin`
3. The directory containing the `trout` binary (`TROUT_BIN` or the running executable)
4. `PATH`

When found, `trout` forwards all remaining arguments, standard I/O, environment variables (adding `TROUT_BIN` and `TROUT_SUBCOMMAND`), and the child exit code verbatim. Built-in subcommands cannot be shadowed, and invalid names (such as flags or path separators) fall back to the standard unknown-subcommand error.

External `trout-<subcmd>` executables can also federate MCP tools into `trout mcp`:

- **Manifest discovery:** `trout mcp` probes discovered `trout-<subcmd>` binaries with `--trout-mcp-manifest` (stdin closed, bounded timeout via `TROUT_MCP_PLUGIN_TIMEOUT_MS`, default `2000` ms). Plugins return JSON matching `{"protocol":"trout-mcp-plugin/v1","tools":[...]}` using standard MCP tool schemas (`name`, `description`, `inputSchema`). Non-MCP executables that exit non-zero or return other output are ignored.
- **Tool proxying:** Calls to external tools are forwarded to `trout-<subcmd> mcp` over stdio JSON-RPC 2.0 (`initialize`, `notifications/initialized`, `tools/call`), preserving rich MCP `content` blocks (text, image, resource) and `isError` / JSON-RPC errors. The 12 built-in `trout mcp` tools cannot be shadowed. Set `TROUT_MCP_DISABLE_PLUGINS=1` to disable external MCP plugin discovery.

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
