#!/usr/bin/env node
// Freestanding Wasm ABI v1 host verification + 1,000-node & 10,000-node performance benchmark
// for `packages/trout-ui` (Phase 1, #195).
//
// Usage:
//   node benchmarks/ui_core_bench/bench_wasm.mjs <path-to-trout-ui-core.wasm> [--enforce-budgets]
import fs from "node:fs";
import zlib from "node:zlib";
import { performance } from "node:perf_hooks";

const wasmPath = process.argv[2];
if (!wasmPath) {
  console.error("usage: bench_wasm.mjs <core.wasm> [--enforce-budgets]");
  process.exit(2);
}
const enforceBudgets = process.argv.includes("--enforce-budgets");

// ABI v1 field indices in `FrameHeader` (34 x 8-byte little-endian i64 slots = 272 bytes).
const HDR = {
  abi_version: 0,
  viewport_w_q64: 1,
  viewport_h_q64: 2,
  scale_q64: 3,
  safe_top_q64: 4,
  safe_right_q64: 5,
  safe_bottom_q64: 6,
  safe_left_q64: 7,
  density_q64: 8,
  cell_w_q64: 9,
  cell_h_q64: 10,
  pointer_id: 11,
  pointer_kind: 12,
  pointer_phase: 13,
  pointer_x_q64: 14,
  pointer_y_q64: 15,
  pointer_buttons: 16,
  wheel_dx_q64: 17,
  wheel_dy_q64: 18,
  lifecycle_event: 19,
  frame_no: 20,
  frame_kind: 21,
  step_status: 22,
  node_count: 23,
  text_run_count: 24,
  text_round: 25,
  draw_cmd_count: 26,
  text_bytes_len: 27,
  overflow_nodes: 28,
  overflow_cmds: 29,
  overflow_text: 30,
  duplicate_key_node: 31,
  unclosed_containers: 32,
  unlabelled_interactive: 33,
};
const HDR_WORDS = 34;

// ABI v1 slice field order in `FrameCols` (51 x 16-byte slice headers = 816 bytes).
const COL_FIELDS = [
  "parent",
  "prev",
  "kind",
  "w_mode",
  "h_mode",
  "align_main",
  "align_cross",
  "wrap_flag",
  "clip_flag",
  "key_id",
  "msg_idx",
  "spec_w",
  "spec_h",
  "min_w",
  "max_w",
  "min_h",
  "max_h",
  "pad_l",
  "pad_r",
  "pad_t",
  "pad_b",
  "gap",
  "aux0",
  "aux1",
  "bg_rgba",
  "border_rgba",
  "border_w",
  "radius",
  "fg_rgba",
  "font_q64",
  "text_w",
  "text_h",
  "text_max_w",
  "meas_w",
  "meas_h",
  "out_x",
  "out_y",
  "out_w",
  "out_h",
  "work0",
  "work1",
  "work2",
  "work3",
  "clip_x0",
  "clip_y0",
  "clip_x1",
  "clip_y1",
  "clip_stack",
  "text_runs",
  "draw_cmds",
  "text_bytes",
];
const COL_INDEX = Object.fromEntries(COL_FIELDS.map((name, idx) => [name, idx]));

const Q64 = 64n;
const pt = (n) => BigInt(n) * Q64;

const KIND_ROW = 1n;
const KIND_SCROLL = 4n;
const KIND_BOX = 6n;
const KIND_TEXT = 7n;

const SIZE_HUG = 0n;
const SIZE_FIXED = 1n;
const SIZE_FILL = 2n;

const ALIGN_START = 0n;
const ALIGN_CENTER = 1n;

const FRAME_IDLE = 0n;
const FRAME_PAINT = 1n;
const FRAME_RELAYOUT = 2n;

const STEP_DONE = 0n;
const STEP_NEEDS_TEXT = 1n;

const POINTER_TOUCH = 1n;
const LIFECYCLE_NONE = 0n;
const LIFECYCLE_RESUME = 3n;

const DRAW_CMD_STRIDE = 12;
const TEXT_RUN_STRIDE = 6;
const CMD_CLIP_PUSH = 3n;
const CMD_CLIP_POP = 4n;

