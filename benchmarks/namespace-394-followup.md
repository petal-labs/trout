# #394 verification and loader follow-up

The comparisons use release builds of the pre-series compiler (`9d8b5a1`), the original #394 compiler (`e2cf218`), and the follow-up (`7611777`). All ran on the same shared Linux x86-64 host. Each workflow and loader comparison alternated lanes for 30 measured pairs after two warmups. The workflow used the authenticated object cache. The loader used the same source for the `namespace_load` executable on both sides. Each process had to load the entry and every generated leaf.

## Paired results

| Comparison | Median peak loader RSS, 1,001 files, depth 16 | Median strict verify after a body edit | Pass / inconclusive / regression, loader | Pass / inconclusive / regression, workflow |
| --- | ---: | ---: | ---: | ---: |
| Original #394 → follow-up | 30,712 → 29,280 KiB | 4.58 → 4.82 ms | 13 / 23 / 0 | 13 / 19 / 3 |
| Pre-series → follow-up | 30,624 → 29,280 KiB | 5.01 → 5.39 ms | 8 / 25 / 3 | 16 / 17 / 2 |

All 12 loader RSS comparisons passed against #394. The 1,001-file result at depth 16 improved by 4.66% (95% interval −4.87% to −4.46%). Against pre-series the loader still flagged RSS at 10 leaves at depths 1 and 4 and at 100 leaves at depth 1. The original regression was reproduced on the same host before changing the loader. [Pre-fix reproduction](baselines/issue-394-followup-reproduction-load.json.gz) · [Direct loader comparison](baselines/issue-394-followup-direct-load.json.gz) · [Cumulative loader comparison](baselines/issue-394-followup-cumulative-load.json.gz)

A 120-pair repeat confirmed two of the three small-loader flags. At 10 leaves and depth 4, median peak RSS was 1,864 → 1,888 KiB (+24 KiB). At 100 leaves and depth 1, p95 was 4,120 → 4,128 KiB (+8 KiB). The 10-leaf depth-1 case passed on the repeat. All four RSS controls passed when both lanes used the same follow-up executable. Reproduce with `--load-only --modules 10 100 --depths 1 4 --pairs 120`. [Extended comparison](baselines/issue-394-followup-small-confirm.json.gz) · [Same-binary calibration](baselines/issue-394-followup-small-aa.json.gz)

Both full workflow comparisons were inconclusive on body-edit verification latency. The direct comparison flagged p95 verifier RSS after body, contract and unrelated edits. The cumulative comparison flagged p95 test-command time and time to first test after an unrelated edit. Median time to first test after a body edit was 475 ms in the cumulative run, above #224’s 100 ms objective. Every measured unchanged rebuild hit the authenticated object cache in both lanes, and each edited verification had zero disk proof hits and five writes. The #391 gate remains open on this shared Linux host. [Direct workflow](baselines/issue-394-followup-direct-workflow.json.gz) · [Cumulative workflow](baselines/issue-394-followup-cumulative-workflow.json.gz)

## Verification after a leaf-body edit

The largest increase we could localize inside the original #394 process was between opening the first source file and opening the proof cache. This interval includes loading and checking the workspace and preparing the cache lookup. The verifier copied the workspace AST again after checking, and scanned a cloned set of items for specification gaps even when the source contained no specification functions. The CLI now shares one snapshot between checking and verification. The verifier skips that scan when there are no specification functions to match.

| Median on the edited fixture | Pre-series | Original #394 | Follow-up |
| --- | ---: | ---: | ---: |
| Fresh-process strict verify, 600 trials pinned to one CPU, ms | 4.059 | 4.461 | 4.284 |
| Fresh-process strict verify, 100 unpinned trials, ms | 3.638 | 3.902 | 3.707 |
| Fresh-process `check`, same edited files, 100 unpinned trials, ms | 1.859 | 2.074 | 2.076 |
| Fresh-process `--version`, 100 unpinned trials, ms | 1.462 | 1.450 | 1.429 |
| First source open to first proof-cache access, µs | 369 | 513 | 408 |
| First cache access to last proof rename, µs | 655 | 664 | 641 |

