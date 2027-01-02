#!/usr/bin/env python3
"""Pinned-font multilingual rendering qualification harness for Trout i18n (#300).

Runs real headless Chromium (HarfBuzz/Skia + pinned system fonts) against
`crates/trout-cli/tests/fixtures/i18n/rendering-v1-vectors.json` without
inferring shaping correctness from call counts:

1. `browser_dom`: HTML/DOM layout with explicit `lang`/`dir`, line breaks via
   `Range.getClientRects()`, grapheme-aligned caret/selection/composition checks.
2. `canvas2d_adapter_fixed`: Canvas 2D `fillText` with explicit `ctx.direction`
   and `wrapTextLocaleAware` from `web/trout-i18n-intl.mjs`, producing a trusted
   same-font pixel reference per fixture.
3. `ui_branch_canvas2d_4f40dcab`: Isolated reproduction of
   `packages/trout-ui-web/web/canvas2d.mjs@4f40dcab` (`wrapLines` space-only
   split, missing `ctx.direction`, UTF-16 `slice` overlay).
4. `ui_branch_webgpu_4f40dcab`: Isolated reproduction of
   `packages/trout-ui-web/web/webgpu.mjs@4f40dcab` (`for (const ch of line)`
   per-code-point glyph atlas blitting) compared pixel-for-pixel and by ink
   width against the same-font shaped reference.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
VECTORS_PATH = REPO_ROOT / "crates/trout-cli/tests/fixtures/i18n/rendering-v1-vectors.json"
ADAPTER_PATH = REPO_ROOT / "web/trout-i18n-intl.mjs"


def find_chrome() -> str | None:
    for candidate in ("google-chrome", "chromium", "chromium-browser"):
        found = shutil.which(candidate)
        if found:
            return found
    return None


def run_browser_qualification(chrome_path: str, vectors: dict) -> dict:
    from playwright.sync_api import sync_playwright

    adapter_src = ADAPTER_PATH.read_text(encoding="utf-8")
    # Strip ES export keywords so helper functions execute directly inside page.evaluate.
    adapter_inline = (
        adapter_src.replace("export const ", "const ")
        .replace("export class ", "class ")
        .replace("export function ", "function ")
    )

    with sync_playwright() as pw:
        browser = pw.chromium.launch(
            executable_path=chrome_path,
            args=["--no-sandbox", "--disable-gpu", "--font-render-hinting=none"],
        )
        page = browser.new_page(viewport={"width": 900, "height": 700})
        page.set_content("<!doctype html><html><head><meta charset='utf-8'></head><body></body></html>")

        report = page.evaluate(
            """([vectors, adapterInline]) => {
                // Evaluate adapter helpers in local function scope.
                const adapterExports = new Function(
                  adapterInline + "\\nreturn { segmentGraphemes, graphemeBoundaries, snapOffsetToGrapheme, moveCaretByGrapheme, clampSelectionToGraphemes, wrapTextLocaleAware };"
                )();
                const {
                  segmentGraphemes,
                  graphemeBoundaries,
                  snapOffsetToGrapheme,
                  moveCaretByGrapheme,
                  clampSelectionToGraphemes,
                  wrapTextLocaleAware,
                } = adapterExports;

                const FONT_PX = 24;
                const CANVAS_W = 520;
                const CANVAS_H = 80;
                const BASELINE_Y = 48;

                // Isolated ui-branch canvas2d.mjs@4f40dcab lines 76-91 (space-only wrap).
                function uiBranchCanvas2dWrapLines(widthOf, text, maxW) {
                  if (!(maxW > 0) || widthOf(text) <= maxW + 0.01) return [text];
                  const lines = [];
                  let cur = "";
                  for (const word of text.split(" ")) {
                    const next = cur ? `${cur} ${word}` : word;
                    if (cur && widthOf(next) > maxW) {
                      lines.push(cur);
                      cur = word;
                    } else {
                      cur = next;
                    }
                  }
                  lines.push(cur);
                  return lines;
                }

                function makeCanvas(w = CANVAS_W, h = CANVAS_H) {
                  const c = document.createElement("canvas");
                  c.width = w;
                  c.height = h;
                  return c;
                }

                function inkBounds(imgData, w, h) {
                  let minX = w, maxX = -1, minY = h, maxY = -1, nonZero = 0;
                  const d = imgData.data;
                  for (let y = 0; y < h; y++) {
                    for (let x = 0; x < w; x++) {
                      const a = d[(y * w + x) * 4 + 3];
                      if (a > 12) {
                        nonZero += 1;
                        if (x < minX) minX = x;
                        if (x > maxX) maxX = x;
                        if (y < minY) minY = y;
                        if (y > maxY) maxY = y;
                      }
                    }
                  }
                  return {
                    nonZeroPixels: nonZero,
                    inkWidth: maxX >= minX ? (maxX - minX + 1) : 0,
                    inkHeight: maxY >= minY ? (maxY - minY + 1) : 0,
                    minX: maxX >= minX ? minX : 0,
                  };
                }

                // Compare two canvases aligned by left ink edge so RTL/LTR alignment offsets
                // do not mask or inflate actual glyph-shape pixel differences.
                function pixelDiffAligned(imgA, imgB, w, h) {
                  const bA = inkBounds(imgA, w, h);
                  const bB = inkBounds(imgB, w, h);
                  const shift = bB.minX - bA.minX;
                  let unionPixels = 0;
                  let diffPixels = 0;
                  const dA = imgA.data;
                  const dB = imgB.data;
                  for (let y = 0; y < h; y++) {
                    for (let x = 0; x < w; x++) {
                      const idxA = (y * w + x) * 4;
                      const xB = x + shift;
                      const inB = xB >= 0 && xB < w;
                      const idxB = inB ? (y * w + xB) * 4 : -1;
                      const aA = dA[idxA + 3];
                      const aB = inB ? dB[idxB + 3] : 0;
                      if (aA > 12 || aB > 12) {
                        unionPixels += 1;
                        const dr = Math.abs(dA[idxA] - (inB ? dB[idxB] : 0));
                        const dg = Math.abs(dA[idxA + 1] - (inB ? dB[idxB + 1] : 0));
                        const db = Math.abs(dA[idxA + 2] - (inB ? dB[idxB + 2] : 0));
                        const da = Math.abs(aA - aB);
                        if (dr + dg + db + da > 40) {
                          diffPixels += 1;
                        }
                      }
                    }
                  }
                  return {
                    unionPixels,
                    diffPixels,
                    diffRatio: unionPixels > 0 ? Number((diffPixels / unionPixels).toFixed(4)) : 0,
                  };
                }

                function renderShapedCanvas(text, fontCss, dir) {
                  const c = makeCanvas();
                  const ctx = c.getContext("2d");
                  ctx.font = fontCss;
                  ctx.direction = dir;
                  ctx.textBaseline = "alphabetic";
                  ctx.fillStyle = "#000000";
                  const startX = dir === "rtl" ? CANVAS_W - 20 : 20;
                  ctx.fillText(text, startX, BASELINE_Y);
                  const img = ctx.getImageData(0, 0, CANVAS_W, CANVAS_H);
                  const measureWidth = ctx.measureText(text).width;
                  return { img, bounds: inkBounds(img, CANVAS_W, CANVAS_H), measureWidth };
                }

                // Isolated reproduction of packages/trout-ui-web/web/webgpu.mjs@4f40dcab L404-423:
                // Iterates per Unicode code point (`for (const ch of line)`), rasterizes each code point
                // independently into an offscreen glyph bitmap, and advances pen += adv LTR.
                function renderWebgpuPerCodepointAtlas(text, fontCss) {
                  const c = makeCanvas();
                  const ctx = c.getContext("2d");
                  ctx.font = fontCss;
                  ctx.direction = "ltr";
                  ctx.textBaseline = "alphabetic";
                  ctx.fillStyle = "#000000";
                  let pen = 20;
                  let atlasLookups = 0;
                  const glyphCanvas = makeCanvas(96, CANVAS_H);
                  const gctx = glyphCanvas.getContext("2d");
                  for (const ch of text) {
                    if (ch === " ") {
                      pen += ctx.measureText(" ").width;
                      continue;
                    }
                    atlasLookups += 1;
                    gctx.clearRect(0, 0, 96, CANVAS_H);
                    gctx.font = fontCss;
                    gctx.direction = "ltr";
                    gctx.textBaseline = "alphabetic";
                    gctx.fillStyle = "#000000";
                    gctx.fillText(ch, 16, BASELINE_Y);
                    const adv = gctx.measureText(ch).width;
                    ctx.drawImage(glyphCanvas, pen - 16, 0);
                    pen += adv;
                  }
                  const img = ctx.getImageData(0, 0, CANVAS_W, CANVAS_H);
                  return {
                    img,
                    bounds: inkBounds(img, CANVAS_W, CANVAS_H),
                    atlasLookups,
                    penAdvance: Number((pen - 20).toFixed(2)),
                  };
                }

                const shapedCache = {};
                const results = [];

                for (const vc of vectors.cases) {
                  const fontFamily = vectors.pinned_fonts[vc.font_group];
                  const fontCss = `${FONT_PX}px ${fontFamily}`;

                  // 1. Trusted same-font shaped Canvas 2D reference (explicit dir + locale-aware wrap).
                  const shaped = renderShapedCanvas(vc.text, fontCss, vc.dir);
                  shapedCache[vc.id] = shaped;

                  // Check locale-aware wrapping on Canvas 2D.
                  const measureCanvas = makeCanvas(10, 10).getContext("2d");
                  measureCanvas.font = fontCss;
                  const widthOf = (s) => measureCanvas.measureText(s).width;
                  const adapterWrappedLines = wrapTextLocaleAware(vc.locale, vc.text, widthOf, vc.max_width_px);
                  const adapterMaxLineWidth = Math.max(...adapterWrappedLines.map(widthOf));

                  // 2. Real DOM layout check (lang, dir, Range.getClientRects() line breaks, selection & composition).
                  const box = document.createElement("div");
                  box.setAttribute("lang", vc.locale);
                  box.setAttribute("dir", vc.dir);
                  box.style.font = fontCss;
                  box.style.width = `${vc.max_width_px}px`;
                  box.style.overflowWrap = "anywhere";
                  box.style.lineBreak = "strict";
                  box.textContent = vc.text;
                  document.body.appendChild(box);
                  const range = document.createRange();
                  range.selectNodeContents(box.firstChild);
                  const domLineRects = [...range.getClientRects()].filter((r) => r.width > 0.5 && r.height > 0.5);
                  // Group rects by vertical band (~line height) to count visual lines accurately
                  // (bidi runs on one visual line produce multiple rects with the same top).
                  const domLineTops = [];
                  for (const r of domLineRects) {
                    if (!domLineTops.some((t) => Math.abs(t - r.top) < 6)) {
                      domLineTops.push(r.top);
                    }
                  }
                  const computedDir = getComputedStyle(box).direction;
                  box.remove();

                  // 3. Grapheme caret movement, selection clamping, and IME composition span checks.
                  const clusters = segmentGraphemes(vc.locale, vc.text);
                  const bounds = graphemeBoundaries(vc.locale, vc.text);
                  let caretForwardOk = true;
                  let cur = 0;
                  for (let step = 0; step < clusters.length; step++) {
                    const next = moveCaretByGrapheme(vc.locale, vc.text, cur, 1);
                    if (next !== bounds[step + 1]) caretForwardOk = false;
                    cur = next;
                  }
                  const caretBackwardOk = moveCaretByGrapheme(vc.locale, vc.text, vc.text.length, -1) === bounds[bounds.length - 2];
                  let midClusterSnappedOk = true;
                  let uiBranchUtf16SplitDefect = false;
                  if (vc.caret_probe_mid_cluster_utf16 !== undefined) {
                    const mid = vc.caret_probe_mid_cluster_utf16;
                    const snapped = snapOffsetToGrapheme(vc.locale, vc.text, mid, "floor");
                    const sel = clampSelectionToGraphemes(vc.locale, vc.text, mid, mid);
                    midClusterSnappedOk = bounds.includes(snapped) && bounds.includes(sel.start) && bounds.includes(sel.end);
                    // ui-branch canvas2d.mjs L129 uses raw UTF-16 slice(0, n) without grapheme boundaries.
                    uiBranchUtf16SplitDefect = !bounds.includes(mid);
                  }
                  let compositionOk = true;
                  if (vc.composition_sample) {
                    const compIdx = vc.text.indexOf(vc.composition_sample);
                    const compEnd = compIdx + vc.composition_sample.length;
                    const clamped = clampSelectionToGraphemes(vc.locale, vc.text, compIdx, compEnd);
                    compositionOk = clamped.selectedText === vc.composition_sample && bounds.includes(clamped.start) && bounds.includes(clamped.end);
                  }

                  // 4. Isolated ui-branch canvas2d.mjs@4f40dcab wrap & direction check.
                  const uiCanvasLines = uiBranchCanvas2dWrapLines(widthOf, vc.text, vc.max_width_px);
                  const uiCanvasMaxWidth = Math.max(...uiCanvasLines.map(widthOf));
                  const uiCanvasOverflowPx = Number(Math.max(0, uiCanvasMaxWidth - vc.max_width_px).toFixed(2));
                  const uiCanvasRtlDiff = vc.dir === "rtl"
                    ? pixelDiffAligned(shaped.img, renderShapedCanvas(vc.text, fontCss, "ltr").img, CANVAS_W, CANVAS_H)
                    : { diffRatio: 0, diffPixels: 0, unionPixels: shaped.bounds.nonZeroPixels };

                  // 5. Isolated ui-branch webgpu.mjs@4f40dcab per-code-point atlas pixel comparison.
                  const webgpuSim = renderWebgpuPerCodepointAtlas(vc.text, fontCss);
                  const webgpuDiff = pixelDiffAligned(shaped.img, webgpuSim.img, CANVAS_W, CANVAS_H);
                  const inkWidthRatio = shaped.bounds.inkWidth > 0
                    ? Number((webgpuSim.bounds.inkWidth / shaped.bounds.inkWidth).toFixed(3))
                    : 1;

                  // Equivalent-render check (e.g., decomposed accents vs precomposed accents).
                  let equivalentDiffRatio = null;
                  if (vc.equivalent_render_case && shapedCache[vc.equivalent_render_case]) {
                    const eqDiff = pixelDiffAligned(shapedCache[vc.equivalent_render_case].img, shaped.img, CANVAS_W, CANVAS_H);
                    equivalentDiffRatio = eqDiff.diffRatio;
                  }

                  const domWrapPass = vc.expect_wraps ? domLineTops.length >= (vc.min_expected_lines || 2) : true;
                  const adapterWrapPass = vc.expect_wraps
                    ? (adapterWrappedLines.length >= (vc.min_expected_lines || 2) && adapterMaxLineWidth <= vc.max_width_px + 0.5)
                    : true;

                  results.push({
                    id: vc.id,
                    category: vc.category,
                    locale: vc.locale,
                    dir: vc.dir,
                    fontCss,
                    graphemeCount: clusters.length,
                    expectedGraphemes: vc.expected_graphemes,
                    codepointCount: [...vc.text].length,
                    utf16Length: vc.text.length,
                    browserDom: {
                      pass: computedDir === vc.dir && domWrapPass && clusters.length === vc.expected_graphemes && caretForwardOk && caretBackwardOk && midClusterSnappedOk && compositionOk,
                      computedDir,
                      visualLines: domLineTops.length,
                      caretForwardOk,
                      caretBackwardOk,
                      midClusterSnappedOk,
                      compositionOk,
                    },
                    canvas2dAdapterFixed: {
                      pass: shaped.bounds.nonZeroPixels > 0 && adapterWrapPass && (equivalentDiffRatio === null || equivalentDiffRatio < 0.05),
                      nonZeroPixels: shaped.bounds.nonZeroPixels,
                      inkWidthPx: shaped.bounds.inkWidth,
                      measureWidthPx: Number(shaped.measureWidth.toFixed(2)),
                      wrappedLines: adapterWrappedLines.length,
                      maxLineWidthPx: Number(adapterMaxLineWidth.toFixed(2)),
                      equivalentDiffRatio,
                    },
                    uiBranchCanvas2d4f40dcab: {
                      wrappedLines: uiCanvasLines.length,
                      maxLineWidthPx: Number(uiCanvasMaxWidth.toFixed(2)),
                      overflowPx: uiCanvasOverflowPx,
                      missingExplicitDirection: vc.dir === "rtl",
                      rtlPixelDiffRatioWhenDefaultLtr: uiCanvasRtlDiff.diffRatio,
                      utf16OverlaySplitsCluster: uiBranchUtf16SplitDefect,
                      pass: uiCanvasOverflowPx <= 0.5 && vc.dir !== "rtl" && !uiBranchUtf16SplitDefect,
                    },
                    uiBranchWebgpu4f40dcab: {
                      atlasLookups: webgpuSim.atlasLookups,
                      inkWidthPx: webgpuSim.bounds.inkWidth,
                      inkWidthRatioVsShaped: inkWidthRatio,
                      pixelDiffRatioVsShaped: webgpuDiff.diffRatio,
                      pixelDiffCount: webgpuDiff.diffPixels,
                      unionPixels: webgpuDiff.unionPixels,
                      wrappedLines: uiCanvasLines.length,
                      overflowPx: uiCanvasOverflowPx,
                      pass: webgpuDiff.diffRatio < 0.08 && Math.abs(inkWidthRatio - 1.0) < 0.15 && uiCanvasOverflowPx <= 0.5,
                    },
                  });
                }

                return {
                  schema: "trout.i18n.rendering.evidence.v1",
                  userAgent: navigator.userAgent,
                  hardwareWebGpuAvailable: Boolean(navigator.gpu),
                  uiBranchReferenceCommit: vectors.ui_branch_reference.commit,
                  pinnedFonts: vectors.pinned_fonts,
                  cases: results,
                };
            }""",
            [vectors, adapter_inline],
        )

        browser.close()
        return report


def verify_report(report: dict) -> list[str]:
    errors: list[str] = []
    by_id = {c["id"]: c for c in report["cases"]}

    for cid, c in by_id.items():
        if not c["browserDom"]["pass"]:
            errors.append(f"browser_dom failed for {cid}: {c['browserDom']}")
        if not c["canvas2dAdapterFixed"]["pass"]:
            errors.append(f"canvas2d_adapter_fixed failed for {cid}: {c['canvas2dAdapterFixed']}")

    # Confirm actual pinned-font evidence reproduces the documented UI-branch defects
    # without relying solely on call counts.
    fam = by_id["family_zwj_emoji"]
    if fam["uiBranchWebgpu4f40dcab"]["atlasLookups"] != 7:
        errors.append(f"expected 7 atlas lookups for family_zwj_emoji, got {fam['uiBranchWebgpu4f40dcab']['atlasLookups']}")
    if fam["uiBranchWebgpu4f40dcab"]["inkWidthRatioVsShaped"] < 2.0:
        errors.append(f"expected >2x ink width divergence for webgpu family_zwj_emoji, got {fam['uiBranchWebgpu4f40dcab']}")
    if fam["uiBranchWebgpu4f40dcab"]["pixelDiffRatioVsShaped"] < 0.5:
        errors.append(f"expected high pixel diff for webgpu family_zwj_emoji, got {fam['uiBranchWebgpu4f40dcab']}")

    jp = by_id["unspaced_japanese_wrap"]
    if jp["uiBranchCanvas2d4f40dcab"]["wrappedLines"] != 1 or jp["uiBranchCanvas2d4f40dcab"]["overflowPx"] <= 0:
        errors.append(f"expected unbroken overflow in uiBranchCanvas2d4f40dcab for Japanese, got {jp['uiBranchCanvas2d4f40dcab']}")
    if jp["canvas2dAdapterFixed"]["wrappedLines"] < 2:
        errors.append(f"expected >=2 lines in adapter-fixed Japanese wrap, got {jp['canvas2dAdapterFixed']}")

    ar = by_id["arabic_joining"]
    if ar["uiBranchWebgpu4f40dcab"]["pixelDiffRatioVsShaped"] < 0.25:
        errors.append(f"expected visible pixel divergence for unjoined LTR Arabic in webgpu path, got {ar['uiBranchWebgpu4f40dcab']}")

    indic = by_id["indic_devanagari_clusters"]
    if indic["uiBranchWebgpu4f40dcab"]["pixelDiffRatioVsShaped"] < 0.25:
        errors.append(f"expected visible pixel divergence for broken Indic conjuncts in webgpu path, got {indic['uiBranchWebgpu4f40dcab']}")

    decomp = by_id["decomposed_accents"]
    if decomp["canvas2dAdapterFixed"]["equivalentDiffRatio"] is None or decomp["canvas2dAdapterFixed"]["equivalentDiffRatio"] > 0.05:
        errors.append(f"expected decomposed accents to match precomposed pixels on shaped Canvas 2D, got {decomp['canvas2dAdapterFixed']}")

    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description="Run pinned-font multilingual rendering qualification")
    parser.add_argument("--write", type=Path, help="Write JSON evidence report to path")
    parser.add_argument("--check", action="store_true", help="Assert qualification invariants and exit non-zero on failure")
    args = parser.parse_args()

    chrome = find_chrome()
    if not chrome:
        print("ERROR: google-chrome/chromium not found on PATH", file=sys.stderr)
        return 2

    vectors = json.loads(VECTORS_PATH.read_text(encoding="utf-8"))
    report = run_browser_qualification(chrome, vectors)

    encoded = json.dumps(report, indent=2, ensure_ascii=False) + "\n"
    if args.write:
        args.write.parent.mkdir(parents=True, exist_ok=True)
        args.write.write_text(encoded, encoding="utf-8")
    else:
        sys.stdout.write(encoded)

    if args.check:
        errors = verify_report(report)
        if errors:
            for err in errors:
                print(f"QUALIFICATION FAILURE: {err}", file=sys.stderr)
            return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
