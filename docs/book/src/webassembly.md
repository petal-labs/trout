# Running Trout on WebAssembly

A freestanding module exports functions to its host. A WASI command starts at `main`. Both use the same Trout source and verification rules. Run this chapter's commands from the root of a checkout with a development build of Trout, a Clang with `wasm32` support, and a WebAssembly linker. [Toolchain setup](https://github.com/petal-labs/trout/blob/main/docs/cli.md#webassembly)

In [examples/wasm/numbers.tr](https://github.com/petal-labs/trout/blob/main/examples/wasm/numbers.tr), addition wraps at the signed 64-bit boundary. JavaScript can call `add` directly or invoke `main` to print a result.

```trout
pub fn add(a: i64, b: i64) -> i64 {
    a +% b
}

@test
fn addition_wraps() {
    assert_eq(add(i64::MAX, 1), i64::MIN)
}

fn main() ! IO {
    println(add(20, 22))
}
```

## Call a function from Node.js

Build the freestanding module and run the included Node.js host. This program can link without a sysroot or runtime archive.

```sh
mkdir -p target
trout build --bin --target wasm32-unknown-unknown -o target/numbers.wasm examples/wasm/numbers.tr
node examples/wasm/host.mjs target/numbers.wasm
```

The host prints `7` when it adds two JavaScript `BigInt` arguments. It prints `42` when Trout's `main` calls the imported `trout.print_i64` callback. Here is all the JavaScript this particular module needs.

```js
import { readFile } from "node:fs/promises";

const moduleBytes = await readFile("target/numbers.wasm");
const { instance } = await WebAssembly.instantiate(moduleBytes, {
  trout: { print_i64: value => console.log(value.toString()) },
});
console.log(instance.exports.add(3n, 4n).toString());
instance.exports.main();
```

The complete host also shows how to print floats, read a NUL-terminated string, and copy a byte slice by length so embedded zeros survive. It reads the exported `memory` inside each callback so the view follows memory growth. Each host chooses how to display numbers. Trout's built-in Node runner uses six significant digits for floats. A freestanding library containing only `add` can omit `main` and instantiate with an empty import object. [Complete Node.js host](https://github.com/petal-labs/trout/blob/main/examples/wasm/host.mjs)

You can call the same exports in a browser. Open the example page and select the `target/numbers.wasm` you just built. The page uses `File.arrayBuffer()` to read the module and displays the return value and printed output. [Run the browser example](https://github.com/petal-labs/trout/tree/main/examples/wasm#call-trout-from-nodejs-or-a-browser) · [Freestanding WebAssembly Host ABI](https://github.com/petal-labs/trout/blob/main/docs/design/wasm-host-abi.md)

## Run the same source with WASI

Install the WASI runtime bundle, then run the same source as a command. Wasmtime enters through WASI's `_start`, which calls Trout's `main`. The only output is `42`. [WASI bundle installation](https://github.com/petal-labs/trout/blob/main/docs/cli.md#wasm-runtime-setup)

```sh
mkdir -p target
trout build --bin --target wasm32-wasip1 -o target/numbers-wasi.wasm examples/wasm/numbers.tr
wasmtime run target/numbers-wasi.wasm
```

Use `trout run --target wasm32-wasip1 examples/wasm/numbers.tr` to build and run in one step. For a command that takes file arguments, Wasmtime accepts a directory grant before the module path and guest arguments after it. The `tjson` example uses `--dir=sample` to read its logs. For a project with `@sim_test` cases, `trout test --target wasm32-wasip1 --seed 42 --trace` replays them under WASI. [Read files with tjson](https://github.com/petal-labs/trout/tree/main/examples/apps/tjson#run-with-wasi) · [Replay sim_client](https://github.com/petal-labs/trout/tree/main/examples/apps/sim_client#replay-with-wasi)
