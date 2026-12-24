# WebAssembly examples

Build the same [Trout source](numbers.tr) as a module you call from JavaScript or as a WASI Preview 1 command. Run the commands from the root of a Trout checkout with the development CLI on your `PATH`. Both targets need Clang with `wasm32` support and a WebAssembly linker. [Build Trout from source](../../CONTRIBUTING.md#build-from-source) · [Check your toolchain and install a WASI bundle](../../docs/cli.md#webassembly)

## Call Trout from Node.js or a browser

Build the freestanding module without a sysroot or runtime archive, then call it from Node.js.

```sh
mkdir -p target
trout build --bin --target wasm32-unknown-unknown -o target/numbers.wasm examples/wasm/numbers.tr
node examples/wasm/host.mjs target/numbers.wasm
```

The [Node host](host.mjs) calls `add(3n, 4n)` and prints its return value. It then calls Trout's `main`, which sends the sum of 20 and 22 to the host's `trout.print_i64` callback.

```text
7
42
```

To run the same binary in a browser, open [browser.html](browser.html) from your checkout or serve the page locally with Python.

```sh
python3 -m http.server 8000 --bind 127.0.0.1 --directory examples/wasm
```

If using the server, visit `http://127.0.0.1:8000/browser.html`. Select `target/numbers.wasm` in the file picker. The page reads the module locally and displays `add(3, 4) = 7` and `main printed 42`.

## Run Trout as a WASI command

Install the WASI bundle once, then build and run with Wasmtime. The command starts at Trout's `main` and prints `42`.

```sh
mkdir -p target
trout build --bin --target wasm32-wasip1 -o target/numbers-wasi.wasm examples/wasm/numbers.tr
wasmtime run target/numbers-wasi.wasm
```

To build and run in one step, use `trout run --target wasm32-wasip1 examples/wasm/numbers.tr`.

The source also includes a test for the signed 64-bit boundary. It checks that adding one to `i64::MAX` wraps to `i64::MIN` on both targets.

```sh
trout test --target wasm32-unknown-unknown examples/wasm/numbers.tr
trout test --target wasm32-wasip1 examples/wasm/numbers.tr
```

| To try | Example |
| --- | --- |
| Pass arguments and read a JSONL file | [tjson](../apps/tjson/README.md#run-with-wasi) |
| Search a directory tree | [tgrep](../apps/tgrep/README.md#run-with-wasi) |
| Transform a PPM image | [imgfilter](../apps/imgfilter/README.md#run-with-wasi) |
| Replay a network failure with a fixed seed | [sim_client](../apps/sim_client/README.md#replay-with-wasi) |
