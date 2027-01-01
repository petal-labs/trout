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

## Spec import and ghost helper changes

The next run compared the previous release build at `cc91718` with `f044f08` on the same 100-module function-contract workload. Each row shows parent → candidate medians across nine pairs, pinned to CPU 4. The CLI regression suite separately exercises scoped ghost aliases, dependency visibility and transitive spec locks.

| Case | Same name (ms) | Unique (ms) | Same name RSS (MiB) | Unique RSS (MiB) |
| --- | ---: | ---: | ---: | ---: |
| Cold | 21.49 → 20.71 | 22.44 → 20.92 | 8.64 → 8.54 | 8.70 → 8.48 |
| Warm | 10.23 → 11.01 | 11.06 → 10.84 | 8.25 → 8.02 | 8.13 → 8.12 |
| Rename alias | 11.48 → 11.19 | 10.99 → 11.39 | 8.44 → 8.55 | 8.45 → 8.39 |
| Retarget alias | 10.91 → 11.62 | 10.89 → 11.59 | 8.52 → 8.50 | 8.51 → 8.39 |
| Edit contract | 11.99 → 12.96 | 11.53 → 12.16 | 8.64 → 8.67 | 8.45 → 8.48 |
| Edit layout | 11.45 → 12.25 | 11.15 → 13.94 | 8.51 → 8.67 | 8.56 → 8.44 |
| Add unrelated function | 10.92 → 11.90 | 10.79 → 11.93 | 8.42 → 8.15 | 8.32 → 8.26 |

Cold verification was faster in both naming schemes. The largest slowdown was the uniquely named layout edit, from 11.15 to 13.94 ms. Median peak RSS rose by at most 0.16 MiB.

Both revisions produced identical per-symbol verdicts, VC counts, cache hits and writes, and rechecked the same functions in every case. All 101 reports were reused on a warm run. Retargeting the import rechecked and refuted only the caller.

To reproduce, build the two revisions above and run the same command with `--out benchmarks/baselines/issue-396-spec-scopes.json.gz`. [Raw measurements and binary digests](baselines/issue-396-spec-scopes.json.gz)

## Built-in and user-defined type names

After the #223 fix and the single-provider lock changes, we compared `f044f08` and `49107f1` on the same 100-module contract workload. Each entry shows parent → candidate medians across 30 alternating pairs on CPU 4.

| Case | Same name (ms) | Unique (ms) | Same name RSS (MiB) | Unique RSS (MiB) |
| --- | ---: | ---: | ---: | ---: |
| Cold | 23.03 → 23.28 | 23.15 → 23.16 | 8.59 → 8.52 | 8.56 → 8.55 |
| Warm | 11.26 → 11.61 | 11.41 → 11.26 | 8.19 → 8.06 | 8.19 → 8.17 |
| Rename alias | 11.37 → 11.32 | 12.56 → 11.59 | 8.62 → 8.54 | 8.57 → 8.45 |
| Retarget alias | 11.88 → 11.99 | 11.20 → 11.28 | 8.54 → 8.57 | 8.57 → 8.47 |
| Edit contract | 12.90 → 12.00 | 12.20 → 12.15 | 8.65 → 8.55 | 8.53 → 8.43 |
| Edit layout | 12.41 → 11.99 | 12.09 → 11.50 | 8.72 → 8.58 | 8.55 → 8.45 |
| Add unrelated function | 12.01 → 11.26 | 11.13 → 11.46 | 8.31 → 8.28 | 8.31 → 8.24 |

Both binaries produced identical verdicts, obligation counts, disk hits, disk writes and sets of rechecked functions in every case. All 101 warm reports were reused, and retargeting refuted only the caller. The #223 example is a separate conformance test. Its user-defined `Box[T]` now returns the expected 42 on MIR, Cranelift and LLVM.

A separate 60-pair comparison ran the five-function checker workload on the pre-series release build (`9d8b5a1`) and `49107f1` with matching standard libraries, runtime archives and Cargo locks. Median plain `check` was 1.69 → 1.54 ms. Median `check --json` was 1.51 → 1.45 ms. Both compilers returned zero diagnostics.

