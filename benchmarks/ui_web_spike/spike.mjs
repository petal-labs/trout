import { Canvas2DRenderer } from "./renderer_canvas2d.mjs";
import { WebGPURenderer } from "./renderer_webgpu.mjs";

const ABI_VERSION = 1n;
const WORD_BYTES = 8;
const SLICE_HEADER_BYTES = 16;
const STATE_BYTES = 10 * WORD_BYTES; // SpikeState (10 i64 fields)

const ST_ABI_VERSION = 0;
const ST_VP_W = 8;
const ST_VP_H = 16;
const ST_SCROLL_Y = 24;
const ST_SCALE_Q64 = 32;
const ST_SELECTED = 40;
const ST_RECT_COUNT = 48;
const ST_TEXT_COUNT = 56;
const ST_OVERFLOWS = 64;
const ST_FRAME_NO = 72;

const MAX_RECT_CMDS = 4096;
const MAX_TEXT_CMDS = 4096;
const RECT_STRIDE = 12;
const TEXT_STRIDE = 6;

const LATIN_STRINGS = [
  "Trout UI Phase 0 Render Spike — 10,000-node columnar draw list (1/64 pt)",
  ...Array.from({ length: 32 }, (_, i) => `Node #${String(i + 1).padStart(4, "0")} — Layout Engine Columnar Frame`),
  "READY",
  "PAINT",
  "RELAYOUT",
  "REBUILD",
  "PURE",
  "ZERO-ALLOC",
  "120HZ",
  "PROVEN",
];

// Over 180 distinct Japanese/CJK glyphs for Spike 0B cold-miss & eviction testing.
const CJK_STRINGS = [
  "Trout UI 日本語グリフ・アトラス検証 — 1x / 1.25x / 1.5x / 2x DPR",
  "東京タワー周辺のリアルタイム描画性能と高DPI表示確認",
  "京都御所・鴨川沿いの日本語レイアウトおよび禁則処理検査",
  "横浜みなとみらい線と関内駅の乗換案内UIコンポーネント",
  "大阪梅田ターミナルにおける高速スクロールと部分再描画",
  "札幌時計台と大通公園の冬景色イベント一覧テーブル表示",
  "福岡博多ラーメンと天神地下街の検索フィルタ状態管理",
  "名古屋城天守閣の修復記録と年表タイムライン描画試験",
  "仙台青葉城跡と定禅寺通のケヤキ並木マップ座標計算",
  "広島平和記念公園と宮島厳島神社の観光ガイド詳細画面",
  "金沢兼六園の雪吊りと近江町市場の在庫管理ダッシュボード",
  "長崎出島資料館とグラバー園の歴史アーカイブ全文検索",
  "神戸ハーバーランド夜景と六甲山ケーブル時刻表表示",
  "鎌倉鶴岡八幡宮と江ノ電沿線の遅延情報リアルタイム更新",
  "奈良東大寺大仏殿と春日大社の文化財デジタル目録一覧",
  "沖縄首里城正殿復元工程と美ら海水族館混雑度メータ",
  "富士山頂観測所の気象データ時系列グラフ描画ベンチマーク",
  "新幹線運転指令所のダイヤグラム自動レイアウト検証結果",
  "形式検証カーネルによる配列境界チェック省略の最適化効果",
  "零アロケーション列指向フレーム記憶域とメモリ拡張安全性",
  "日本語入力メソッド変換候補ウィンドウ位置同期プロトコル",
  "画面サイズ動的変更時のスワップチェーン再構成遅延測定",
  "高密度二千セル表計算グリッドの選択ハイライト即時応答",
  "フォント輪郭ラスタライズとテクスチャ棚詰めキャッシュ掃除",
  "非WebGPU仮想マシン環境での軽量Canvas2D自動フォールバック",
  "アクセシビリティ木同期とキーボードフォーカス移動順序検査",
  "状態遷移メッセージ列の型安全ディスパッチと差分スナップ",
  "純粋関数コア設計による最小信頼境界と署名検証パイプライン",
  "端末ホスト向け文字幅計算とユニコード書記素クラスタ分割",
  "低消費電力待機時の毎秒零フレーム完全休止保証テスト",
  "複数解像度環境における一画素境界スナップ鮮明度評価",
  "漢字仮名混じり長文の初回キャッシュミス時間スパイク計測",
  "自動回帰試験およびヘッドレス画像出力パイプライン統合確認",
  "変換中",
  "確定済",
  "検証済",
  "高鮮明",
  "日本語",
  "零確保",
  "超高速",
  "描画済",
];

