# Trout UI Phase 0 Render Spikes (0A & 0B)

This document records the reproducible benchmark harness, measured results, visual verification, and **Phase 3 Go/No-Go decision** for GitHub issue **#194** (Spikes 0A and 0B of the Trout UI Architecture Plan).

## 1. Goals & Harness Architecture

Before committing Phase 3 (`trout-ui-web`) to a WebGPU-primary + thin Canvas 2D fallback architecture, Phase 0 validates two high-risk hypotheses with real browser execution:

1. **Spike 0A (WebGPU vs. Canvas 2D at 120 Hz, 8.33 ms budget):** Feed both renderers the **exact same canonical culled flat draw-command buffer** emitted by a pure, zero-effect, zero-allocation Trout `wasm32-unknown-unknown` kernel across four workloads:
   - **Steady scroll:** 10,000-node virtualized list (2,000 rows × 5 nodes/row: card, avatar dot, badge pill, progress bar track + fill, plus header) culled by Trout Wasm to visible items (121 rounded rects + 49 text commands).
   - **Dense grid:** 2,000 simultaneously visible cells (50 × 40) emitting 2,000 bordered cells + 2,000 text labels (11,370 glyphs).
   - **Live viewport resize (`Relayout`):** 40 consecutive viewport resizes spanning `800×560` through `1440×920` with live re-layout and re-culling every frame.
   - **Cold start & headless/VM fallback:** First-frame startup cost, headless CI PNG rendering (`trout ui png`), and automatic Canvas 2D fallback when WebGPU is unavailable or broken.
2. **Spike 0B (WebGPU Offscreen Canvas 2D → Glyph Atlas + HiDPI + CJK):** Validate the zero-font-shaper-in-Wasm text strategy using an offscreen 2D canvas rasterizing into a shelf-packed WebGPU `rgba8unorm` texture atlas at **`1x`, `1.25x`, `1.5x`, and `2x` DPR**, measuring:
   - Cold Japanese/CJK glyph-miss bursts (358 unique kanji/kana/Latin glyphs on frame 0; 428 total across 26 frames).
   - Warm CJK steady-scroll frame latency across all four DPRs.
   - Atlas eviction thrashing under a deliberately undersized `256×256` atlas at `1.5x` DPR.
   - Side-by-side visual crispness of fractional (`1.5x`) and Retina (`2.0x`) DPR PNG snapshots against Canvas 2D.

### Reproducible Harness Files

| File | Responsibility |
| --- | --- |
| `benchmarks/ui_web_spike/draw_kernel.tr` | Pure, strictly verified Trout kernel (`wasm32-unknown-unknown`, Host ABI v1) emitting `12`-word rect commands and `6`-word text commands in `1/64 pt` fixed-point units |
| `benchmarks/ui_web_spike/renderer_canvas2d.mjs` | ~150-line Canvas 2D fallback reading Trout Wasm linear memory directly (`BigInt64Array`) |
| `benchmarks/ui_web_spike/renderer_webgpu.mjs` | Instanced SDF rounded-rect/border/clip WGSL pipeline + instanced glyph-quad WGSL pipeline + shelf-packed `GlyphAtlas` + startup swapchain self-test |
| `benchmarks/ui_web_spike/spike.mjs` & `spike.html` | Browser driver executing Spike 0A, Spike 0B, and deterministic PNG snapshot scenes over `http://localhost` (secure context) |
| `benchmarks/ui_web_spike/run_spike.py` | End-to-end Playwright + Chrome runner that builds `draw_kernel.wasm`, runs both default headless Chrome and WebGPU Vulkan SwiftShader Chrome, and saves JSON + PNGs |

To reproduce locally (requires `trout`, `clang` + `rust-lld` for wasm32, `python3`, `playwright`, and Chrome/Chromium):

```sh
cargo build --locked -p trout-cli
python3 benchmarks/ui_web_spike/run_spike.py --out-dir /tmp/trout-ui-spike
```

## 2. Measurement Environment & Caveats

