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

With a loose source file, `trout check main.tr` follows its imports. For example, `use view` loads `view.tr` or `view/mod.tr` under the entry file’s directory. Nested imports use that same directory as their base. Extra source arguments seed the same search. `run`, `test`, `build`, and `verify` use the same discovery rules.

Use `use web::router::{Router, Route as Endpoint}` to import several names from one module. Each entry can have its own alias. A trailing comma is optional. The formatter keeps groups within 88 columns on one line and writes longer groups or groups containing comments one member per line, with a trailing comma. The same rules apply to `pub use`.

A library entry can publish a stable import path with `pub use router::Router` or `pub use response::Response as Reply`. A consumer of `web` can then write `use web::Reply`. Moving `Response` to another file only requires updating the public binding. This also works for modules, for example `pub use router as routing`. A re-exported item must already be public. Go-to-definition follows the binding to its original source, and `trout query surface` includes the public names of re-exported functions.

A `use` inside a `spec` follows the same discovery rules and introduces its alias only inside that spec. For example, `use rules::allowed as predicate` inside a spec loads the sibling `rules` module. The spec lock covers the selected declaration and its transitive dependencies. Renaming the alias keeps the lock stable. Selecting an identically defined helper from a different module changes it.

A spec lock includes the original module of imported constants, records, enums and named specs. This applies when `main.tr` discovers only the selected provider. A named spec in a sibling module has an owner-qualified key in the lock. When an owner or a dependency in a contract changes, generate a candidate with `trout spec lock` and review the diff before replacing the approved lock. Verify against the approved file with `trout verify --lock-baseline`. Versioned proof and object caches rebuild on demand.

A duplicate callable in the same module, or a duplicate method on the same owner, reports `E0319`. Check the owner before changing the function name. Matching names in separate modules can be selected by importing each under its own alias.

### Querying resolved namespaces

From the repository root, change into [the image filter example](../examples/apps/imgfilter) and run the queries. The first two list package roots and child modules. The declaration and reference queries follow a function in `src/filters.tr`. The final query finds the enum `FilterMode` and returns an empty `locations` array because the example defines no implementation block for it.

```sh
cd examples/apps/imgfilter
trout query modules --manifest trout.toml --json
trout query modules --module imgfilter --manifest trout.toml --json
trout query surface --module imgfilter::filters --manifest trout.toml --json
trout query declaration --symbol imgfilter::filters::invert_channel --manifest trout.toml --json
trout query references --symbol imgfilter::filters::invert_channel --manifest trout.toml --json
trout query implementations --symbol imgfilter::filters::FilterMode --manifest trout.toml --json
```

Start with `modules` to list package roots. Pass a returned path to `--module` to list its immediate children, including public module aliases. A loose project has the root `<loose>` (quote it in a shell). Filtered surface lists public declarations directly in the requested module. The unfiltered surface retains its existing function-signature array.

The namespace JSON envelope contains `schema_version: 1` and an ordered `results` array. Declaration records include the selected public path, canonical owner and path, package name/version/source/locator, kind, visibility, definition, signature, effects and contract references. File ranges are half-open UTF-8 byte offsets. The lowercase hexadecimal `declaration_id` encodes the versioned Trout declaration identity. Two public names for the same declaration share this key. Tools can join records across aliases or use the same encoding in attribute metadata. Reference and implementation queries return the declaration and an ordered list of locations.

Unknown modules, absent declarations and private declarations give an empty public result with exit status 0. An invalid selector (`Q0401`) or an ambiguous name (`Q0402`) produces a diagnostic on stderr and exits 1. Qualify names such as `Client` when several modules declare them. Use `trout describe diagnostics Q0402` for offline help.

The MCP tool `trout_namespace` accepts `query`, `module` or `symbol`, and the usual `manifest` or `files` argument. Its payload matches CLI namespace JSON. `trout_surface` also accepts `module`. In the editor, definition follows the selected declaration, references include uses through aliases, and renaming an explicit local alias edits that binding and its uses. Renaming the declaration preserves explicit alias spellings. The LSP request `trout/namespaceStats` reports cumulative project syntax parses as `parsed_units`.