const GRID_STRINGS = [
  "Grid",
  ...Array.from({ length: 32 }, (_, i) => `R${i}·${((i * 17) % 99).toString().padStart(2, "0")}`),
];

function percentile(sorted, p) {
  if (sorted.length === 0) return 0;
  const idx = Math.min(sorted.length - 1, Math.floor((p / 100) * sorted.length));
  return sorted[idx];
}

function summarize(samples) {
  const s = samples.toSorted((a, b) => a - b);
  const sum = s.reduce((acc, v) => acc + v, 0);
  return {
    count: s.length,
    min: Number(s[0].toFixed(3)),
    p50: Number(percentile(s, 50).toFixed(3)),
    p95: Number(percentile(s, 95).toFixed(3)),
    p99: Number(percentile(s, 99).toFixed(3)),
    max: Number(s[s.length - 1].toFixed(3)),
    mean: Number((sum / s.length).toFixed(3)),
  };
}

class HostArena {
  constructor(memory) {
    this.memory = memory;
    const pagesNeeded = Math.ceil((STATE_BYTES + 2 * SLICE_HEADER_BYTES + (MAX_RECT_CMDS * RECT_STRIDE + MAX_TEXT_CMDS * TEXT_STRIDE) * WORD_BYTES) / 65536) + 1;
    this.base = memory.grow(pagesNeeded) * 65536;
    this.cursor = this.base;
  }

  alloc(bytes) {
    const start = (this.cursor + 7) & ~7;
    this.cursor = start + bytes;
    return start;
  }

  view() {
    return new DataView(this.memory.buffer);
  }

  writeSliceHeader(hdrOff, dataPtr, elemLen) {
    const dv = this.view();
    dv.setUint32(hdrOff, dataPtr >>> 0, true);
    dv.setUint32(hdrOff + 4, 0, true);
    dv.setBigInt64(hdrOff + 8, BigInt(elemLen), true);
  }
}

async function loadKernel(wasmUrl) {
  const t0 = performance.now();
  const resp = await fetch(wasmUrl);
  const bytes = await resp.arrayBuffer();
  const mod = await WebAssembly.compile(bytes);
  const imports = WebAssembly.Module.imports(mod);
  if (imports.length !== 0) {
    throw new Error(`Expected 0 Wasm imports, got ${imports.length}`);
  }
  const instance = await WebAssembly.instantiate(mod, {});
  const exports = instance.exports;
  if (exports.abi_version() !== ABI_VERSION) {
    throw new Error(`ABI version mismatch: got ${exports.abi_version()}`);
  }
  const arena = new HostArena(exports.memory);
  const stateOff = arena.alloc(STATE_BYTES);
  const rectHdrOff = arena.alloc(SLICE_HEADER_BYTES);
  const textHdrOff = arena.alloc(SLICE_HEADER_BYTES);
  const rectDataOff = arena.alloc(MAX_RECT_CMDS * RECT_STRIDE * WORD_BYTES);
  const textDataOff = arena.alloc(MAX_TEXT_CMDS * TEXT_STRIDE * WORD_BYTES);
  arena.writeSliceHeader(rectHdrOff, rectDataOff, MAX_RECT_CMDS * RECT_STRIDE);
  arena.writeSliceHeader(textHdrOff, textDataOff, MAX_TEXT_CMDS * TEXT_STRIDE);

  return {
    exports,
    arena,
    stateOff,
    rectHdrOff,
    textHdrOff,
    rectDataOff,
    textDataOff,
    wasmBytes: bytes.byteLength,
    wasmInitMs: performance.now() - t0,
  };
}

