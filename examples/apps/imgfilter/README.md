# imgfilter

A standalone Trout starter application that reads, filters, and writes Netpbm PPM (`P3` ASCII and `P6` binary) images using formally verified channel bounds, verified pool capacity contracts, and graceful `PoolFull` handling.

## Project Layout

- `trout.toml` — package manifest (`strict = true`, zero trusted modules)
- `src/filters.tr` — formally verified `[0, 255]` channel math and pool-budgeted pixel filters + `@test` suite
- `src/ppm.tr` — `P3` (ASCII) and `P6` (binary) PPM parser/encoder with comment support + `@test` suite
- `src/main.tr` — CLI entry point (`std::cli`, `std::fs`, `std::bytes`, `std::fmt`, `std::io`), zero-arg demo mode, and `@sim_test` virtual-FS round-trip test
- `sample/tiny.ppm` — 4x4 sample RGB `P3` image

## Formally Verified Contracts (Tier 0, no `cvc5` required)

All obligations are proved directly by `trout-kernel` on Tier 0 (`0 unknown`, `0 refuted`):

- **Channel bounds `[0, 255]` (`src/filters.tr`):**
  - `clamp_channel(v)` — proves `ret >= 0 && ret <= 255`.
  - `invert_channel(c)` — requires `c in [0, 255]`; proves `ret in [0, 255] && ret == 255 - c`.
  - `brighten_channel(c, delta)` — requires `c in [0, 255]`; handles any `i64` delta without overflow and proves `ret in [0, 255]`.
  - `luma_channel(r, g, b)` — requires `r, g, b in [0, 255]`; proves both the exact Rec. 601 quotient `floor((77*r + 150*g + 29*b) / 256)`, `ret in [0, 255]`, and loop termination (`dec rem`).
- **Pool capacity & bounds (`src/filters.tr`):**
  - `invert_pixels`, `brighten_pixels`, and `grayscale_pixels` carry `req p.remaining() >= layout_of[u8](pixels.len)` so `p.alloc_slice[u8](pixels.len, 0)` and all pixel buffer accesses are statically verified.
- **Graceful `PoolFull` handling:**
  - `try_invert_pixels`, `try_brighten_pixels`, `try_grayscale_pixels`, and `try_apply_filter` check `p.remaining() < layout_of[u8](pixels.len)` before allocating, returning `Err(PoolFull)` without advancing the pool cursor.
  - Triggerable from the CLI via `--budget <bytes>` (e.g. `--budget 63` for `sample/tiny.ppm`, whose 48 pixel bytes require `layout_of[u8](48) == 64` bytes), demonstrated in zero-arg `trout run`, and asserted in `@test` and `@sim_test`.

## CLI Options

```text
imgfilter                                   Run built-in in-memory demo on sample/tiny.ppm
imgfilter [OPTIONS]

Options:
  -m, --mode <invert|grayscale|brighten>    Filter mode (default: invert)
  -d, --delta <n>                           Brightness delta for brighten mode (default: 30)
  -i, --input <path>                        Input PPM file (default: sample/tiny.ppm)
  -o, --output <path>                       Output PPM file (omit for in-memory dry run)
  -f, --format <p3|p6>                      Output PPM format (default: match input)
  -b, --budget <bytes>                      Pixel filter pool budget in bytes (demonstrates PoolFull)
  -h, --help                                Show help text
```

## Verify, Test, and Run

Run from `examples/apps/imgfilter/`:

```bash
# Check formatting
trout fmt --check

# Formal verification (Tier 0, strict)
trout verify --strict

# Unit tests + SimRuntime virtual-FS tests (Cranelift and LLVM -O3)
trout test
trout test --release

# Zero-arg in-memory demo (reads sample/tiny.ppm, leaves working tree untouched)
trout run

# Build a release binary and filter an image
trout build --bin --release -o /tmp/imgfilter
/tmp/imgfilter --mode invert --input sample/tiny.ppm --output /tmp/out.ppm
/tmp/imgfilter --mode grayscale --input sample/tiny.ppm --format p6 --output /tmp/gray.ppm
/tmp/imgfilter --mode brighten --delta -40 --input sample/tiny.ppm --output /tmp/dark.ppm
/tmp/imgfilter --mode invert --input sample/tiny.ppm --budget 63
```

## Run with WASI

Install the [WASI runtime bundle](../../../docs/cli.md#wasm-runtime-setup), then run from `examples/apps/imgfilter`. Wasmtime makes `sample/tiny.ppm` available through the `sample` directory preopen.

```sh
trout build --bin --target wasm32-wasip1 -o /tmp/imgfilter.wasm
wasmtime run --dir=sample /tmp/imgfilter.wasm --mode invert --input sample/tiny.ppm
```

This dry run inverts the 4×4 image and reports a cyan first pixel, `first_rgb=(0, 255, 255)`.
