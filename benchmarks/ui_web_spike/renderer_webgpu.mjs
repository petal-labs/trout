// Instanced WebGPU primary renderer + Spike 0B Shelf-Packed Glyph Atlas
// Consumes the exact same Trout canonical flat draw-command buffer as renderer_canvas2d.mjs.
// Follows Modern Web Guidance: create pipelines/buffers BEFORE acquiring the webgpu canvas
// context so a setup failure can cleanly hand the canvas to Canvas 2D fallback.

const RECT_STRIDE = 12;
const TEXT_STRIDE = 6;
const Q64_INV = 1 / 64;

const MAX_RECTS = 8192;
const MAX_GLYPHS = 65536;

// Rect instance = 12 x f32 (48 bytes):
//   rect: vec4f(x, y, w, h)
//   clip: vec4f(cx0, cy0, cx1, cy1)
//   style: vec4f(radius, borderW, bitcast<f32>(fillU32), bitcast<f32>(borderU32))
const RECT_WGSL = /* wgsl */ `
struct Globals {
  viewport: vec2f,
  dpr: f32,
  _pad: f32,
};

struct RectInst {
  rect: vec4f,
  clip: vec4f,
  radius: f32,
  border_w: f32,
  fill_rgba: u32,
  border_rgba: u32,
};

@group(0) @binding(0) var<uniform> globals: Globals;
@group(0) @binding(1) var<storage, read> rects: array<RectInst>;

struct VsOut {
  @builtin(position) pos: vec4f,
  @location(0) local_px: vec2f,
  @location(1) half_size: vec2f,
  @location(2) world_px: vec2f,
  @location(3) clip_px: vec4f,
  @location(4) radius: f32,
  @location(5) border_w: f32,
  @location(6) fill_color: vec4f,
  @location(7) border_color: vec4f,
};

fn unpack_rgba(c: u32) -> vec4f {
  return vec4f(
    f32((c >> 24u) & 0xffu),
    f32((c >> 16u) & 0xffu),
    f32((c >> 8u) & 0xffu),
    f32(c & 0xffu)
  ) / 255.0;
}

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, @builtin(instance_index) iid: u32) -> VsOut {
  var corners = array<vec2f, 6>(
    vec2f(0.0, 0.0), vec2f(1.0, 0.0), vec2f(0.0, 1.0),
    vec2f(1.0, 0.0), vec2f(1.0, 1.0), vec2f(0.0, 1.0),
  );
  let uv = corners[vid];
  let inst = rects[iid];
  let xy = inst.rect.xy + uv * inst.rect.zw;
  let ndc = vec2f(
    (xy.x / globals.viewport.x) * 2.0 - 1.0,
    1.0 - (xy.y / globals.viewport.y) * 2.0
  );

  var out: VsOut;
  out.pos = vec4f(ndc, 0.0, 1.0);
  out.half_size = inst.rect.zw * 0.5;
  out.local_px = (uv - vec2f(0.5, 0.5)) * inst.rect.zw;
  out.world_px = xy;
  out.clip_px = inst.clip;
  out.radius = min(inst.radius, min(out.half_size.x, out.half_size.y));
  out.border_w = inst.border_w;
  out.fill_color = unpack_rgba(inst.fill_rgba);
  out.border_color = unpack_rgba(inst.border_rgba);
  return out;
}

fn sdf_round_rect(p: vec2f, half_ext: vec2f, r: f32) -> f32 {
  let q = abs(p) - half_ext + vec2f(r, r);
  return length(max(q, vec2f(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4f {
  if (in.world_px.x < in.clip_px.x || in.world_px.y < in.clip_px.y ||
      in.world_px.x > in.clip_px.z || in.world_px.y > in.clip_px.w) {
    discard;
  }
  let aa = 0.5 / max(globals.dpr, 1.0);
  let dist = sdf_round_rect(in.local_px, in.half_size, in.radius);
  let outer_alpha = 1.0 - smoothstep(-aa, aa, dist);
  if (outer_alpha <= 0.001) {
    discard;
  }
  var color = in.fill_color;
  if (in.border_w > 0.0 && in.border_color.a > 0.0) {
    let inner_alpha = 1.0 - smoothstep(-aa, aa, dist + in.border_w);
    color = mix(in.border_color, in.fill_color, inner_alpha);
  }
  return vec4f(color.rgb, color.a * outer_alpha);
}
`;