function writeState(kernel, { width, height, scrollY, dpr, selected }) {
  const dv = kernel.arena.view();
  const off = kernel.stateOff;
  dv.setBigInt64(off + ST_ABI_VERSION, ABI_VERSION, true);
  dv.setBigInt64(off + ST_VP_W, BigInt(Math.round(width * 64)), true);
  dv.setBigInt64(off + ST_VP_H, BigInt(Math.round(height * 64)), true);
  dv.setBigInt64(off + ST_SCROLL_Y, BigInt(Math.round(scrollY * 64)), true);
  dv.setBigInt64(off + ST_SCALE_Q64, BigInt(Math.round(dpr * 64)), true);
  dv.setBigInt64(off + ST_SELECTED, BigInt(selected), true);
}

function readCounts(kernel) {
  const dv = kernel.arena.view();
  const off = kernel.stateOff;
  return {
    rectCount: Number(dv.getBigInt64(off + ST_RECT_COUNT, true)),
    textCount: Number(dv.getBigInt64(off + ST_TEXT_COUNT, true)),
    overflows: Number(dv.getBigInt64(off + ST_OVERFLOWS, true)),
  };
}

function makeFreshCanvas() {
  const host = document.getElementById("stage");
  const canvas = document.createElement("canvas");
  canvas.setAttribute("role", "img");
  canvas.setAttribute("aria-label", "Trout UI rendering benchmark canvas");
  host.replaceChildren(canvas);
  return canvas;
}

async function createRenderer(kind, { atlasSize = 1024, allowOffscreenFallback = false } = {}) {
  const canvas = makeFreshCanvas();
  const t0 = performance.now();
  if (kind === "webgpu") {
    const gpu = await WebGPURenderer.create(canvas, { atlasSize, allowOffscreenFallback });
    if (gpu) {
      return { renderer: gpu, initMs: performance.now() - t0, fellBack: false };
    }
    // Automatic fallback to Canvas 2D on the same untouched canvas (Modern Web Guidance).
    const c2d = new Canvas2DRenderer(canvas);
    return { renderer: c2d, initMs: performance.now() - t0, fellBack: true };
  }
  const c2d = new Canvas2DRenderer(canvas);
  return { renderer: c2d, initMs: performance.now() - t0, fellBack: false };
}

