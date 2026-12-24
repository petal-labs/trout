# tjson

Bounded-memory JSONL log analyzer and aggregator written in Trout.

`tjson` parses newline-delimited JSON log records (`{"service": "...", "level": "...", "latency_ms": ...}`), filters by level and latency, aggregates per-service counts in a fixed-capacity `std::collections::HashMap`, and emits a valid JSON summary using `std::json::JsonWriter`.

## Bounded Memory Model

Each input line is parsed inside a fixed-size per-record `@stack` subpool carved to `--budget` bytes (clamped by a formally verified contract to `64..=4096` bytes, default `512`). When a record exceeds the per-record pool ceiling, `std::json::parse` or `Value::as_str` returns `JsonPoolFull` cleanly instead of crashing or growing heap memory: `tjson` increments `skipped_oversized`, reclaims the per-record stack pool, and continues processing subsequent records.

In `--stdin` mode, lines are streamed one at a time via `std::io::read_line` into a fresh per-line fixed `@stack` pool, keeping memory usage `O(1)` regardless of stream length.

## CLI Options

```text
tjson [OPTIONS] [FILE]

  -f, --file <path>       Read JSONL records from file (default: sample/events.jsonl)
      --stdin             Read JSONL records line-by-line from stdin
  -l, --level <level>     Filter by log level (case-insensitive, e.g. error)
      --min-latency <ms>  Include only records with latency_ms >= <ms> (default: 0)
  -b, --budget <bytes>    Per-record @stack pool budget in bytes (64..4096, default: 512)
  -h, --help              Show help message
```

## Verify, Test, and Run

Run from `examples/apps/tjson`:

```bash
# Format check
trout fmt --check

# Formal verification (Tier 0, zero unknown/refuted obligations)
trout verify --strict

# Unit tests (Cranelift dev + LLVM -O3 release)
trout test
trout test --release

# Run with zero args (processes sample/events.jsonl by default)
trout run

# Build a native release binary and test CLI flags + stdin streaming
trout build --bin --release -o /tmp/tjson
/tmp/tjson --file sample/events.jsonl --level error
/tmp/tjson --file sample/events.jsonl --budget 1024
/tmp/tjson --stdin < sample/events.jsonl
```

## Run with WASI

After installing the [WASI runtime bundle](../../../docs/cli.md#wasm-runtime-setup), run these commands from `examples/apps/tjson`. Wasmtime exposes the sample directory to the guest and passes the filter arguments to `tjson`.

```sh
trout build --bin --target wasm32-wasip1 -o /tmp/tjson.wasm
wasmtime run --dir=sample /tmp/tjson.wasm --file sample/events.jsonl --level error
```

The JSON summary reports three matching records and a maximum latency of 310 ms. To supply the records on stdin, run `wasmtime run /tmp/tjson.wasm --stdin --level error < sample/events.jsonl`.
