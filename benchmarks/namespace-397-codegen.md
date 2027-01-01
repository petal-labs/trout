# Module isolation from MIR to the linked artifact (#397)

The #393 response project calls the JSON and HTML encoders, constructs two distinct client layouts, and reads both. The unique-name control performs the same operations in one file. Every recorded native executable, Wasm module and MIR run printed `42, 43, 7, 11` in order.

## Build and execution

Medians over 30 alternating parent/candidate pairs after two warm-up pairs per case. An arrow gives parent → candidate. Clean and warm times cover the entire CLI process. RSS is peak memory during the clean build. Runtime includes process startup and, for Wasm, Node startup and instantiation.

| Profile and fixture | Clean (ms) | Warm (ms) | Peak RSS (MiB) | Runtime (ms) | Stripped (bytes) |
| --- | ---: | ---: | ---: | ---: | ---: |
| cranelift/control | 181.46 → 172.88 | 118.51 → 119.36 | 66.4 → 66.5 | 1.30 → 1.32 | 8016 → 8016 |
| cranelift/collision | 170.08 → 174.97 | 119.97 → 118.36 | 66.4 → 66.4 | 1.29 → 1.28 | 8016 → 8016 |
| llvm/control | 216.90 → 210.56 | 110.23 → 108.08 | 66.4 → 66.4 | 1.18 → 1.17 | 7736 → 7736 |
| llvm/collision | 199.44 → 208.10 | 107.75 → 104.38 | 66.4 → 66.5 | 1.17 → 1.15 | 7736 → 7736 |
| wasm32-unknown-unknown/control | 107.85 → 108.72 | 34.92 → 42.22 | 55.8 → 55.8 | 62.52 → 54.11 | 298 → 338 |
| wasm32-unknown-unknown/collision | 103.34 → 102.50 | 32.09 → 43.56 | 55.9 → 55.8 | 60.34 → 57.75 | 437 → 738 |
| wasm32-wasip1/control | 208.58 → 213.60 | 156.00 → 143.50 | 67.4 → 67.4 | 53.54 → 55.10 | 950 → 950 |
| wasm32-wasip1/collision | 212.51 → 221.54 | 157.14 → 155.82 | 67.4 → 67.5 | 50.22 → 58.50 | 950 → 950 |

## Phase timing and cache behavior

The candidate records lowering including declaration bindings, object lookup or compilation, and linking or writing. The parent CLI exposes aggregate compile time. Both report wall time and cache hits on the same command. Times below are candidate clean-build medians in milliseconds. The last two columns give paired median wall-time changes with bootstrap 95% intervals in percent.

| Profile and fixture | MIR lowering | Object | Link | Clean delta [95% CI] | Warm delta [95% CI] |
| --- | ---: | ---: | ---: | ---: | ---: |
| cranelift/control | 0.518 | 4.029 | 151.472 | -4.7% [-19.0, +6.4] | +0.7% [-22.1, +12.7] |
| cranelift/collision | 0.529 | 3.756 | 151.352 | +2.9% [-13.6, +18.2] | -1.3% [-14.4, +9.0] |
| llvm/control | 0.449 | 65.718 | 147.212 | -2.9% [-10.7, +9.5] | -2.0% [-7.4, +4.1] |
| llvm/collision | 0.468 | 64.010 | 137.471 | +4.3% [-2.4, +16.3] | -3.1% [-6.1, +3.6] |
| wasm32-unknown-unknown/control | 0.479 | 72.061 | 27.916 | +0.8% [-4.3, +7.1] | +20.9% [-16.5, +50.1] |
| wasm32-unknown-unknown/collision | 0.494 | 64.826 | 27.735 | -0.8% [-9.1, +7.2] | +35.7% [+7.5, +62.2] |
| wasm32-wasip1/control | 0.466 | 58.861 | 151.415 | +2.4% [-1.6, +10.2] | -8.0% [-11.4, +0.1] |
| wasm32-wasip1/collision | 0.496 | 63.394 | 155.573 | +4.2% [-6.1, +12.8] | -0.8% [-10.0, +10.6] |

Every cold build missed and every unchanged rebuild hit on both compilers. Reversing the sibling import order with the candidate reused the object on all four profiles. The integration regression separately retargets an import to a different declaration, requires a miss, and checks the resulting output.

## MIR and generated code

The independent probe runs release-mode lowering and the MIR interpreter before native code generation. The candidate also binds source declaration origins during the lowering interval.

| Fixture | Lowering (µs) | Interpreter (µs) | MIR steps |
| --- | ---: | ---: | ---: |
| control | 497.18 → 637.67 | 67.12 → 65.83 | 47 → 47 |
| collision | 486.85 → 719.94 | 69.37 → 68.49 | 47 → 47 |

| Profile and fixture | Code (bytes) | Data (bytes) | Exported names, parent → candidate |
| --- | ---: | ---: | ---: |
| cranelift/control | 3291 → 3291 | 8 → 8 | 7 → 7 |
| cranelift/collision | 3291 → 3291 | 8 → 8 | 7 → 7 |
| llvm/control | 3003 → 3003 | 8 → 8 | 7 → 7 |
| llvm/collision | 3003 → 3003 | 8 → 8 | 7 → 7 |
| wasm32-unknown-unknown/control | 103 → 103 | 0 → 0 | 8 → 8 |
| wasm32-unknown-unknown/collision | 103 → 103 | 0 → 0 | 8 → 8 |
| wasm32-wasip1/control | 764 → 764 | 0 → 0 | 2 → 2 |
| wasm32-wasip1/collision | 764 → 764 | 0 → 0 | 2 → 2 |