// Glyph instance = 12 x f32 (48 bytes):
//   quad: vec4f(x, y, w, h) in logical CSS px
//   uv:   vec4f(u0, v0, u1, v1)
//   color_rgba: u32, clip_y1: f32, pad0, pad1
const GLYPH_WGSL = /* wgsl */ `
struct Globals {
  viewport: vec2f,
  dpr: f32,
  _pad: f32,
};

struct GlyphInst {
  quad: vec4f,
  uv: vec4f,
  color_rgba: u32,
  clip_y1: f32,
  _p0: f32,
  _p1: f32,
};

@group(0) @binding(0) var<uniform> globals: Globals;
@group(0) @binding(1) var<storage, read> glyphs: array<GlyphInst>;
@group(0) @binding(2) var atlas_sampler: sampler;
@group(0) @binding(3) var atlas_tex: texture_2d<f32>;

struct VsOut {
  @builtin(position) pos: vec4f,
  @location(0) uv: vec2f,
  @location(1) color: vec4f,
  @location(2) world_y: f32,
  @location(3) clip_y1: f32,
};

fn unpack_rgba(c: u32) -> vec4f {
  return vec4f(
    f32((c >> 24u) & 0xffu),
    f32((c >> 16u) & 0xffu),
    f32((c >> 8u) & 0xffu),
    f32(c & 0xffu)
  ) / 255.0;
}

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, @builtin(instance_index) iid: u32) -> VsOut {
  var corners = array<vec2f, 6>(
    vec2f(0.0, 0.0), vec2f(1.0, 0.0), vec2f(0.0, 1.0),
    vec2f(1.0, 0.0), vec2f(1.0, 1.0), vec2f(0.0, 1.0),
  );
  let c = corners[vid];
  let g = glyphs[iid];
  let xy = g.quad.xy + c * g.quad.zw;
  let ndc = vec2f(
    (xy.x / globals.viewport.x) * 2.0 - 1.0,
    1.0 - (xy.y / globals.viewport.y) * 2.0
  );
  var out: VsOut;
  out.pos = vec4f(ndc, 0.0, 1.0);
  out.uv = mix(g.uv.xy, g.uv.zw, c);
  out.color = unpack_rgba(g.color_rgba);
  out.world_y = xy.y;
  out.clip_y1 = g.clip_y1;
  return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4f {
  if (in.world_y > in.clip_y1) {
    discard;
  }
  let alpha = textureSample(atlas_tex, atlas_sampler, in.uv).a;
  if (alpha <= 0.01) {
    discard;
  }
  return vec4f(in.color.rgb, in.color.a * alpha);
}
`;

export class GlyphAtlas {
  constructor(device, size = 1024) {
    this.device = device;
    this.size = size;
    this.texture = device.createTexture({
      size: [size, size, 1],
      format: "rgba8unorm",
      usage:
        GPUTextureUsage.TEXTURE_BINDING |
        GPUTextureUsage.COPY_DST |
        GPUTextureUsage.RENDER_ATTACHMENT,
    });
    this.scratch =
      typeof OffscreenCanvas !== "undefined"
        ? new OffscreenCanvas(128, 128)
        : Object.assign(document.createElement("canvas"), { width: 128, height: 128 });
    this.sctx = this.scratch.getContext("2d", { willReadFrequently: true });
    this.entries = new Map();
    this.cursorX = 1;
    this.cursorY = 1;
    this.rowHeight = 0;
    this.evictions = 0;
    this.totalMisses = 0;
    this.totalHits = 0;
    this.useWriteTexture = false;
    this.copyExternalFailures = 0;
  }

  clear() {
    this.entries.clear();
    this.cursorX = 1;
    this.cursorY = 1;
    this.rowHeight = 0;
    this.evictions += 1;
  }

