# UI C-spike: wgpu-native memory footprint and live resize (#199)

Status: measured on one machine (Apple M1 Pro, macOS 27.2.1, `aarch64-apple-darwin`).
Harness: [`ui-wgpu-native-spike/harness.m`](ui-wgpu-native-spike/harness.m) (NSWindow + CAMetalLayer + wgpu surface).

## Builds compared

| Build | Archive size | Notes |
| --- | --- | --- |
| Official `v29.0.1.1` release | 34.4 MB | upstream prebuilt |
| Custom, Metal+WGSL only | 29.7 MB | `cargo build --release --no-default-features --features wgsl,metal` |
| Custom, size-tuned | 9.6 MB | same features, plus `lto=fat`, `opt-level=s`, `panic=abort`, `codegen-units=1`, `strip=symbols` (env `CARGO_PROFILE_RELEASE_*`) |

The custom builds take about 35 s each on this machine. The pinned toolchain is 1.93 per upstream `rust-toolchain.toml`; the spike used the local rustc.

## Memory (device creation, first buffer + 1024² texture)

| Build | RSS before | RSS after device | RSS after first block | phys footprint after block |
| --- | --- | --- | --- | --- |
| Official | 40.2 MiB | 44.7 | 44.9 | 11.9 MiB |
| Custom Metal-only | 40.2 | 44.3 | 44.7 | 11.9 |
| Custom size-tuned | 40.0 | 42.8 | 42.9 | 11.5 |

**The 128 MiB first-block figure from the issue did not reproduce on this hardware.** With the official build,
device creation and a first allocation add under 5 MiB of RSS on an Apple M1 Pro (unified memory), so there is no
large gap for a custom build to recover. Blood's number may be specific to discrete GPUs, other wgpu versions, or
other allocator hints; this spike did not test those. GPU-side allocation (`MTLDevice.currentAllocatedSize` of the
wgpu device) was not captured because wgpu-native does not expose its `MTLDevice`; Instruments would be needed.
What a custom build does buy here is archive size (34 MB → 9.6 MB), not runtime memory.

## Live-resize (240 frames, `setContentSize:` + `drawableSize` + `wgpuSurfaceConfigure` every frame, `Fifo`)

| Build | p50 | p95 | p99 | max |
| --- | --- | --- | --- | --- |
| Official | 8.35 ms | 11.17 | 13.61 | 49.46 |
| Custom Metal-only | 8.34 | 10.55 | 16.47 | 43.03 |
| Custom size-tuned | 8.34 | 10.43 | 11.81 | 40.16 |

p50 matches the 120 Hz display. A real window was created and presented to in this session, but resizing was
scripted (not a user drag through the system's live-resize loop), and reconfiguring on every frame produced
a few 40-50 ms outliers in all builds (likely the first reconfigure/window-server hand-off; not isolated).
A human-driven drag, `presentsWithTransaction`, and `displaySyncEnabled` variants remain unmeasured and are the
follow-up for #200. No stutter attributable to the official-vs-custom choice was observed.

## Linking through `[ffi.<name>.<triple>]`

The size-tuned archive was linked into a Trout program through a pinned table
(`archive`, `sha256`, `frameworks = ["Metal","QuartzCore","AppKit","Foundation","IOKit","CoreFoundation"]`, `libs = ["objc"]`)
and called `wgpuGetVersion` from a `trusted extern "C"` block. It linked and ran, returning the same value as the same
call from C. This validates #191's framework and archive linking on a real Metal-dependent archive. It does not yet
exercise `wgpuCreateInstance`/surfaces from Trout (needs pointer-handle FFI types in the #200 bindings).

## Recommended signed-archive pipeline for #200

1. Pin the upstream source by tag **and** commit (`wgpu-native` with submodules) in the `trout-ui-native` package.
2. Build in CI with a fixed Rust toolchain: `cargo build --release --locked --target aarch64-apple-darwin --no-default-features --features wgsl,metal` with the size-tuned profile above. Use `SOURCE_DATE_EPOCH` and `-C link-arg=-Wl,-no_uuid`-style flags where supported to push toward reproducibility; verify by building twice and comparing sha256 (not yet done in this spike).
3. Publish `libwgpu_native.a` as a release asset together with its sha256 and a Sigstore signature (the registry already verifies Sigstore/Rekor for packages).
4. The package manifest pins the asset: `[ffi.wgpu.aarch64-apple-darwin] archive = ... sha256 = ...`; `trout build` already refuses a mismatching archive before the linker runs. Only the root `trout.toml` grants `[trust].ffi`.
5. `trout.lock` records each pinned archive as `ffi_archives = ["<ffi>@<triple>=<sha256>"]` and `trout query trust-audit` lists per-target archives as `ffi_archive` entries (done). `native/build.sh` emits the manifest stanza (`ffi-native.<triple>.toml`) and, with `TROUT_SIGN_ARCHIVE=1`, a Sigstore bundle via `cosign sign-blob`; `trout registry verify-archive` verifies that bundle against a registry root; checking it automatically at fetch/build time is still open. Reproducibility: with `libtool -D`, two builds of the arm64 and of the x86_64 archive each give identical sha256 (same toolchain and inputs). The x86_64 archive was only link-checked under Rosetta, not run as a window.

## Not done

- No build of other triples (`x86_64-apple-darwin`).
- No reproducibility proof (double-build comparison), no actual signing.
- No GPU memory counters; no human-driven resize drag.