Native counts are defined global symbols in the emitted object. Wasm counts are module exports. The LLVM collision and control objects each have four direct calls to `trout_rt_print_i64`. The compiler folded the encoder and reader results. Neither object gained an indirect call or an initialization routine. WASI exports `_start` and `memory`. The freestanding export section includes the owner-qualified names of constructors and methods, increasing the stripped collision fixture by 301 bytes. The recorded section sizes and disassembly distinguish that metadata from executable code.

## Tail latency and calibration

Both sides of the A/A run used the candidate CLI and MIR probe. Each row compares 30 pairs per run. The A/B columns show parent and candidate p95 times and the paired 95% interval for the change. The calibration column gives the median A/A change and its interval. Program RSS is measured separately from the compiler and includes the Node engine for Wasm.

| Profile and fixture | Build | p95 parent → candidate (ms) | p95 change [95% CI] | A/A median change [95% CI] |
| --- | --- | ---: | ---: | ---: |
| cranelift/control | clean | 1160.28 → 872.82 | -24.8% [-82.6, +110.7] | +5.7% [-1.0, +19.9] |
| cranelift/control | warm | 255.35 → 255.31 | -0.0% [-77.4, +163.6] | +2.7% [-1.0, +8.8] |
| cranelift/collision | clean | 601.66 → 629.70 | +4.7% [-71.2, +256.2] | +2.1% [-2.2, +6.9] |
| cranelift/collision | warm | 227.78 → 209.46 | -8.0% [-71.1, +49.3] | +2.5% [-2.2, +4.3] |
| llvm/control | clean | 675.83 → 674.77 | -0.2% [-56.6, +151.5] | +3.6% [+0.3, +6.9] |
| llvm/control | warm | 233.11 → 403.32 | +73.0% [-47.6, +453.9] | +1.1% [-1.3, +5.5] |
| llvm/collision | clean | 673.87 → 435.67 | -35.3% [-71.2, +55.5] | +7.3% [+0.2, +19.4] |
| llvm/collision | warm | 124.66 → 264.85 | +112.5% [+0.9, +662.2] | +3.0% [-2.9, +6.9] |
| wasm32-unknown-unknown/control | clean | 214.25 → 199.20 | -7.0% [-56.8, +145.3] | -0.5% [-5.7, +1.6] |
| wasm32-unknown-unknown/control | warm | 72.32 → 63.54 | -12.1% [-27.1, +243.8] | -0.6% [-5.0, +2.3] |
| wasm32-unknown-unknown/collision | clean | 401.67 → 252.47 | -37.1% [-68.7, +13.8] | -0.0% [-8.6, +9.0] |
| wasm32-unknown-unknown/collision | warm | 113.47 → 63.90 | -43.7% [-66.4, +13.4] | -6.4% [-20.3, +16.6] |
| wasm32-wasip1/control | clean | 258.02 → 603.26 | +133.8% [-17.2, +215.5] | +0.5% [-3.2, +4.0] |
| wasm32-wasip1/control | warm | 293.00 → 481.42 | +64.3% [-58.2, +303.3] | +1.9% [-0.3, +6.0] |
| wasm32-wasip1/collision | clean | 364.47 → 431.94 | +18.5% [-33.9, +72.0] | +0.1% [-3.6, +3.5] |
| wasm32-wasip1/collision | warm | 234.40 → 394.36 | +68.2% [-41.6, +199.2] | +1.7% [-3.0, +4.6] |

| Profile and fixture | Program peak RSS (MiB) | Warm builds per second |
| --- | ---: | ---: |
| cranelift/control | 0.50 → 0.50 | 8.44 → 8.38 |
| cranelift/collision | 0.50 → 0.50 | 8.34 → 8.45 |
| llvm/control | 0.50 → 0.50 | 9.07 → 9.25 |
| llvm/collision | 0.50 → 0.50 | 9.28 → 9.58 |
| wasm32-unknown-unknown/control | 27.34 → 27.34 | 28.64 → 23.69 |
| wasm32-unknown-unknown/collision | 27.34 → 27.34 | 31.16 → 22.96 |
| wasm32-wasip1/control | 28.46 → 28.46 | 6.41 → 6.97 |
| wasm32-wasip1/collision | 28.46 → 28.46 | 6.36 → 6.42 |

[Raw A/A calibration](baselines/issue-397-codegen-aa.json.gz)

## Reproduction

The parent CLI reports `trout 0.2.0+49107f107752e8f84ff1eecd266986c7e49fe70e`. Its compiler sources match merge `de5e03c` from #407. The candidate reports `trout 0.2.0+ea6aa3b28ded78753be28ae7a8e71824ccdeffb2`. Later editor and layout-query presentation fixes do not change the compiled fixture. Measurements used Linux x86-64, an AMD EPYC 9V74, CPU 4, rustc 1.101.0 and LLVM 19. Workspace tests ran on separate cores. The raw report includes binary, probe, runtime and fixture hashes.

Build the candidate with `cargo build --release --locked -p trout-cli --bin trout --example namespace_mir`. Build the parent MIR probe against the #407 tree using the same example with the candidate-only `bind_origins` call removed. Set `TROUT_RT_ARCHIVE` to the matching native archive, `TROUT_STD_PATH` to the standard library, and put Rust’s LLVM tools on `PATH`. The target runtime directory contains a subdirectory per Wasm target, including the WASI sysroot.

```sh
taskset -c 4 python3 benchmarks/namespace_codegen.py \
  --parent target/397/parent \
  --parent-mir-probe target/397/probe-build/release/examples/namespace_mir \
  --candidate target/release/trout --mir-probe target/release/examples/namespace_mir \
  --target-runtimes target/namespace-tools \
  --out benchmarks/baselines/issue-397-codegen.json.gz
```

[Raw paired measurements, symbols and sections](baselines/issue-397-codegen.json.gz)
