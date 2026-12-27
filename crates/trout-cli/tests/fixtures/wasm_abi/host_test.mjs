import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";

if (process.argv.length !== 3) {
  console.error("Usage: node host_test.mjs <abi_probe.wasm>");
  process.exit(1);
}

// Documented ABI v1 constants (docs/design/wasm-host-abi.md)
const ABI_VERSION = 1n;
const WORD_BYTES = 8;
const SLICE_HEADER_BYTES = 16;

// FloatProbe field byte offsets (declaration order, 8-byte word slots)
const FP_FLAG = 0;
const FP_RATIO = 8;
const FP_TAG = 16;
const FLOAT_PROBE_BYTES = 24;

// FrameState field byte offsets (declaration order, 8-byte word slots)
const FS_ABI_VERSION = 0;
const FS_FRAME_NO = 8;
const FS_SCALE_Q64 = 16;
const FS_OVERFLOWS = 24;
const FS_LABEL_OFF = 32;
const FS_LABEL_LEN = 40;
const FRAME_STATE_BYTES = 48;

// FrameSummary field byte offsets (aggregate return via trailing out_ret)
const SUM_WRITTEN = 0;
const SUM_OVERFLOWS = 8;
const SUM_CHECKSUM = 16;
const FRAME_SUMMARY_BYTES = 24;

class HostArena {
  constructor(memory, initialPages = 2) {
    this.memory = memory;
    this.base = memory.grow(initialPages) * 65536;
    this.cursor = this.base;
    this.limit = memory.buffer.byteLength;
  }

  view() {
    return new DataView(this.memory.buffer);
  }

  bytes() {
    return new Uint8Array(this.memory.buffer);
  }

  alloc(bytes, align = 8) {
    const start = (this.cursor + (align - 1)) & ~(align - 1);
    const end = start + bytes;
    if (end > this.limit) {
      const neededPages = Math.ceil((end - this.limit) / 65536);
      this.memory.grow(neededPages);
      this.limit = this.memory.buffer.byteLength;
    }
    this.cursor = end;
    return start;
  }

  writeSliceHeader(hdrOff, dataPtr, elemLen) {
    const dv = this.view();
    dv.setUint32(hdrOff, dataPtr >>> 0, true);
    dv.setUint32(hdrOff + 4, 0, true);
    dv.setBigInt64(hdrOff + 8, BigInt(elemLen), true);
  }
}

const wasmBytes = await readFile(process.argv[2]);
const mod = await WebAssembly.compile(wasmBytes);

// 1. Pure module must have zero Wasm imports.
const imports = WebAssembly.Module.imports(mod);
assert.equal(imports.length, 0, `expected 0 Wasm imports, got ${JSON.stringify(imports)}`);

const instance = await WebAssembly.instantiate(mod, {});
const exports = instance.exports;
assert.ok(exports.memory instanceof WebAssembly.Memory, "missing exported memory");

// 2. Startup ABI version check.
assert.equal(exports.abi_version(), ABI_VERSION, "ABI version mismatch");

// 3. C1 (#185) regression check inside freestanding Wasm.
assert.equal(exports.c1_regression(5n), 5n, "C1 regression failed: let b = a\\n-1 must leave b == 5");
assert.equal(exports.c1_tail(5n), -1n, "C1 tail expression failed");

// 4. Allocate host arena strictly above Wasm stack & static data via memory.grow().
const arena = new HostArena(exports.memory, 2);
assert.ok(arena.base >= 1048576, `host arena base ${arena.base} must sit above 1 MiB stack`);

// 4a. Struct bool + f32 low-32-bit word-slot layout round-trip.
const floatProbeOff = arena.alloc(FLOAT_PROBE_BYTES);
{
  const dv = arena.view();
  dv.setBigInt64(floatProbeOff + FP_FLAG, 1n, true);
  dv.setFloat32(floatProbeOff + FP_RATIO, 1.25, true);
  dv.setUint32(floatProbeOff + FP_RATIO + 4, 0, true);
  dv.setBigInt64(floatProbeOff + FP_TAG, 42n, true);

  assert.equal(exports.probe_float_struct(floatProbeOff), 0n);

  const after = arena.view();
  assert.equal(after.getBigInt64(floatProbeOff + FP_FLAG, true), 0n);
  assert.ok(Math.abs(after.getFloat32(floatProbeOff + FP_RATIO, true) - 2.5) < 1e-6);
  assert.equal(after.getBigInt64(floatProbeOff + FP_TAG, true), 99n);
}

