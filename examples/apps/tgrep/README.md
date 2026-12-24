# tgrep

A bounded-memory recursive text search CLI written in Trout.

## Highlights

- **Explicit capabilities**: `main` declares `! FS, IO, Env` — no ambient heap (`! Mem`), network, or clock access. A pure `! FS` traversal entry point (`run_search_fs`) lets `@sim_test` deterministically exercise recursive search on `SimRuntime` without mocking `IO`.
- **Bounded `@stack` pool per file**: Each file is read and UTF-8-validated inside a scoped `StackPool::fixed(131200)` (holding up to 64 KiB raw bytes plus its immutable `Str` copy and pool headers). Files exceeding `--max-bytes` or triggering `FsPoolFull` / `Utf8Error::PoolFull` are skipped and counted as oversized; binary files (NUL bytes or `Utf8Error::InvalidUtf8`) are skipped and counted as binary.
- **Stdlib dogfooding**: Uses `std::cli` (`parse_known`, `has_flag`, `option_str`, `positionals`), `std::env` (`args`, `exit_code`), `std::fs` (`read_dir`, `is_dir`, `is_file`, `path_exists`, `read_file`), `std::path` (`normalize`, `join`, `basename`), `std::str` (`contains`, `next_line`, `to_ascii_lower`, `eq_ignore_ascii_case`, `slice`), `std::fmt` (`writer`, `write_i64`, `parse_i64`, `finish_view`), and `std::io` (`buffered_writer`, `write_str`, `write_line`, `put`, `flush`, `stdout_text`, `eprintln`).
- **Tier 0 verified contracts**: `clamp_max_bytes`, `clamp_max_depth`, `file_pool_budget`, `next_depth`, `advance_depth`, `max_search_start`, and `SearchStats` accounting methods carry `req`/`ens` contracts proved under `trout verify --strict` without requiring `cvc5`.

## Usage

```text
tgrep [OPTIONS] <pattern> [path]
tgrep                     # default demo: searches "trout" in "sample"
```

Options:
- `-i`, `--ignore-case` — ASCII case-insensitive matching
- `-m`, `--max-bytes <N>` — per-file byte limit (`64..65536`, default `65536`)
- `-h`, `--help` — print usage help

Output lines use `path:line:text`, followed by a summary line:

```text
# summary: <matches> matches across <files> files (skipped: <bin> binary, <budget> oversized, <err> errors)
```

## Verify, Test, and Run

Run from `examples/apps/tgrep`:

```bash
# Check formatting
trout fmt --check

# Verify all formal contracts (passes on Tier 0 without cvc5)
trout verify --strict

# Run unit tests and deterministic @sim_test on Cranelift and LLVM -O3
trout test
trout test --release

# Run the zero-arg default search over sample/
trout run

# Build a release binary and search with flags
trout build --bin --release -o /tmp/tgrep
/tmp/tgrep -i trout sample
/tmp/tgrep --max-bytes=180 -i trout sample
/tmp/tgrep --help
```

## Run with WASI

Install the [WASI runtime bundle](../../../docs/cli.md#wasm-runtime-setup), then run from `examples/apps/tgrep`. The directory preopen lets `tgrep` descend into `sample/nested`.

```sh
trout build --bin --target wasm32-wasip1 -o /tmp/tgrep.wasm
wasmtime run --dir=sample /tmp/tgrep.wasm -i trout sample
```

The case-insensitive search finds seven matches across three files and skips one binary file.
