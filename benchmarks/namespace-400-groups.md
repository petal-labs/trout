# Grouped imports

The workload imports 1, 10, 100 or 1,000 public functions from one sibling module. Each import has a local alias. The executable calls the final alias, so truncating the list changes the outcome. The malformed fixture replaces the final alias with `*`. Each syntax probe checks the error range or checks that formatting twice is stable and preserves the explicit names and aliases.

## Results

Linux x86-64 on AMD EPYC 9V74 80-Core Processor, CPU 4. The parent was `f1eb0e2` and the candidate was `ae5001f`. Each arrow runs from individual imports to grouped imports on the candidate.

| Imports | Parent check, ms | Candidate check, ms | Median check change [95% CI] | p95 check, ms | Peak compiler RSS, MiB | Check allocations |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1.84 | 1.73 → 1.77 | +2.3% [-5.2, +18.5] | 3.05 → 5.60 | 6.12 → 6.12 | 365 → 367 |
| 10 | 2.07 | 2.17 → 2.10 | -3.3% [-11.8, +3.4] | 6.01 → 3.20 | 6.12 → 6.12 | 1,364 → 1,339 |
| 100 | 4.92 | 4.25 → 4.19 | -1.3% [-6.5, +2.4] | 7.39 → 7.22 | 6.46 → 6.46 | 11,442 → 11,147 |
| 1,000 | 25.69 | 19.22 → 18.82 | -2.1% [-19.5, +3.1] | 56.57 → 32.35 | 9.68 → 9.66 | 111,877 → 108,882 |

The one-import p95 increase in the 30-pair sample did not reproduce in a separate 120-pair check-only run. Its p95 was 4.28 ms for individual imports and 3.53 ms for the group (paired 95% interval for the change −38.9% to +15.4%).

| Imports | Parse, µs | Format, µs | Bind, µs | Malformed parse, µs |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 37.6 → 35.9 | 6.4 → 6.5 | 53.1 → 51.5 | 17.6 → 14.1 |
| 10 | 49.2 → 42.9 | 9.0 → 8.0 | 88.6 → 86.6 | 25.9 → 23.6 |
| 100 | 119.8 → 103.6 | 16.0 → 9.1 | 338.9 → 322.3 | 103.5 → 88.6 |
| 1,000 | 661.5 → 561.2 | 57.8 → 27.2 | 2611.1 → 2360.6 | 667.7 → 558.6 |

At all four sizes both spellings read exactly two source files and produced identical alias-to-declaration ID mappings. The parent and both candidate spellings produced identical optimized object symbol tables and disassembly, executable section sizes, stdout and exit codes. The 1,000-member grouped case checked 53,128 imports per second. Paired timings cover Linux x86-64 only.

The five native control programs also retained their output checksums and stripped sizes across the recorded backend modes. To repeat the control run, set `TROUT_BIN` to each pinned CLI and run the following command with the same runtime. [Control results](baselines/issue-400-controls.json.gz)

```sh
taskset -c 1 python3 -B benchmarks/run.py --langs trout \
    --only noop,hello,sieve,matmul_f64,json_parse --warmup 2 --runs 3 --out controls.json
```

## Reproduction

Use a locked release build of the merged parent and the candidate, a shared native runtime and the same bundled standard library. Set `BASE` and `CANDIDATE` to the two checkout paths, `BINS` to an empty output directory, and `TROUT_RT_ARCHIVE` to the absolute path to the native release archive. Run on Linux x86-64 with GNU binutils, a native linker and glibc's memusage profiler.

```sh
for side in parent candidate; do
    if [ "$side" = parent ]; then root=$BASE; else root=$CANDIDATE; fi
    mkdir -p "$BINS/$side"
    (cd "$root" && cargo build --locked --release -p trout-cli -p trout-check \
        --bin trout --example namespace_resolve)
    cp "$root/target/release/trout" "$root/target/release/examples/namespace_resolve" "$BINS/$side/"
    rustc --edition=2024 -O --crate-type rlib --crate-name trout_syntax \
        "$root/crates/trout-syntax/src/lib.rs" -o "$BINS/$side/libtrout_syntax.rlib"
    rustc --edition=2024 -O "$CANDIDATE/crates/trout-syntax/examples/namespace_group_syntax.rs" \
        --extern "trout_syntax=$BINS/$side/libtrout_syntax.rlib" -o "$BINS/$side/namespace_group_syntax"
done
cd "$CANDIDATE"
export TROUT_STD_PATH="$CANDIDATE/std"
taskset -c 4 python3 -B benchmarks/namespace_groups.py --parent "$BINS/parent" \
    --candidate "$BINS/candidate" --profiler /usr/lib/x86_64-linux-gnu/libmemusage.so \
    --output benchmarks/baselines/issue-400-groups.json.gz
```

The harness rotates four fresh processes per measurement (parent singles, a parent A/A repeat, candidate singles and candidate groups), discards two warmups, then records 30 paired observations per size. The filesystem is warm. Syntax times cover the consumer only. Binding includes linking both units. Check time and peak compiler RSS cover the entire CLI process. Allocation counts are separate untimed glibc malloc, calloc and realloc call totals for `trout check`. Native builds use LLVM release with LTO disabled. Program RSS is a separate observation of the resulting executable.

[Raw samples, build identities, input hashes, and bootstrap median and p95 comparisons](baselines/issue-400-groups.json.gz)