On the pinned control, the follow-up was 3.95% faster than #394 at the median (paired 95% interval −6.11% to −1.80%). It was still 5.56% slower than pre-series (+2.39% to +7.69%). All 1,800 measured invocations produced valid verdicts with zero disk proof hits and five proof writes. A separate 100-trial run measured the intervals above by timing `open`, `rename` and the JSON write in the same binaries. Those intervals include filesystem work. [Focused comparison](baselines/issue-394-followup-verify-edit.json.gz) · [Phase, heap and mapping samples](baselines/issue-394-followup-profiles.json.gz)

The remaining difference also appeared during plain `check`. The `--version` control showed similar startup times, and the follow-up spent less time than pre-series from first cache access to last proof write. These controls localize further investigation to loading and semantic checking.

## Loose-file loader

At 1,001 files and depth 16, glibc measured 31,047,572 bytes of peak live heap before the series and 31,047,579 bytes in the original #394 build. The seven-byte increase was also present at 2, 11 and 101 files. Five end-of-load snapshots showed the same resident heap and anonymous memory on both original builds at 1,001 files. The standalone executable grew because clients linked destruction code for the index and its context even when they never queried it.

The parser now moves tokens into the AST. The database reuses the input vector during bulk loading, and the standard library directory is canonicalized once per batch. A depth-16 syscall trace counted 32,006 `readlink` calls, down from 36,006. Storing the destructor with the cached query result also lets the linker discard its code in the loose-file client. That change alone reduced the loader's GNU `size` text column from 2,926,571 to 2,903,867 bytes. The pre-series value was 2,899,811 bytes.

| Loader metric, 1,001 files at depth 16 | Pre-series | Original #394 | Follow-up |
| --- | ---: | ---: | ---: |
| Total allocated bytes, common std path | 45,382,831 | 45,430,878 | 44,546,576 |
| Peak live heap, bytes | 31,047,572 | 31,047,579 | 30,744,858 |

A stopped-process check on 101 files showed a median 2,032 KiB of resident data before the series and 1,998 KiB on the follow-up. Resident executable mappings were 876 and 940 KiB respectively. File-backed pages can affect process RSS even when heap use falls. A snapshot taken at output describes that instant only.

## Declaration index

Both 10,001-declaration layouts reproduced the reference identity digests across 30 randomized file orders and fresh directories. The unique-name fixture took 38.4 ms to build the index at the median and sustained 23.4 million lookups per second. The repeated-name fixture took 30.8 ms and sustained 27.4 million lookups per second. Index construction added 63,268 allocation calls over parsing on both layouts. The unique-name binder added 63,006. These are standalone measurements on a shared host. [Index samples and binder comparison](baselines/issue-394-followup-index.json.gz)

## Reproducing the paired runs

Build the release CLI, the runtime archive and the loader example in each checkout as described in the [benchmark instructions](README.md#paired-namespace-measurements). Copy the identical example source into revisions that predate it. Substitute the checkout for the desired reference in `BASE` and run the commands from the candidate checkout.

```sh
python3 benchmarks/namespace_bench.py ab --base-root "$BASE" --candidate-root . --out target/workflow.json
python3 benchmarks/namespace_bench.py ab --load-only --base-root "$BASE" --candidate-root . --out target/loader.json
python3 benchmarks/namespace_bench.py compare target/workflow.json
python3 benchmarks/namespace_bench.py compare target/loader.json
```

The comparison command also reads the compressed workflow and loader captures. Each capture includes the hashes of the binaries and fixtures, commands, cache outcomes, and raw trials. A positive lower bound on either the median or p95 paired interval flags the workload. An inconclusive interval leaves the gate open.

For the focused comparison, supply two or three checkouts in the desired order with the candidate last. On Linux, `taskset` pins the harness and all its children to one available CPU. The driver records the affinity, cycles through every lane ordering, and checks the proof result outside the timer. Each fresh process receives the same edited files and a new copy of a primed proof cache.

```sh
taskset -c 0 python3 benchmarks/namespace_verify_edit.py \
  --root base "$PRE_SERIES" --root before "$ORIGINAL_394" --root after . \
  --rounds 600 --out target/verify-edit.json
```

On glibc Linux the loader accepts the same newline-delimited `inputs` file for allocation and syscall measurements. Run these separately from the paired timings, from the generated fixture directory with the same `TROUT_STD_PATH` in each lane.

```sh
LD_PRELOAD=/usr/lib/x86_64-linux-gnu/libmemusage.so "$LOADER" inputs
strace -c -e trace=readlink "$LOADER" inputs
size "$LOADER"
```
