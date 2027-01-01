# Explicit public re-exports (#399)

Merged parent `67945e2` and candidate `35691ea` use the same locked dependencies, standard library and runtime. Both compile the direct-import controls. Only the candidate compiles the public facades. Each fixture has a separate application package. In the wide case, the library imports 1,000 functions from one implementation module. Adding `pub` to those imports gives the consumer 1,000 public paths. The diamond has two paths to the same original function. Depth counts the bindings traversed before reaching the original declaration.

Linux x86-64, AMD EPYC 9V74, CPU 4. Two warmups and 30 paired trials rotated the order of the parent, a second parent run for A/A calibration, the candidate with direct imports, and the candidate with re-exports. Each sample starts a fresh process. The loader probe times source discovery, indexing and binding in the library. The application check and surface query include package loading, semantic checking and JSON serialization.

## Import and query cost

Times are milliseconds. The CI column is the paired bootstrap 95% interval for the median check change from candidate direct to candidate facade. The p95 columns and compiler RSS use those same two inputs.

| Fixture | Parent direct check | Candidate direct check | Facade check | Change [95% CI] | p95 check, direct → facade | Check RSS, MiB | Surface query, direct → facade |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 exports | 41.48 | 41.12 | 52.07 | +26.6% [+9.5, +39.6] | 78.43 → 93.73 | 9.48 → 9.82 | 44.32 → 57.41 |
| Diamond | 3.48 | 3.81 | 4.18 | +9.5% [-10.8, +42.5] | 8.96 → 7.93 | 5.77 → 5.76 | 3.22 → 3.58 |
| Depth 1 | 3.36 | 3.39 | 3.79 | +11.6% [-9.8, +26.8] | 5.20 → 5.42 | 5.77 → 5.73 | 3.44 → 3.53 |
| Depth 8 | 3.77 | 3.64 | 3.73 | +2.4% [-8.0, +10.7] | 4.68 → 4.68 | 5.84 → 5.77 | 3.73 → 3.66 |
| Depth 32 | 6.09 | 5.87 | 5.90 | +0.5% [-8.2, +10.2] | 7.80 → 8.00 | 6.02 → 6.01 | 5.70 → 6.05 |

On the wide direct control, median check time went from 41.48 ms on the parent to 41.12 ms on the candidate. Publishing the 1,000 names added 10.95 ms to the candidate check and 346 KiB of peak RSS. The loader probe took 32.26 ms direct and 41.61 ms with the facade. Binding accounted for 3.24 ms and 7.39 ms, respectively. The surface query emitted 1,000 direct signatures or 2,000 signatures including the public names, approximately 22,560 and 34,840 entries per second. The p95 estimates are noisy. The raw results include A/A samples, median and p95 intervals, per-phase clocks, entry counts and peak RSS.

## Retargeting and generated code

Each diamond remap starts from a copy of a populated cache restored to its original directory. All 30 trials reused the unchanged object and all three cached proof reports. Changing the imported declaration returned 2 in place of 1, rebuilt the object and reused two of the three reports. The facade edit changed only the public binding. An integration test separately retargets a call to a function with a stronger precondition and observes a refuted verdict with the original proof cache.

| Median time (ms) | Parent direct | Candidate direct | Facade |
| --- | ---: | ---: | ---: |
| Unchanged build | 98.46 | 101.97 | 96.82 |
| Unchanged verify | 4.46 | 4.37 | 4.32 |
| Retargeted build | 142.45 | 144.46 | 147.93 |
| Retargeted verify | 4.38 | 4.65 | 4.96 |

The parent, direct candidate and facade each emitted three proof reports with three obligations. The two implementation functions and application entry were the only Trout functions in the object symbol tables. The direct and facade objects had identical disassembly on both targets. The stripped native binary was 4,344 bytes with 262 bytes of text and 8 bytes of data. The stripped freestanding Wasm binary was 125 bytes with a 16-byte code section. The facade native executable used 512 KiB of peak RSS in the separate runtime observation.

On the five protected controls (`noop`, `hello`, `sieve`, `matmul_f64` and `json_parse`), all output checksums and stripped binary sizes matched for Cranelift and all three LLVM profiles. The control runs were smoke tests with three timing samples. The paired namespace measurements cover Linux x86-64. macOS ARM64 timing was unavailable.

## Reproduction

In both checkouts build the locked CLI and loader probe. Make LLVM inspection tools available on `PATH`. Use a matching native runtime archive and the freestanding Wasm archive.

```sh
cargo build --release --locked -p trout-cli -p trout-check --bin trout --example namespace_resolve
TROUT_STD_PATH="$PWD/std" TROUT_RT_ARCHIVE="$NATIVE_RT" taskset -c 4 \
  python3 benchmarks/namespace_reexports.py \
    --parent "$PARENT/target/release/trout" --candidate target/release/trout \
    --wasm-rt "$WASM_RT" --output benchmarks/baselines/issue-399-reexports.json.gz
TROUT_BIN="$CLI" TROUT_RT_ARCHIVE="$NATIVE_RT" python3 benchmarks/run.py \
  --langs trout --only noop,hello,sieve,matmul_f64,json_parse --warmup 2 --runs 3 --out controls.json
```

[Paired trials, input hashes, proof and object checks](baselines/issue-399-reexports.json.gz) · [Protected control results](baselines/issue-399-controls.json.gz)
