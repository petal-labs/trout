# Running Trout on WebAssembly

A freestanding module exports functions to its host. A WASI command starts at `main`. Both use the same Trout source and verification rules.

Save this example as `numbers.tr`. Its addition wraps at the signed 64-bit boundary. JavaScript can call `add` directly or invoke `main` to print a result.

```trout
pub fn add(a: i64, b: i64) -> i64 {
    a +% b
}

fn main() ! IO {
    println(add(20, 22))
}
```

## Call a function from Node.js

Build the freestanding module, then save the JavaScript below as `host.mjs` in the same directory.

```sh
trout build --bin --target wasm32-unknown-unknown -o numbers.wasm numbers.tr
node host.mjs
```

```js
import { readFile } from "node:fs/promises";

let instance;
const bytes = () => new Uint8Array(instance.exports.memory.buffer);
const line = data => {
  process.stdout.write(data);
  process.stdout.write("\n");
};
const trout = {
  print_i64: value => line(value.toString()),
  print_f64: value => line(value.toString()),
  print_str(ptr) {
    const memory = bytes();
    const start = ptr >>> 0;
    const end = memory.indexOf(0, start);
    if (end < 0) throw new RangeError("Unterminated Trout string");
    line(memory.subarray(start, end));
  },
  print_bytes(ptr, len) {
    line(new Uint8Array(instance.exports.memory.buffer, ptr >>> 0, Number(len)));
  },
};

({ instance } = await WebAssembly.instantiate(await readFile("numbers.wasm"), { trout }));
console.log(instance.exports.add(3n, 4n).toString());
instance.exports.main();
```

This prints `7` and `42` on separate lines. Each host callback chooses how to display its argument. Trout's built-in Node runner uses six significant digits for floats. Construct memory views when a callback runs so they see the current buffer after memory growth. A freestanding library containing only `add` can instantiate with an empty import object.

## Run the same source with WASI

After installing the WASI runtime bundle, use either the linked command directly or the Trout runner.

```sh
trout build --bin --target wasm32-wasip1 -o numbers-wasi.wasm numbers.tr
wasmtime run --dir=. numbers-wasi.wasm
trout run --target wasm32-wasip1 numbers.tr
```

`--dir=.` makes the current directory available to the guest. Use `trout test --target wasm32-wasip1 --seed 77 --trace` on projects with `@sim_test` cases. [Runtime bundle installation and runner selection](../../cli.md#webassembly)
