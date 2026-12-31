# Import resolution before and after one import edit

Linux x86-64 release builds compare the pre-series compiler (`9d8b5a1`), the parent of #395 (`9684dc5`), and the resolver implementation (`464588d`). Each of 30 rounds runs every compiler and a second copy of the parent for A/A calibration. The run discards two warmups. Every check starts a new process, selects a manifest, and must exit successfully with an empty JSON diagnostic list. The operating system file cache is warm. The benchmark process was pinned to CPU 4 on an AMD EPYC 9V74. Build and validation processes shared CPUs 0–2. These measurements cover the compiler on Linux x86-64.

The chain has 32 linked modules. Both diamond branches import the same leaf. The fanout contains 1,000 leaf modules and 10,000 qualified calls with unique leaf names, which all three compilers can check. All fixtures add one selected module for the edit. The entry retargets `use first as choice` to `use second as choice` while its call to `choice::choice_value()` stays the same. The direct and dependency lanes select the same library from the same workspace.

On the 1,000-module fixture, the direct check took 332 ms against 292 ms on the parent and 330 ms pre-series. Selecting the library through a dependency took 369 ms against 701 ms on the parent, and peak RSS fell from 210 MiB to 54 MiB. After changing the import, the same two checks took 329 ms and 360 ms. The largest median increase on either small fixture was 0.66 ms.

## End-to-end check

Times are median milliseconds from launch to exit. The interval is the paired bootstrap 95% interval for the median change from the parent. RSS is median peak compiler RSS in MiB, parent → candidate. The raw report includes p95, A/A noise, pre-series comparisons, toolchain and fixture fingerprints, and individual samples.

| Graph | Load | Edit | Pre-series ms | Parent ms | #395 ms | Change vs parent (95% interval) | Peak RSS MiB |
| --- | --- | --- | ---: | ---: | ---: | --- | ---: |
| Chain | direct | before | 5.40 | 4.46 | 5.06 | +13.4% (+9.1% to +19.8%) | 5.89 → 6.21 |
| Chain | dependency | before | 5.57 | 4.71 | 5.20 | +10.4% (+4.5% to +21.0%) | 6.01 → 6.21 |
| Chain | direct | after | 5.39 | 4.63 | 5.29 | +14.3% (+11.5% to +19.6%) | 5.88 → 6.19 |
| Chain | dependency | after | 5.56 | 4.76 | 5.36 | +12.6% (+8.4% to +17.5%) | 5.98 → 6.21 |
| Diamond | direct | before | 3.42 | 2.81 | 3.05 | +8.6% (-1.1% to +15.5%) | 5.59 → 5.95 |
| Diamond | dependency | before | 3.58 | 2.85 | 3.08 | +7.9% (+1.7% to +12.3%) | 5.62 → 5.99 |
| Diamond | direct | after | 3.45 | 2.89 | 3.14 | +8.8% (+1.9% to +15.9%) | 5.63 → 5.96 |
| Diamond | dependency | after | 3.64 | 2.97 | 3.03 | +2.1% (-3.3% to +8.7%) | 5.62 → 5.99 |
| Fanout | direct | before | 330.15 | 291.79 | 331.62 | +13.6% (+5.2% to +18.3%) | 48.96 → 49.61 |
| Fanout | dependency | before | 769.20 | 700.80 | 369.34 | -47.3% (-65.6% to -41.6%) | 210.07 → 53.64 |
| Fanout | direct | after | 321.53 | 297.01 | 329.34 | +10.9% (+1.8% to +15.7%) | 48.92 → 49.64 |
| Fanout | dependency | after | 656.51 | 640.83 | 359.98 | -43.8% (-50.6% to -40.3%) | 209.59 → 53.52 |

## Discovery, indexing and binding

The candidate-only probe times manifest source discovery and parsing, indexing the original ASTs, then binding imports and references for the selected library. The CLI timings above include semantic checking and workspace resolution as well. Reads count source-file reads by discovery. Hits count requests served from the discovery cache within that process. Each selected file is read once, including the shared diamond leaf.

| Graph | Edit | Units | Reads | Hits | Discovery ms | Index ms | Binding ms |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Chain | before | 34 | 34 | 33 | 1.05 | 0.26 | 0.44 |
| Chain | after | 34 | 34 | 33 | 1.03 | 0.25 | 0.43 |
| Diamond | before | 5 | 5 | 6 | 0.22 | 0.06 | 0.09 |
| Diamond | after | 5 | 5 | 6 | 0.21 | 0.06 | 0.09 |
| Fanout | before | 1002 | 1002 | 1 | 60.64 | 20.70 | 48.96 |
| Fanout | after | 1002 | 1002 | 1 | 62.10 | 21.31 | 50.02 |

## Reproduction

Build the locked release CLI in each checkout and build the probe in the candidate checkout. Set `PRE_SERIES`, `PARENT`, and `CANDIDATE` to the respective checkout paths. Set `HARNESS` to the checkout containing this report and its benchmark driver. The CLI versions identify the commits and the driver verifies matching lockfile, runtime and standard library source trees. The compiler check produces no program binary.

```sh
for dir in "$PRE_SERIES" "$PARENT" "$CANDIDATE"; do
  (cd "$dir" && cargo build --release --locked -p trout-cli)
done
cd "$CANDIDATE"
cargo build --release --locked -p trout-check --example namespace_resolve
export TROUT_STD_PATH="$CANDIDATE/std"
taskset -c 4 python3 "$HARNESS/benchmarks/namespace_resolve.py" \
  --baseline "$PARENT/target/release/trout" --candidate target/release/trout \
  --pre-series "$PRE_SERIES/target/release/trout" \
  --probe target/release/examples/namespace_resolve --aa --rounds 30 --out resolution.json.gz
```

[Raw samples and paired comparisons](baselines/issue-395-resolution.json.gz)
