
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