To reproduce the verification comparison, run the command above with `--pairs 30 --out benchmarks/baselines/issue-396-nominal-types.json.gz`. To reproduce the cumulative checker comparison, build both revisions in separate checkouts and run

```sh
taskset -c 4 python3 benchmarks/namespace_check.py --wall-only --rounds 60 \
  --root pre-series "$PRE_SERIES" --root candidate "$CANDIDATE_CHECKOUT" \
  --out benchmarks/baselines/issue-396-pre-series-check.json
```

[Verification samples and recheck sets](baselines/issue-396-nominal-types.json.gz) · [Pre-series check samples and paired intervals](baselines/issue-396-pre-series-check.json)

## Whole-PR comparison

The release build at `651abe6` has the same Git tree as the PR merge base (`12f5352`). We compared it directly with `49107f1` on Linux x86-64, using two warmup pairs followed by 30 measured pairs per workload on CPU 4. Median wall-time changes include paired bootstrap 95% intervals. RSS measures the verifier process. Both builds returned identical verdicts and VC counts for every input.

| Case | Names | Median (ms) | Median change (95% interval) | p95 (ms) | Median RSS (MiB) |
| --- | --- | ---: | ---: | ---: | ---: |
| Cold | same-name | 17.85 → 22.92 | +28.4% (+20.4%, +40.5%) | 22.77 → 30.80 | 8.01 → 8.55 |
| Cold | unique | 18.61 → 23.20 | +24.6% (+16.1%, +34.0%) | 23.48 → 30.53 | 7.88 → 8.55 |
| Warm | same-name | 8.96 → 11.86 | +32.4% (+20.5%, +43.4%) | 12.54 → 17.03 | 7.40 → 8.09 |
| Warm | unique | 8.76 → 11.31 | +29.0% (+18.3%, +38.7%) | 11.10 → 19.71 | 7.29 → 8.23 |
| Rename alias | same-name | 17.74 → 11.97 | -32.5% (-38.2%, -27.4%) | 95.27 → 15.02 | 7.93 → 8.56 |
| Rename alias | unique | 17.71 → 11.95 | -32.5% (-37.6%, -26.5%) | 22.30 → 17.10 | 7.89 → 8.42 |
| Retarget alias | same-name | 17.57 → 11.95 | -32.0% (-38.8%, -27.0%) | 21.73 → 14.80 | 8.02 → 8.57 |
| Retarget alias | unique | 17.33 → 12.17 | -29.8% (-33.3%, -23.0%) | 20.33 → 16.77 | 7.76 → 8.42 |
| Edit contract | same-name | 18.32 → 13.13 | -28.3% (-32.7%, -22.1%) | 26.37 → 17.55 | 8.02 → 8.54 |
| Edit contract | unique | 18.47 → 13.08 | -29.2% (-35.7%, -21.7%) | 22.92 → 21.54 | 7.82 → 8.46 |
| Edit layout | same-name | 18.31 → 12.47 | -31.9% (-36.0%, -21.7%) | 20.27 → 17.08 | 8.01 → 8.55 |
| Edit layout | unique | 17.64 → 12.75 | -27.7% (-32.5%, -21.8%) | 21.59 → 19.17 | 7.89 → 8.49 |
| Add unrelated function | same-name | 18.15 → 11.77 | -35.2% (-38.4%, -28.7%) | 23.61 → 15.22 | 7.89 → 8.25 |
| Add unrelated function | unique | 17.54 → 12.00 | -31.6% (-36.0%, -22.6%) | 21.79 → 18.65 | 7.79 → 8.28 |

The parent rechecked all 101 functions after an alias retarget. The candidate rechecked the caller, refuted it, and reused the 100 unaffected reports. Reproduce this run with the command above using `651abe6` as the parent, `49107f1` as the candidate, `--pairs 30` and `--out benchmarks/baselines/issue-396-pr-comparison.json.gz`. Run two untimed warmup pairs first. [Whole-PR measurements](baselines/issue-396-pr-comparison.json.gz)