const stateOff = arena.alloc(FRAME_STATE_BYTES);
const colHdrOff = arena.alloc(SLICE_HEADER_BYTES);
const colDataOff = arena.alloc(2 * WORD_BYTES);
const textHdrOff = arena.alloc(SLICE_HEADER_BYTES);
const textData = new TextEncoder().encode("hello-trout-ui");
const textDataOff = arena.alloc(textData.length, 8);
arena.bytes().set(textData, textDataOff);

arena.writeSliceHeader(colHdrOff, colDataOff, 2);
arena.writeSliceHeader(textHdrOff, textDataOff, textData.length);

// 4b. Negative startup handshake: wrong ABI version must fail loudly.
{
  const dv = arena.view();
  dv.setBigInt64(stateOff + FS_ABI_VERSION, 99n, true);
  assert.equal(exports.abi_handshake(stateOff, colHdrOff, textHdrOff), -1n);
}

// 4c. Positive startup handshake verifying FrameState, mut Slice[i64], and packed Bytes.
{
  const dv = arena.view();
  dv.setBigInt64(stateOff + FS_ABI_VERSION, ABI_VERSION, true);
  dv.setBigInt64(stateOff + FS_FRAME_NO, 7n, true);
  dv.setBigInt64(stateOff + FS_SCALE_Q64, 96n, true); // 1.5x in 1/64 pt
  dv.setBigInt64(stateOff + FS_OVERFLOWS, 0n, true);
  dv.setBigInt64(stateOff + FS_LABEL_OFF, 6n, true); // "trout"
  dv.setBigInt64(stateOff + FS_LABEL_LEN, 5n, true);
  dv.setBigInt64(colDataOff, 1234567890123n, true);
  dv.setBigInt64(colDataOff + WORD_BYTES, 0n, true);

  const status = exports.abi_handshake(stateOff, colHdrOff, textHdrOff);
  assert.equal(status, 0n, `abi_handshake failed with status ${status}`);

  const after = arena.view();
  assert.equal(after.getBigInt64(stateOff + FS_FRAME_NO, true), 8n);

  const expectedByteSum = BigInt(
    Array.from(new TextEncoder().encode("trout")).reduce((acc, b) => acc + b, 0)
  );
  assert.equal(after.getBigInt64(colDataOff, true), expectedByteSum);
  assert.equal(after.getBigInt64(colDataOff + WORD_BYTES, true), BigInt(textData.length));
}

// 4d. Aggregate return via trailing out_ret pointer (`make_summary -> FrameSummary`).
const summaryOff = arena.alloc(FRAME_SUMMARY_BYTES);
{
  exports.make_summary(11n, 2n, 777n, summaryOff);
  const dv = arena.view();
  assert.equal(dv.getBigInt64(summaryOff + SUM_WRITTEN, true), 11n);
  assert.equal(dv.getBigInt64(summaryOff + SUM_OVERFLOWS, true), 2n);
  assert.equal(dv.getBigInt64(summaryOff + SUM_CHECKSUM, true), 777n);
}

// 5. Cross-call columnar state, non-trapping overflow, memory.grow() detachment,
//    and integer-offset relocation invariant.
const parentHdrOff = arena.alloc(SLICE_HEADER_BYTES);
const widthHdrOff = arena.alloc(SLICE_HEADER_BYTES);

const cap = 4;
const parentDataOff = arena.alloc(cap * WORD_BYTES);
const widthDataOff = arena.alloc(cap * WORD_BYTES);
arena.writeSliceHeader(parentHdrOff, parentDataOff, cap);
arena.writeSliceHeader(widthHdrOff, widthDataOff, cap);

// Frame 1: fits inside cap=4
const csum1 = exports.step_frame(stateOff, summaryOff, parentHdrOff, widthHdrOff, textHdrOff, 3n);
{
  const dv = arena.view();
  assert.equal(dv.getBigInt64(summaryOff + SUM_WRITTEN, true), 3n);
  assert.equal(dv.getBigInt64(summaryOff + SUM_OVERFLOWS, true), 0n);
  assert.equal(dv.getBigInt64(summaryOff + SUM_CHECKSUM, true), csum1);
  assert.equal(dv.getBigInt64(stateOff + FS_FRAME_NO, true), 9n);
  assert.equal(dv.getBigInt64(parentDataOff, true), -1n);
  assert.equal(dv.getBigInt64(parentDataOff + WORD_BYTES, true), 0n);
  assert.equal(dv.getBigInt64(parentDataOff + 2 * WORD_BYTES, true), 1n);
  assert.equal(dv.getBigInt64(widthDataOff, true), 96n);
  assert.equal(dv.getBigInt64(widthDataOff + WORD_BYTES, true), 192n);
  assert.equal(dv.getBigInt64(widthDataOff + 2 * WORD_BYTES, true), 288n);
}