  get(ch, fontPx, dpr, frameStats) {
    // Quantize to physical pixels for crisp HiDPI rendering at 1x/1.25x/1.5x/2x.
    const physFontPx = Math.max(8, Math.round(fontPx * dpr));
    const key = `${physFontPx}:${ch}`;
    const cached = this.entries.get(key);
    if (cached) {
      this.totalHits += 1;
      return cached;
    }

    this.totalMisses += 1;
    frameStats.atlasMisses += 1;
    const t0 = performance.now();

    const sctx = this.sctx;
    sctx.font = `${physFontPx}px system-ui, "Noto Sans CJK JP", "Hiragino Sans", sans-serif`;
    sctx.textBaseline = "top";
    const m = sctx.measureText(ch);
    const advPhys = Math.max(1, Math.ceil(m.width));
    const gw = Math.min(120, advPhys + 4);
    const gh = Math.min(120, Math.ceil(physFontPx * 1.35) + 4);

    if (this.cursorX + gw + 1 >= this.size) {
      this.cursorX = 1;
      this.cursorY += this.rowHeight + 1;
      this.rowHeight = 0;
    }
    if (this.cursorY + gh + 1 >= this.size) {
      this.clear();
      frameStats.atlasEvictions += 1;
    }

    sctx.clearRect(0, 0, gw, gh);
    sctx.fillStyle = "#ffffff";
    sctx.fillText(ch, 2, 2);

    if (!this.useWriteTexture) {
      try {
        this.device.queue.copyExternalImageToTexture(
          { source: this.scratch, origin: { x: 0, y: 0 } },
          { texture: this.texture, origin: { x: this.cursorX, y: this.cursorY } },
          { width: gw, height: gh }
        );
      } catch {
        this.copyExternalFailures += 1;
        this.useWriteTexture = true;
      }
    }
    if (this.useWriteTexture) {
      const pixels = sctx.getImageData(0, 0, gw, gh).data;
      this.device.queue.writeTexture(
        { texture: this.texture, origin: { x: this.cursorX, y: this.cursorY } },
        pixels,
        { bytesPerRow: gw * 4, rowsPerImage: gh },
        { width: gw, height: gh }
      );
    }

    const inv = 1 / this.size;
    const entry = {
      u0: this.cursorX * inv,
      v0: this.cursorY * inv,
      u1: (this.cursorX + gw) * inv,
      v1: (this.cursorY + gh) * inv,
      wCss: gw / dpr,
      hCss: gh / dpr,
      advCss: advPhys / dpr,
      padCss: 2 / dpr,
    };

    this.entries.set(key, entry);
    this.cursorX += gw + 1;
    if (gh > this.rowHeight) this.rowHeight = gh;
    frameStats.atlasUploadMs += performance.now() - t0;
    return entry;
  }

  destroy() {
    this.texture.destroy();
  }
}

async function probeSwapchainSupport() {
  if (!("gpu" in navigator)) return { ok: false, reason: "no-navigator-gpu" };
  let device = null;
  try {
    const adapter = await navigator.gpu.requestAdapter();
    if (!adapter) return { ok: false, reason: "no-adapter" };
    device = await adapter.requestDevice();
    const format = navigator.gpu.getPreferredCanvasFormat();
    const probeCanvas = document.createElement("canvas");
    probeCanvas.width = 4;
    probeCanvas.height = 4;
    const ctx = probeCanvas.getContext("webgpu");
    if (!ctx) {
      device.destroy();
      return { ok: false, reason: "no-webgpu-context" };
    }
    ctx.configure({ device, format, alphaMode: "opaque" });
    const enc = device.createCommandEncoder();
    const pass = enc.beginRenderPass({
      colorAttachments: [
        {
          view: ctx.getCurrentTexture().createView(),
          clearValue: { r: 0, g: 0, b: 0, a: 1 },
          loadOp: "clear",
          storeOp: "store",
        },
      ],
    });
    pass.end();
    device.queue.submit([enc.finish()]);
    await device.queue.onSubmittedWorkDone();
    device.destroy();
    return { ok: true, reason: null };
  } catch (err) {
    if (device) {
      try {
        device.destroy();
      } catch {}
    }
    return { ok: false, reason: String(err?.message ?? err) };
  }
}

export class WebGPURenderer {
  constructor(canvas, device, format, resources) {
    this.kind = "webgpu";
    this.canvas = canvas;
    this.device = device;
    this.format = format;
    this.context = resources.context ?? null;
    this.surfaceMode = resources.surfaceMode;
    this.swapchainProbeFailed = resources.swapchainProbeFailed;
    this.swapchainProbeError = resources.swapchainProbeError ?? null;
    this.offscreenTarget = null;
    this.offscreenWidth = 0;
    this.offscreenHeight = 0;
    this.globalsBuffer = resources.globalsBuffer;
    this.rectBuffer = resources.rectBuffer;
    this.glyphBuffer = resources.glyphBuffer;
    this.rectPipeline = resources.rectPipeline;
    this.glyphPipeline = resources.glyphPipeline;
    this.rectBindGroup = resources.rectBindGroup;
    this.glyphBindGroup = resources.glyphBindGroup;
    this.sampler = resources.sampler;
    this.atlas = resources.atlas;
    this.adapterInfo = resources.adapterInfo;

    this.globalsData = new Float32Array(4);
    this.rectFloat = new Float32Array(MAX_RECTS * 12);
    this.rectU32 = new Uint32Array(this.rectFloat.buffer);
    this.glyphFloat = new Float32Array(MAX_GLYPHS * 12);
    this.glyphU32 = new Uint32Array(this.glyphFloat.buffer);

    this.width = 0;
    this.height = 0;
    this.dpr = 1;
    this.resizeCount = 0;
    this.lost = false;
  }

