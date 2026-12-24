import { readFile } from "node:fs/promises";

if (process.argv.length !== 3) {
  console.error("Usage: node host.mjs <numbers.wasm>");
  process.exit(1);
}

function writeLine(data) {
  process.stdout.write(data);
  process.stdout.write("\n");
}

// Read memory inside each callback so a Wasm memory.grow cannot leave a stale view.
const trout = {
  print_i64(value) {
    writeLine(value.toString());
  },
  print_f64(value) {
    writeLine(value.toString());
  },
  print_str(ptr) {
    const memory = new Uint8Array(instance.exports.memory.buffer);
    const start = ptr >>> 0;
    const end = memory.indexOf(0, start);
    if (end < 0) throw new RangeError("Unterminated Trout string");
    writeLine(Buffer.from(memory.subarray(start, end)));
  },
  print_bytes(ptr, len) {
    const bytes = new Uint8Array(instance.exports.memory.buffer, ptr >>> 0, Number(len));
    writeLine(Buffer.from(bytes));
  },
};

const { instance } = await WebAssembly.instantiate(await readFile(process.argv[2]), { trout });
console.log(instance.exports.add(3n, 4n).toString());
instance.exports.main();
