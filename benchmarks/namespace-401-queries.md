# Namespace queries and editor navigation

Measured merged parent `af07a2b` and candidate `bd73718` on Linux x86-64, AMD EPYC 9V74 80-Core Processor, pinned to CPU 4. Each project has a manifest, one entry point and one function in each sibling module. The entry point imports every sibling and calls the first module’s function.

The first-definition timer starts at LSP initialization in a fresh process. Cold indexing additionally waits for the first references query to complete, which exercises the entire navigation index on both binaries. Warm operations reuse that process. An edit changes the caller’s unsaved body and waits for diagnostics and the same definition. CLI queries start a fresh process against the same on-disk fixture. The parent supplies its unfiltered JSON surface as the control for the new module filter. Filesystem caches are warm after two discarded rounds.

## Latency

Thirty paired rounds rotate two parent runs and one candidate. Times are milliseconds. The interval is the paired bootstrap 95% interval for the median percentage change. The raw data also includes p95 intervals and parent/parent calibration.

| Modules | Operation | Parent median | Candidate median | Parent p95 | Candidate p95 | Median change [95% CI] |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 100 | First definition | 13.43 | 14.45 | 46.33 | 31.30 | +7.6% [-3.0, +18.8] |
| 100 | Cold index + first references | 14.08 | 16.91 | 48.24 | 35.57 | +20.1% [+7.4, +31.1] |
| 100 | Completion | 0.50 | 0.14 | 0.94 | 0.42 | -71.5% [-74.2, -67.6] |
| 100 | Definition | 0.11 | 0.08 | 0.22 | 0.12 | -24.9% [-30.7, -18.0] |
| 100 | References | 0.26 | 0.12 | 0.33 | 0.27 | -53.3% [-57.3, -46.8] |
| 100 | Rename | 0.26 | 0.11 | 0.53 | 0.19 | -58.9% [-62.1, -51.7] |
| 100 | Edit + definition | 5.99 | 6.46 | 9.68 | 12.93 | +8.0% [+4.0, +18.7] |
| 100 | Unfiltered surface | 7.81 | 8.27 | 16.14 | 19.94 | +5.9% [-1.5, +14.0] |
| 100 | Filtered surface | 7.56 | 9.95 | 13.19 | 20.04 | +31.6% [+22.9, +42.0] |
| 1,000 | First definition | 119.49 | 130.33 | 793.03 | 197.39 | +9.1% [-9.8, +22.4] |
| 1,000 | Cold index + first references | 122.31 | 153.92 | 803.81 | 222.17 | +25.8% [+5.1, +41.7] |
| 1,000 | Completion | 4.76 | 0.27 | 17.53 | 0.79 | -94.3% [-95.8, -90.1] |
| 1,000 | Definition | 0.27 | 0.09 | 0.59 | 0.21 | -68.1% [-76.2, -60.2] |
| 1,000 | References | 2.45 | 0.35 | 5.28 | 0.57 | -85.8% [-89.9, -84.0] |
| 1,000 | Rename | 2.68 | 0.34 | 4.55 | 0.74 | -87.2% [-88.8, -83.7] |
| 1,000 | Edit + definition | 63.61 | 77.50 | 406.82 | 169.78 | +21.8% [+2.2, +32.9] |
| 1,000 | Unfiltered surface | 65.13 | 62.31 | 139.76 | 177.93 | -4.3% [-21.5, +6.9] |
| 1,000 | Filtered surface | 66.88 | 84.19 | 96.50 | 475.94 | +25.9% [+14.2, +48.0] |

At 1,000 modules the first definition after an edit took 77.5 ms, down from 115.7 ms in the confirmation run before direct binding lookup. The parent took 63.6 ms in the final comparison. Building the full reverse-reference index added 31.6 ms relative to the parent, while subsequent completion, definition, references and rename each took less than 0.4 ms. Filtered CLI p95 was noisy on this host. The two identical parent binaries measured 96.5 and 432.4 ms, and the candidate measured 475.9 ms.

## Memory and response sizes

Resident memory is sampled on the server after cold indexing and after the edit. CLI memory is peak process RSS. LSP sizes count compact JSON result bytes. CLI sizes include all stdout bytes. Each pair reads parent → candidate.

| Modules | Cold RSS, MiB | Post-edit RSS, MiB | Unfiltered peak, MiB | Filtered peak, MiB | Completion bytes | Unfiltered bytes | Filtered bytes |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 100 | 8.89 → 8.71 | 8.95 → 9.02 | 7.13 → 6.75 | 7.14 → 6.79 | 169 → 59 | 16,563 → 16,563 | 16,563 → 723 |
| 1,000 | 16.11 → 16.54 | 16.25 → 19.46 | 14.60 → 14.22 | 14.57 → 13.97 | 169 → 59 | 169,563 → 169,563 | 169,563 → 723 |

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
