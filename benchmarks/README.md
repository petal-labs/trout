# Trout vs. Rust vs. Blood Benchmark Suite

Reproducible performance, binary size, peak RSS, and compile-latency benchmarks comparing:

- **Trout** (`trout build --bin --backend cranelift`, `--release`, `--release --lto=thin`, plus an ISA-normalized `x86-64-v3` LLVM probe on x86-64 hosts)
- **Rust** (`rustc -C opt-level=3`, `-C target-cpu=x86-64-v3`, lean `lto=fat`/`panic=abort`/`strip=symbols`, and `-C opt-level=z`)
- **Blood** (`blood build` default target CPU, `BLOOD_CPU=generic`, and `blood build --opt z`)

## Workloads

### Size Ladder (Startup & Runtime Floor)
- `noop` — minimal `main` returning `0` (zero I/O, zero pools)
- `hello` — single `println("hello world")`

### Matched-Algorithm Compute & Memory Kernels (Zero External Crates)
- `fib_rec` — recursive Fibonacci `fib(42)`
- `sieve` — Sieve of Eratosthenes up to `2,000,000` × 5 rounds
- `matmul_f64` — dense `256 × 256` IEEE-754 `f64` matrix multiply (`i-k-j` order) × 4 rounds
- `prefix_dot` — `1,000,000`-element `i64` prefix sum + dot product × 25 rounds
- `fnv1a_64` — FNV-1a 64-bit hash over a deterministic 4 MiB buffer × 16 rounds (64 MiB)

### Idiomatic Standard Library Workloads
- `sort_i64` — stdlib sort on `500,000` pseudo-random `i64` values × 3 rounds
- `hashmap_i64` — stdlib HashMap `100,000` inserts + `200,000` lookups × 3 rounds
- `hashmap_rand_i64` — stdlib HashMap `100,000` inserts of full-entropy keys + `200,000` random lookups alternating hits and misses × 3 rounds
- `crc32_4mb` — stdlib CRC-32 IEEE over 4 MiB × 8 rounds (32 MiB)
- `sha256_4mb` — stdlib SHA-256 over 2 MiB × 4 rounds (8 MiB), testing both pure-Trout `std::hash::sha256` and runtime-backed `std::crypto::sha256` (`sha256_rt_4mb.tr`)
- `json_parse` — single-pass parsing of `40,000` structured NDJSON records

## Running

```sh
# 1. Build Trout in release mode
cargo build --release --locked -p trout-cli && cargo build --profile runtime --locked -p trout-rt-abi

# 2. Run all available toolchains (auto-discovers trout, rustc, and blood;
#    skips Blood automatically if not installed)
python3 benchmarks/run.py --runs 7 --warmup 2

# 3. Run only Trout and Rust, or a subset of workloads
python3 benchmarks/run.py --langs trout,rust --only matmul_f64,sieve --runs 5

# 4. Save a baseline and compare after an optimization PR
python3 benchmarks/run.py --out benchmarks/out/before.json
python3 benchmarks/run.py --out benchmarks/out/after.json
python3 benchmarks/run.py --compare benchmarks/out/before.json benchmarks/out/after.json
```

`--compare` warns on stderr when the two reports measured RSS differently (for example, a report from before the C launcher), since their memory and timing columns are not comparable.

Environment overrides: `TROUT_BIN`, `TROUT_RT_ARCHIVE`, `RUSTC_BIN`, `BLOOD_BIN`, `TROUT_CC`.

Every benchmark enforces **exact stdout checksum parity** across all enabled toolchains and profiles before timing is recorded. Build outputs and JSON reports in `benchmarks/out/` are gitignored.

Peak RSS (`maxrss_kib`) is measured by a small C launcher, `benchmarks/measure_rss.c`, which `run.py` compiles into `benchmarks/out/` with the system C compiler and uses to `wait4` each benchmark process. Measuring from Python would report Python's own ~18 MB high-water mark for every benchmark on Linux, because a forked child inherits it. If no compiler is available, `run.py` warns and falls back to Python's `wait4`; `meta.rss_source` records which was used (`launcher` or `python-wait4`).
