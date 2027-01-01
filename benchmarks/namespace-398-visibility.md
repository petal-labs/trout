# Module and package visibility (#398)

Release builds of the merged parent (`8603e2c`) and candidate (`56decb1`) checked the same 100-module fanout and its dependent workspace member. Each leaf declares 34 module-private, 33 package-only and 33 public functions. A public library entry calls one package-only function in each leaf, and the application calls that entry. The parent uses its implicit sibling-access spelling for package-only functions. The two entry modules add two functions to the 10,000 declarations.

Linux x86-64, one pinned CPU, two warmups and 30 trials with a second parent run in each trial for A/A calibration. The harness rotates the order of the three processes. The binding clock excludes discovery and indexing. Surface timing includes loading, checking and JSON serialization. RSS comes from fresh compiler processes.

| Measurement | Median, parent → candidate | p95, parent → candidate | Median change [paired 95% CI, %] | A/A median change |
| --- | ---: | ---: | ---: | ---: |
| Binding only (ms) | 26.14 → 25.12 | 104.63 → 47.40 | -3.9% [-42.0, +10.9] | -6.4% |
| Discovery, index and binding (ms) | 76.91 → 72.15 | 174.56 → 93.00 | -6.2% [-15.8, +8.1] | -2.8% |
| Dependent check (ms) | 172.28 → 151.28 | 921.07 → 324.25 | -12.2% [-16.9, +1.6] | -1.6% |
| Public surface query (ms) | 210.43 → 192.53 | 964.08 → 239.50 | -8.5% [-24.0, -5.2] | +0.0% |
| Load peak RSS (MiB) | 16.29 → 16.40 | 16.45 → 16.47 | +0.7% [+0.3, +0.8] | -0.0% |
| Check peak RSS (MiB) | 32.01 → 30.73 | 32.14 → 30.87 | -4.0% [-4.0, -3.8] | -0.0% |
| Surface peak RSS (MiB) | 45.86 → 44.62 | 45.99 → 44.73 | -2.7% [-2.7, -2.5] | +0.0% |

The parent returned 10,002 signatures. The candidate returned the 3,300 public leaf functions and the library entry. Median check throughput went from 58,046 to 66,102 leaf declarations per second. Binding timings have wide intervals. The load RSS increase was 110 KiB. The samples show no drastic regression.

Both native executables returned 100, occupied 146,648 bytes stripped, and contained 142,411 bytes of text and 8 bytes of data. The separately measured program peak RSS was 672 KiB on the parent and 656 KiB on the candidate. Both clean builds missed the object cache and both unchanged rebuilds hit. Narrowing `answer` from public to package-only (private on the parent) made both warm builds reject the dependent. The candidate reported E0150 with the application use and library definition. Restoring the original visibility yielded an object-cache hit on both versions. Build, denied-edit and execution measurements are single observations. The paired timing comparison covers Linux x86-64.

## Reproduction

Build each revision in its own checkout with locked dependencies using `cargo build --release --locked -p trout-cli` and `cargo build --release --locked -p trout-check --example namespace_resolve`. Use the matching native runtime archive. From the candidate checkout, with `PARENT` pointing to the parent checkout, run

```sh
TROUT_RT_ARCHIVE="$PWD/target/runtime/libtrout_rt.a" taskset -c 4 \
  python3 benchmarks/namespace_visibility.py \
  --parent "$PARENT/target/release/trout" --candidate target/release/trout \
  --parent-probe "$PARENT/target/release/examples/namespace_resolve" \
  --candidate-probe target/release/examples/namespace_resolve \
  --parent-std "$PARENT/std" --candidate-std std \
  --output benchmarks/baselines/issue-398-visibility.json.gz
```

[Raw samples, confidence intervals, toolchain and input hashes, cache observations and diagnostics](baselines/issue-398-visibility.json.gz)