  static async create(
    canvas,
    { atlasSize = 1024, allowOffscreenFallback = false, onFallback = null } = {}
  ) {
    if (!("gpu" in navigator)) return null;

    // Self-test swapchain presentation on a disposable canvas before touching the target canvas
    // so broken headless/VM swapchains cleanly fall back to Canvas 2D without rendering black.
    const probe = await probeSwapchainSupport();
    const useOffscreen = !probe.ok;
    if (useOffscreen && !allowOffscreenFallback) {
      return null;
    }

    let device = null;
    try {
      const adapter = await navigator.gpu.requestAdapter();
      if (!adapter) return null;
      const adapterInfo = adapter.info
        ? {
            vendor: adapter.info.vendor,
            architecture: adapter.info.architecture,
            description: adapter.info.description,
            isFallbackAdapter: !!adapter.info.isFallbackAdapter,
          }
        : null;
      device = await adapter.requestDevice();
      const format = useOffscreen ? "rgba8unorm" : navigator.gpu.getPreferredCanvasFormat();

      device.pushErrorScope("out-of-memory");
      device.pushErrorScope("validation");

      const globalsBuffer = device.createBuffer({
        size: 16,
        usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST,
      });
      const rectBuffer = device.createBuffer({
        size: MAX_RECTS * 48,
        usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST,
      });
      const glyphBuffer = device.createBuffer({
        size: MAX_GLYPHS * 48,
        usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST,
      });

      const atlas = new GlyphAtlas(device, atlasSize);
      const sampler = device.createSampler({
        magFilter: "linear",
        minFilter: "linear",
      });

      const blend = {
        color: { srcFactor: "src-alpha", dstFactor: "one-minus-src-alpha", operation: "add" },
        alpha: { srcFactor: "one", dstFactor: "one-minus-src-alpha", operation: "add" },
      };

      const rectModule = device.createShaderModule({ code: RECT_WGSL });
      const rectPipeline = await device.createRenderPipelineAsync({
        layout: "auto",
        vertex: { module: rectModule, entryPoint: "vs_main" },
        fragment: { module: rectModule, entryPoint: "fs_main", targets: [{ format, blend }] },
        primitive: { topology: "triangle-list" },
      });

      const glyphModule = device.createShaderModule({ code: GLYPH_WGSL });
      const glyphPipeline = await device.createRenderPipelineAsync({
        layout: "auto",
        vertex: { module: glyphModule, entryPoint: "vs_main" },
        fragment: { module: glyphModule, entryPoint: "fs_main", targets: [{ format, blend }] },
        primitive: { topology: "triangle-list" },
      });

      const rectBindGroup = device.createBindGroup({
        layout: rectPipeline.getBindGroupLayout(0),
        entries: [
          { binding: 0, resource: { buffer: globalsBuffer } },
          { binding: 1, resource: { buffer: rectBuffer } },
        ],
      });

      const glyphBindGroup = device.createBindGroup({
        layout: glyphPipeline.getBindGroupLayout(0),
        entries: [
          { binding: 0, resource: { buffer: globalsBuffer } },
          { binding: 1, resource: { buffer: glyphBuffer } },
          { binding: 2, resource: sampler },
          { binding: 3, resource: atlas.texture.createView() },
        ],
      });

      const validationErr = await device.popErrorScope();
      const oomErr = await device.popErrorScope();
      if (validationErr || oomErr) {
        device.destroy();
        return null;
      }

      let context = null;
      if (!useOffscreen) {
        // Acquire and configure the WebGPU context ONCE after all GPU setup succeeds (Modern Web Guidance).
        context = canvas.getContext("webgpu");
        if (!context) {
          device.destroy();
          return null;
        }
        context.configure({
          device,
          format,
          alphaMode: "opaque",
        });
      }

      const renderer = new WebGPURenderer(canvas, device, format, {
        context,
        surfaceMode: useOffscreen ? "offscreen_texture" : "swapchain",
        swapchainProbeFailed: useOffscreen,
        swapchainProbeError: probe.reason,
        globalsBuffer,
        rectBuffer,
        glyphBuffer,
        rectPipeline,
        glyphPipeline,
        rectBindGroup,
        glyphBindGroup,
        sampler,
        atlas,
        adapterInfo,
      });

      device.addEventListener("uncapturederror", () => {
        if (!renderer.lost && onFallback) {
          renderer.lost = true;
          onFallback("uncapturederror");
        }
      });
      device.lost.then((info) => {
        if (info.reason !== "destroyed" && !renderer.lost && onFallback) {
          renderer.lost = true;
          onFallback(info.reason || "device-lost");
        }
      });

      return renderer;
    } catch {
      if (device) device.destroy();
      return null;
    }
  }