- **Browser:** Headless Google Chrome `158.0.0.0` (`X11; Linux x86_64`) via Playwright over `http://localhost` (secure context).
- **Wasm Kernel (`draw_kernel.tr`):**
  - `trout fmt --check`: pass
  - `trout verify --strict`: pass (`2` proven, `0` refuted, `0` unknown, `13` checked)
  - `trout build --bin --target wasm32-unknown-unknown --lto=thin`: **4,196 bytes raw / 1,921 bytes gzipped** (**3.2%** of the 60 KB gzipped Phase 3 Wasm budget), **0 Wasm imports**.
- **Two Chrome launch profiles tested:**
  1. **Default headless Chrome (no GPU flags):** `navigator.gpu` is exposed on `localhost`, `requestAdapter()` resolves to `null`, triggering automatic fallback to Canvas 2D (`fallbackTriggered: true`).
  2. **WebGPU Vulkan SwiftShader Chrome** (`--enable-unsafe-webgpu --use-vulkan=swiftshader --enable-features=Vulkan --ignore-gpu-blocklist`): Exposes a real WebGPU device (`vendor: "google"`, `architecture: "swiftshader"`, `isFallbackAdapter: true`).
- **Important SwiftShader Caveat (CPU Frame Time vs. Software GPU Time):**
  - SwiftShader executes Vulkan fragment shaders on CPU threads, so `endToEndMs` (`await device.queue.onSubmittedWorkDone()`) includes software CPU rasterization (45–449 ms/frame), which is orders of magnitude slower than any hardware GPU (< 1 ms for 13,000 2D quads).
  - Therefore, the tables below report **both** main-thread submission cost (`cpuFrameMs` = resize + Wasm + staging pack + atlas upload + `queue.submit`) and full synchronization (`endToEndMs` = including `onSubmittedWorkDone()`). Main-thread `cpuFrameMs` directly predicts hardware-GPU 120 Hz headroom, while SwiftShader `endToEndMs` directly exposes why production must **not** select software fallback adapters over Canvas 2D.
- **Headless Linux Swapchain Discovery:**
  - On Linux headless Chrome 158 with `--use-vulkan=swiftshader`, `navigator.gpu.requestAdapter()` succeeds, but submitting a render pass to `canvas.getContext("webgpu").getCurrentTexture()` terminates the Dawn instance (`OperationError: A valid external Instance reference no longer exists.`) due to missing headless Ozone/DMA-BUF swapchain interop.
  - Rendering to an offscreen `GPUTexture` (`rgba8unorm`, `RENDER_ATTACHMENT | COPY_SRC`) on the same Vulkan SwiftShader device executes the exact same `RECT_WGSL` and `GLYPH_WGSL` shaders, `copyExternalImageToTexture` atlas uploads, and `onSubmittedWorkDone()` synchronization with zero errors, and `copyTextureToBuffer` readback captures the exact rendered pixels for visual PNG comparison.
  - In production mode (`allowOffscreenFallback: false`), our 4×4 disposable-canvas swapchain self-test (`probeSwapchainSupport()`) detects this failure **before** binding the main `<canvas>` and hands the untouched canvas cleanly to Canvas 2D rather than presenting a black screen.

## 3. Spike 0A Results: WebGPU vs. Canvas 2D

### 3.1 Trout Wasm Kernel Cost (`wasmMs`, Identical Across Both Renderers)

| Scenario | Emitted Commands | Overflows | p50 (ms) | p95 (ms) | p99 (ms) | Mean (ms) |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| `steady_scroll` (10,000 nodes culled) | 121 rects, 49 text | 0 | 0.0 | 0.1 | 0.1 | 0.010–0.017 |
| `dense_grid` (50 × 40 visible cells) | 2,000 rects, 2,000 text | 0 | 0.1 | 0.2 | 0.2–0.4 | 0.073–0.100 |
| `live_resize` (40 resizes, 10k nodes) | 106 rects, 43 text | 0 | 0.0 | 0.1 | 0.1–0.5 | 0.010–0.037 |

