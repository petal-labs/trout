# Explicit public re-exports (#399)

Merged parent `67945e2` and candidate `d5f37b0` use the same locked dependencies, standard library and runtime. Both compile the direct-import controls. Only the candidate compiles the public facades. Each fixture has a separate application package. In the wide case, the library imports 1,000 functions from one implementation module. Adding `pub` to those imports gives the consumer 1,000 public paths. The diamond has two paths to the same original function. Depth counts the bindings traversed before reaching the original declaration.

Linux x86-64, AMD EPYC 9V74, CPU 4. Two warmups and 30 paired trials rotated the order of the parent, a second parent run for A/A calibration, the candidate with direct imports, and the candidate with re-exports. Each sample starts a fresh process. The loader probe times source discovery, indexing and binding in the library. The application check and surface query include package loading, semantic checking and JSON serialization.

## Import and query cost

Times are milliseconds. The CI column is the paired bootstrap 95% interval for the median check change from candidate direct to candidate facade. The p95 columns and compiler RSS use those same two inputs.

| Fixture | Parent direct check | Candidate direct check | Facade check | Change [95% CI] | p95 check, direct → facade | Check RSS, MiB | Surface query, direct → facade |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 exports | 37.19 | 40.80 | 45.33 | +11.1% [+3.0, +26.5] | 49.42 → 67.76 | 9.46 → 9.79 | 42.30 → 51.56 |
| Diamond | 3.49 | 2.95 | 3.02 | +2.5% [-16.6, +14.3] | 6.35 → 5.65 | 5.74 → 5.74 | 2.96 → 3.01 |
| Depth 1 | 3.66 | 3.29 | 3.64 | +10.7% [-7.4, +25.3] | 6.25 → 4.85 | 5.74 → 5.74 | 3.32 → 3.88 |
| Depth 8 | 4.48 | 3.95 | 4.18 | +5.7% [-4.5, +26.8] | 6.86 → 8.82 | 5.86 → 5.86 | 4.14 → 4.41 |
| Depth 32 | 6.71 | 5.54 | 5.87 | +6.1% [-3.7, +18.4] | 8.06 → 11.91 | 5.99 → 5.99 | 5.16 → 5.58 |

On the wide direct control, median check time went from 37.19 ms on the parent to 40.80 ms on the candidate. Publishing the 1,000 names added 4.53 ms to the candidate check and 342 KiB of peak RSS. The loader probe took 32.88 ms direct and 39.96 ms with the facade. Binding accounted for 3.24 ms and 6.79 ms, respectively. The surface query emitted 1,000 direct signatures or 2,000 signatures including the public names, approximately 23,639 and 38,793 entries per second. The p95 estimates are noisy. The raw results include A/A samples, median and p95 intervals, per-phase clocks, entry counts and peak RSS.

## Retargeting and generated code

Each diamond remap starts from a copy of a populated cache restored to its original directory. All 30 trials reused the unchanged object and all three cached proof reports. Changing the imported declaration returned 2 in place of 1, rebuilt the object and reused two of the three reports. The facade edit changed only the public binding. An integration test separately retargets a call to a function with a stronger precondition and observes a refuted verdict with the original proof cache.

| Median time (ms) | Parent direct | Candidate direct | Facade |
| --- | ---: | ---: | ---: |
| Unchanged build | 98.23 | 91.79 | 94.88 |
| Unchanged verify | 4.24 | 3.98 | 3.65 |
| Retargeted build | 139.59 | 138.97 | 139.01 |
| Retargeted verify | 5.10 | 4.12 | 4.15 |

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
