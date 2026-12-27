// Thin (~150-line) Canvas 2D fallback renderer consuming Trout's canonical flat
// draw-command buffer directly from WebAssembly.Memory (ABI v1, 1/64 pt units).

const RECT_STRIDE = 12;
const TEXT_STRIDE = 6;
const Q64_INV = 1 / 64;

function rgbaCss(packed) {
  const u = Number(packed & 0xffffffffn) >>> 0;
  const r = (u >>> 24) & 0xff;
  const g = (u >>> 16) & 0xff;
  const b = (u >>> 8) & 0xff;
  const a = (u & 0xff) / 255;
  return a === 1 ? `rgb(${r} ${g} ${b})` : `rgb(${r} ${g} ${b} / ${a.toFixed(3)})`;
}

export class Canvas2DRenderer {
  constructor(canvas) {
    this.kind = "canvas2d";
    this.canvas = canvas;
    this.ctx = canvas.getContext("2d", { alpha: false });
    if (!this.ctx) {
      throw new Error("Failed to acquire 2D canvas context");
    }
    this.colorCache = new Map();
    this.width = 0;
    this.height = 0;
    this.dpr = 1;
  }

  color(packed) {
    let s = this.colorCache.get(packed);
    if (s === undefined) {
      s = rgbaCss(packed);
      this.colorCache.set(packed, s);
    }
    return s;
  }

  resize(widthCss, heightCss, dpr) {
    const pw = Math.max(1, Math.round(widthCss * dpr));
    const ph = Math.max(1, Math.round(heightCss * dpr));
    if (this.canvas.width !== pw || this.canvas.height !== ph || this.dpr !== dpr) {
      this.canvas.width = pw;
      this.canvas.height = ph;
      this.canvas.style.width = `${widthCss}px`;
      this.canvas.style.height = `${heightCss}px`;
      this.width = widthCss;
      this.height = heightCss;
      this.dpr = dpr;
    }
  }

  render(memory, rectDataOff, rectCount, textDataOff, textCount, stringTable) {
    const ctx = this.ctx;
    const dpr = this.dpr;
    const buf = memory.buffer;
    const rects = new BigInt64Array(buf, rectDataOff, rectCount * RECT_STRIDE);
    const texts = new BigInt64Array(buf, textDataOff, textCount * TEXT_STRIDE);

    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.fillStyle = "#0d1117";
    ctx.fillRect(0, 0, this.width, this.height);

    let activeClipKey = "";
    let clipped = false;

    for (let i = 0; i < rectCount; i++) {
      const b = i * RECT_STRIDE;
      const x = Number(rects[b]) * Q64_INV;
      const y = Number(rects[b + 1]) * Q64_INV;
      const w = Number(rects[b + 2]) * Q64_INV;
      const h = Number(rects[b + 3]) * Q64_INV;
      const radius = Number(rects[b + 4]) * Q64_INV;
      const borderW = Number(rects[b + 5]) * Q64_INV;
      const fill = rects[b + 6];
      const border = rects[b + 7];
      const cx0 = Number(rects[b + 8]) * Q64_INV;
      const cy0 = Number(rects[b + 9]) * Q64_INV;
      const cx1 = Number(rects[b + 10]) * Q64_INV;
      const cy1 = Number(rects[b + 11]) * Q64_INV;

      const clipKey = `${cx0},${cy0},${cx1},${cy1}`;
      if (clipKey !== activeClipKey) {
        if (clipped) {
          ctx.restore();
        }
        ctx.save();
        ctx.beginPath();
        ctx.rect(cx0, cy0, Math.max(0, cx1 - cx0), Math.max(0, cy1 - cy0));
        ctx.clip();
        clipped = true;
        activeClipKey = clipKey;
      }

      if (radius > 0) {
        ctx.beginPath();
        ctx.roundRect(x, y, w, h, radius);
        if (fill !== 0n) {
          ctx.fillStyle = this.color(fill);
          ctx.fill();
        }
        if (borderW > 0 && border !== 0n) {
          ctx.lineWidth = borderW;
          ctx.strokeStyle = this.color(border);
          ctx.stroke();
        }
      } else {
        if (fill !== 0n) {
          ctx.fillStyle = this.color(fill);
          ctx.fillRect(x, y, w, h);
        }
        if (borderW > 0 && border !== 0n) {
          ctx.lineWidth = borderW;
          ctx.strokeStyle = this.color(border);
          ctx.strokeRect(x + borderW * 0.5, y + borderW * 0.5, w - borderW, h - borderW);
        }
      }
    }

    if (clipped) {
      ctx.restore();
    }

    ctx.textBaseline = "top";
    let lastFont = "";
    let lastColor = -1n;

    for (let i = 0; i < textCount; i++) {
      const b = i * TEXT_STRIDE;
      const x = Number(texts[b]) * Q64_INV;
      const y = Number(texts[b + 1]) * Q64_INV;
      const fontPx = Number(texts[b + 2]) * Q64_INV;
      const color = texts[b + 3];
      const textId = Number(texts[b + 4]);
      const clipY1 = Number(texts[b + 5]) * Q64_INV;

      if (y > clipY1) continue;
      const str = stringTable[textId] ?? "";
      if (!str) continue;

      const font = `${fontPx}px system-ui, "Noto Sans CJK JP", "Hiragino Sans", sans-serif`;
      if (font !== lastFont) {
        ctx.font = font;
        lastFont = font;
      }
      if (color !== lastColor) {
        ctx.fillStyle = this.color(color);
        lastColor = color;
      }
      ctx.fillText(str, x, y);
    }

    return {
      rectCount,
      textCount,
      glyphs: 0,
      atlasMisses: 0,
      atlasEvictions: 0,
      atlasUploadMs: 0,
    };
  }

  async flush() {
    // Canvas 2D commands are synchronous on the 2D context.
  }

  destroy() {
    this.colorCache.clear();
  }
}