**Finding:** Trout Wasm layout, culling, and flat draw-command emission consumes **≤ 0.4 ms at p99** even for 2,000 simultaneously visible cells (< 5% of an 8.33 ms 120 Hz budget). Renderer cost dominates the web frame budget.

### 3.2 Cold Start & Fallback Behavior

| Profile / Renderer | `wasmInitMs` | `rendererInitMs` | `firstFrameMs` | Total Cold Start (ms) | Outcome |
| --- | ---: | ---: | ---: | ---: | --- |
| Default headless Chrome → Auto (`webgpu` requested) | 10.3 | — | — | — | `requestAdapter() === null` → automatic Canvas 2D fallback (`fallbackTriggered: true`) |
| Default headless Chrome → Canvas 2D | 10.3 | 0.8 | 17.3 | **28.4** | Crisp PNG (`fallback_cjk_1.5x.png`) |
| WebGPU SwiftShader Chrome → Canvas 2D | 11.1 | 0.6 | 22.2 | **33.9** | Crisp PNG |
| WebGPU SwiftShader Chrome → WebGPU (Vulkan offscreen) | 11.1 | 108.7 | 359.3 | **479.1** | `swapchainProbeFailed: true`, offscreen shaders + readback verified |

### 3.3 Frame Latency Head-to-Head (`1280×800` @ `1x` DPR, 120 Hz Budget = `8.33 ms`)

| Scenario | Renderer | Main-Thread `cpuFrameMs` p50 / p95 / p99 (ms) | End-to-End `endToEndMs` p50 / p95 / p99 (ms) | Draw Calls | 120 Hz CPU Budget (`≤ 8.33 ms` p99) |
| --- | --- | ---: | ---: | ---: | --- |
| `steady_scroll` (80 frames, 121 rects / 49 text / 1,050 glyphs) | Canvas 2D (default headless) | 0.7 / 1.9 / **2.9** | 0.7 / 1.9 / **2.9** | ~290 Canvas ops | Pass |
| `steady_scroll` (80 frames) | Canvas 2D (SwiftShader Chrome) | 0.7 / 1.8 / **3.6** | 0.7 / 1.8 / **3.6** | ~290 Canvas ops | Pass |
| `steady_scroll` (80 frames) | **WebGPU** (instanced SDF + atlas) | **0.6 / 1.2 / 2.9** | 56.8 / 79.3 / 97.8 *(SwiftShader CPU)* | **2** | **Pass** |
| `dense_grid` (30 frames, 2,000 rects / 2,000 text / 11,370 glyphs) | Canvas 2D (default headless) | 9.9 / 83.3 / **315.5** | 9.9 / 83.3 / **315.5** | ~8,000 Canvas ops | **FAIL (38× over)** |
| `dense_grid` (30 frames) | Canvas 2D (SwiftShader Chrome) | 9.9 / 101.5 / **236.4** | 9.9 / 101.5 / **236.4** | ~8,000 Canvas ops | **FAIL (28× over)** |
| `dense_grid` (30 frames) | **WebGPU** (instanced SDF + atlas) | **4.6 / 6.4 / 7.8** | 448.8 / 534.2 / 545.5 *(SwiftShader CPU)* | **2** | **Pass (30×–40× lower p99 CPU)** |
| `live_resize` (40 frames, 40 resizes) | Canvas 2D (default headless) | 3.8 / 8.2 / **8.3** | 3.8 / 8.2 / **8.3** | ~260 Canvas ops + backing alloc | Borderline (at ceiling) |
| `live_resize` (40 frames, 40 resizes) | Canvas 2D (SwiftShader Chrome) | 4.2 / 7.4 / **7.7** | 4.2 / 7.4 / **7.7** | ~260 Canvas ops + backing alloc | Borderline |
| `live_resize` (40 frames, 40 resizes) | **WebGPU** (instanced SDF + atlas) | **0.6 / 1.1 / 1.3** | 44.6 / 61.2 / 62.3 *(SwiftShader CPU)* | **2** | **Pass (6× lower p99 CPU)** |