## Check code and contracts

| Command | What it does |
| --- | --- |
| `trout fmt [--check]` | Format source files, or report differences without writing them. Every comment is kept. One inside an expression moves to the line above it. |
| `trout check [--strict]` | Check types, mutation, memory pools, effects and permissions. Also reports everything that would stop a build, in each function and test that needs no type arguments. With `--json`, a diagnostic has a `location` (`path:line:col`) when its position is known. |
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
| `trout run [--release]` | Compile and run `main`. Native development builds use Cranelift. Release builds use LLVM with `-O3`. Both WebAssembly targets use LLVM. Everything after `--` goes to the program: `trout run -- input.txt --verbose`, or `trout run main.tr -- input.txt`. The program uses the terminal's own input and output. With `--json`, its output is captured and its input is empty. |
| `trout build [-o OUT]` | Emit an object file. Use `--bin` for an executable or `--emit-ir` for the compiler's intermediate representation. `--emit-header PATH` writes a C header for `trusted extern` imports and scalar `trout_*` exports. |
| `trout bench --iters 3` | Compare compile time, execution time and results across the two backends. |

Use `--backend cranelift` or `--backend llvm` to select a backend explicitly for `test`, `run` or `build`. For ThinLTO on Linux, install `lld` and pass `--release --lto=thin` when building.

`trout build --bin --release` strips the symbol table from the executable. Pass `--symbols` to keep it, for profilers and debuggers. Development builds, `trout run` and `trout test` never strip. Every `--bin` build reuses a copy of the embedded runtime archive cached under `runtime/` in the Trout cache directory (`TROUT_CACHE_DIR`, default `~/.trout/cache`), and native Linux links use `ld.lld` when it is installed.

Each `@sim_test` runs twice with the same seed. Trout compares event order and checks that all scopes and handles were released. Virtual time advances to the next deadline. Use `net::fail_next(addr)` to trigger a one-time endpoint failure. See the [simulation guide](book/src/async-and-dst.md), [native and simulated scopes](../crates/trout-cli/tests/fixtures/scope.tr), and [socket APIs](../std/net.tr).

### Verification targets

Use `--target TRIPLE` with `check`, `verify`, `query` and `spec lock` to analyze another target. The default on supported hosts is the native profile. Editors can pass `initializationOptions.target` to the language server or `target` to MCP analysis tools.

```sh
trout verify --strict --target x86_64-pc-windows-msvc examples/runnable/verified_contracts.tr
trout spec lock --target x86_64-pc-windows-msvc -o windows.spec examples/runnable/verified_contracts.tr
trout verify --target x86_64-pc-windows-msvc --lock-baseline windows.spec examples/runnable/verified_contracts.tr
```

The Windows x64 MSVC profile supports analysis and object generation. For example, run `trout build --target x86_64-pc-windows-msvc --backend cranelift -o hello.obj benchmarks/trout/hello.tr`. Both Cranelift and `--backend llvm` emit AMD64 COFF. Adding `--lto=thin` to LLVM emits bitcode for an LTO-capable linker. Linking and executing these programs requires an x64 MSVC host. Windows GNU and ARM64 triples are rejected. MSVC uses LLP64 with 8-byte pointers and 4-byte C `long`. Trout integer widths, 64-bit `usize`, pool layouts and strict IEEE-754 semantics stay fixed. The object and executable suffixes are `.obj` and `.exe`.

Linux, macOS and both Wasm targets retain `lp64-ieee754-strict-v0.1`. Windows uses `llp64-ieee754-strict-v0.3`. Identical inputs under the same policy produce the same `trout.lock.spec` bytes on any host. Changing policy requires reviewing a separate baseline. A mismatch reports `L0101`. The local `trout.lock.spec`, when present, must still match the approved baseline. Dependency pins in `trout.lock` keep their portable v1 policy.

Proof, layout and object cache keys are versioned. Old entries become cold misses and need no manual migration. Proofs share an arithmetic policy across LP64 and Wasm. Frame and object caches distinguish concrete target triples even when arithmetic agrees. Native object entries are authenticated with a per-user key under `~/.trout/object-cache-keys`, outside the selected cache; if private key storage is unavailable, builds safely recompile instead of accepting disk objects.

