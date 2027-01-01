# Strict verification across 100 module owners

The parent is the #93 PR head (`651abe6`). The candidate is the #396 proof-binding implementation (`be3599e`). Each release binary ran nine times per case on Linux x86-64, pinned to CPU 4. The parent and candidate alternated first position between pairs. Each process verified 100 modules with distinct preconditions and a caller that passes zero. In the same-name fixture, all modules export `value`. The control gives each export a unique name.

## Wall time and peak memory

Times are median milliseconds from launch to exit. The last two columns show the median peak RSS in MiB for the parent and candidate.

| Case | Same name, parent | Same name, candidate | Unique, parent | Unique, candidate | Same name RSS | Unique RSS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Cold | 16.39 | 19.60 | 16.55 | 17.44 | 8.08 → 8.61 | 8.08 → 8.60 |
| Warm, unchanged | 8.02 | 9.69 | 8.00 | 8.75 | 7.61 → 7.99 | 7.61 → 8.18 |
| Rename alias | 19.12 | 21.12 | 18.19 | 20.75 | 8.16 → 8.55 | 8.12 → 8.55 |
| Retarget alias | 17.97 | 21.20 | 18.92 | 17.93 | 8.22 → 8.66 | 8.09 → 8.54 |
| Edit contract | 17.71 | 20.93 | 17.30 | 18.48 | 8.23 → 8.55 | 8.08 → 8.64 |
| Edit layout | 17.49 | 19.46 | 16.78 | 21.37 | 8.20 → 8.62 | 8.14 → 8.59 |
| Add unrelated function | 16.49 | 17.94 | 16.94 | 18.87 | 8.14 → 8.60 | 8.14 → 8.55 |

## Proof results and invalidation

Each edit began with a fresh copy of the cold run’s populated disk cache. The counts below agreed across both binaries, both naming schemes and all nine pairs.

| Case | Reports | Verification conditions | Disk hits | Disk writes |
| --- | ---: | ---: | ---: | ---: |
| Cold | 101 | 103 | 0 | 101 |
| Warm, unchanged | 101 | 103 | 101 | 0 |
| Rename alias | 101 | 103 | 0 | 101 |
| Retarget alias | 101 | 102 | 0 | 100 |
| Edit contract | 101 | 103 | 0 | 101 |
| Edit layout | 101 | 103 | 0 | 101 |
| Add unrelated function | 102 | 103 | 0 | 102 |

The warm run reused every proof. Retargeting the import from module 0 to module 1 changed the callee’s required argument from zero to one. The verifier refuted the caller and stored only the 100 proven reports. Every other case produced only proven reports.

Renaming the alias preserves its resolved declaration identity. The CLI’s persisted report key still covers all source bytes in the workspace, so every source edit in this fixture rechecked every report, including edits to an unrelated module. The raw capture lists each rechecked symbol and its verdict for each process.

## Reproduce

Build `trout` at each revision with `cargo build --locked --release -p trout-cli` and keep both binaries. From a checkout containing the benchmark, set `PARENT` and `CANDIDATE` to their paths and run

```sh
taskset -c 4 python3 benchmarks/namespace_proofs.py \
  --parent "$PARENT" --candidate "$CANDIDATE" --modules 100 --pairs 9 \
  --out benchmarks/baselines/issue-396-proof-bindings.json.gz
```

[Raw paired measurements, binary digests, host details and per-symbol verdicts](baselines/issue-396-proof-bindings.json.gz)