**Key Spike 0A Takeaways:**
1. **Canvas 2D collapses on dense scenes:** On `dense_grid` (2,000 simultaneously visible cells), Canvas 2D's p50 already exceeds 120 Hz (`9.9 ms`) and its p99 spikes to **236–316 ms** due to thousands of per-primitive JS-to-Skia `roundRect` / `fill` / `stroke` / `fillText` calls and backing-store flushes.
2. **WebGPU keeps main-thread p99 under 8.33 ms on every scenario:** Packing all 2,000 rounded rects and 11,370 glyphs into two contiguous typed-array staging buffers and **2 instanced draw calls** holds `dense_grid` main-thread CPU time to **4.6 ms p50 / 7.8 ms p99** — a **30×–40×** p99 latency reduction over Canvas 2D — and cuts `live_resize` p99 CPU cost by **6×** (`1.3 ms` vs `7.7–8.3 ms`).
3. **Never choose a software WebGPU fallback adapter (`isFallbackAdapter: true`) in production:** On SwiftShader, Canvas 2D is **80× faster end-to-end** on `steady_scroll` (`0.7 ms` vs `56.8 ms`) and **45× faster** at p50 on `dense_grid` (`9.9 ms` vs `448.8 ms`). Production adapter selection MUST reject `adapter.info?.isFallbackAdapter === true` and fall back to Canvas 2D.

## 4. Spike 0B Results: WebGPU Glyph Atlas, Fractional HiDPI & Japanese/CJK

### 4.1 Cold Burst vs. Warm Steady Scroll Across DPR (`1024×1024` Atlas, 41 Japanese/CJK Strings)

Each DPR run starts with a fresh `1024×1024` `rgba8unorm` atlas. Frame 0 renders a cold screen of Japanese kanji, hiragana, katakana, and Latin text (**358 unique glyph misses**, **706 glyphs drawn**). Frames 1–25 scroll through additional Japanese rows (**70 incremental misses**, reaching **428 total cached glyphs**, **0 evictions**).

| DPR | Cold Frame 0 CPU (ms) | Cold Atlas Upload (ms, 358 misses) | Warm CPU p50 / p95 / p99 (ms) | Warm End-to-End p50 / p99 *(SwiftShader)* | Warm Misses / Evictions | Upload Path / Failures |
| ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `1.0x` | 60.9 | 57.3 (~0.16 ms/glyph) | **0.8 / 2.7 / 3.1** | 45.2 / 67.4 | 70 / **0** | `copyExternalImageToTexture` / **0** |
| `1.25x` | 46.9 | 45.1 (~0.13 ms/glyph) | **0.7 / 2.6 / 2.6** | 52.7 / 77.6 | 70 / **0** | `copyExternalImageToTexture` / **0** |
| `1.5x` | 53.7 | 52.0 (~0.15 ms/glyph) | **0.8 / 2.2 / 3.4** | 70.4 / 100.9 | 70 / **0** | `copyExternalImageToTexture` / **0** |
| `2.0x` | 57.7 | 56.3 (~0.16 ms/glyph) | **1.2 / 3.3 / 3.4** | 106.6 / 167.4 | 70 / **0** | `copyExternalImageToTexture` / **0** |

### 4.2 Atlas Eviction Stress Test (`256×256` Undersized Atlas @ `1.5x` DPR, 15 Frames)

| Atlas Size | DPR | Frames | Total Evictions | Total Misses | CPU Frame p50 / p95 / p99 (ms) | End-to-End p50 / p99 *(SwiftShader)* |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `256×256` | `1.5x` | 15 | **99** | **8,793** | **52.8 / 70.0 / 70.0** | 328.2 / 453.2 |

### 4.3 Visual Verification (PNG Inspection)

Side-by-side PNG snapshots were generated and visually inspected for `cjk_list` at `1.5x` DPR (Canvas 2D, headless fallback Canvas 2D, WebGPU), `cjk_list` at `2.0x` DPR (Canvas 2D, WebGPU), and `dense_grid` at `1.0x` DPR (Canvas 2D, WebGPU):