async function runScenario(kernel, renderer, scenario, { frames = 60, dpr = 1, strings = LATIN_STRINGS } = {}) {
  const wasmMs = [];
  const renderCpuMs = [];
  const cpuFrameMs = [];
  const endToEndMs = [];
  let lastCounts = null;
  let lastStats = null;

  for (let f = 0; f < frames; f++) {
    let width = 1280;
    let height = 800;
    let scrollY = f * 24;
    const selected = f % 20;

    if (scenario === "live_resize") {
      width = 800 + ((f * 47) % 640);
      height = 560 + ((f * 31) % 360);
      scrollY = f * 12;
    }

    const tStart = performance.now();
    renderer.resize(width, height, dpr);
    writeState(kernel, { width, height, scrollY, dpr, selected });

    const tWasm0 = performance.now();
    if (scenario === "dense_grid") {
      const cols = 40;
      const rows = 50;
      const cellW = BigInt(Math.round((width / cols) * 64));
      const cellH = BigInt(Math.round((height / rows) * 64));
      kernel.exports.step_dense_grid(
        kernel.stateOff,
        kernel.rectHdrOff,
        kernel.textHdrOff,
        BigInt(rows),
        BigInt(cols),
        cellW,
        cellH
      );
    } else {
      // 2,000 rows x 5 nodes/row = 10,000 nodes
      kernel.exports.step_scroll_list(
        kernel.stateOff,
        kernel.rectHdrOff,
        kernel.textHdrOff,
        2000n
      );
    }
    const tWasm1 = performance.now();
    lastCounts = readCounts(kernel);

    const tRen0 = performance.now();
    lastStats = renderer.render(
      kernel.exports.memory,
      kernel.rectDataOff,
      lastCounts.rectCount,
      kernel.textDataOff,
      lastCounts.textCount,
      scenario === "dense_grid" ? GRID_STRINGS : strings
    );
    const tRen1 = performance.now();
    cpuFrameMs.push(tRen1 - tStart);
    await renderer.flush();
    const tEnd = performance.now();

    wasmMs.push(tWasm1 - tWasm0);
    renderCpuMs.push(tRen1 - tRen0);
    endToEndMs.push(tEnd - tStart);
  }

  return {
    scenario,
    renderer: renderer.kind,
    dpr,
    counts: lastCounts,
    lastStats,
    wasmMs: summarize(wasmMs),
    renderCpuMs: summarize(renderCpuMs),
    cpuFrameMs: summarize(cpuFrameMs),
    endToEndMs: summarize(endToEndMs),
    resizeCount: renderer.resizeCount ?? 0,
    syncMode: renderer.kind === "webgpu" ? "onSubmittedWorkDone" : "sync_2d",
  };
}

