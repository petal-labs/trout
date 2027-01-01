# Strict verification after local edits

This follow-up to the [first #396 comparison](namespace-396-proof-bindings.md) uses the same 100 modules, distinct preconditions and caller. It compares the previous proof cache (`be3599e`) with verifier read tracking (`cc91718`). Each edit starts from a separate copy of the cache populated by the cold run.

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

Each release binary ran nine times per case with alternating first position on a Linux x86-64 host. The benchmark was pinned to CPU 4 while the workspace coverage build used CPUs 0–2. Times are median milliseconds from launch to exit. The final two columns give median peak process RSS in MiB.

| Case | Same name, parent | Same name, candidate | Unique, parent | Unique, candidate | Same name RSS | Unique RSS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Cold | 26.18 | 22.26 | 22.93 | 31.44 | 8.47 → 8.36 | 8.41 → 8.36 |
| Warm | 13.77 | 10.94 | 14.20 | 13.79 | 7.82 → 7.91 | 7.96 → 7.91 |
| Rename alias | 31.37 | 13.06 | 33.47 | 15.20 | 8.47 → 8.29 | 8.33 → 8.25 |
| Retarget alias | 31.15 | 15.61 | 32.60 | 14.54 | 8.42 → 8.25 | 8.45 → 8.29 |
| Edit contract | 30.14 | 15.55 | 33.80 | 15.46 | 8.42 → 8.34 | 8.40 → 8.24 |
| Edit layout | 32.72 | 15.33 | 34.05 | 15.48 | 8.28 → 8.26 | 8.48 → 8.25 |
| Add unrelated function | 32.80 | 14.37 | 34.26 | 14.80 | 8.44 → 8.09 | 8.40 → 8.09 |

## Reproduce

Build each revision with `cargo build --locked --release -p trout-cli` and keep its binary. Set `PARENT` and `CANDIDATE` to those paths. From this checkout run

```sh
taskset -c 4 python3 benchmarks/namespace_proofs.py \
  --parent "$PARENT" --candidate "$CANDIDATE" --modules 100 --pairs 9 \
  --out benchmarks/baselines/issue-396-proof-reads.json.gz
```

For a mixed cache result the driver repeats the command outside the timer, with a fresh copy of the seed cache and `TROUT_TRACE_PROOF_RECHECKS=1`. It checks the verdicts and hit count against the timed run and records the names of the rechecked functions.

[Raw measurements, binary digests, per-symbol verdicts and invalidation sets](baselines/issue-396-proof-reads.json.gz)