  resetAtlas(atlasSize = 1024) {
    this.atlas.destroy();
    this.atlas = new GlyphAtlas(this.device, atlasSize);
    this.glyphBindGroup = this.device.createBindGroup({
      layout: this.glyphPipeline.getBindGroupLayout(0),
      entries: [
        { binding: 0, resource: { buffer: this.globalsBuffer } },
        { binding: 1, resource: { buffer: this.glyphBuffer } },
        { binding: 2, resource: this.sampler },
        { binding: 3, resource: this.atlas.texture.createView() },
      ],
    });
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
      this.resizeCount += 1;

      if (this.surfaceMode === "offscreen_texture") {
        if (this.offscreenTarget) {
          this.offscreenTarget.destroy();
        }
        this.offscreenTarget = this.device.createTexture({
          size: [pw, ph, 1],
          format: this.format,
          usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC,
        });
        this.offscreenWidth = pw;
        this.offscreenHeight = ph;
      }
    }
  }

  render(memory, rectDataOff, rectCount, textDataOff, textCount, stringTable) {
    const buf = memory.buffer;
    const rects = new BigInt64Array(buf, rectDataOff, rectCount * RECT_STRIDE);
    const texts = new BigInt64Array(buf, textDataOff, textCount * TEXT_STRIDE);

    const frameStats = {
      rectCount: Math.min(rectCount, MAX_RECTS),
      textCount,
      glyphs: 0,
      atlasMisses: 0,
      atlasEvictions: 0,
      atlasUploadMs: 0,
    };

    // Pack rect commands into single contiguous staging buffer (zero JS object allocations).
    const rf = this.rectFloat;
    const ru = this.rectU32;
    const nRects = frameStats.rectCount;
    for (let i = 0; i < nRects; i++) {
      const s = i * RECT_STRIDE;
      const d = i * 12;
      rf[d] = Number(rects[s]) * Q64_INV;
      rf[d + 1] = Number(rects[s + 1]) * Q64_INV;
      rf[d + 2] = Number(rects[s + 2]) * Q64_INV;
      rf[d + 3] = Number(rects[s + 3]) * Q64_INV;
      rf[d + 4] = Number(rects[s + 8]) * Q64_INV;
      rf[d + 5] = Number(rects[s + 9]) * Q64_INV;
      rf[d + 6] = Number(rects[s + 10]) * Q64_INV;
      rf[d + 7] = Number(rects[s + 11]) * Q64_INV;
      rf[d + 8] = Number(rects[s + 4]) * Q64_INV;
      rf[d + 9] = Number(rects[s + 5]) * Q64_INV;
      ru[d + 10] = Number(rects[s + 6] & 0xffffffffn) >>> 0;
      ru[d + 11] = Number(rects[s + 7] & 0xffffffffn) >>> 0;
    }

    // Pack glyph quads using the shelf-packed GlyphAtlas.
    const gf = this.glyphFloat;
    const gu = this.glyphU32;
    let gCount = 0;
    const dpr = this.dpr;
    for (let i = 0; i < textCount; i++) {
      const s = i * TEXT_STRIDE;
      const startX = Number(texts[s]) * Q64_INV;
      const y = Number(texts[s + 1]) * Q64_INV;
      const fontPx = Number(texts[s + 2]) * Q64_INV;
      const color = Number(texts[s + 3] & 0xffffffffn) >>> 0;
      const textId = Number(texts[s + 4]);
      const clipY1 = Number(texts[s + 5]) * Q64_INV;
      if (y > clipY1) continue;
      const str = stringTable[textId] ?? "";
      let penX = Math.round(startX * dpr) / dpr;
      const penY = Math.round(y * dpr) / dpr;
      for (const ch of str) {
        if (gCount >= MAX_GLYPHS) break;
        if (ch === " ") {
          penX += fontPx * 0.35;
          continue;
        }
        const e = this.atlas.get(ch, fontPx, dpr, frameStats);
        const d = gCount * 12;
        gf[d] = penX - e.padCss;
        gf[d + 1] = penY - e.padCss;
        gf[d + 2] = e.wCss;
        gf[d + 3] = e.hCss;
        gf[d + 4] = e.u0;
        gf[d + 5] = e.v0;
        gf[d + 6] = e.u1;
        gf[d + 7] = e.v1;
        gu[d + 8] = color;
        gf[d + 9] = clipY1;
        gf[d + 10] = 0;
        gf[d + 11] = 0;
        penX += e.advCss;
        gCount += 1;
      }
    }
    frameStats.glyphs = gCount;

    this.globalsData[0] = this.width;
    this.globalsData[1] = this.height;
    this.globalsData[2] = this.dpr;
    this.globalsData[3] = 0;

    this.device.queue.writeBuffer(this.globalsBuffer, 0, this.globalsData);
    if (nRects > 0) {
      this.device.queue.writeBuffer(this.rectBuffer, 0, rf.subarray(0, nRects * 12));
    }
    if (gCount > 0) {
      this.device.queue.writeBuffer(this.glyphBuffer, 0, gf.subarray(0, gCount * 12));
    }

    const targetView =
      this.surfaceMode === "offscreen_texture"
        ? this.offscreenTarget.createView()
        : this.context.getCurrentTexture().createView();

    const encoder = this.device.createCommandEncoder();
    const pass = encoder.beginRenderPass({
      colorAttachments: [
        {
          view: targetView,
          clearValue: { r: 13 / 255, g: 17 / 255, b: 23 / 255, a: 1 },
          loadOp: "clear",
          storeOp: "store",
        },
      ],
    });

    if (nRects > 0) {
      pass.setPipeline(this.rectPipeline);
      pass.setBindGroup(0, this.rectBindGroup);
      pass.draw(6, nRects);
    }
    if (gCount > 0) {
      pass.setPipeline(this.glyphPipeline);
      pass.setBindGroup(0, this.glyphBindGroup);
      pass.draw(6, gCount);
    }

    pass.end();
    this.device.queue.submit([encoder.finish()]);
    return frameStats;
  }

  async flush() {
    await this.device.queue.onSubmittedWorkDone();
  }

  // Copies the rendered offscreen WebGPU framebuffer onto the visible <canvas> so headless PNG
  // snapshots capture the exact pixel output of RECT_WGSL + GLYPH_WGSL.
  async presentReadbackToCanvas() {
    if (this.surfaceMode !== "offscreen_texture" || !this.offscreenTarget) return;
    const w = this.offscreenWidth;
    const h = this.offscreenHeight;
    const unpaddedRow = w * 4;
    const bytesPerRow = (unpaddedRow + 255) & ~255;
    const readback = this.device.createBuffer({
      size: bytesPerRow * h,
      usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
    });
    const enc = this.device.createCommandEncoder();
    enc.copyTextureToBuffer(
      { texture: this.offscreenTarget },
      { buffer: readback, bytesPerRow, rowsPerImage: h },
      [w, h, 1]
    );
    this.device.queue.submit([enc.finish()]);
    await this.device.queue.onSubmittedWorkDone();
    await readback.mapAsync(GPUMapMode.READ);
    const mapped = new Uint8Array(readback.getMappedRange());
    const tight = new Uint8ClampedArray(w * h * 4);
    for (let y = 0; y < h; y++) {
      tight.set(mapped.subarray(y * bytesPerRow, y * bytesPerRow + unpaddedRow), y * unpaddedRow);
    }
    readback.unmap();
    readback.destroy();
    const ctx2d = this.canvas.getContext("2d");
    ctx2d.putImageData(new ImageData(tight, w, h), 0, 0);
  }

  destroy() {
    if (this.offscreenTarget) this.offscreenTarget.destroy();
    this.atlas.destroy();
    this.globalsBuffer.destroy();
    this.rectBuffer.destroy();
    this.glyphBuffer.destroy();
    this.device.destroy();
  }
}