function assert(cond, msg) {
  if (!cond) {
    throw new Error(`ASSERTION FAILED: ${msg}`);
  }
}

class HostArena {
  constructor(memory, initialPages = 64) {
    this.memory = memory;
    this.base = memory.grow(initialPages) * 65536;
    this.cursor = this.base;
    this.limit = memory.buffer.byteLength;
    this._view = new DataView(this.memory.buffer);
  }

  view() {
    if (this._view.buffer !== this.memory.buffer) {
      this._view = new DataView(this.memory.buffer);
    }
    return this._view;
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

  setI64(structPtr, wordIdx, val) {
    this.view().setBigInt64(structPtr + wordIdx * 8, BigInt(val), true);
  }

  getI64(structPtr, wordIdx) {
    return this.view().getBigInt64(structPtr + wordIdx * 8, true);
  }
}

function allocFrameBuffers(arena, nodeCap, cmdCap, textBytesCap) {
  const hdrPtr = arena.alloc(HDR_WORDS * 8, 8);
  const colsPtr = arena.alloc(COL_FIELDS.length * 16, 8);
  const ptrs = {};

  for (const name of COL_FIELDS) {
    let elemCount = nodeCap;
    let byteSize = nodeCap * 8;
    if (name === "clip_stack") {
      elemCount = 64;
      byteSize = 64 * 8;
    } else if (name === "text_runs") {
      elemCount = nodeCap * TEXT_RUN_STRIDE;
      byteSize = elemCount * 8;
    } else if (name === "draw_cmds") {
      elemCount = cmdCap * DRAW_CMD_STRIDE;
      byteSize = elemCount * 8;
    } else if (name === "text_bytes") {
      elemCount = textBytesCap;
      byteSize = textBytesCap;
    }
    const dataPtr = arena.alloc(byteSize, 8);
    ptrs[name] = { ptr: dataPtr, len: elemCount };
    arena.writeSliceHeader(colsPtr + COL_INDEX[name] * 16, dataPtr, elemCount);
  }

  // Zero header
  for (let i = 0; i < HDR_WORDS; i++) {
    arena.setI64(hdrPtr, i, 0n);
  }
  arena.setI64(hdrPtr, HDR.abi_version, 1n);
  arena.setI64(hdrPtr, HDR.viewport_w_q64, pt(1280));
  arena.setI64(hdrPtr, HDR.viewport_h_q64, pt(720));
  arena.setI64(hdrPtr, HDR.scale_q64, Q64);
  arena.setI64(hdrPtr, HDR.density_q64, Q64);
  arena.setI64(hdrPtr, HDR.cell_w_q64, pt(8));
  arena.setI64(hdrPtr, HDR.cell_h_q64, pt(16));
  arena.setI64(hdrPtr, HDR.frame_kind, FRAME_RELAYOUT);
  arena.setI64(hdrPtr, HDR.duplicate_key_node, -1n);

  return { hdrPtr, colsPtr, ptrs };
}

// Populates a realistic scrollable UI list: 1 root scroll container + `rows` rows x 5 nodes/row
// (row container + status dot + title text + badge box + bar box) = 1 + 5*rows nodes.
function populateScrollList(arena, buf, rows, scrollYPt = 640) {
  const { hdrPtr, ptrs } = buf;
  const nodeCount = 1 + rows * 5;
  const dv = arena.view();

  const writeCol = (name, idx, val) => {
    dv.setBigInt64(ptrs[name].ptr + idx * 8, val, true);
  };

  // Write a shared sample label "Row Item" into text_bytes[0..8]
  const label = Buffer.from("Row Item", "utf8");
  new Uint8Array(arena.memory.buffer, ptrs.text_bytes.ptr, label.length).set(label);

  // Zero all node columns first
  for (const name of COL_FIELDS) {
    if (name === "clip_stack" || name === "text_runs" || name === "draw_cmds" || name === "text_bytes") {
      continue;
    }
    new BigInt64Array(arena.memory.buffer, ptrs[name].ptr, nodeCount).fill(0n);
  }

  // Node 0: root scroll container filling 1280 x 720 viewport
  writeCol("parent", 0, -1n);
  writeCol("prev", 0, -1n);
  writeCol("kind", 0, KIND_SCROLL);
  writeCol("w_mode", 0, SIZE_FILL);
  writeCol("h_mode", 0, SIZE_FILL);
  writeCol("clip_flag", 0, 1n);
  writeCol("pad_l", 0, pt(16));
  writeCol("pad_r", 0, pt(16));
  writeCol("pad_t", 0, pt(16));
  writeCol("pad_b", 0, pt(16));
  writeCol("gap", 0, pt(4));
  writeCol("aux0", 0, 0n);
  writeCol("aux1", 0, pt(scrollYPt));
  writeCol("bg_rgba", 0, 0x0d1117ffn);
  writeCol("msg_idx", 0, -1n);
  writeCol("text_w", 0, -1n);
  writeCol("text_h", 0, -1n);
  writeCol("text_max_w", 0, -1n);

  let prevRow = -1n;
  for (let r = 0; r < rows; r++) {
    const rowIdx = 1 + r * 5;
    const dotIdx = rowIdx + 1;
    const txtIdx = rowIdx + 2;
    const badgeIdx = rowIdx + 3;
    const barIdx = rowIdx + 4;

    // Row container
    writeCol("parent", rowIdx, 0n);
    writeCol("prev", rowIdx, prevRow);
    writeCol("kind", rowIdx, KIND_ROW);
    writeCol("w_mode", rowIdx, SIZE_FILL);
    writeCol("h_mode", rowIdx, SIZE_FIXED);
    writeCol("spec_h", rowIdx, pt(28));
    writeCol("align_main", rowIdx, ALIGN_START);
    writeCol("align_cross", rowIdx, ALIGN_CENTER);
    writeCol("pad_l", rowIdx, pt(10));
    writeCol("pad_r", rowIdx, pt(10));
    writeCol("gap", rowIdx, pt(8));
    writeCol("bg_rgba", rowIdx, (r & 1) === 0 ? 0x161b22ffn : 0x1c2128ffn);
    writeCol("border_rgba", rowIdx, 0x30363dffn);
    writeCol("border_w", rowIdx, Q64);
    writeCol("radius", rowIdx, pt(6));
    writeCol("key_id", rowIdx, BigInt(rowIdx + 1));
    writeCol("msg_idx", rowIdx, BigInt(r));
    prevRow = BigInt(rowIdx);

    // Child 0: status dot (fixed 12x12)
    writeCol("parent", dotIdx, BigInt(rowIdx));
    writeCol("prev", dotIdx, -1n);
    writeCol("kind", dotIdx, KIND_BOX);
    writeCol("w_mode", dotIdx, SIZE_FIXED);
    writeCol("h_mode", dotIdx, SIZE_FIXED);
    writeCol("spec_w", dotIdx, pt(12));
    writeCol("spec_h", dotIdx, pt(12));
    writeCol("bg_rgba", dotIdx, 0x238636ffn);
    writeCol("radius", dotIdx, pt(6));
    writeCol("key_id", dotIdx, BigInt(dotIdx + 1));
    writeCol("msg_idx", dotIdx, -1n);

    // Child 1: text label (fill width, unmeasured initially to test NeedsText round!)
    writeCol("parent", txtIdx, BigInt(rowIdx));
    writeCol("prev", txtIdx, BigInt(dotIdx));
    writeCol("kind", txtIdx, KIND_TEXT);
    writeCol("w_mode", txtIdx, SIZE_FILL);
    writeCol("h_mode", txtIdx, SIZE_HUG);
    writeCol("aux0", txtIdx, 0n);
    writeCol("aux1", txtIdx, BigInt(label.length));
    writeCol("fg_rgba", txtIdx, 0xe6edf3ffn);
    writeCol("font_q64", txtIdx, pt(14));
    writeCol("text_w", txtIdx, -1n);
    writeCol("text_h", txtIdx, -1n);
    writeCol("text_max_w", txtIdx, -1n);
    writeCol("key_id", txtIdx, BigInt(txtIdx + 1));
    writeCol("msg_idx", txtIdx, -1n);

    // Child 2: badge box (fixed 64x18)
    writeCol("parent", badgeIdx, BigInt(rowIdx));
    writeCol("prev", badgeIdx, BigInt(txtIdx));
    writeCol("kind", badgeIdx, KIND_BOX);
    writeCol("w_mode", badgeIdx, SIZE_FIXED);
    writeCol("h_mode", badgeIdx, SIZE_FIXED);
    writeCol("spec_w", badgeIdx, pt(64));
    writeCol("spec_h", badgeIdx, pt(18));
    writeCol("bg_rgba", badgeIdx, 0x21262dffn);
    writeCol("border_rgba", badgeIdx, 0x388bfd88n);
    writeCol("border_w", badgeIdx, Q64);
    writeCol("radius", badgeIdx, pt(9));
    writeCol("key_id", badgeIdx, BigInt(badgeIdx + 1));
    writeCol("msg_idx", badgeIdx, -1n);

    // Child 3: progress bar (fixed 80x8)
    writeCol("parent", barIdx, BigInt(rowIdx));
    writeCol("prev", barIdx, BigInt(badgeIdx));
    writeCol("kind", barIdx, KIND_BOX);
    writeCol("w_mode", barIdx, SIZE_FIXED);
    writeCol("h_mode", barIdx, SIZE_FIXED);
    writeCol("spec_w", barIdx, pt(80));
    writeCol("spec_h", barIdx, pt(8));
    writeCol("bg_rgba", barIdx, 0x3fb950ffn);
    writeCol("radius", barIdx, pt(4));
    writeCol("key_id", barIdx, BigInt(barIdx + 1));
    writeCol("msg_idx", barIdx, -1n);
  }

  arena.setI64(hdrPtr, HDR.node_count, BigInt(nodeCount));
  arena.setI64(hdrPtr, HDR.text_bytes_len, BigInt(label.length));
  arena.setI64(hdrPtr, HDR.text_round, 0n);
  arena.setI64(hdrPtr, HDR.frame_kind, FRAME_RELAYOUT);
  return nodeCount;
}

function fulfillHostTextRuns(arena, buf) {
  const { hdrPtr, ptrs } = buf;
  const runCount = Number(arena.getI64(hdrPtr, HDR.text_run_count));
  const dv = arena.view();
  for (let r = 0; r < runCount; r++) {
    const base = ptrs.text_runs.ptr + r * TEXT_RUN_STRIDE * 8;
    const nodeIdx = Number(dv.getBigInt64(base, true));
    const len = dv.getBigInt64(base + 16, true);
    dv.setBigInt64(ptrs.text_w.ptr + nodeIdx * 8, len * pt(8), true);
    dv.setBigInt64(ptrs.text_h.ptr + nodeIdx * 8, pt(16), true);
  }
  return runCount;
}

function percentile(sorted, p) {
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil(sorted.length * p) - 1));
  return sorted[idx];
}

