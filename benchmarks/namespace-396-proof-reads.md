# Strict verification after local edits

This run uses the same 100 modules, distinct preconditions and caller as the first #396 comparison. It compares the previous proof cache (`be3599e`) with verifier read tracking (`cc91718`). Each edit starts from a separate copy of the cache populated by the cold run.

## Invalidation and verdicts

The counts agreed across nine pairs and both naming schemes. Arrows go from the previous implementation to the candidate.

| Case | Reports | VCs | Disk hits | Disk writes | Rechecked |
| --- | ---: | ---: | ---: | ---: | ---: |
| Cold | 101 | 103 | 0 → 0 | 101 → 101 | 101 → 101 |
| Warm | 101 | 103 | 101 → 101 | 0 → 0 | 0 → 0 |
| Rename alias | 101 | 103 | 0 → 100 | 101 → 1 | 101 → 1 |
| Retarget alias | 101 | 102 | 0 → 100 | 100 → 0 | 101 → 1 |
| Edit contract | 101 | 103 | 0 → 99 | 101 → 2 | 101 → 2 |
| Edit layout | 101 | 103 | 0 → 99 | 101 → 2 | 101 → 2 |
| Add unrelated function | 102 | 103 | 0 → 101 | 102 → 1 | 102 → 1 |

The longer alias moved the caller’s diagnostic spans. Both that rename and the retarget rechecked only the caller. Retargeting to module 1 refuted the caller in every run. The contract edit rechecked the module 0 function and the caller that uses it. Adding a field before that function moved the spans of its contract, producing the same two rechecks. Adding an unrelated function checked only the new declaration. Every other verdict was proven. A separate CLI regression checks that renaming the alias without moving any spans reuses the caller as well.

Verification paths that read the entire workspace still validate the workspace fingerprint. A change to the contract-closure hash attached to a report also requires fresh verification.

## Wall time and peak memory

Each release binary ran nine times per case with alternating first position on a Linux x86-64 host. The benchmark was pinned to CPU 4 after the workspace tests and coverage export finished. Times are median milliseconds from launch to exit. The final two columns give median peak process RSS in MiB.

| Case | Same name, parent | Same name, candidate | Unique, parent | Unique, candidate | Same name RSS | Unique RSS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Cold | 21.15 | 24.95 | 19.87 | 24.35 | 8.46 → 8.70 | 8.40 → 8.65 |
| Warm | 10.21 | 11.50 | 9.95 | 11.19 | 7.86 → 8.07 | 8.02 → 8.20 |
| Rename alias | 21.10 | 11.74 | 21.26 | 10.94 | 8.41 → 8.44 | 8.44 → 8.58 |
| Retarget alias | 20.78 | 11.23 | 20.00 | 10.58 | 8.37 → 8.45 | 8.45 → 8.57 |
| Edit contract | 19.35 | 11.67 | 20.30 | 11.03 | 8.42 → 8.58 | 8.39 → 8.58 |
| Edit layout | 19.06 | 13.28 | 20.15 | 11.27 | 8.41 → 8.52 | 8.42 → 8.45 |
| Add unrelated function | 19.42 | 11.19 | 18.97 | 11.09 | 8.39 → 8.33 | 8.43 → 8.33 |

Across both naming schemes, post-edit verification took 10.58–13.28 ms. Cold verification added 3.80 ms with shared names and 4.48 ms with unique names.

## Reproduce

Build each revision with `cargo build --locked --release -p trout-cli` and keep its binary. Set `PARENT` and `CANDIDATE` to those paths. From this checkout run

```sh
taskset -c 4 python3 benchmarks/namespace_proofs.py \
  --parent "$PARENT" --candidate "$CANDIDATE" --modules 100 --pairs 9 \
  --out benchmarks/baselines/issue-396-proof-reads.json.gz
```

For a mixed cache result the driver repeats the command outside the timer, with a fresh copy of the seed cache and `TROUT_TRACE_PROOF_RECHECKS=1`. It checks the verdicts and hit count against the timed run and records the names of the rechecked functions.

[First #396 comparison](namespace-396-proof-bindings.md) · [Raw measurements, binary digests, per-symbol verdicts and invalidation sets](baselines/issue-396-proof-reads.json.gz)