### Windows executable builds

Install Visual Studio C++ Build Tools with the x64 MSVC toolset and Windows 10 or 11 SDK, and LLVM with Clang and lld-link. Building Trout itself also needs NASM for aws-lc-sys. In either ordinary PowerShell or a Visual Studio developer shell, `trout doctor --json` compiles a ThinLTO probe, links it against the runtime and checks its output and exit code.

```powershell
trout build benchmarks/trout/hello.tr
trout build --bin --release --lto=thin -o "hello world.exe" benchmarks/trout/hello.tr
& ".\hello world.exe"
trout run --release --lto=thin benchmarks/trout/hello.tr
```

On this host the default build writes `a.obj`, and `--bin` writes `a.exe`. An explicit `-o` path is used verbatim. IR-only output needs no linker. The default backend is Cranelift. Use `--release` for LLVM O3 and add `--lto=thin` to link LLVM bitcode with lld-link. Native `run` and `test` accept the same release and ThinLTO options. Native tests, simulations and benchmarks use the same toolchain. For release builds, `--symbols` preserves the COFF symbol table while retaining dead stripping. This does not produce a PDB.

- Set `TROUT_CC` to select Clang. For nonstandard library layouts, point `TROUT_MSVC_ROOT` at a versioned VC tools directory containing `lib/x64` and `TROUT_WINDOWS_SDK` at the Windows Kits 10 root or its versioned library directory containing `um/x64` and `ucrt/x64`.
- Build options `--linker`, `--runtime-archive` and `--sysroot` take precedence over `TROUT_LINKER`, `TROUT_RUNTIME_ARCHIVE` and `TROUT_SYSROOT`. The corresponding variables ending in `_X86_64_PC_WINDOWS_MSVC` take precedence over the generic variables.
- Trout looks for `lib/trout_rt.lib` in the selected or installed sysroot before staging the embedded runtime in its cache. Use `trout setup sysroot x86_64-pc-windows-msvc --runtime-archive PATH` for a managed copy. In `link-libs.txt` quote search paths containing spaces, for example `/libpath:"C:\my libraries" example.lib`.
- Set `TROUT_LINK_TRACE` to a JSON Lines file to capture linker arguments and archive and link timings. Records contain local paths. To repeat the CI checks after a debug CLI build, run `python -X utf8 ci/test_windows_link.py standard` or use `developer` in the x64 developer shell.

### Cross-compilation