- **Pixel-aligned HiDPI crispness confirmed:** Quantizing rasterized font size to `Math.round(fontPx * dpr)`, snapping glyph origins to physical pixel boundaries (`Math.round(x * dpr) / dpr`), and scaling the SDF anti-aliasing half-width inversely with DPR (`aa = 0.5 / max(dpr, 1.0)`) produced crisp Japanese kanji/kana, Latin glyphs, 1px borders, pill badges, and circular avatar dots at both **`1.5x` fractional DPR** and **`2.0x` Retina DPR**, matching Canvas 2D side-by-side.
- **Dense grid parity confirmed:** All 2,000 cells, borders, selected-cell highlight, and cell text labels match between WebGPU and Canvas 2D from the identical Trout Wasm draw-command buffer.

## 5. Phase 3 Go / No-Go Decision & Mandatory Refinements

### Decision: **GO** — Dual-Renderer Web Host (`WebGPU` Primary + Thin `Canvas 2D` Fallback) + Offscreen-2D Glyph Atlas

Both spikes pass their go/no-go gates with clear, quantitative justification:

1. **Keep the dual-renderer architecture over the shared Trout canonical draw-command buffer:**
   - **WebGPU primary** is decisively required for 120 Hz on dense UIs (`7.8 ms` p99 CPU vs `236–316 ms` on Canvas 2D for 2,000 cells) and live resizes (`1.3 ms` p99 CPU vs `7.7–8.3 ms`).
   - **Thin Canvas 2D fallback (~150 LOC)** is required and proven for headless CI (`trout ui png`), non-WebGPU browsers/VMs (`requestAdapter() === null`), software-only WebGPU adapters (`isFallbackAdapter === true`), and environments where the WebGPU swapchain fails its startup probe.
2. **Adopt the Offscreen Canvas 2D → WebGPU Glyph Atlas (zero font shaper in Wasm)** — warm steady-state CJK scrolling holds `0.7–1.2 ms` p50 / `2.6–3.4 ms` p99 CPU across `1x`/`1.25x`/`1.5x`/`2x` DPR with crisp fractional-DPR output — **subject to five mandatory Phase 3 refinements discovered in this spike:**
   - **R1 — Reject software adapters & probe the swapchain before binding `<canvas>`:** In Phase 3 startup, check `adapter.info?.isFallbackAdapter`, create pipelines/buffers inside `out-of-memory` + `validation` error scopes, and run a 1-frame disposable-canvas swapchain self-test before calling `canvas.getContext("webgpu")`. Wire `uncapturederror` and `device.lost` to swap to Canvas 2D live if the GPU device fails later.
   - **R2 — Never call `context.configure()` per resize frame:** Configure the WebGPU canvas context once at startup and let `canvas.width`/`canvas.height` updates reallocate the swapchain texture automatically.
   - **R3 — Batch glyph-atlas uploads to eliminate cold-burst spikes:** Frame 0's 358 individual `copyExternalImageToTexture` calls cost 45–57 ms (~0.15 ms/call). Phase 3 should rasterize all misses for a frame onto a single staging strip and perform **one batched upload per frame** (plus pre-warming printable ASCII during startup) to pull cold-screen CJK latency below 16 ms. Keep `getImageData` + `queue.writeTexture` as an automatic fallback if `copyExternalImageToTexture` throws.
   - **R4 — Size the atlas to `2048×2048` (or paged `1024×1024` texture array) with generational/LRU shelf eviction:** `1024×1024` held 428 CJK+Latin glyphs at `2x` DPR with 0 evictions, whereas `256×256` thrashed (99 evictions, 70 ms frames). Starting at `2048×2048` (16 MB RGBA or 4 MB `r8unorm` alpha-only!) gives 4×–16× capacity and prevents intra-frame thrashing.
   - **R5 — Key the atlas by grapheme cluster or shaped short run (not raw codepoints):** Per-codepoint caching works for CJK and monospace grids, but Phase 3 must segment via `Intl.Segmenter` / shaped word runs so Latin kerning, ligatures, emoji ZWJ sequences, and complex scripts (Arabic, Devanagari) render accurately through the same instanced quad pipeline.