function benchmarkTree(exports, arena, rows, warmupIters, measureIters) {
  const nodeCap = 1 + rows * 5;
  const cmdCap = 2048;
  const buf = allocFrameBuffers(arena, nodeCap, cmdCap, 256);
  const nodeCount = populateScrollList(arena, buf, rows, 640);

  // Initial NeedsText handshake
  const st1 = exports.step_frame(buf.hdrPtr, buf.colsPtr);
  assert(st1 === STEP_NEEDS_TEXT, `expected STEP_NEEDS_TEXT on initial frame, got ${st1}`);
  const filled = fulfillHostTextRuns(arena, buf);
  assert(filled === rows, `expected ${rows} text runs, got ${filled}`);

  const st2 = exports.step_frame(buf.hdrPtr, buf.colsPtr);
  assert(st2 === STEP_DONE, `expected STEP_DONE after text measurement, got ${st2}`);

  const cmdCount = Number(arena.getI64(buf.hdrPtr, HDR.draw_cmd_count));
  const overflows = arena.getI64(buf.hdrPtr, HDR.overflow_cmds);
  assert(overflows === 0n, `unexpected draw_cmd overflow: ${overflows}`);
  assert(cmdCount > 20 && cmdCount < 400, `expected culled visible cmds (~100-250), got ${cmdCount}`);

  // Verify balanced CMD_CLIP_PUSH / CMD_CLIP_POP
  let pushes = 0;
  let pops = 0;
  const dv = arena.view();
  for (let ci = 0; ci < cmdCount; ci++) {
    const op = dv.getBigInt64(buf.ptrs.draw_cmds.ptr + ci * DRAW_CMD_STRIDE * 8, true);
    if (op === CMD_CLIP_PUSH) pushes++;
    if (op === CMD_CLIP_POP) pops++;
  }
  assert(pushes === 1 && pops === 1, `expected 1 balanced clip pair, got push=${pushes} pop=${pops}`);

  // Warm up until both warmupIters and >= 150ms have elapsed so V8's background
  // Liftoff -> TurboFan Wasm tier-up completes cleanly before timed sampling starts.
  const warmStart = performance.now();
  for (let i = 0; i < warmupIters || performance.now() - warmStart < 150; i++) {
    arena.setI64(buf.hdrPtr, HDR.frame_kind, FRAME_RELAYOUT);
    const s = exports.step_frame(buf.hdrPtr, buf.colsPtr);
    assert(s === STEP_DONE, `warmup step failed: ${s}`);
  }

  // Measure across 3 independent rounds and take median p50/p99 to filter single VM
  // scheduler preemption spikes while preserving true single-frame wall-clock budgets.
  const measureKind = (frameKind, rounds = 3) => {
    const p50s = [];
    const p99s = [];
    for (let r = 0; r < rounds; r++) {
      const samples = new Array(measureIters);
      for (let i = 0; i < measureIters; i++) {
        arena.setI64(buf.hdrPtr, HDR.frame_kind, frameKind);
        const t0 = performance.now();
        const s = exports.step_frame(buf.hdrPtr, buf.colsPtr);
        const t1 = performance.now();
        assert(s === STEP_DONE, `measure frame kind=${frameKind} failed: ${s}`);
        samples[i] = t1 - t0;
      }
      samples.sort((a, b) => a - b);
      p50s.push(percentile(samples, 0.5));
      p99s.push(percentile(samples, 0.99));
    }
    p50s.sort((a, b) => a - b);
    p99s.sort((a, b) => a - b);
    return {
      p50: p50s[Math.floor(p50s.length / 2)],
      p99: p99s[Math.floor(p99s.length / 2)],
    };
  };

  const relayout = measureKind(FRAME_RELAYOUT, 3);
  const paint = measureKind(FRAME_PAINT, 3);

  return {
    nodeCount,
    cmdCount,
    relayoutP50Ms: relayout.p50,
    relayoutP99Ms: relayout.p99,
    paintP50Ms: paint.p50,
    paintP99Ms: paint.p99,
    buf,
  };
}

