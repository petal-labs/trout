# Namespace queries and editor navigation

Measured merged parent `af07a2b` and candidate `ed6cfdf` on Linux x86-64, AMD EPYC 9V74 80-Core Processor, pinned to CPU 4. Each project has a manifest, one entry point and one function in each sibling module. The entry point imports every sibling and calls the first module’s function.

The cold measurement starts at LSP initialization in a fresh process and ends when the first definition resolves. Warm operations reuse that process. An edit changes the caller’s unsaved body and waits for diagnostics and the same definition. CLI queries start a fresh process against the same on-disk fixture. The parent supplies its unfiltered JSON surface as the control for the new module filter. Filesystem caches are warm after two discarded rounds.

## Latency

Thirty paired rounds rotate two parent runs and one candidate. Times are milliseconds. The interval is the paired bootstrap 95% interval for the median percentage change. The raw data also includes p95 intervals and parent/parent calibration.

| Modules | Operation | Parent median | Candidate median | Parent p95 | Candidate p95 | Median change [95% CI] |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 100 | Cold index | 16.40 | 19.45 | 46.74 | 42.55 | +18.6% [-11.1, +42.9] |
| 100 | Completion | 0.62 | 0.20 | 2.24 | 0.84 | -67.8% [-74.8, -55.1] |
| 100 | Definition | 0.12 | 0.09 | 0.36 | 0.37 | -25.5% [-39.3, -14.9] |
| 100 | References | 0.30 | 0.17 | 0.63 | 1.32 | -44.7% [-56.6, -23.9] |
| 100 | Rename | 0.27 | 0.14 | 2.15 | 1.65 | -46.6% [-56.1, -36.3] |
| 100 | Edit + definition | 7.75 | 9.80 | 27.44 | 20.19 | +26.5% [-5.9, +41.6] |
| 100 | Unfiltered surface | 9.50 | 8.86 | 28.17 | 24.75 | -6.7% [-16.5, +9.2] |
| 100 | Filtered surface | 10.04 | 12.17 | 28.62 | 38.35 | +21.3% [-14.2, +58.1] |
| 1,000 | Cold index | 153.68 | 219.33 | 303.46 | 827.46 | +42.7% [+10.3, +86.5] |
| 1,000 | Completion | 5.88 | 0.26 | 15.97 | 15.41 | -95.6% [-97.2, -94.2] |
| 1,000 | Definition | 0.38 | 0.14 | 3.01 | 1.51 | -63.6% [-68.3, -54.7] |
| 1,000 | References | 3.39 | 0.45 | 21.65 | 1.23 | -86.8% [-93.4, -84.4] |
| 1,000 | Rename | 3.54 | 0.38 | 7.35 | 2.09 | -89.2% [-92.1, -86.2] |
| 1,000 | Edit + definition | 91.05 | 132.45 | 406.48 | 409.12 | +45.5% [+13.1, +91.6] |
| 1,000 | Unfiltered surface | 83.86 | 86.02 | 210.74 | 179.86 | +2.6% [-17.2, +24.5] |
| 1,000 | Filtered surface | 82.65 | 112.32 | 742.95 | 431.99 | +35.9% [+13.7, +76.8] |

## Memory and response sizes

Resident memory is sampled on the server after cold indexing and after the edit. CLI memory is peak process RSS. LSP sizes count compact JSON result bytes. CLI sizes include all stdout bytes. Each pair reads parent → candidate.

| Modules | Cold RSS, MiB | Post-edit RSS, MiB | Unfiltered peak, MiB | Filtered peak, MiB | Completion bytes | Unfiltered bytes | Filtered bytes |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 100 | 8.82 → 8.67 | 8.93 → 9.04 | 7.11 → 6.72 | 7.14 → 6.84 | 169 → 59 | 16,563 → 16,563 | 16,563 → 723 |
| 1,000 | 16.09 → 16.59 | 16.29 → 19.52 | 14.58 → 14.24 | 14.61 → 13.96 | 169 → 59 | 169,563 → 169,563 | 169,563 → 723 |

All 60 measured candidate edits parsed exactly one source unit. The parent has no parse counter. All reference and rename requests found precisely two locations. Filtered completion returned one visible function. The raw samples also record definition, references and rename response sizes.

The five protected native controls retained their output checksums and stripped executable sizes for every recorded backend mode. Paired timings are from Linux x86-64. The protocol workflow covers macOS and Windows separately. [Namespace samples and intervals](baselines/issue-401-queries.json.gz) · [Native control samples](baselines/issue-401-controls.json.gz)

## Reproduction

Build each revision with the same Rust toolchain. Set `BASE` and `CANDIDATE` to absolute paths to the two release binaries. Use the same standard library and native runtime archive for both. The report includes CLI and fixture hashes and toolchain details.

```sh
cargo build --locked --release -p trout-cli -p trout-rt-abi
taskset -c 4 python3 -B benchmarks/namespace_queries.py --base "$BASE" \
    --candidate "$CANDIDATE" --output namespace-queries.json.gz
for side in parent candidate; do
    if [ "$side" = parent ]; then cli=$BASE; else cli=$CANDIDATE; fi
    TROUT_BIN="$cli" taskset -c 1 python3 -B benchmarks/run.py --langs trout \
        --only noop,hello,sieve,matmul_f64,json_parse --warmup 2 --runs 3 --out "controls-$side.json"
done
```