window.__runSpike = async function runSpike({ mode = "auto", allowOffscreenFallback = false } = {}) {
  const kernel = await loadKernel("./draw_kernel.wasm");
  const report = {
    mode,
    userAgent: navigator.userAgent,
    isSecureContext: window.isSecureContext,
    hasNavigatorGpu: "gpu" in navigator,
    wasmBytes: kernel.wasmBytes,
    wasmInitMs: Number(kernel.wasmInitMs.toFixed(3)),
    spike0A: {},
    spike0B: {},
  };

  async function benchKind(kind, rendererObj, initMs, fellBack) {
    const cold0 = performance.now();
    rendererObj.resize(1280, 800, 1);
    writeState(kernel, { width: 1280, height: 800, scrollY: 0, dpr: 1, selected: 2 });
    kernel.exports.step_scroll_list(kernel.stateOff, kernel.rectHdrOff, kernel.textHdrOff, 2000n);
    const counts = readCounts(kernel);
    rendererObj.render(
      kernel.exports.memory,
      kernel.rectDataOff,
      counts.rectCount,
      kernel.textDataOff,
      counts.textCount,
      LATIN_STRINGS
    );
    await rendererObj.flush();
    const firstFrameMs = performance.now() - cold0;

    // Warmup 5 frames then benchmark Spike 0A scenarios
    await runScenario(kernel, rendererObj, "steady_scroll", { frames: 5, dpr: 1 });
    const steadyScroll = await runScenario(kernel, rendererObj, "steady_scroll", { frames: 80, dpr: 1 });
    const denseGrid = await runScenario(kernel, rendererObj, "dense_grid", { frames: 30, dpr: 1 });
    const liveResize = await runScenario(kernel, rendererObj, "live_resize", { frames: 40, dpr: 1 });

    report.spike0A[kind] = {
      fellBack,
      coldStart: {
        wasmInitMs: Number(kernel.wasmInitMs.toFixed(3)),
        rendererInitMs: Number(initMs.toFixed(3)),
        firstFrameMs: Number(firstFrameMs.toFixed(3)),
        totalColdStartMs: Number((kernel.wasmInitMs + initMs + firstFrameMs).toFixed(3)),
      },
      steadyScroll,
      denseGrid,
      liveResize,
    };
  }

  // 1. Always benchmark Canvas 2D first.
  const c2dSetup = await createRenderer("canvas2d");
  await benchKind("canvas2d", c2dSetup.renderer, c2dSetup.initMs, false);
  c2dSetup.renderer.destroy();

  // 2. Attempt WebGPU (falls back cleanly to Canvas 2D if unavailable or swapchain fails in strict mode).
  const gpuSetup = await createRenderer("webgpu", { atlasSize: 1024, allowOffscreenFallback });
  report.webgpuAvailable = !gpuSetup.fellBack;
  report.webgpuAdapter = gpuSetup.renderer.adapterInfo ?? null;
  report.webgpuSurfaceMode = gpuSetup.renderer.surfaceMode ?? null;
  report.swapchainProbeFailed = gpuSetup.renderer.swapchainProbeFailed ?? null;
  report.swapchainProbeError = gpuSetup.renderer.swapchainProbeError ?? null;
  report.fallbackTriggered = gpuSetup.fellBack;

  if (!gpuSetup.fellBack && mode !== "canvas2d") {
    const gpuRenderer = gpuSetup.renderer;
    await benchKind("webgpu", gpuRenderer, gpuSetup.initMs, false);

    // Spike 0B: Reuse the single WebGPU device and reset only the GlyphAtlas per DPR/size.
    report.spike0B.dprRuns = {};
    for (const dpr of [1, 1.25, 1.5, 2]) {
      gpuRenderer.resetAtlas(1024);
      gpuRenderer.resize(1280, 800, dpr);

      // Frame 0: Cold Japanese/CJK burst
      const tCold0 = performance.now();
      writeState(kernel, { width: 1280, height: 800, scrollY: 0, dpr, selected: 1 });
      kernel.exports.step_scroll_list(kernel.stateOff, kernel.rectHdrOff, kernel.textHdrOff, 2000n);
      const counts = readCounts(kernel);
      const coldStats = gpuRenderer.render(
        kernel.exports.memory,
        kernel.rectDataOff,
        counts.rectCount,
        kernel.textDataOff,
        counts.textCount,
        CJK_STRINGS
      );
      const coldCpuMs = performance.now() - tCold0;
      await gpuRenderer.flush();
      const coldTotalMs = performance.now() - tCold0;

      // Frames 1..25: Warm CJK steady scroll (cache hit steady state)
      const warmCpuSamples = [];
      const warmEndToEndSamples = [];
      let warmMisses = 0;
      let warmEvictions = 0;
      for (let f = 1; f <= 25; f++) {
        const t0 = performance.now();
        writeState(kernel, { width: 1280, height: 800, scrollY: f * 32, dpr, selected: f % 10 });
        kernel.exports.step_scroll_list(kernel.stateOff, kernel.rectHdrOff, kernel.textHdrOff, 2000n);
        const c = readCounts(kernel);
        const st = gpuRenderer.render(
          kernel.exports.memory,
          kernel.rectDataOff,
          c.rectCount,
          kernel.textDataOff,
          c.textCount,
          CJK_STRINGS
        );
        warmCpuSamples.push(performance.now() - t0);
        await gpuRenderer.flush();
        warmEndToEndSamples.push(performance.now() - t0);
        warmMisses += st.atlasMisses;
        warmEvictions += st.atlasEvictions;
      }

      report.spike0B.dprRuns[String(dpr)] = {
        coldCjkCpuMs: Number(coldCpuMs.toFixed(3)),
        coldCjkEndToEndMs: Number(coldTotalMs.toFixed(3)),
        coldAtlasMisses: coldStats.atlasMisses,
        coldAtlasUploadMs: Number(coldStats.atlasUploadMs.toFixed(3)),
        coldGlyphsDrawn: coldStats.glyphs,
        warmCjkCpuMs: summarize(warmCpuSamples),
        warmCjkEndToEndMs: summarize(warmEndToEndSamples),
        warmMisses,
        warmEvictions,
        totalAtlasEntries: gpuRenderer.atlas.entries.size,
        atlasUploadMethod: gpuRenderer.atlas.useWriteTexture
          ? "writeTexture"
          : "copyExternalImageToTexture",
        copyExternalFailures: gpuRenderer.atlas.copyExternalFailures,
      };
    }

    // Eviction stress test: tiny 256x256 atlas at 1.5x DPR scrolling through CJK
    gpuRenderer.resetAtlas(256);
    gpuRenderer.resize(1280, 800, 1.5);
    const evictCpuMs = [];
    const evictEndToEndMs = [];
    let totalEvictions = 0;
    let totalMisses = 0;
    for (let f = 0; f < 15; f++) {
      const t0 = performance.now();
      writeState(kernel, { width: 1280, height: 800, scrollY: f * 64, dpr: 1.5, selected: f });
      kernel.exports.step_scroll_list(kernel.stateOff, kernel.rectHdrOff, kernel.textHdrOff, 2000n);
      const c = readCounts(kernel);
      const st = gpuRenderer.render(
        kernel.exports.memory,
        kernel.rectDataOff,
        c.rectCount,
        kernel.textDataOff,
        c.textCount,
        CJK_STRINGS
      );
      evictCpuMs.push(performance.now() - t0);
      await gpuRenderer.flush();
      evictEndToEndMs.push(performance.now() - t0);
      totalEvictions += st.atlasEvictions;
      totalMisses += st.atlasMisses;
    }
    report.spike0B.evictionStress = {
      atlasSize: 256,
      dpr: 1.5,
      frames: 15,
      totalEvictions,
      totalMisses,
      cpuFrameMs: summarize(evictCpuMs),
      endToEndMs: summarize(evictEndToEndMs),
      atlasUploadMethod: gpuRenderer.atlas.useWriteTexture
        ? "writeTexture"
        : "copyExternalImageToTexture",
      copyExternalFailures: gpuRenderer.atlas.copyExternalFailures,
    };
    gpuRenderer.destroy();
  } else {
    gpuSetup.renderer.destroy();
  }

  document.getElementById("status").textContent = JSON.stringify(report, null, 2);
  return report;
};