// 1. Load module & enforce zero imports + <= 60 KB gzipped size
const wasmBytes = fs.readFileSync(wasmPath);
const gzipBytes = zlib.gzipSync(wasmBytes, { level: 9 }).length;
const mod = new WebAssembly.Module(wasmBytes);
const imports = WebAssembly.Module.imports(mod);
assert(imports.length === 0, `expected 0 wasm imports, got ${JSON.stringify(imports)}`);
assert(gzipBytes <= 60 * 1024, `gzipped wasm ${gzipBytes} bytes exceeds 60 KB budget`);

const instance = new WebAssembly.Instance(mod, {});
const exports = instance.exports;
assert(exports.abi_version() === 1n, `abi_version mismatch: ${exports.abi_version()}`);

const arena = new HostArena(exports.memory, 64);

// 2. Startup ABI v1 layout/offset handshake
{
  const hb = allocFrameBuffers(arena, 8, 16, 64);
  arena.setI64(hb.hdrPtr, HDR.viewport_w_q64, pt(640));
  arena.setI64(hb.hdrPtr, HDR.scale_q64, 96n);
  arena.setI64(hb.hdrPtr, HDR.pointer_kind, POINTER_TOUCH);
  arena.setI64(hb.hdrPtr, HDR.lifecycle_event, LIFECYCLE_RESUME);
  arena.setI64(hb.ptrs.parent.ptr, 0, 42n);
  const rc = exports.abi_handshake(hb.hdrPtr, hb.colsPtr);
  assert(rc === 0n, `abi_handshake failed with code ${rc}`);
  assert(arena.getI64(hb.ptrs.out_x.ptr, 0) === 1337n, "abi_handshake sentinel out_x[0] mismatch");
  assert(arena.getI64(hb.hdrPtr, HDR.frame_no) === 1n, "abi_handshake frame_no mismatch");
}

