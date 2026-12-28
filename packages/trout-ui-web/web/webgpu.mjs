// WebGPU primary renderer over the canonical 12-word draw list. Rects and
// borders are SDF instances; text is a shelf-packed glyph atlas rasterized
// with Canvas 2D. Batches preserve command order, so overlap behaves exactly
// like the Canvas 2D fallback. `create` resolves to null on any setup failure
// so the caller can fall back before the canvas is bound to a context type.
import {
  CMD_BORDER, CMD_CLIP_POP, CMD_CLIP_PUSH, CMD_RECT, CMD_TEXT, DRAW_CMD_STRIDE, Q64,
} from "./session.mjs";
import { FONT_FAMILY, wrapLines } from "./canvas2d.mjs";

const MAX_RECTS = 8192;
const MAX_GLYPHS = 32768;
const RECT_FLOATS = 12;
const GLYPH_FLOATS = 16;
const NO_CLIP = [-1e9, -1e9, 1e9, 1e9];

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
const GLYPH_WGSL = /* wgsl */ `
struct Globals {
  viewport: vec2f,
  dpr: f32,
  _pad: f32,
};

struct GlyphInst {
  quad: vec4f,
  uv: vec4f,
  clip: vec4f,
  color_rgba: u32,
  _p0: u32,
  _p1: u32,
  _p2: u32,
};

@group(0) @binding(0) var<uniform> globals: Globals;
@group(0) @binding(1) var<storage, read> glyphs: array<GlyphInst>;
@group(0) @binding(2) var atlas_sampler: sampler;
@group(0) @binding(3) var atlas_tex: texture_2d<f32>;

struct VsOut {
  @builtin(position) pos: vec4f,
  @location(0) uv: vec2f,
  @location(1) color: vec4f,
  @location(2) world_px: vec2f,
  @location(3) clip_px: vec4f,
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
  out.world_px = xy;
  out.clip_px = g.clip;
  return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4f {
  if (in.world_px.x < in.clip_px.x || in.world_px.y < in.clip_px.y ||
      in.world_px.x > in.clip_px.z || in.world_px.y > in.clip_px.w) {
    discard;
  }
  let alpha = textureSample(atlas_tex, atlas_sampler, in.uv).a;
  if (alpha <= 0.01) {
    discard;
  }
  return vec4f(in.color.rgb, in.color.a * alpha);
}
`;

class GlyphAtlas {
  constructor(device, size = 2048) {
    this.device = device;
    this.size = size;
    this.texture = device.createTexture({
      size: [size, size, 1],
      format: "rgba8unorm",
      usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST,
    });
    this.scratch = new OffscreenCanvas(160, 160);
    this.sctx = this.scratch.getContext("2d", { willReadFrequently: true });
    this.entries = new Map();
    this.cursorX = 1;
    this.cursorY = 1;
    this.rowHeight = 0;
    this.generation = 0;
  }

  // Returns the glyph entry, or null when the atlas is full (caller resets and retries).
  get(ch, fontPx, dpr) {
    const phys = Math.max(8, Math.round(fontPx * dpr));
    const key = `${phys}:${ch}`;
    const hit = this.entries.get(key);
    if (hit) return hit;
    const sctx = this.sctx;
    sctx.font = `${phys}px ${FONT_FAMILY}`;
    sctx.textBaseline = "top";
    const adv = Math.max(1, sctx.measureText(ch).width);
    const gw = Math.min(150, Math.ceil(adv) + 4);
    const gh = Math.min(150, Math.ceil(phys * 1.4) + 4);
    if (this.cursorX + gw + 1 >= this.size) {
      this.cursorX = 1;
      this.cursorY += this.rowHeight + 1;
      this.rowHeight = 0;
    }
    if (this.cursorY + gh + 1 >= this.size) return null;
    sctx.clearRect(0, 0, 160, 160);
    sctx.fillStyle = "#fff";
    sctx.fillText(ch, 2, 2);
    const pixels = sctx.getImageData(0, 0, gw, gh).data;
    this.device.queue.writeTexture(
      { texture: this.texture, origin: { x: this.cursorX, y: this.cursorY } },
      pixels,
      { bytesPerRow: gw * 4, rowsPerImage: gh },
      { width: gw, height: gh },
    );
    const inv = 1 / this.size;
    const e = {
      u0: this.cursorX * inv,
      v0: this.cursorY * inv,
      u1: (this.cursorX + gw) * inv,
      v1: (this.cursorY + gh) * inv,
      w: gw / dpr,
      h: gh / dpr,
      adv: adv / dpr,
      pad: 2 / dpr,
    };
    this.entries.set(key, e);
    this.cursorX += gw + 1;
    this.rowHeight = Math.max(this.rowHeight, gh);
    return e;
  }

  reset() {
    this.entries.clear();
    this.cursorX = 1;
    this.cursorY = 1;
    this.rowHeight = 0;
    this.generation += 1;
  }
}

