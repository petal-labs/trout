# Freestanding WebAssembly Host ABI (v1)

This document specifies the memory layout, calling convention, startup handshake, and memory-growth contract that a JavaScript/Web host may rely on when calling a freestanding Trout module compiled for `--target wasm32-unknown-unknown`.

It is verified automatically on `wasm32-unknown-unknown` by `crates/trout-cli/tests/wasm_host_abi.rs` (executing `crates/trout-cli/tests/fixtures/wasm_abi/abi_probe.tr` under Node.js via `host_test.mjs`).

---

## 1. Module & Linear Memory Contract

A freestanding Trout module built with:

```sh
trout build --bin --target wasm32-unknown-unknown -o app.wasm app.tr
```

is linked by `wasm-ld` / `rust-lld` (`crates/trout-llvm/src/link.rs`) with:

- `--gc-sections --export-memory --stack-first -z stack-size=1048576 --no-entry`
- `+bulk-memory` LLVM target feature (no libc dependency)
- Little-endian byte order, 32-bit linear-memory pointers (`i32`), 64 KiB Wasm pages

### Imports and Exports

- **Zero imports for pure modules:** Functions with no host effects (`! IO`, etc.) emit zero Wasm imports and instantiate with `WebAssembly.instantiate(bytes, {})`.
- **Exported memory:** Always exported as `instance.exports.memory`.
- **Exported functions:** Top-level functions are exported with their leading `trout_` symbol prefix stripped (e.g. `pub fn step_frame(...)` exports as `instance.exports.step_frame`). *(Note: until #146 / C6 lands, private helpers may also appear in the export table; hosts must rely only on documented `pub` entry points.)*

### Linear Memory Map and Host Arena Allocation

| Region | Byte Range | Owner |
| --- | --- | --- |
| Wasm shadow stack | `[0, 1_048_576)` | Compiler (`--stack-first`, grows downward from 1 MiB and traps on underflow) |
| Static data (`.rodata` / `.data`) | `[1_048_576, initial_pages * 65_536)` | Compiler / linker |
| Host-owned frame arena | `[arena_base, memory.buffer.byteLength)` | Host, allocated via `memory.grow(pages)` |

**Host allocation rule:** Never hardcode offsets inside the module's initial memory pages. Allocate host-owned state and column arenas strictly above static data using `WebAssembly.Memory.prototype.grow`:

```js
const { memory } = instance.exports;
const arenaBase = memory.grow(initialPages) * 65536; // guaranteed 64 KiB-aligned, disjoint from stack & static data
```

All struct instances, slice headers, and 8-byte word columns allocated inside the host arena **must be 8-byte aligned** (`offset % 8 === 0`).

---

## 2. Exported Function Calling Convention

Trout lowers parameters and return values in `crates/trout-mir/src/lower.rs` and `crates/trout-llvm/src/types.rs` as follows:

| Trout Parameter / Return | Wasm Type | JS Value | Notes |
| --- | --- | --- | --- |
| `in` integer (`i8`..`i64`, `u8`..`u64`, `isize`, `usize`) | `i64` | `BigInt` | Signed types sign-extended, unsigned zero-extended |
| `in` `bool` | `i64` | `BigInt` (`0n` or `1n`) | Non-zero is `true` |
| `in` `f32` | `f32` | `Number` | IEEE-754 binary32 |
| `in` `f64` | `f64` | `Number` | IEEE-754 binary64 |
| `mut` scalar (`mut x: i64`, etc.) | `i32` | `Number` (byte offset) | Points to an 8-byte-aligned word slot in linear memory |
| `in` or `mut` aggregate (`struct`, `enum`, `tuple`, `Slice[T]`, `mut Slice[T]`, `Str`, `Bytes`, `i128`, `u128`) | `i32` | `Number` (byte offset) | Always passed by pointer to an 8-byte-aligned aggregate in linear memory |
| Scalar return (`i64`, `bool`, `f32`, `f64`) | `i64` / `f32` / `f64` | `BigInt` / `Number` | Returned directly |
| `unit` return | *(none)* | `undefined` | Void function |
| Aggregate return (`-> MyStruct`, `-> Result[...]`, etc.) | *(none)* + trailing `i32` `out_ret` param | `Number` (byte offset) | Caller appends an extra final `i32` argument pointing to an 8-byte-aligned output slot of `word_count(Ret) * 8` bytes |

---

## 3. In-Memory Word-Slot Layout (ABI Version 1)

In **ABI v1**, Trout represents every aggregate in linear memory as a contiguous array of **8-byte (64-bit) little-endian word slots** (`word_count * 8` bytes, 8-byte aligned).

> **Important (pre-C5 / #190):** `trout query layout` currently reports tightly packed C-style sizes (e.g., 4 bytes for `i32`, 16 bytes for a 4×`i32` struct), whereas MIR/LLVM emit 8-byte word slots (32 bytes for that struct, and 8 bytes per `Slice[i32]` element). Until #190 (C5) aligns runtime storage with packed layout—which will bump the ABI version from `1` to `2`—hosts **must** follow the word-slot layout documented here and verify `ABI_VERSION` at startup.

### 3.1 Primitive Values Inside Aggregates

| Type | Words | Bytes | Encoding inside the 8-byte little-endian slot(s) |
| --- | :---: | :---: | --- |
| `i64`, `isize`, `i32`, `i16`, `i8` | 1 | 8 | Signed 64-bit little-endian (`DataView.getBigInt64` / `setBigInt64`) |
| `u64`, `usize`, `u32`, `u16`, `u8` | 1 | 8 | Unsigned 64-bit little-endian (`DataView.getBigUint64` / `setBigUint64`) |
| `bool` | 1 | 8 | `0n` (`false`) or `1n` (`true`) |
| `f64` | 1 | 8 | IEEE-754 binary64 (`DataView.getFloat64` / `setFloat64`) |
| `f32` | 1 | 8 | IEEE-754 binary32 in **low 4 bytes** (`+0..+4`, `getFloat32`/`setFloat32`), **high 4 bytes (`+4..+8`) zeroed** |
| `i128`, `u128` | 2 | 16 | Word 0 (`+0..+8`): low 64 bits (`u64`); Word 1 (`+8..+16`): high 64 bits (`i64` / `u64`) |

### 3.2 Fat Views (`Slice[T]`, `mut Slice[T]`, `Str`, `Bytes`)

Every slice, string, or byte view header occupies **2 words (16 bytes)**, 8-byte aligned:

| Word | Byte Offset | Field | Encoding on `wasm32` |
| :---: | :---: | --- | --- |
| 0 | `+0..+8` | `data_ptr` | Unsigned 32-bit linear-memory byte offset in **bytes `+0..+4`** (`setUint32(off, ptr, true)`), with **bytes `+4..+8` zeroed** (`setUint32(off + 4, 0, true)`) |
| 1 | `+8..+16` | `len` | Non-negative 64-bit element count (`setBigInt64(off + 8, BigInt(len), true)`) |

#### Backing-Buffer Element Strides (ABI v1)

| View Type | Element Stride (bytes) | Alignment | Notes |
| --- | :---: | :---: | --- |
| `Bytes`, `Str`, `Slice[u8]`, `mut Slice[u8]` | **1** | 1 | Tightly packed byte array (`Uint8Array`) |
| `Slice[i64]`, `mut Slice[i64]`, `Slice[f64]`, `mut Slice[f64]` | **8** | 8 | Native 8-byte word array (`BigInt64Array` / `Float64Array`) |
| `Slice[i32]`, `mut Slice[i32]`, `Slice[u32]`, `Slice[f32]`, `Slice[bool]` | **8** *(ABI v1)* | 8 | 1 word per element today; will pack to 4 bytes in ABI v2 (#190 / C5) |
| `Slice[S]`, `mut Slice[S]` (aggregate `S`) | `word_count(S) * 8` | 8 | Contiguous array of `S` records |

### 3.3 Composite Types

- **Structs:** Fields are stored in **declaration order**. Field `k` starts at byte offset `sum(word_count(field_0..field_{k-1})) * 8`. Empty (zero-field) structs occupy 1 word (8 bytes).
- **Tuples:** Elements are stored in declaration order with `sum(word_count(elem_i)) * 8` bytes.
- **Enums:** Word 0 (`+0..+8`) stores the 0-based variant tag (`i64` in declaration order). Words `1..` hold the active variant's payload fields concatenated in declaration order; total size is `(1 + max_variant_payload_words) * 8` bytes.

---

## 4. Startup ABI Version & Layout Handshake

Because host-side offsets are written outside Trout's typechecker, every freestanding host module **must** enforce a loud startup handshake before running frame 0:

1. **Version check:** Export `pub fn abi_version() -> i64` returning the module's ABI constant (`1` for word-slot ABI v1; bumped to `2` when #190 packs 32-bit slices). The host rejects any mismatch immediately at startup.
2. **Layout & sentinel round-trip:** Export a pure handshake function (e.g. `pub fn abi_handshake(mut probe: AbiProbe, mut col: Slice[i64], bytes: Bytes) -> i64`) that:
   - Checks expected host-reported `abi_version` and stride constants,
   - Reads known sentinel values written by the host across every field kind used by the module (`i64`, `bool`, `f32`, `mut Slice[i64]`, `Bytes`),
   - Mutates sentinel fields and column slots in place and returns a status code (`0` on exact match, negative error code on mismatch).
3. **Fail loud:** If `abi_version()` does not match or `abi_handshake(...) != 0n` or any written-back sentinel differs at its documented offset, the host aborts initialization before drawing a frame.

---

## 5. The Integer-Offset Invariant (Safe `WebAssembly.Memory` Growth)

Trout UI cores never trap on column overflow: when a column reaches capacity, the core drops overflow nodes, increments an overflow counter, and returns to the host. The host then grows Wasm linear memory (`memory.grow(deltaPages)`), allocates larger column buffers, and re-runs the frame.

In WebAssembly/JavaScript, **`memory.grow()` immediately detaches every existing `ArrayBuffer`, `TypedArray`, and `DataView`** pointing into `instance.exports.memory.buffer`. To keep growth completely safe and zero-bug:

1. **Never cache JS views across calls that may grow memory.** Access linear memory through a thin helper that refreshes `DataView` / `TypedArray` whenever `view.buffer !== memory.buffer`.
2. **Never store raw linear-memory addresses in persistent Trout state or frame columns.** All cross-call references—tree links (`parent`, `prev`), string-table slices (`text_off`, `text_len`), message indices (`msg_idx`), and cursor/focus targets—**must** be integer indices or relative byte offsets into a host-managed buffer.
3. **Only transient call-frame slice headers hold linear-memory pointers.** When the host relocates a column after `memory.grow()`, it copies the existing bytes/words into the new region, updates `data_ptr` and `len` in the 16-byte slice header, and re-invokes the core. Because persistent state contains only integer offsets and indices, every link stays valid across arbitrarily many reallocations.

---

## 6. Reference JavaScript Host Pattern

```js
class HostArena {
  constructor(memory, initialPages = 2) {
    this.memory = memory;
    this.base = memory.grow(initialPages) * 65536;
    this.cursor = this.base;
    this.limit = memory.buffer.byteLength;
  }

  // Always refresh views after any potential memory.grow().
  view() {
    return new DataView(this.memory.buffer);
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
```