// 3. Non-trapping draw_cmd overflow + WebAssembly.Memory.grow relocation test
{
  const smallBuf = allocFrameBuffers(arena, 64, 4, 128);
  populateScrollList(arena, smallBuf, 10, 0);
  assert(exports.step_frame(smallBuf.hdrPtr, smallBuf.colsPtr) === STEP_NEEDS_TEXT, "overflow test NeedsText");
  fulfillHostTextRuns(arena, smallBuf);
  assert(exports.step_frame(smallBuf.hdrPtr, smallBuf.colsPtr) === STEP_DONE, "overflow test must not trap");
  const dropped = arena.getI64(smallBuf.hdrPtr, HDR.overflow_cmds);
  assert(dropped > 0n, `expected positive overflow_cmds with 4-slot buffer, got ${dropped}`);

  // Force memory.grow(), relocate draw_cmds to larger buffer, refresh header & re-run
  const grownPage = exports.memory.grow(4);
  const newCmdPtr = grownPage * 65536;
  arena.limit = exports.memory.buffer.byteLength;
  arena.writeSliceHeader(smallBuf.colsPtr + COL_INDEX.draw_cmds * 16, newCmdPtr, 256 * DRAW_CMD_STRIDE);
  arena.setI64(smallBuf.hdrPtr, HDR.overflow_cmds, 0n);
  arena.setI64(smallBuf.hdrPtr, HDR.frame_kind, FRAME_PAINT);
  assert(exports.step_frame(smallBuf.hdrPtr, smallBuf.colsPtr) === STEP_DONE, "post-grow re-run failed");
  assert(arena.getI64(smallBuf.hdrPtr, HDR.overflow_cmds) === 0n, "post-grow overflow_cmds must be 0");
  assert(arena.getI64(smallBuf.hdrPtr, HDR.draw_cmd_count) > 20n, "post-grow draw_cmd_count too small");
}