// Renders a single deterministic scene for visual PNG inspection / CI `trout ui png`.
window.__renderSnapshot = async function renderSnapshot({
  rendererKind = "canvas2d",
  scenario = "cjk_list",
  dpr = 1.5,
  width = 960,
  height = 540,
  allowOffscreenFallback = false,
} = {}) {
  const kernel = await loadKernel("./draw_kernel.wasm");
  const { renderer, fellBack } = await createRenderer(rendererKind, {
    atlasSize: 1024,
    allowOffscreenFallback,
  });
  renderer.resize(width, height, dpr);
  writeState(kernel, { width, height, scrollY: 0, dpr, selected: 2 });

  if (scenario === "dense_grid") {
    const cols = 40;
    const rows = 50;
    kernel.exports.step_dense_grid(
      kernel.stateOff,
      kernel.rectHdrOff,
      kernel.textHdrOff,
      BigInt(rows),
      BigInt(cols),
      BigInt(Math.round((width / cols) * 64)),
      BigInt(Math.round((height / rows) * 64))
    );
  } else {
    kernel.exports.step_scroll_list(kernel.stateOff, kernel.rectHdrOff, kernel.textHdrOff, 2000n);
  }
  const counts = readCounts(kernel);
  const strings = scenario === "cjk_list" ? CJK_STRINGS : scenario === "dense_grid" ? GRID_STRINGS : LATIN_STRINGS;
  const stats = renderer.render(
    kernel.exports.memory,
    kernel.rectDataOff,
    counts.rectCount,
    kernel.textDataOff,
    counts.textCount,
    strings
  );
  await renderer.flush();
  if (typeof renderer.presentReadbackToCanvas === "function") {
    await renderer.presentReadbackToCanvas();
  }
  const surfaceMode = renderer.surfaceMode ?? "canvas2d";
  renderer.destroy();
  return { kind: renderer.kind, surfaceMode, fellBack, counts, stats };
};
