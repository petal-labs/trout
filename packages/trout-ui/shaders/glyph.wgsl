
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