// 4. 1,000-node (200 rows x 5) and 10,000-node (2,000 rows x 5) benchmarks
const b1k = benchmarkTree(exports, arena, 200, 150, 500);
const b10k = benchmarkTree(exports, arena, 2000, 40, 200);

const summary = {
  wasm_bytes: wasmBytes.length,
  wasm_gzip_bytes: gzipBytes,
  wasm_imports: imports.length,
  nodes_1k: {
    nodes: b1k.nodeCount,
    culled_cmds: b1k.cmdCount,
    relayout_p50_ms: Number(b1k.relayoutP50Ms.toFixed(4)),
    relayout_p99_ms: Number(b1k.relayoutP99Ms.toFixed(4)),
    paint_p50_ms: Number(b1k.paintP50Ms.toFixed(4)),
    paint_p99_ms: Number(b1k.paintP99Ms.toFixed(4)),
  },
  nodes_10k: {
    nodes: b10k.nodeCount,
    culled_cmds: b10k.cmdCount,
    relayout_p50_ms: Number(b10k.relayoutP50Ms.toFixed(4)),
    relayout_p99_ms: Number(b10k.relayoutP99Ms.toFixed(4)),
    paint_p50_ms: Number(b10k.paintP50Ms.toFixed(4)),
    paint_p99_ms: Number(b10k.paintP99Ms.toFixed(4)),
  },
};

console.log(JSON.stringify(summary, null, 2));

if (enforceBudgets) {
  assert(b1k.relayoutP99Ms <= 0.3, `1k-node relayout p99 ${b1k.relayoutP99Ms.toFixed(3)}ms > 0.3ms budget`);
  assert(b10k.relayoutP99Ms <= 2.0, `10k-node relayout p99 ${b10k.relayoutP99Ms.toFixed(3)}ms > 2.0ms budget`);
}