const intersect = (a, b) => [Math.max(a[0], b[0]), Math.max(a[1], b[1]), Math.min(a[2], b[2]), Math.min(a[3], b[3])];

export class WebGpuRenderer {
  static async create(canvas, { onLost = null } = {}) {
    if (!globalThis.navigator?.gpu || typeof OffscreenCanvas === "undefined") return null;
    let device = null;
    try {
      const adapter = await navigator.gpu.requestAdapter();
      if (!adapter) return null;
      device = await adapter.requestDevice();
      const format = navigator.gpu.getPreferredCanvasFormat();
      device.pushErrorScope("validation");
      const globals = device.createBuffer({ size: 16, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST });
      const rectBuf = device.createBuffer({ size: MAX_RECTS * RECT_FLOATS * 4, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST });
      const glyphBuf = device.createBuffer({ size: MAX_GLYPHS * GLYPH_FLOATS * 4, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST });
      const atlas = new GlyphAtlas(device);
      const sampler = device.createSampler({ magFilter: "linear", minFilter: "linear" });
      const blend = {
        color: { srcFactor: "src-alpha", dstFactor: "one-minus-src-alpha", operation: "add" },
        alpha: { srcFactor: "one", dstFactor: "one-minus-src-alpha", operation: "add" },
      };
      const pipeline = (code) => {
        const module = device.createShaderModule({ code });
        return device.createRenderPipelineAsync({
          layout: "auto",
          vertex: { module, entryPoint: "vs_main" },
          fragment: { module, entryPoint: "fs_main", targets: [{ format, blend }] },
          primitive: { topology: "triangle-list" },
        });
      };
      const [rectPipe, glyphPipe] = await Promise.all([pipeline(RECT_WGSL), pipeline(GLYPH_WGSL)]);
      const rectBind = device.createBindGroup({
        layout: rectPipe.getBindGroupLayout(0),
        entries: [{ binding: 0, resource: { buffer: globals } }, { binding: 1, resource: { buffer: rectBuf } }],
      });
      const glyphBind = device.createBindGroup({
        layout: glyphPipe.getBindGroupLayout(0),
        entries: [
          { binding: 0, resource: { buffer: globals } },
          { binding: 1, resource: { buffer: glyphBuf } },
          { binding: 2, resource: sampler },
          { binding: 3, resource: atlas.texture.createView() },
        ],
      });
      if (await device.popErrorScope()) {
        device.destroy();
        return null;
      }
      // Bind the canvas to WebGPU only after every fallible setup step succeeded.
      const context = canvas.getContext("webgpu");
      if (!context) {
        device.destroy();
        return null;
      }
      context.configure({ device, format, alphaMode: "opaque" });
      const r = new WebGpuRenderer(canvas, device, context, { globals, rectBuf, glyphBuf, atlas, rectPipe, glyphPipe, rectBind, glyphBind });
      device.lost.then((info) => {
        if (!r.closed && onLost) onLost(info.reason || "device-lost");
      });
      return r;
    } catch {
      if (device) device.destroy();
      return null;
    }
  }

  constructor(canvas, device, context, res) {
    this.kind = "webgpu";
    this.canvas = canvas;
    this.device = device;
    this.context = context;
    Object.assign(this, res);
    this.rectData = new Float32Array(MAX_RECTS * RECT_FLOATS);
    this.rectU32 = new Uint32Array(this.rectData.buffer);
    this.glyphData = new Float32Array(MAX_GLYPHS * GLYPH_FLOATS);
    this.glyphU32 = new Uint32Array(this.glyphData.buffer);
    this.stats = { frames: 0, rects: 0, glyphs: 0, overflow: 0 };
  }

  // Repaints from the draw list. `session.text(off, len)` resolves text bytes.
  render(cmds, session, width, height, dpr = 1) {
    const gen = this.atlas.generation;
    this.renderOnce(cmds, session, width, height, dpr);
    // An atlas reset mid-frame invalidates UVs packed earlier in the frame.
    if (this.atlas.generation !== gen) this.renderOnce(cmds, session, width, height, dpr);
  }