// Frame 2: overflow (request 10 nodes with cap=4) must NOT trap.
exports.step_frame(stateOff, summaryOff, parentHdrOff, widthHdrOff, textHdrOff, 10n);
{
  const dv = arena.view();
  assert.equal(dv.getBigInt64(summaryOff + SUM_WRITTEN, true), 4n);
  assert.equal(dv.getBigInt64(summaryOff + SUM_OVERFLOWS, true), 6n);
  assert.equal(dv.getBigInt64(stateOff + FS_OVERFLOWS, true), 6n);
  assert.equal(dv.getBigInt64(stateOff + FS_FRAME_NO, true), 10n);
}

// Grow linear memory and relocate FrameState, text bytes, and columns to the new page.
// Verify old TypedArray views detach and integer offsets (label_off, label_len, parent indices) stay valid.
const staleView = new BigInt64Array(exports.memory.buffer, widthDataOff, cap);
const grownBase = exports.memory.grow(2) * 65536;
arena.limit = exports.memory.buffer.byteLength;
assert.equal(staleView.byteLength, 0, "expected pre-grow TypedArray view to detach");

const newStateOff = grownBase;
const newSummaryOff = grownBase + 64;
const newParentHdrOff = grownBase + 96;
const newWidthHdrOff = grownBase + 112;
const newTextHdrOff = grownBase + 128;
const newTextDataOff = grownBase + 144;
const newCap = 16;
const newParentDataOff = grownBase + 256;
const newWidthDataOff = grownBase + 256 + newCap * WORD_BYTES;

{
  const mem = arena.bytes();
  mem.copyWithin(newStateOff, stateOff, stateOff + FRAME_STATE_BYTES);
  mem.copyWithin(newTextDataOff, textDataOff, textDataOff + textData.length);
  // Poison old locations to prove nothing reads stale addresses.
  mem.fill(0xaa, stateOff, stateOff + FRAME_STATE_BYTES);
  mem.fill(0xbb, textDataOff, textDataOff + textData.length);
}

arena.writeSliceHeader(newParentHdrOff, newParentDataOff, newCap);
arena.writeSliceHeader(newWidthHdrOff, newWidthDataOff, newCap);
arena.writeSliceHeader(newTextHdrOff, newTextDataOff, textData.length);

// Frame 3: re-run 10 nodes in the grown & relocated arena.
const csum3 = exports.step_frame(
  newStateOff,
  newSummaryOff,
  newParentHdrOff,
  newWidthHdrOff,
  newTextHdrOff,
  10n
);
{
  const dv = arena.view();
  assert.equal(dv.getBigInt64(newSummaryOff + SUM_WRITTEN, true), 10n);
  assert.equal(dv.getBigInt64(newSummaryOff + SUM_OVERFLOWS, true), 0n);
  assert.equal(dv.getBigInt64(newStateOff + FS_OVERFLOWS, true), 0n);
  assert.equal(dv.getBigInt64(newStateOff + FS_FRAME_NO, true), 11n);

  let expectedChecksum = BigInt("t".charCodeAt(0)); // text[label_off=6] == 't'
  for (let i = 0; i < 10; i++) {
    const parent = dv.getBigInt64(newParentDataOff + i * WORD_BYTES, true);
    const width = dv.getBigInt64(newWidthDataOff + i * WORD_BYTES, true);
    assert.equal(parent, BigInt(i - 1), `parent[${i}] mismatch`);
    assert.equal(width, 96n * BigInt(i + 1), `width[${i}] mismatch`);
    expectedChecksum += width + parent;
  }
  assert.equal(csum3, expectedChecksum);
  assert.equal(dv.getBigInt64(newSummaryOff + SUM_CHECKSUM, true), expectedChecksum);
}

console.log("wasm_host_abi: ok");