Both backends can produce objects for Linux x86-64, Linux ARM64 and macOS Apple Silicon (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` and `aarch64-apple-darwin`).

```sh
trout build --target aarch64-apple-darwin -o app.o
trout build --release --target x86_64-unknown-linux-gnu --emit-ir > app.ll
```

To link an executable for another native platform, install `lld` and use `trout setup sysroot` to supply the target libraries and runtime. On a Linux host of the target architecture, `bash ci/package-linux-sysroot.sh OUT_DIR [TRIPLE]` packages that bundle; `TRIPLE` defaults to `x86_64-unknown-linux-gnu`. You can also pass `--sysroot` and `--runtime-archive` to `trout build --bin --target TRIPLE`. See the [cross-linking guide](spec-v0.3.md).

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
- `trout i18n check <manifest.json> [--locales L1,L2,...] [--json]` validates `trout.i18n.catalog.v1` message catalogs (placeholder drift, invalid CLDR plural categories, missing `other`, duplicate IDs, missing mandatory translations, and fallback cycles) with stable `I18N001`–`I18N012` diagnostics (`file`, `message_id`, `line`, `column`). `trout i18n compile <manifest.json> --out <output.tr> [--locales L1,L2,...] [--no-bindings] [--check] [--json]` compiles selected target locales into deterministic `.rodata` tables and callable typed bindings for `std::i18n::catalog` ([catalog spec](design/i18n-catalog-v1.md)).
- `trout query surface --json` lists public signatures and contracts. The default documentation view also shows the public API. Use `trout doc --include-private` to include module-private and package-only declarations and fields. Layout queries and the `trout_layout` MCP tool use owner-qualified keys for sibling module types, so records with the same source name have distinct entries. Other queries include `proof`, `effects`, `layout` and `trust-audit`.
- `trout lsp` and `trout mcp` start the [editor and coding agent servers](book/src/editor-and-agents.md) over standard input and output.

## Inspect the compiler offline (`trout describe`)

`trout describe [topic [item]] [--json]` reports compiler-owned language, type, diagnostic, and target reference data completely offline from any directory. It never reads `trout.toml`, `std/`, `PATH`, installed sysroots, caches, or external tools, never spawns subprocesses or makes network requests, and never writes to disk.

### Command boundary

| Command | Scope |
| --- | --- |
| `trout describe [topic [item]] [--json]` | Compiled-in compiler support, language syntax, primitive/built-in types, active diagnostics, and target profiles. Environment- and project-independent. |
| `trout doctor [--json]` | Local host environment probe (`clang`, `lld`, managed sysroots, runtime archives, Wasm runners). |
| `trout guide [topic] [--json]` | Narrative onboarding walkthroughs and conceptual guides. |
| `trout query <kind> --json` | Semantic analysis of a specific Trout project or file set. |

### Topics

- `trout describe [--json]` lists every registered reference topic.
- `trout describe features [--json]` reports compiler identity (`compiler.toolchain`, `compiler.version`, `compiler.kernel_version`) separately from supported `language_specs`, `advertised_topics`, audited `features` (`status`: `supported`, `restricted`, or `unsupported`; `maturity`: `stable`, `beta`, or `planned`; `restrictions`, `backends`, `targets`, `related_topics`, and `evidence`), and recognized `targets` (`pointer_bytes`, `c_long_bytes`, `stack_align`, `backends`, `object_emission`, `binary_linking`, `direct_execution`, `sim_test`, and `restrictions`).
- `trout describe features <id|triple> [--json]` looks up a single feature, explicit alias (such as `wasm` or `sim`), or target triple (such as `x86_64-pc-windows-msvc`).
- `trout describe syntax [item] [--json]` lists the 40 reserved keywords, contextual forms, Pratt operator precedence table, grammar constructs, and compiler-checked examples (for example `trout describe syntax match`, `trout describe syntax contracts`, `trout describe syntax +%`, or `trout describe syntax -- -`).
- `trout describe types [id] [--json]` reports built-in scalars, verification-only `int`/`real`, region-tagged views (`Str`, `Bytes`, `Slice`, `MutSlice`), `Option`/`Result`, pools, concurrency types, exact decimal bounds (including 128-bit extremes), and compiler-derived layouts across all target profiles.
- `trout describe diagnostics [code] [--json]` lists all active `E*`, `V*`, and `L*` diagnostic codes, retired exclusions, multi-variant meanings (such as `E0316`), conditional proof obligation verdicts (such as `V0104` proven vs refuted vs runtime trap), corrective guidance, and failing/fixed examples.
- `trout describe builtins [item] [--json]` lists audited public language builtins, compiler bit intrinsics (both method and `core::` spellings, such as `rotate_left` / `core::rotate_left` and `count_ones` / `core::count_ones`), pool/view primitives, verification-only intrinsics (`old`, `forall`, `exists`), and reviewed internal exclusion categories without publishing private ABI symbols.

### Exit codes and JSON schema evolution

- **Exit codes:** `0` on success (index, topic list, item lookup, or `--help`); `1` on any error (unknown flag, extra argument, unknown topic, unknown item, or ambiguous alias).
- **JSON contract (`--json`):** Always writes exactly one parseable UTF-8 JSON object to `stdout` and nothing to `stderr`, regardless of `--json` flag position.
  - Success envelope: `{ "schema_version": 1, "toolchain": "...", "kind": "index|topic|item|help", "topic": ... , "selector": ..., "results": { ... } }`.
  - Error envelope: `{ "schema_version": 1, "toolchain": "...", "error": { "code": "...", "message": "...", "topic": ..., "selector": ..., "available_topics": [...], "candidates": [...] } }`, where `error.code` is one of `unknown_flag`, `unexpected_argument`, `unknown_topic`, `unknown_item`, or `ambiguous_alias`.
- **Schema evolution:** Within `schema_version: 1`, existing envelope fields, error codes, and entry shapes remain stable; new topics or fields are additive only. Breaking structural changes require bumping `schema_version`.

### Copyable discovery and verification commands

```sh
# Discover topics and inspect compiler capabilities offline
trout describe --json
trout describe features --json
trout describe syntax match --json
trout describe syntax --json -- -
trout describe types i64 --json
trout describe diagnostics E0305 --json
trout describe diagnostics V0104 --json
trout describe builtins rotate_left --json
trout describe builtins core::rotate_left --json

# Run the offline CLI contract matrix and catalog drift check (or set TROUT_BIN)
cargo build --locked -p trout-cli
python3 ci/test_cli.py
python3 ci/check_describe_catalog.py
python3 -m unittest -v ci/test_describe_catalog.py
```

### Extending catalogs, exclusions, and snapshots

- **Adding compiler syntax, types, targets, diagnostics, or builtins:** Update the corresponding `crates/trout-cli/src/describe_*.rs` catalog alongside the compiler change; `ci/check_describe_catalog.py` compares live `trout describe --json` output directly against `ALL_KEYWORDS`, `bin_op_binding_power`, `TargetProfile::ALL`, `primitive_layout`, `ErrorKind::ALL`, non-test `E*/V*/L*` source emissions, and public builtins, and executes catalog examples.
- **Reviewing exclusions:** Retired diagnostic codes live in `RETIRED_DIAGNOSTIC_ALLOWLIST` (`ci/check_describe_catalog.py`) and `RETIRED_EXCLUSIONS` (`describe_diagnostics.rs`) with explicit reasons; internal runtime/stdlib bridges stay in `EXCLUDED_INTERNAL_CATEGORIES` (`describe_builtins.rs`) and must never publish private ABI symbols.
- **Updating JSON snapshots:** Additive v1 fields or new `describe_*` topics update only the new/changed keys in `ci/snapshots/cli.json` (never alter unrelated CLI schemas); verify with `python3 ci/test_cli.py` and `python3 ci/check_describe_catalog.py`.

## Editor and agent protocols

Run `trout lsp` or `trout mcp` directly with binary pipes. Protocol messages use
UTF-8. LSP counts body **bytes** in `Content-Length`, while MCP sends one JSON
object per line. Read stderr separately. Requests run synchronously. A late
cancellation notification is harmless, but cannot interrupt a running tool.
For orderly LSP shutdown, wait for the `shutdown` response and send `exit`.
Closing stdin ends either server.

LSP accepts absolute file URIs such as `file:///C:/Trout%20work/a%23b.tr`.
Windows also accepts `file://server/share/src/main.tr`. Escape literal percent
signs as `%25`. Encode each path component separately and leave separators
intact. MCP accepts these URIs or native paths for project inputs, files,
baselines and output. Native paths are literal. Existing file aliases in a
file list count once, with the first path retained for diagnostics.

LSP positions count UTF-16 code units from zero. A non-BMP scalar takes two
units. LF and CRLF each advance one line. For a CLI or MCP byte column, count
the UTF-16 units in the text before the indicated byte on that line. Subtract
one from one-based line numbers for LSP.

The nearest `trout.toml` selects the project. The server uses full document
sync. Saves and file renames refresh disk modules while preserving open
buffers. Closing a document drops its overlay. Use
`initializationOptions.target` to select a target or send
`workspace/didChangeConfiguration` with
`{"settings":{"trout":{"target":"x86_64-pc-windows-msvc"}}}` to recheck
open buffers. MCP reads the project from disk on each call.

To reproduce the native protocol checks, run `cargo build --locked -p trout-cli`
and `python3 -X utf8 ci/test_protocols.py` (use `python` on Windows). Set
`TROUT_BIN` to exercise an installed executable. The harness copies the
executable outside the checkout, uses isolated caches and records startup,
edit, query and resource samples in `target/protocols/results.json`.
Compare results only on matching hardware and builds.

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