  renderOnce(cmds, session, width, height, dpr) {
    const rf = this.rectData;
    const ru = this.rectU32;
    const gf = this.glyphData;
    const gu = this.glyphU32;
    const batches = [];
    let nRect = 0;
    let nGlyph = 0;
    let overflow = 0;
    const clips = [NO_CLIP];
    const push = (kind) => {
      const last = batches[batches.length - 1];
      const first = kind === "rect" ? nRect : nGlyph;
      if (last && last.kind === kind && last.first + last.count === first) return last;
      const b = { kind, first, count: 0 };
      batches.push(b);
      return b;
    };
    const addRect = (x, y, w, h, radius, borderW, fill, border) => {
      if (nRect >= MAX_RECTS) {
        overflow += 1;
        return;
      }
      const b = push("rect");
      const c = clips[clips.length - 1];
      const d = nRect * RECT_FLOATS;
      rf[d] = x; rf[d + 1] = y; rf[d + 2] = w; rf[d + 3] = h;
      rf[d + 4] = c[0]; rf[d + 5] = c[1]; rf[d + 6] = c[2]; rf[d + 7] = c[3];
      rf[d + 8] = radius; rf[d + 9] = borderW;
      ru[d + 10] = fill; ru[d + 11] = border;
      nRect += 1;
      b.count += 1;
    };
    const u32 = (v) => Number(BigInt.asUintN(32, v)) >>> 0;
    const measureCtx = this.atlas.sctx;

    for (let i = 0; i < cmds.length; i += DRAW_CMD_STRIDE) {
      const op = Number(cmds[i]);
      const x = Number(cmds[i + 1]) / Q64;
      const y = Number(cmds[i + 2]) / Q64;
      const w = Number(cmds[i + 3]) / Q64;
      const h = Number(cmds[i + 4]) / Q64;
      if (op === CMD_RECT) {
        addRect(x, y, w, h, Number(cmds[i + 5]) / Q64, 0, u32(cmds[i + 6]), 0);
      } else if (op === CMD_BORDER) {
        const color = u32(cmds[i + 7]);
        addRect(x, y, w, h, Number(cmds[i + 5]) / Q64, Number(cmds[i + 6]) / Q64, color & 0xffffff00, color);
      } else if (op === CMD_CLIP_PUSH) {
        clips.push(intersect(clips[clips.length - 1], [x, y, x + w, y + h]));
      } else if (op === CMD_CLIP_POP) {
        if (clips.length > 1) clips.pop();
      } else if (op === CMD_TEXT) {
        const pt = Number(cmds[i + 5]) / Q64;
        const color = u32(cmds[i + 6]);
        const text = session.text(Number(cmds[i + 7]), Number(cmds[i + 8]));
        measureCtx.font = `${pt}px ${FONT_FAMILY}`;
        const lines = wrapLines((s) => measureCtx.measureText(s).width, text, w);
        const clip = clips[clips.length - 1];
        lines.forEach((line, n) => {
          let pen = Math.round(x * dpr) / dpr;
          const top = Math.round((y + n * pt * 1.25) * dpr) / dpr;
          for (const ch of line) {
            if (ch === " ") {
              pen += measureCtx.measureText(" ").width;
              continue;
            }
            if (nGlyph >= MAX_GLYPHS) {
              overflow += 1;
              continue;
            }
            const e = this.glyph(ch, pt, dpr);
            const b = push("glyph");
            const d = nGlyph * GLYPH_FLOATS;
            gf[d] = pen - e.pad; gf[d + 1] = top - e.pad; gf[d + 2] = e.w; gf[d + 3] = e.h;
            gf[d + 4] = e.u0; gf[d + 5] = e.v0; gf[d + 6] = e.u1; gf[d + 7] = e.v1;
            gf[d + 8] = clip[0]; gf[d + 9] = clip[1]; gf[d + 10] = clip[2]; gf[d + 11] = clip[3];
            gu[d + 12] = color;
            nGlyph += 1;
            b.count += 1;
            pen += e.adv;
          }
        });
      }
    }

    const q = this.device.queue;
    q.writeBuffer(this.globals, 0, new Float32Array([width, height, dpr, 0]));
    if (nRect) q.writeBuffer(this.rectBuf, 0, rf.subarray(0, nRect * RECT_FLOATS));
    if (nGlyph) q.writeBuffer(this.glyphBuf, 0, gf.subarray(0, nGlyph * GLYPH_FLOATS));
    const enc = this.device.createCommandEncoder();
    const pass = enc.beginRenderPass({
      colorAttachments: [{
        view: this.context.getCurrentTexture().createView(),
        clearValue: { r: 1 / 255, g: 4 / 255, b: 9 / 255, a: 1 },
        loadOp: "clear",
        storeOp: "store",
      }],
    });
    for (const b of batches) {
      if (b.kind === "rect") {
        pass.setPipeline(this.rectPipe);
        pass.setBindGroup(0, this.rectBind);
      } else {
        pass.setPipeline(this.glyphPipe);
        pass.setBindGroup(0, this.glyphBind);
      }
      pass.draw(6, b.count, 0, b.first);
    }
    pass.end();
    q.submit([enc.finish()]);
    this.stats = { frames: this.stats.frames + 1, rects: nRect, glyphs: nGlyph, overflow };
  }

  // When the atlas is full it starts over; `render` then repaints the frame.
  glyph(ch, pt, dpr) {
    let e = this.atlas.get(ch, pt, dpr);
    if (!e) {
      this.atlas.reset();
      e = this.atlas.get(ch, pt, dpr);
    }
    return e;
  }

  destroy() {
    this.closed = true;
    this.atlas.texture.destroy();
    this.globals.destroy();
    this.rectBuf.destroy();
    this.glyphBuf.destroy();
    this.device.destroy();
  }
}
