// Flat scalar C ABI over wgpu-native and AppKit for `trout-ui-native`.
// Every function takes and returns scalars so Trout's `trusted extern "C"`
// block needs no struct or callback support. A window is an opaque i64 handle.
#import <Cocoa/Cocoa.h>
#import <QuartzCore/CAMetalLayer.h>
#import <CoreText/CoreText.h>
#include <stdint.h>
#include <math.h>
#include <stdlib.h>
#include "webgpu/webgpu.h"
#include "webgpu/wgpu.h"
#include "rect_wgsl.h"
#include "glyph_wgsl.h"

@interface TNDelegate : NSObject <NSWindowDelegate>
@property(nonatomic) BOOL closed;
@end
@implementation TNDelegate
- (void)windowWillClose:(NSNotification *)n { self.closed = YES; }
@end

@interface TNView : NSView <NSTextInputClient>
@property(nonatomic) void *tn;
@end

#define EVENT_CAP 256
#define TEST_CLOSE_SUBTYPE 0x7c1
#define TEST_SCROLL_SUBTYPE 0x7c2
#define TEST_IME_SUBTYPE 0x7c3
#define TEST_RESIZE_SUBTYPE 0x7c4
#define TEST_STR_SLOTS 16

typedef struct {
  NSWindow *window;
  TNDelegate *delegate;
  CAMetalLayer *layer;
  WGPUInstance instance;
  WGPUSurface surface;
  WGPUAdapter adapter;
  WGPUDevice device;
  WGPUQueue queue;
  WGPUSurfaceConfiguration config;
  WGPUTextureFormat format;
  WGPUBuffer globals, rects;
  WGPURenderPipeline rect_pipe;
  WGPUBindGroup rect_bind;
  WGPUBuffer glyph_buf;
  WGPURenderPipeline glyph_pipe;
  WGPUBindGroup glyph_bind;
  WGPUTexture atlas_tex;
  WGPUSampler atlas_sampler;
  struct GlyphEntry *glyph_table;
  uint32_t glyph_count, atlas_x, atlas_y, atlas_row_h;
  WGPUBuffer probe_buf;
  int64_t probe_x, probe_y, probe_value, probe_w, probe_h, probe_changed;
  int64_t events[EVENT_CAP][5];
  uint32_t ev_head, ev_tail;
  int64_t cur[5];
  int64_t last_w_q64, last_h_q64, last_scale_q64;
  int close_sent;
  // Consecutive frames that failed with an unexpected surface error (see tn_frame_draw).
  int surface_errs;
  int sim_lost;
  // Single-line text input state (UTF-16 indices), driven by NSTextInputClient.
  TNView *view;
  NSMutableString *text;
  NSInteger t_caret, t_anchor, m_loc, m_len;
  int t_active;
  int64_t t_cap;
  double cr_x, cr_y, cr_w, cr_h;
  int64_t t_state[4];
  NSString *test_strs[TEST_STR_SLOTS];
  uint32_t test_str_next;
} TN;

#define MAX_RECTS 8192
#define RECT_FLOATS 12
#define DRAW_CMD_STRIDE 12
#define Q64 64.0
enum { CMD_RECT = 1, CMD_BORDER = 2, CMD_CLIP_PUSH = 3, CMD_CLIP_POP = 4 };
#define MAX_CLIPS 64
#define MAX_GLYPHS 32768
#define GLYPH_FLOATS 16
#define MAX_BATCHES 4096
#define ATLAS_SIZE 2048
#define GLYPH_TABLE_CAP 8192
#define GLYPH_PAD 2
#define LINE_HEIGHT 1.25
enum { CMD_TEXT = 5 };

// One rasterized glyph in the atlas. `x_off`/`y_off` place the quad's top-left relative to the
// pen position on the baseline, in logical pixels (y down); the rasterization is aligned to
// whole physical pixels so the quad samples the atlas texel for texel.
typedef struct GlyphEntry {
  CTFontRef font;
  CGGlyph glyph;
  uint32_t scale100;
  uint8_t used, empty;
  float u0, v0, u1, v1, w, h, x_off, y_off;
} GlyphEntry;


static void on_adapter(WGPURequestAdapterStatus s, WGPUAdapter a, WGPUStringView m, void *u1, void *u2) {
  if (s == WGPURequestAdapterStatus_Success) ((TN *)u1)->adapter = a;
}
static void on_device(WGPURequestDeviceStatus s, WGPUDevice d, WGPUStringView m, void *u1, void *u2) {
  if (s == WGPURequestDeviceStatus_Success) ((TN *)u1)->device = d;
}

static NSSize content_size(TN *t) {
  return [t->window contentRectForFrameRect:t->window.frame].size;
}

static void configure(TN *t) {
  CGFloat sc = t->window.backingScaleFactor;
  NSSize sz = content_size(t);
  uint32_t w = (uint32_t)(sz.width * sc), h = (uint32_t)(sz.height * sc);
  if (w == 0 || h == 0) return;
  t->layer.contentsScale = sc;
  t->layer.drawableSize = CGSizeMake(w, h);
  t->config.width = w;
  t->config.height = h;
  wgpuSurfaceConfigure(t->surface, &t->config);
}

static void on_map(WGPUMapAsyncStatus s, WGPUStringView m, void *u1, void *u2) { *(int *)u1 = s == WGPUMapAsyncStatus_Success ? 1 : -1; }

#define PROBE_MAX 64

// Reads back the region set by `tn_probe_pixel`/`tn_probe_region`: its top-left pixel into
// `probe_value` as 0xRRGGBBAA, and how many pixels differ from it into `probe_changed`.
static void read_probe(TN *t) {
  int done = 0;
  size_t bytes = 256 * (size_t)t->probe_h;
  wgpuBufferMapAsync(t->probe_buf, WGPUMapMode_Read, 0, bytes,
                     (WGPUBufferMapCallbackInfo){.mode = WGPUCallbackMode_AllowProcessEvents, .callback = on_map, .userdata1 = &done});
  while (!done) wgpuDevicePoll(t->device, 1, NULL);
  if (done > 0) {
    const uint8_t *p = wgpuBufferGetConstMappedRange(t->probe_buf, 0, bytes);
    // The surface format is BGRA8; report RGBA.
    t->probe_value = ((int64_t)p[2] << 24) | ((int64_t)p[1] << 16) | ((int64_t)p[0] << 8) | p[3];
    int64_t changed = 0;
    for (int64_t y = 0; y < t->probe_h; y++)
      for (int64_t x = 0; x < t->probe_w; x++)
        if (memcmp(p + y * 256 + x * 4, p, 4) != 0) changed++;
    t->probe_changed = changed;
    wgpuBufferUnmap(t->probe_buf);
  }
  t->probe_x = -1;
}

// Asks the next presented frame to capture the framebuffer pixel at (x, y) in physical pixels.
void tn_probe_pixel(int64_t h, int64_t x, int64_t y) {
  TN *t = (TN *)(intptr_t)h;
  t->probe_x = x;
  t->probe_y = y;
  t->probe_w = t->probe_h = 1;
  t->probe_value = -1;
  t->probe_changed = -1;
}

// Like `tn_probe_pixel` for a `w` x `h` region (at most 64 x 64); see `tn_probe_changed`.
void tn_probe_region(int64_t h, int64_t x, int64_t y, int64_t w, int64_t hh) {
  TN *t = (TN *)(intptr_t)h;
  tn_probe_pixel(h, x, y);
  t->probe_w = w < 1 ? 1 : (w > PROBE_MAX ? PROBE_MAX : w);
  t->probe_h = hh < 1 ? 1 : (hh > PROBE_MAX ? PROBE_MAX : hh);
}

// Pixels of the probed region that differ from its top-left pixel, or -1 before capture.
int64_t tn_probe_changed(int64_t h) { return ((TN *)(intptr_t)h)->probe_changed; }

// The captured pixel as 0xRRGGBBAA, or -1 when no frame captured one yet.
int64_t tn_probe_value(int64_t h) { return ((TN *)(intptr_t)h)->probe_value; }

// The same SDF rect shader the web host uses (packages/trout-ui/shaders/rect.wgsl).
static int create_rect_pipeline(TN *t) {
  WGPUShaderSourceWGSL wgsl = {.chain = {.sType = WGPUSType_ShaderSourceWGSL},
                               .code = {(const char *)rect_wgsl, rect_wgsl_len}};
  WGPUShaderModuleDescriptor md = {.nextInChain = (WGPUChainedStruct *)&wgsl};
  WGPUShaderModule mod = wgpuDeviceCreateShaderModule(t->device, &md);
  WGPUBlendState blend = {
      .color = {WGPUBlendOperation_Add, WGPUBlendFactor_SrcAlpha, WGPUBlendFactor_OneMinusSrcAlpha},
      .alpha = {WGPUBlendOperation_Add, WGPUBlendFactor_One, WGPUBlendFactor_OneMinusSrcAlpha}};
  WGPUColorTargetState target = {.format = t->format, .blend = &blend, .writeMask = WGPUColorWriteMask_All};
  WGPUFragmentState fs = {.module = mod, .entryPoint = {"fs_main", WGPU_STRLEN}, .targetCount = 1, .targets = &target};
  WGPURenderPipelineDescriptor pd = {
      .vertex = {.module = mod, .entryPoint = {"vs_main", WGPU_STRLEN}},
      .fragment = &fs,
      .primitive = {.topology = WGPUPrimitiveTopology_TriangleList},
      .multisample = {.count = 1, .mask = 0xFFFFFFFF}};
  t->rect_pipe = wgpuDeviceCreateRenderPipeline(t->device, &pd);
  wgpuShaderModuleRelease(mod);
  if (!t->rect_pipe) return 0;
  WGPUBufferDescriptor gd = {.size = 16, .usage = WGPUBufferUsage_Uniform | WGPUBufferUsage_CopyDst};
  t->globals = wgpuDeviceCreateBuffer(t->device, &gd);
  WGPUBufferDescriptor rd = {.size = MAX_RECTS * RECT_FLOATS * 4,
                             .usage = WGPUBufferUsage_Storage | WGPUBufferUsage_CopyDst};
  t->rects = wgpuDeviceCreateBuffer(t->device, &rd);
  WGPUBindGroupEntry be[2] = {
      {.binding = 0, .buffer = t->globals, .size = 16},
      {.binding = 1, .buffer = t->rects, .size = MAX_RECTS * RECT_FLOATS * 4}};
  WGPUBindGroupDescriptor bd = {.layout = wgpuRenderPipelineGetBindGroupLayout(t->rect_pipe, 0),
                                .entryCount = 2, .entries = be};
  t->rect_bind = wgpuDeviceCreateBindGroup(t->device, &bd);
  WGPUBufferDescriptor pb = {.size = 256 * PROBE_MAX, .usage = WGPUBufferUsage_MapRead | WGPUBufferUsage_CopyDst};
  t->probe_buf = wgpuDeviceCreateBuffer(t->device, &pb);
  t->probe_x = -1;
  t->probe_value = -1;
  t->probe_changed = -1;
  t->probe_w = t->probe_h = 1;
  return t->rect_bind != NULL;
}

// The same glyph shader the web host uses (packages/trout-ui/shaders/glyph.wgsl), fed by an
// RGBA atlas whose alpha channel holds Core Text coverage.
static int create_glyph_pipeline(TN *t) {
  WGPUShaderSourceWGSL wgsl = {.chain = {.sType = WGPUSType_ShaderSourceWGSL},
                               .code = {(const char *)glyph_wgsl, glyph_wgsl_len}};
  WGPUShaderModuleDescriptor md = {.nextInChain = (WGPUChainedStruct *)&wgsl};
  WGPUShaderModule mod = wgpuDeviceCreateShaderModule(t->device, &md);
  WGPUBlendState blend = {
      .color = {WGPUBlendOperation_Add, WGPUBlendFactor_SrcAlpha, WGPUBlendFactor_OneMinusSrcAlpha},
      .alpha = {WGPUBlendOperation_Add, WGPUBlendFactor_One, WGPUBlendFactor_OneMinusSrcAlpha}};
  WGPUColorTargetState target = {.format = t->format, .blend = &blend, .writeMask = WGPUColorWriteMask_All};
  WGPUFragmentState fs = {.module = mod, .entryPoint = {"fs_main", WGPU_STRLEN}, .targetCount = 1, .targets = &target};
  WGPURenderPipelineDescriptor pd = {
      .vertex = {.module = mod, .entryPoint = {"vs_main", WGPU_STRLEN}},
      .fragment = &fs,
      .primitive = {.topology = WGPUPrimitiveTopology_TriangleList},
      .multisample = {.count = 1, .mask = 0xFFFFFFFF}};
  t->glyph_pipe = wgpuDeviceCreateRenderPipeline(t->device, &pd);
  wgpuShaderModuleRelease(mod);
  if (!t->glyph_pipe) return 0;
  WGPUBufferDescriptor gd = {.size = MAX_GLYPHS * GLYPH_FLOATS * 4,
                             .usage = WGPUBufferUsage_Storage | WGPUBufferUsage_CopyDst};
  t->glyph_buf = wgpuDeviceCreateBuffer(t->device, &gd);
  WGPUTextureDescriptor td = {.usage = WGPUTextureUsage_TextureBinding | WGPUTextureUsage_CopyDst,
                              .dimension = WGPUTextureDimension_2D,
                              .size = {ATLAS_SIZE, ATLAS_SIZE, 1},
                              .format = WGPUTextureFormat_RGBA8Unorm,
                              .mipLevelCount = 1,
                              .sampleCount = 1};
  t->atlas_tex = wgpuDeviceCreateTexture(t->device, &td);
  WGPUSamplerDescriptor sd = {.addressModeU = WGPUAddressMode_ClampToEdge,
                              .addressModeV = WGPUAddressMode_ClampToEdge,
                              .addressModeW = WGPUAddressMode_ClampToEdge,
                              .magFilter = WGPUFilterMode_Linear,
                              .minFilter = WGPUFilterMode_Linear,
                              .mipmapFilter = WGPUMipmapFilterMode_Nearest,
                              .lodMaxClamp = 32,
                              .maxAnisotropy = 1};
  t->atlas_sampler = wgpuDeviceCreateSampler(t->device, &sd);
  WGPUTextureView tv = wgpuTextureCreateView(t->atlas_tex, NULL);
  WGPUBindGroupEntry be[4] = {
      {.binding = 0, .buffer = t->globals, .size = 16},
      {.binding = 1, .buffer = t->glyph_buf, .size = MAX_GLYPHS * GLYPH_FLOATS * 4},
      {.binding = 2, .sampler = t->atlas_sampler},
      {.binding = 3, .textureView = tv}};
  WGPUBindGroupDescriptor bd = {.layout = wgpuRenderPipelineGetBindGroupLayout(t->glyph_pipe, 0),
                                .entryCount = 4, .entries = be};
  t->glyph_bind = wgpuDeviceCreateBindGroup(t->device, &bd);
  wgpuTextureViewRelease(tv);
  t->glyph_table = calloc(GLYPH_TABLE_CAP, sizeof(GlyphEntry));
  return t->glyph_bind != NULL && t->glyph_table != NULL;
}

// ---- Text: Core Text measurement, wrapping and glyph rasterization ----

static CTFontRef make_font(double pt) {
  return CTFontCreateUIFontForLanguage(kCTFontUIFontSystem, pt > 1 ? pt : 1, NULL);
}

static CTLineRef make_line(CTFontRef f, NSString *s) {
  NSAttributedString *as = [[NSAttributedString alloc] initWithString:s attributes:@{(__bridge id)kCTFontAttributeName : (__bridge id)f}];
  return CTLineCreateWithAttributedString((__bridge CFAttributedStringRef)as);
}

static double str_width(CTFontRef f, NSString *s) {
  if (s.length == 0) return 0;
  CTLineRef l = make_line(f, s);
  double w = CTLineGetTypographicBounds(l, NULL, NULL, NULL);
  CFRelease(l);
  return w;
}

// Greedy word wrap, the same algorithm as the web host's `wrapLines`.
static NSArray<NSString *> *wrap_lines(CTFontRef f, NSString *text, double max_w) {
  if (!(max_w > 0) || str_width(f, text) <= max_w + 0.01) return @[ text ];
  NSMutableArray<NSString *> *lines = [NSMutableArray array];
  NSString *cur = @"";
  BOOL have = NO;
  for (NSString *word in [text componentsSeparatedByString:@" "]) {
    NSString *next = have ? [NSString stringWithFormat:@"%@ %@", cur, word] : word;
    if (have && cur.length > 0 && str_width(f, next) > max_w) {
      [lines addObject:cur];
      cur = word;
    } else {
      cur = next;
      have = YES;
    }
  }
  [lines addObject:cur];
  return lines;
}

static NSString *utf8_string(const uint8_t *buf, int64_t buf_len, int64_t off, int64_t len) {
  if (!buf || off < 0 || len < 0 || off > buf_len - len) return @"";
  NSString *s = [[NSString alloc] initWithBytes:buf + off length:(NSUInteger)len encoding:NSUTF8StringEncoding];
  return s ? s : @"";
}

// Measures a text run at `font_q64` points wrapped to `max_w_q64` (<= 0 for no wrap). Returns
// the widest line width (which == 0) or the total height (which == 1) in Q64 logical pixels.
// Height is `lines * pt * 1.25`, matching the web host and the draw path below.
int64_t tn_text_measure(int64_t h, const uint8_t *buf, int64_t buf_len, int64_t off, int64_t len,
                        int64_t font_q64, int64_t max_w_q64, int64_t which) {
  @autoreleasepool {
    double pt = font_q64 / Q64;
    CTFontRef f = make_font(pt);
    NSString *text = utf8_string(buf, buf_len, off, len);
    NSArray<NSString *> *lines = wrap_lines(f, text, max_w_q64 > 0 ? max_w_q64 / Q64 : 0);
    double widest = 0;
    for (NSString *l in lines) widest = fmax(widest, str_width(f, l));
    CFRelease(f);
    return which == 0 ? (int64_t)ceil(widest * Q64) : (int64_t)ceil(lines.count * pt * LINE_HEIGHT * Q64);
  }
}

static void glyph_atlas_reset(TN *t) {
  for (uint32_t i = 0; i < GLYPH_TABLE_CAP; i++)
    if (t->glyph_table[i].used && t->glyph_table[i].font) CFRelease(t->glyph_table[i].font);
  memset(t->glyph_table, 0, GLYPH_TABLE_CAP * sizeof(GlyphEntry));
  t->glyph_count = 0;
  t->atlas_x = t->atlas_y = 1;
  t->atlas_row_h = 0;
}

// Finds or rasterizes `glyph` of `font`; NULL when the atlas is full (the caller resets it and
// repaints the frame).
static GlyphEntry *glyph_get(TN *t, CTFontRef font, CGGlyph glyph) {
  CGFloat sc = t->window.backingScaleFactor;
  uint32_t scale100 = (uint32_t)(sc * 100.0 + 0.5);
  uint64_t hash = (uint64_t)CFHash(font) * 1099511628211ULL ^ ((uint64_t)glyph * 2654435761ULL) ^ scale100;
  uint32_t idx = (uint32_t)(hash % GLYPH_TABLE_CAP);
  while (t->glyph_table[idx].used) {
    GlyphEntry *e = &t->glyph_table[idx];
    if (e->glyph == glyph && e->scale100 == scale100 && CFEqual(e->font, font)) return e;
    idx = (idx + 1) % GLYPH_TABLE_CAP;
  }
  if (t->glyph_count >= GLYPH_TABLE_CAP / 2) return NULL;

  CGRect r;
  CTFontGetBoundingRectsForGlyphs(font, kCTFontOrientationHorizontal, &glyph, &r, 1);
  int bx = (int)floor(r.origin.x * sc) - GLYPH_PAD, by = (int)floor(r.origin.y * sc) - GLYPH_PAD;
  int gw = (int)ceil((r.origin.x + r.size.width) * sc) + GLYPH_PAD - bx;
  int gh = (int)ceil((r.origin.y + r.size.height) * sc) + GLYPH_PAD - by;
  GlyphEntry *e = &t->glyph_table[idx];
  e->used = 1;
  e->font = (CTFontRef)CFRetain(font);
  e->glyph = glyph;
  e->scale100 = scale100;
  t->glyph_count++;
  if (r.size.width <= 0 || r.size.height <= 0 || gw > 256 || gh > 256) {
    e->empty = 1;
    return e;
  }
  if (t->atlas_x + gw + 1 >= ATLAS_SIZE) {
    t->atlas_x = 1;
    t->atlas_y += t->atlas_row_h + 1;
    t->atlas_row_h = 0;
  }
  if (t->atlas_y + gh + 1 >= ATLAS_SIZE) {
    CFRelease(e->font);
    memset(e, 0, sizeof *e);
    t->glyph_count--;
    return NULL;
  }
  uint8_t *alpha = calloc((size_t)gw * gh, 1);
  uint8_t *rgba = malloc((size_t)gw * gh * 4);
  CGContextRef ctx = CGBitmapContextCreate(alpha, gw, gh, 8, gw, NULL, (CGBitmapInfo)kCGImageAlphaOnly);
  CGContextScaleCTM(ctx, sc, sc);
  CGPoint pos = CGPointMake(-bx / sc, -by / sc);
  CTFontDrawGlyphs(font, &glyph, &pos, 1, ctx);
  CGContextRelease(ctx);
  for (int i = 0; i < gw * gh; i++) {
    rgba[i * 4] = rgba[i * 4 + 1] = rgba[i * 4 + 2] = 255;
    rgba[i * 4 + 3] = alpha[i];
  }
  WGPUTexelCopyTextureInfo dst = {.texture = t->atlas_tex, .origin = {t->atlas_x, t->atlas_y, 0}, .aspect = WGPUTextureAspect_All};
  WGPUTexelCopyBufferLayout layout = {.bytesPerRow = (uint32_t)gw * 4, .rowsPerImage = (uint32_t)gh};
  WGPUExtent3D ext = {(uint32_t)gw, (uint32_t)gh, 1};
  wgpuQueueWriteTexture(t->queue, &dst, rgba, (size_t)gw * gh * 4, &layout, &ext);
  free(alpha);
  free(rgba);
  e->u0 = (float)t->atlas_x / ATLAS_SIZE;
  e->v0 = (float)t->atlas_y / ATLAS_SIZE;
  e->u1 = (float)(t->atlas_x + gw) / ATLAS_SIZE;
  e->v1 = (float)(t->atlas_y + gh) / ATLAS_SIZE;
  e->w = gw / sc;
  e->h = gh / sc;
  e->x_off = bx / sc;
  e->y_off = -(by + gh) / sc;
  t->atlas_x += gw + 1;
  if ((uint32_t)gh > t->atlas_row_h) t->atlas_row_h = gh;
  return e;
}

// Returns a handle, or 0 when no window or GPU device could be created.
int64_t tn_window_open(int64_t width, int64_t height) {
  @autoreleasepool {
    [NSApplication sharedApplication];
    [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
    TN *t = calloc(1, sizeof(TN));
    t->window = [[NSWindow alloc]
        initWithContentRect:NSMakeRect(120, 120, (CGFloat)width, (CGFloat)height)
                  styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable |
                            NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskResizable
                    backing:NSBackingStoreBuffered
                      defer:NO];
    t->window.releasedWhenClosed = NO;
    t->delegate = [TNDelegate new];
    t->window.delegate = t->delegate;
    t->layer = [CAMetalLayer layer];
    t->view = [[TNView alloc] initWithFrame:NSMakeRect(0, 0, (CGFloat)width, (CGFloat)height)];
    t->view.tn = t;
    t->m_loc = NSNotFound;
    t->window.contentView = t->view;
    [t->view setWantsLayer:YES];
    [t->view setLayer:t->layer];
    [t->window makeFirstResponder:t->view];
    [t->window makeKeyAndOrderFront:nil];
    [NSApp finishLaunching];
    [NSApp activateIgnoringOtherApps:YES];

    t->instance = wgpuCreateInstance(NULL);
    WGPUSurfaceSourceMetalLayer src = {
        .chain = {.sType = WGPUSType_SurfaceSourceMetalLayer}, .layer = (__bridge void *)t->layer};
    WGPUSurfaceDescriptor sd = {.nextInChain = (WGPUChainedStruct *)&src};
    t->surface = wgpuInstanceCreateSurface(t->instance, &sd);
    WGPURequestAdapterOptions ao = {.compatibleSurface = t->surface};
    wgpuInstanceRequestAdapter(t->instance, &ao,
                               (WGPURequestAdapterCallbackInfo){.callback = on_adapter, .userdata1 = t});
    if (!t->adapter) { free(t); return 0; }
    wgpuAdapterRequestDevice(t->adapter, NULL,
                             (WGPURequestDeviceCallbackInfo){.callback = on_device, .userdata1 = t});
    if (!t->device) { free(t); return 0; }
    t->queue = wgpuDeviceGetQueue(t->device);
    WGPUSurfaceCapabilities caps = {0};
    wgpuSurfaceGetCapabilities(t->surface, t->adapter, &caps);
    t->format = caps.formats[0];
    t->config = (WGPUSurfaceConfiguration){.device = t->device,
                                           .usage = WGPUTextureUsage_RenderAttachment | WGPUTextureUsage_CopySrc,
                                           .format = t->format,
                                           .presentMode = WGPUPresentMode_Fifo,
                                           .alphaMode = caps.alphaModes[0]};
    wgpuSurfaceCapabilitiesFreeMembers(caps);
    configure(t);
    if (!create_rect_pipeline(t) || !create_glyph_pipeline(t)) { free(t); return 0; }
    glyph_atlas_reset(t);
    return (int64_t)(intptr_t)t;
  }
}

// Input events are queued as four words: kind, a, b, c. Coordinates are logical pixels in
// Q64 fixed point with the origin at the top-left of the content area.
enum { EV_POINTER = 1, EV_KEY = 2, EV_CHAR = 3, EV_RESIZE = 4, EV_CLOSE = 5, EV_WHEEL = 6, EV_TEXT = 7 };
enum { PTR_MOVE = 1, PTR_DOWN = 2, PTR_UP = 3 };

static void push_event5(TN *t, int64_t kind, int64_t a, int64_t b, int64_t c, int64_t d) {
  if (t->ev_head - t->ev_tail >= EVENT_CAP) return;
  int64_t *e = t->events[t->ev_head++ % EVENT_CAP];
  e[0] = kind; e[1] = a; e[2] = b; e[3] = c; e[4] = d;
}

static void push_event(TN *t, int64_t kind, int64_t a, int64_t b, int64_t c) { push_event5(t, kind, a, b, c, 0); }


// ---- Text input -------------------------------------------------------------------------
// The shim owns the focused text field's edit state while it is active: AppKit's input
// context (and so the macOS IME) talks to `TNView`, which edits `t->text` and queues EV_TEXT.
// Trout then reads the UTF-8 bytes and ranges back with `tn_text_read` / `tn_text_state`.

static BOOL t_has_marked(TN *t) { return t->m_loc != NSNotFound; }

static NSRange t_sel(TN *t) {
  NSInteger lo = MIN(t->t_caret, t->t_anchor), hi = MAX(t->t_caret, t->t_anchor);
  return NSMakeRange((NSUInteger)lo, (NSUInteger)(hi - lo));
}

static NSString *t_plain(id v) {
  NSString *s = [v isKindOfClass:[NSAttributedString class]] ? [(NSAttributedString *)v string] : (NSString *)v;
  // Single line: control characters (newlines, tabs) are dropped.
  NSMutableString *out = [NSMutableString stringWithCapacity:s.length];
  for (NSUInteger i = 0; i < s.length; i++) {
    unichar c = [s characterAtIndex:i];
    if (c >= 32 && c != 127) [out appendFormat:@"%C", c];
  }
  return out;
}

// Replaces `r` with `s`. A rejected edit (it would exceed the host buffer) changes nothing.
// With `mark`, the inserted text becomes the marked range and the selection is `sel` within it.
static BOOL t_replace(TN *t, NSRange r, NSString *s, BOOL mark, NSRange sel) {
  if (r.location > t->text.length) r.location = t->text.length;
  if (r.length > t->text.length - r.location) r.length = t->text.length - r.location;
  NSMutableString *next = [t->text mutableCopy];
  [next replaceCharactersInRange:r withString:s];
  if ((int64_t)[next lengthOfBytesUsingEncoding:NSUTF8StringEncoding] > t->t_cap) return NO;
  t->text = next;
  if (mark && s.length > 0) {
    t->m_loc = (NSInteger)r.location;
    t->m_len = (NSInteger)s.length;
    t->t_anchor = t->m_loc + (NSInteger)MIN(sel.location, s.length);
    t->t_caret = t->t_anchor + (NSInteger)MIN(sel.length, s.length - MIN(sel.location, s.length));
  } else {
    t->m_loc = NSNotFound;
    t->m_len = 0;
    t->t_caret = t->t_anchor = (NSInteger)(r.location + s.length);
  }
  push_event(t, EV_TEXT, 1, 0, 0);
  return YES;
}

static NSRange t_target(TN *t, NSRange replacement) {
  if (replacement.location != NSNotFound) return replacement;
  if (t_has_marked(t)) return NSMakeRange((NSUInteger)t->m_loc, (NSUInteger)t->m_len);
  return t_sel(t);
}

static void t_select(TN *t, NSInteger caret, BOOL extend) {
  caret = MAX(0, MIN(caret, (NSInteger)t->text.length));
  t->t_caret = caret;
  if (!extend) t->t_anchor = caret;
  push_event(t, EV_TEXT, 1, 0, 0);
}

static NSInteger t_step(TN *t, NSInteger from, int dir) {
  if (dir < 0) {
    if (from <= 0) return 0;
    return (NSInteger)[t->text rangeOfComposedCharacterSequenceAtIndex:(NSUInteger)(from - 1)].location;
  }
  if (from >= (NSInteger)t->text.length) return (NSInteger)t->text.length;
  NSRange r = [t->text rangeOfComposedCharacterSequenceAtIndex:(NSUInteger)from];
  return (NSInteger)(r.location + r.length);
}

// Start of the previous (dir < 0) or end of the next word from `from`; words are runs of
// letters and digits.
static NSInteger t_word(TN *t, NSInteger from, int dir) {
  NSString *s = t->text;
  NSCharacterSet *w = [NSCharacterSet alphanumericCharacterSet];
  NSInteger i = from, n = (NSInteger)s.length;
  if (dir < 0) {
    while (i > 0 && ![w characterIsMember:[s characterAtIndex:(NSUInteger)(i - 1)]]) i--;
    while (i > 0 && [w characterIsMember:[s characterAtIndex:(NSUInteger)(i - 1)]]) i--;
  } else {
    while (i < n && ![w characterIsMember:[s characterAtIndex:(NSUInteger)i]]) i++;
    while (i < n && [w characterIsMember:[s characterAtIndex:(NSUInteger)i]]) i++;
  }
  return i;
}

// The clipboard. TROUT_UI_PASTEBOARD names a private pasteboard so tests leave the user's
// clipboard alone.
static NSPasteboard *t_pasteboard(void) {
  const char *n = getenv("TROUT_UI_PASTEBOARD");
  return n ? [NSPasteboard pasteboardWithName:[NSString stringWithUTF8String:n]] : [NSPasteboard generalPasteboard];
}

static void t_copy(TN *t) {
  NSRange s = t_sel(t);
  if (s.length == 0) return;
  NSPasteboard *pb = t_pasteboard();
  [pb clearContents];
  [pb setString:[t->text substringWithRange:s] forType:NSPasteboardTypeString];
}

static void t_paste(TN *t) {
  NSString *clip = [t_pasteboard() stringForType:NSPasteboardTypeString];
  NSString *s = clip ? t_plain(clip) : @"";
  if (s.length > 0) (void)t_replace(t, t_target(t, NSMakeRange(NSNotFound, 0)), s, NO, NSMakeRange(0, 0));
}

@implementation TNView
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)isOpaque { return YES; }
- (void)keyDown:(NSEvent *)e { (void)e; }

- (void)insertText:(id)str replacementRange:(NSRange)rr {
  TN *t = (TN *)self.tn;
  if (!t->t_active) return;
  (void)t_replace(t, t_target(t, rr), t_plain(str), NO, NSMakeRange(0, 0));
}

- (void)setMarkedText:(id)str selectedRange:(NSRange)sr replacementRange:(NSRange)rr {
  TN *t = (TN *)self.tn;
  if (!t->t_active) return;
  (void)t_replace(t, t_target(t, rr), t_plain(str), YES, sr);
}

- (void)unmarkText {
  TN *t = (TN *)self.tn;
  if (!t_has_marked(t)) return;
  t->m_loc = NSNotFound;
  t->m_len = 0;
  push_event(t, EV_TEXT, 1, 0, 0);
}

- (NSRange)selectedRange { return t_sel((TN *)self.tn); }
- (NSRange)markedRange {
  TN *t = (TN *)self.tn;
  return t_has_marked(t) ? NSMakeRange((NSUInteger)t->m_loc, (NSUInteger)t->m_len) : NSMakeRange(NSNotFound, 0);
}
- (BOOL)hasMarkedText { return t_has_marked((TN *)self.tn); }

- (NSAttributedString *)attributedSubstringForProposedRange:(NSRange)r actualRange:(NSRangePointer)actual {
  TN *t = (TN *)self.tn;
  if (r.location > t->text.length) return nil;
  if (r.length > t->text.length - r.location) r.length = t->text.length - r.location;
  if (actual) *actual = r;
  return [[NSAttributedString alloc] initWithString:[t->text substringWithRange:r]];
}

- (NSArray<NSAttributedStringKey> *)validAttributesForMarkedText { return @[]; }

// Where the IME places its candidate window: the caret Trout reported, in screen coordinates.
- (NSRect)firstRectForCharacterRange:(NSRange)r actualRange:(NSRangePointer)actual {
  TN *t = (TN *)self.tn;
  if (actual) *actual = r;
  NSRect rc = NSMakeRect(t->cr_x, content_size(t).height - t->cr_y - t->cr_h, MAX(t->cr_w, 1), t->cr_h);
  return [t->window convertRectToScreen:[self convertRect:rc toView:nil]];
}

- (NSUInteger)characterIndexForPoint:(NSPoint)p { (void)p; return 0; }

- (void)doCommandBySelector:(SEL)sel {
  TN *t = (TN *)self.tn;
  if (!t->t_active) return;
  NSString *n = NSStringFromSelector(sel);
  NSRange s = t_sel(t);
  NSInteger len = (NSInteger)t->text.length;
  if ([n isEqualToString:@"deleteBackward:"] || [n isEqualToString:@"deleteForward:"]) {
    if (s.length == 0) {
      BOOL back = [n isEqualToString:@"deleteBackward:"];
      NSInteger a = back ? t_step(t, t->t_caret, -1) : t->t_caret, b = back ? t->t_caret : t_step(t, t->t_caret, 1);
      s = NSMakeRange((NSUInteger)a, (NSUInteger)(b - a));
    }
    if (s.length > 0) (void)t_replace(t, s, @"", NO, NSMakeRange(0, 0));
  } else if ([n isEqualToString:@"moveLeft:"]) {
    t_select(t, s.length ? (NSInteger)s.location : t_step(t, t->t_caret, -1), NO);
  } else if ([n isEqualToString:@"moveRight:"]) {
    t_select(t, s.length ? (NSInteger)(s.location + s.length) : t_step(t, t->t_caret, 1), NO);
  } else if ([n isEqualToString:@"moveLeftAndModifySelection:"]) {
    t_select(t, t_step(t, t->t_caret, -1), YES);
  } else if ([n isEqualToString:@"moveRightAndModifySelection:"]) {
    t_select(t, t_step(t, t->t_caret, 1), YES);
  } else if ([n isEqualToString:@"moveToBeginningOfLine:"] || [n isEqualToString:@"moveToBeginningOfDocument:"] ||
             [n isEqualToString:@"moveUp:"]) {
    t_select(t, 0, NO);
  } else if ([n isEqualToString:@"moveToEndOfLine:"] || [n isEqualToString:@"moveToEndOfDocument:"] ||
             [n isEqualToString:@"moveDown:"]) {
    t_select(t, len, NO);
  } else if ([n isEqualToString:@"moveToBeginningOfLineAndModifySelection:"]) {
    t_select(t, 0, YES);
  } else if ([n isEqualToString:@"moveToEndOfLineAndModifySelection:"]) {
    t_select(t, len, YES);
  } else if ([n isEqualToString:@"moveWordLeft:"] || [n isEqualToString:@"moveWordBackward:"]) {
    t_select(t, t_word(t, s.length ? (NSInteger)s.location : t->t_caret, -1), NO);
  } else if ([n isEqualToString:@"moveWordRight:"] || [n isEqualToString:@"moveWordForward:"]) {
    t_select(t, t_word(t, s.length ? (NSInteger)(s.location + s.length) : t->t_caret, 1), NO);
  } else if ([n isEqualToString:@"moveWordLeftAndModifySelection:"]) {
    t_select(t, t_word(t, t->t_caret, -1), YES);
  } else if ([n isEqualToString:@"moveWordRightAndModifySelection:"]) {
    t_select(t, t_word(t, t->t_caret, 1), YES);
  } else if ([n isEqualToString:@"deleteWordBackward:"] || [n isEqualToString:@"deleteWordForward:"] ||
             [n isEqualToString:@"deleteToBeginningOfLine:"] || [n isEqualToString:@"deleteToEndOfLine:"]) {
    if (s.length == 0) {
      NSInteger c = t->t_caret, a = c, b = c;
      if ([n isEqualToString:@"deleteWordBackward:"]) a = t_word(t, c, -1);
      else if ([n isEqualToString:@"deleteWordForward:"]) b = t_word(t, c, 1);
      else if ([n isEqualToString:@"deleteToBeginningOfLine:"]) a = 0;
      else b = len;
      s = NSMakeRange((NSUInteger)a, (NSUInteger)(b - a));
    }
    if (s.length > 0) (void)t_replace(t, s, @"", NO, NSMakeRange(0, 0));
  } else if ([n isEqualToString:@"selectAll:"]) {
    t->t_anchor = 0;
    t_select(t, len, YES);
  }
}
@end

static void t_activate(TN *t, int on, int64_t cap) {
  if (on && !t->t_active) {
    if (!t->text) { t->text = [NSMutableString new]; t->m_loc = NSNotFound; }
  }
  if (!on && t->t_active && t_has_marked(t)) {
    [[t->view inputContext] discardMarkedText];
    t->m_loc = NSNotFound;
    t->m_len = 0;
    push_event(t, EV_TEXT, 1, 0, 0);
  }
  t->t_active = on;
  t->t_cap = cap;
  [[t->view inputContext] invalidateCharacterCoordinates];
}

// Hands a key press to the input context so the IME sees it. Tab and Escape stay ordinary key
// events (focus traversal) unless a composition is in progress, and so do Command shortcuts.
static BOOL t_handle_key(TN *t, NSEvent *e) {
  if (!t->t_active) return NO;
  if (e.modifierFlags & NSEventModifierFlagCommand) {
    BOOL shift = (e.modifierFlags & NSEventModifierFlagShift) != 0;
    NSInteger len = (NSInteger)t->text.length;
    switch (e.keyCode) {
    case 0: t->t_anchor = 0; t_select(t, len, YES); return YES;  // Cmd+A
    case 8: t_copy(t); return YES;                               // Cmd+C
    case 7:                                                      // Cmd+X
      t_copy(t);
      if (t_sel(t).length > 0) (void)t_replace(t, t_sel(t), @"", NO, NSMakeRange(0, 0));
      return YES;
    case 9: t_paste(t); return YES;                              // Cmd+V
    case 123: t_select(t, 0, shift); return YES;                 // Cmd+Left
    case 124: t_select(t, len, shift); return YES;               // Cmd+Right
    case 51:                                                     // Cmd+Backspace
      if (t_sel(t).length > 0) (void)t_replace(t, t_sel(t), @"", NO, NSMakeRange(0, 0));
      else if (t->t_caret > 0) (void)t_replace(t, NSMakeRange(0, (NSUInteger)t->t_caret), @"", NO, NSMakeRange(0, 0));
      return YES;
    default: return NO;
    }
  }
  if ((e.keyCode == 48 || e.keyCode == 53) && !t_has_marked(t)) return NO;
  [t->view interpretKeyEvents:@[ e ]];
  return YES;
}

// macOS virtual key code to the engine's key codes (0 when unmapped).
static int64_t engine_key(unsigned short code) {
  switch (code) {
  case 48: return 1;           // Tab
  case 36: case 76: return 2;  // Return, keypad Enter
  case 49: return 3;           // Space
  case 53: return 4;           // Escape
  case 126: return 5;          // Up
  case 125: return 6;          // Down
  case 123: return 7;          // Left
  case 124: return 8;          // Right
  case 115: return 9;          // Home
  case 119: return 10;         // End
  default: return 0;
  }
}

static void queue_pointer(TN *t, NSEvent *e, int64_t phase) {
  NSPoint p = e.locationInWindow;
  NSSize sz = content_size(t);
  push_event(t, EV_POINTER, (int64_t)llround(p.x * Q64), (int64_t)llround((sz.height - p.y) * Q64), phase);
}

// EV_WHEEL: a, b = pointer position; c, d = scroll offset deltas (Q64 logical pixels): the
// amount to add to a container's scroll offset, so it already follows the user's natural
// scrolling setting. Line-based wheels (no precise deltas) scroll ten points per line.
static void queue_wheel_at(TN *t, NSEvent *e, int64_t x_q64, int64_t y_q64) {
  double k = e.hasPreciseScrollingDeltas ? 1.0 : 10.0;
  push_event5(t, EV_WHEEL, x_q64, y_q64,
              (int64_t)llround(-e.scrollingDeltaX * k * Q64), (int64_t)llround(-e.scrollingDeltaY * k * Q64));
}

static void queue_wheel(TN *t, NSEvent *e) {
  NSPoint p = e.locationInWindow;
  queue_wheel_at(t, e, (int64_t)llround(p.x * Q64), (int64_t)llround((content_size(t).height - p.y) * Q64));
}

static void queue_event(TN *t, NSEvent *e) {
  switch (e.type) {
  case NSEventTypeScrollWheel: queue_wheel(t, e); break;
  case NSEventTypeLeftMouseDown: queue_pointer(t, e, PTR_DOWN); break;
  case NSEventTypeLeftMouseUp: queue_pointer(t, e, PTR_UP); break;
  case NSEventTypeMouseMoved:
  case NSEventTypeLeftMouseDragged: queue_pointer(t, e, PTR_MOVE); break;
  case NSEventTypeKeyDown: {
    push_event(t, EV_KEY, engine_key(e.keyCode), (e.modifierFlags & NSEventModifierFlagShift) ? 1 : 0, e.keyCode);
    NSString *chars = e.characters;
    if (chars.length > 0 && !(e.modifierFlags & (NSEventModifierFlagCommand | NSEventModifierFlagControl))) {
      unichar c = [chars characterAtIndex:0];
      if (c >= 32 && c != 127 && !(c >= 0xF700 && c <= 0xF8FF)) push_event(t, EV_CHAR, c, 0, e.keyCode);
    }
    break;
  }
  default: break;
  }
}

// Test hook: asks the event loop to close the window once it reaches this point in the queue.
void tn_test_post_close(int64_t h) {
  (void)h;
  NSEvent *e = [NSEvent otherEventWithType:NSEventTypeApplicationDefined location:NSZeroPoint modifierFlags:0
                                  timestamp:0 windowNumber:0 context:nil subtype:TEST_CLOSE_SUBTYPE data1:0 data2:0];
  [NSApp postEvent:e atStart:NO];
}

// Drains pending OS events into the input queue. Waits up to `timeout_ms` for the first one
// (0 = poll, negative = until an event arrives), so a host loop can sleep instead of
// spinning. Returns 1 while the window is open, 0 once it closed.
int64_t tn_window_wait(int64_t h, int64_t timeout_ms) {
  TN *t = (TN *)(intptr_t)h;
  @autoreleasepool {
    t->window.acceptsMouseMovedEvents = YES;
    NSDate *until = timeout_ms < 0 ? [NSDate distantFuture]
                    : timeout_ms == 0 ? nil : [NSDate dateWithTimeIntervalSinceNow:timeout_ms / 1000.0];
    NSEvent *e;
    while ((e = [NSApp nextEventMatchingMask:NSEventMaskAny
                                   untilDate:until
                                      inMode:NSDefaultRunLoopMode
                                     dequeue:YES])) {
      until = nil;
      if (e.type == NSEventTypeApplicationDefined && e.subtype == TEST_SCROLL_SUBTYPE) {
        int32_t dx = (int32_t)(uint32_t)((uint64_t)e.data2 & 0xffffffffu), dy = (int32_t)(uint32_t)((uint64_t)e.data2 >> 32);
        CGEventRef cg = CGEventCreateScrollWheelEvent(NULL, kCGScrollEventUnitPixel, 2, dy, dx);
        CGEventSetIntegerValueField(cg, kCGScrollWheelEventIsContinuous, 1);
        NSEvent *se = [NSEvent eventWithCGEvent:cg];
        CFRelease(cg);
        queue_wheel_at(t, se, (int64_t)((uint64_t)e.data1 & 0xffffffffu), (int64_t)((uint64_t)e.data1 >> 32));
        continue;
      }
      if (e.type == NSEventTypeApplicationDefined && e.subtype == TEST_CLOSE_SUBTYPE) {
        [t->window close];
        continue;
      }
      if (e.type == NSEventTypeApplicationDefined && e.subtype == TEST_RESIZE_SUBTYPE) {
        [t->window setContentSize:NSMakeSize((CGFloat)e.data1, (CGFloat)e.data2)];
        continue;
      }
      if (e.type == NSEventTypeApplicationDefined && e.subtype == TEST_IME_SUBTYPE) {
        int64_t kind = e.data1 & 0xff, loc = (e.data1 >> 8) & 0xffff, len = (e.data1 >> 24) & 0xffff;
        NSString *str = t->test_strs[e.data2 % TEST_STR_SLOTS];
        if (kind == 1) [t->view setMarkedText:str selectedRange:NSMakeRange((NSUInteger)loc, (NSUInteger)len) replacementRange:NSMakeRange(NSNotFound, 0)];
        else if (kind == 2) [t->view insertText:str replacementRange:NSMakeRange(NSNotFound, 0)];
        else if (kind == 3) [t->view unmarkText];
        continue;
      }
      BOOL ours = e.window == t->window;
      BOOL to_text = ours && e.type == NSEventTypeKeyDown && t_handle_key(t, e);
      if (ours && !to_text) queue_event(t, e);
      // Key presses are ours; forwarding them would only beep.
      if (e.type != NSEventTypeKeyDown) [NSApp sendEvent:e];
      // A click or Tab can move focus into or out of a text field, which changes how the
      // events behind it must be routed: hand control back so the host updates first.
      if (ours && (e.type == NSEventTypeLeftMouseUp || (e.type == NSEventTypeKeyDown && !to_text && e.keyCode == 48))) break;
    }
    NSSize sz = content_size(t);
    int64_t w = (int64_t)llround(sz.width * Q64), ht = (int64_t)llround(sz.height * Q64);
    int64_t sc = (int64_t)llround(t->window.backingScaleFactor * Q64);
    if (w != t->last_w_q64 || ht != t->last_h_q64 || sc != t->last_scale_q64) {
      t->last_w_q64 = w; t->last_h_q64 = ht; t->last_scale_q64 = sc;
      push_event(t, EV_RESIZE, w, ht, sc);
    }
    if (t->delegate.closed && !t->close_sent) { t->close_sent = 1; push_event(t, EV_CLOSE, 0, 0, 0); }
  }
  return t->delegate.closed ? 0 : 1;
}

int64_t tn_window_pump(int64_t h) { return tn_window_wait(h, 0); }

// Pops the next event and returns its kind (0 when the queue is empty); read its words with
// `tn_event_word`.
int64_t tn_event_next(int64_t h) {
  TN *t = (TN *)(intptr_t)h;
  if (t->ev_head == t->ev_tail) return 0;
  int64_t *e = t->events[t->ev_tail++ % EVENT_CAP];
  for (int i = 0; i < 5; i++) t->cur[i] = e[i];
  return t->cur[0];
}

int64_t tn_event_word(int64_t h, int64_t i) { return ((TN *)(intptr_t)h)->cur[i % 5]; }

// Test hooks: post real NSEvents through AppKit so they take the same path as user input.
// `x`/`y` are logical Q64 coordinates from the top-left of the content area.
void tn_test_post_mouse(int64_t h, int64_t phase, int64_t x_q64, int64_t y_q64) {
  TN *t = (TN *)(intptr_t)h;
  NSEventType type = phase == PTR_DOWN ? NSEventTypeLeftMouseDown
                     : phase == PTR_UP ? NSEventTypeLeftMouseUp : NSEventTypeMouseMoved;
  NSPoint p = NSMakePoint(x_q64 / Q64, content_size(t).height - y_q64 / Q64);
  NSEvent *e = [NSEvent mouseEventWithType:type location:p modifierFlags:0 timestamp:0
                              windowNumber:t->window.windowNumber context:nil
                               eventNumber:0 clickCount:1 pressure:1.0];
  [NSApp postEvent:e atStart:NO];
}

// Test hook: queues a scroll at a logical Q64 point, in order with the other posted events.
// A synthetic window-less scroll NSEvent never reaches the window, so the position and pixel
// deltas travel in an application-defined event; the handler builds the scroll NSEvent from a
// CGEvent (continuous, as a trackpad reports) and decodes it through `queue_wheel_at`, the same
// code real wheel events take.
void tn_test_post_scroll(int64_t h, int64_t x_q64, int64_t y_q64, int64_t dx, int64_t dy) {
  (void)h;
  NSEvent *e = [NSEvent otherEventWithType:NSEventTypeApplicationDefined location:NSZeroPoint modifierFlags:0
                                  timestamp:0 windowNumber:0 context:nil subtype:TEST_SCROLL_SUBTYPE
                                      data1:(NSInteger)(((uint64_t)(uint32_t)x_q64) | ((uint64_t)(uint32_t)y_q64 << 32))
                                      data2:(NSInteger)(((uint64_t)(uint32_t)(int32_t)dx) | ((uint64_t)(uint32_t)(int32_t)dy << 32))];
  [NSApp postEvent:e atStart:NO];
}

void tn_test_post_key(int64_t h, int64_t key_code, int64_t shift, int64_t cp) {
  TN *t = (TN *)(intptr_t)h;
  unichar u = (unichar)cp;
  NSString *s = cp ? [NSString stringWithCharacters:&u length:1] : @"";
  NSEvent *e = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
                           modifierFlags:shift ? NSEventModifierFlagShift : 0 timestamp:0
                            windowNumber:t->window.windowNumber context:nil characters:s
             charactersIgnoringModifiers:s isARepeat:NO keyCode:(unsigned short)key_code];
  [NSApp postEvent:e atStart:NO];
}


// Like `tn_test_post_key` with modifier bits: 1 = Shift, 2 = Command, 4 = Option.
void tn_test_post_key_mod(int64_t h, int64_t key_code, int64_t mods, int64_t cp) {
  TN *t = (TN *)(intptr_t)h;
  unichar u = (unichar)cp;
  NSString *s = cp ? [NSString stringWithCharacters:&u length:1] : @"";
  NSEventModifierFlags f = ((mods & 1) ? NSEventModifierFlagShift : 0) | ((mods & 2) ? NSEventModifierFlagCommand : 0) |
                           ((mods & 4) ? NSEventModifierFlagOption : 0);
  NSEvent *e = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint modifierFlags:f timestamp:0
                            windowNumber:t->window.windowNumber context:nil characters:s
             charactersIgnoringModifiers:s isARepeat:NO keyCode:(unsigned short)key_code];
  [NSApp postEvent:e atStart:NO];
}

// Test hook: resizes the content area (logical points) when the event loop reaches this point.
void tn_test_post_resize(int64_t h, int64_t w, int64_t hh) {
  (void)h;
  NSEvent *e = [NSEvent otherEventWithType:NSEventTypeApplicationDefined location:NSZeroPoint modifierFlags:0
                                  timestamp:0 windowNumber:0 context:nil subtype:TEST_RESIZE_SUBTYPE
                                      data1:(NSInteger)w data2:(NSInteger)hh];
  [NSApp postEvent:e atStart:NO];
}

// Test hook: the next frame behaves as if the surface was reported lost. (wgpu aborts when a
// surface is queried after it was really unconfigured, so the status is simulated.)
void tn_test_lose_surface(int64_t h) { ((TN *)(intptr_t)h)->sim_lost = 1; }

// Enables or disables IME-aware text input for the focused text field; `cap` is the most UTF-8
// bytes the host buffer holds. While active, key presses go through the input context (so the
// macOS IME works) instead of becoming EV_KEY / EV_CHAR events.
void tn_text_active(int64_t h, int64_t on, int64_t cap) { t_activate((TN *)(intptr_t)h, (int)on, cap); }

// The caret's rectangle in logical Q64 pixels (top-left origin); the IME anchors its candidate
// window to it.
void tn_text_caret_rect(int64_t h, int64_t x, int64_t y, int64_t w, int64_t ht) {
  TN *t = (TN *)(intptr_t)h;
  t->cr_x = x / Q64; t->cr_y = y / Q64; t->cr_w = w / Q64; t->cr_h = ht / Q64;
  [[t->view inputContext] invalidateCharacterCoordinates];
}

static int64_t u8_offset(NSString *s, NSInteger u16) {
  if (u16 < 0) return -1;
  if ((NSUInteger)u16 > s.length) u16 = (NSInteger)s.length;
  return (int64_t)[[s substringToIndex:(NSUInteger)u16] lengthOfBytesUsingEncoding:NSUTF8StringEncoding];
}

// Copies the field's UTF-8 text into `buf` (capacity `cap`) and snapshots the edit state for
// `tn_text_state`. Returns the byte length, or -1 when it does not fit.
int64_t tn_text_read(int64_t h, uint8_t *buf, int64_t cap) {
  TN *t = (TN *)(intptr_t)h;
  if (!t->text) return 0;
  NSData *d = [t->text dataUsingEncoding:NSUTF8StringEncoding];
  if ((int64_t)d.length > cap) return -1;
  memcpy(buf, d.bytes, d.length);
  t->t_state[0] = u8_offset(t->text, t->t_caret);
  t->t_state[1] = u8_offset(t->text, t->t_anchor);
  t->t_state[2] = t_has_marked(t) ? u8_offset(t->text, t->m_loc) : -1;
  t->t_state[3] = t_has_marked(t) ? u8_offset(t->text, t->m_loc + t->m_len) : -1;
  return (int64_t)d.length;
}

// 0 = caret, 1 = anchor, 2 = composition start (-1 when none), 3 = composition end, as UTF-8
// byte offsets from the last `tn_text_read`.
int64_t tn_text_state(int64_t h, int64_t which) { return ((TN *)(intptr_t)h)->t_state[which & 3]; }

static NSInteger u16_offset(const uint8_t *buf, int64_t len, int64_t off) {
  if (off < 0) return 0;
  if (off > len) off = len;
  return (NSInteger)utf8_string(buf, len, 0, off).length;
}

// Replaces the field's text with the host's (UTF-8 `buf`, caret and anchor as byte offsets).
// Called when a field is activated so the shim edits what the app actually holds.
void tn_text_set(int64_t h, const uint8_t *buf, int64_t len, int64_t caret, int64_t anchor) {
  TN *t = (TN *)(intptr_t)h;
  t->text = [utf8_string(buf, len, 0, len) mutableCopy];
  t->m_loc = NSNotFound;
  t->m_len = 0;
  t->t_caret = u16_offset(buf, len, caret);
  t->t_anchor = u16_offset(buf, len, anchor);
}

// Moves the caret to the character boundary nearest `x_q64` (logical Q64 pixels from the start
// of the text drawn at `font_q64` points); `extend` keeps the anchor (drag selection). Ignored
// during a composition.
void tn_text_place(int64_t h, int64_t x_q64, int64_t font_q64, int64_t extend) {
  TN *t = (TN *)(intptr_t)h;
  if (!t->text || t_has_marked(t)) return;
  NSInteger i = 0, n = (NSInteger)t->text.length;
  if (n > 0) {
    CTFontRef f = make_font(font_q64 / Q64);
    CTLineRef l = make_line(f, t->text);
    CFIndex at = CTLineGetStringIndexForPosition(l, CGPointMake(x_q64 / Q64, 0));
    CFRelease(l);
    CFRelease(f);
    i = at == kCFNotFound ? (x_q64 < 0 ? 0 : n) : (NSInteger)at;
    if (i > 0 && i < n) i = (NSInteger)[t->text rangeOfComposedCharacterSequenceAtIndex:(NSUInteger)i].location;
  }
  t_select(t, i, extend != 0);
}

// Test hooks: drive the input client the way the IME does, in order with other posted events.
// kind 1 = setMarkedText (selection `sel_loc`/`sel_len` inside it), 2 = insertText, 3 = unmarkText.
void tn_test_ime(int64_t h, int64_t kind, const uint8_t *utf8, int64_t len, int64_t sel_loc, int64_t sel_len) {
  TN *t = (TN *)(intptr_t)h;
  NSString *s = [[NSString alloc] initWithBytes:utf8 length:(NSUInteger)len encoding:NSUTF8StringEncoding] ?: @"";
  uint32_t slot = t->test_str_next++ % TEST_STR_SLOTS;
  t->test_strs[slot] = s;
  NSEvent *e = [NSEvent otherEventWithType:NSEventTypeApplicationDefined location:NSZeroPoint modifierFlags:0
                                  timestamp:0 windowNumber:0 context:nil subtype:TEST_IME_SUBTYPE
                                      data1:(NSInteger)(kind | (sel_loc << 8) | (sel_len << 24)) data2:(NSInteger)slot];
  [NSApp postEvent:e atStart:NO];
}

// Test hook: the screen rectangle the IME would anchor its candidate window to
// (0 = x, 1 = y, 2 = width, 3 = height; AppKit screen coordinates, origin bottom-left).
int64_t tn_test_first_rect(int64_t h, int64_t which) {
  TN *t = (TN *)(intptr_t)h;
  NSRect r = [t->view firstRectForCharacterRange:NSMakeRange(0, 0) actualRange:NULL];
  double v[4] = {r.origin.x, r.origin.y, r.size.width, r.size.height};
  return (int64_t)llround(v[which & 3]);
}

// 0 = framebuffer width px, 1 = height px, 2 = scale factor * 100.
int64_t tn_window_metric(int64_t h, int64_t which) {
  TN *t = (TN *)(intptr_t)h;
  switch (which) {
  case 0: return t->config.width;
  case 1: return t->config.height;
  default: return (int64_t)(t->window.backingScaleFactor * 100.0 + 0.5);
  }
}

// Draws one frame from the canonical 12-word draw list (`cmds`, `n` words) over a clear
// colour. Rects and borders use the shared SDF shader and text runs (`text` holds the bytes
// the commands index) draw as Core Text glyphs from an atlas; images are skipped for now.
// Returns 0 when presented, 1 when the surface was lost or outdated and has been
// reconfigured (the frame is skipped), 2 on a fatal error, 3 when the window is occluded
// (nothing to draw; try again later).
int64_t tn_frame_draw(int64_t h, const int64_t *cmds, int64_t cmds_len, int64_t n, const uint8_t *text,
                      int64_t text_len, double r, double g, double b) {
  TN *t = (TN *)(intptr_t)h;
  @autoreleasepool {
    CGFloat sc = t->window.backingScaleFactor;
    NSSize sz = content_size(t);
    if ((uint32_t)(sz.width * sc) != t->config.width || (uint32_t)(sz.height * sc) != t->config.height)
      configure(t);
    if (t->sim_lost) {
      t->sim_lost = 0;
      configure(t);
      return 1;
    }
    WGPUSurfaceTexture st;
    wgpuSurfaceGetCurrentTexture(t->surface, &st);
    switch ((int)st.status) {
    case WGPUSurfaceGetCurrentTextureStatus_SuccessOptimal:
    case WGPUSurfaceGetCurrentTextureStatus_SuccessSuboptimal:
      break;
    case WGPUSurfaceGetCurrentTextureStatus_Timeout:
    case WGPUSurfaceGetCurrentTextureStatus_Outdated:
    case WGPUSurfaceGetCurrentTextureStatus_Lost:
      if (st.texture) wgpuTextureRelease(st.texture);
      configure(t);
      return 1;
    case WGPUSurfaceGetCurrentTextureStatus_Occluded:
      if (st.texture) wgpuTextureRelease(st.texture);
      return 3;
    default:
      // An unexpected error (for example the surface lost its configuration): reconfigure
      // once and let the host retry; a second consecutive failure is fatal.
      if (st.texture) wgpuTextureRelease(st.texture);
      if (t->surface_errs++ == 0) {
        configure(t);
        return 1;
      }
      return 2;
    }
    t->surface_errs = 0;

    if (n > cmds_len) n = cmds_len;
    // Rect and glyph instances in command order, batched by kind so later commands paint over
    // earlier ones, with the active clip rect baked in.
    static float inst[MAX_RECTS * RECT_FLOATS];
    static float ginst[MAX_GLYPHS * GLYPH_FLOATS];
    static struct { int glyph; uint32_t first, count; } batches[MAX_BATCHES];
    uint32_t *inst_u = (uint32_t *)inst;
    uint32_t *ginst_u = (uint32_t *)ginst;
    uint32_t count = 0, gcount = 0, nb = 0;
    for (int attempt = 0; attempt < 2; attempt++) {
      float clips[MAX_CLIPS][4] = {{-1e9f, -1e9f, 1e9f, 1e9f}};
      int top = 0, restart = 0;
      count = gcount = nb = 0;
#define BATCH(isglyph, cnt, firstv)                                                       \
  do {                                                                                    \
    if (nb && batches[nb - 1].glyph == (isglyph)) batches[nb - 1].count++;                \
    else if (nb < MAX_BATCHES) { batches[nb].glyph = (isglyph); batches[nb].first = (firstv); batches[nb].count = 1; nb++; } \
  } while (0)
      for (int64_t i = 0; cmds && i + DRAW_CMD_STRIDE <= n && !restart; i += DRAW_CMD_STRIDE) {
        int64_t op = cmds[i];
        float x = (float)(cmds[i + 1] / Q64), y = (float)(cmds[i + 2] / Q64);
        float w = (float)(cmds[i + 3] / Q64), hh = (float)(cmds[i + 4] / Q64);
        if (op == CMD_RECT || op == CMD_BORDER) {
          if (count >= MAX_RECTS) continue;
          uint32_t d = count * RECT_FLOATS;
          uint32_t color = (uint32_t)cmds[i + (op == CMD_RECT ? 6 : 7)];
          inst[d] = x; inst[d + 1] = y; inst[d + 2] = w; inst[d + 3] = hh;
          for (int k = 0; k < 4; k++) inst[d + 4 + k] = clips[top][k];
          inst[d + 8] = (float)(cmds[i + 5] / Q64);
          inst[d + 9] = op == CMD_RECT ? 0.0f : (float)(cmds[i + 6] / Q64);
          inst_u[d + 10] = op == CMD_RECT ? color : (color & 0xffffff00u);
          inst_u[d + 11] = op == CMD_RECT ? 0 : color;
          BATCH(0, 1, count);
          count++;
        } else if (op == CMD_TEXT) {
          double pt = cmds[i + 5] / Q64;
          uint32_t color = (uint32_t)cmds[i + 6];
          NSString *str = utf8_string(text, text_len, cmds[i + 7], cmds[i + 8]);
          CTFontRef f = make_font(pt);
          double line_h = pt * LINE_HEIGHT;
          double asc = CTFontGetAscent(f), desc = CTFontGetDescent(f);
          NSArray<NSString *> *lines = wrap_lines(f, str, w);
          for (NSUInteger li = 0; li < lines.count && !restart; li++) {
            NSString *line = lines[li];
            if (line.length == 0) continue;
            CTLineRef ln = make_line(f, line);
            double baseline = y + li * line_h + (line_h - (asc + desc)) / 2 + asc;
            double base_px = round(baseline * sc);
            CFArrayRef runs = CTLineGetGlyphRuns(ln);
            for (CFIndex ri = 0; ri < CFArrayGetCount(runs) && !restart; ri++) {
              CTRunRef run = (CTRunRef)CFArrayGetValueAtIndex(runs, ri);
              CFIndex gn = CTRunGetGlyphCount(run);
              CGGlyph gl[gn];
              CGPoint ps[gn];
              CTRunGetGlyphs(run, CFRangeMake(0, 0), gl);
              CTRunGetPositions(run, CFRangeMake(0, 0), ps);
              CTFontRef rf = (CTFontRef)CFDictionaryGetValue(CTRunGetAttributes(run), kCTFontAttributeName);
              for (CFIndex gi = 0; gi < gn; gi++) {
                GlyphEntry *e = glyph_get(t, rf, gl[gi]);
                if (!e) {
                  glyph_atlas_reset(t);
                  if (attempt == 0) { restart = 1; break; }
                  e = glyph_get(t, rf, gl[gi]);
                  if (!e) continue;
                }
                if (e->empty || gcount >= MAX_GLYPHS) continue;
                double pen_px = round((x + ps[gi].x) * sc);
                uint32_t d = gcount * GLYPH_FLOATS;
                ginst[d] = (float)(pen_px / sc) + e->x_off;
                ginst[d + 1] = (float)(base_px / sc) + e->y_off;
                ginst[d + 2] = e->w; ginst[d + 3] = e->h;
                ginst[d + 4] = e->u0; ginst[d + 5] = e->v0; ginst[d + 6] = e->u1; ginst[d + 7] = e->v1;
                for (int k = 0; k < 4; k++) ginst[d + 8 + k] = clips[top][k];
                ginst_u[d + 12] = color;
                BATCH(1, 1, gcount);
                gcount++;
              }
            }
            CFRelease(ln);
          }
          CFRelease(f);
        } else if (op == CMD_CLIP_PUSH && top + 1 < MAX_CLIPS) {
          const float *c = clips[top];
          float nc[4] = {fmaxf(c[0], x), fmaxf(c[1], y), fminf(c[2], x + w), fminf(c[3], y + hh)};
          top++;
          for (int k = 0; k < 4; k++) clips[top][k] = nc[k];
        } else if (op == CMD_CLIP_POP && top > 0) {
          top--;
        }
      }
#undef BATCH
      if (!restart) break;
    }
    float globals[4] = {(float)(t->config.width / sc), (float)(t->config.height / sc), (float)sc, 0};
    wgpuQueueWriteBuffer(t->queue, t->globals, 0, globals, sizeof globals);
    if (count) wgpuQueueWriteBuffer(t->queue, t->rects, 0, inst, count * RECT_FLOATS * 4);
    if (gcount) wgpuQueueWriteBuffer(t->queue, t->glyph_buf, 0, ginst, gcount * GLYPH_FLOATS * 4);

    WGPUTextureView v = wgpuTextureCreateView(st.texture, NULL);
    WGPUCommandEncoder ce = wgpuDeviceCreateCommandEncoder(t->device, NULL);
    WGPURenderPassColorAttachment ca = {.view = v,
                                        .loadOp = WGPULoadOp_Clear,
                                        .storeOp = WGPUStoreOp_Store,
                                        .depthSlice = WGPU_DEPTH_SLICE_UNDEFINED,
                                        .clearValue = {r, g, b, 1.0}};
    WGPURenderPassDescriptor rd = {.colorAttachmentCount = 1, .colorAttachments = &ca};
    WGPURenderPassEncoder rp = wgpuCommandEncoderBeginRenderPass(ce, &rd);
    for (uint32_t k = 0; k < nb; k++) {
      wgpuRenderPassEncoderSetPipeline(rp, batches[k].glyph ? t->glyph_pipe : t->rect_pipe);
      wgpuRenderPassEncoderSetBindGroup(rp, 0, batches[k].glyph ? t->glyph_bind : t->rect_bind, 0, NULL);
      wgpuRenderPassEncoderDraw(rp, 6, batches[k].count, 0, batches[k].first);
    }
    wgpuRenderPassEncoderEnd(rp);
    wgpuRenderPassEncoderRelease(rp);
    int probing = t->probe_x >= 0 && t->probe_x < t->config.width && t->probe_y >= 0 && t->probe_y < t->config.height;
    if (probing) {
      uint32_t pw = (uint32_t)fmin((double)t->probe_w, (double)t->config.width - t->probe_x);
      uint32_t ph = (uint32_t)fmin((double)t->probe_h, (double)t->config.height - t->probe_y);
      t->probe_w = pw;
      t->probe_h = ph;
      WGPUTexelCopyTextureInfo src = {.texture = st.texture, .origin = {(uint32_t)t->probe_x, (uint32_t)t->probe_y, 0}};
      WGPUTexelCopyBufferInfo dst = {.layout = {.bytesPerRow = 256, .rowsPerImage = ph}, .buffer = t->probe_buf};
      WGPUExtent3D one = {pw, ph, 1};
      wgpuCommandEncoderCopyTextureToBuffer(ce, &src, &dst, &one);
    }
    WGPUCommandBuffer cb = wgpuCommandEncoderFinish(ce, NULL);
    wgpuQueueSubmit(t->queue, 1, &cb);
    if (probing) read_probe(t);
    wgpuSurfacePresent(t->surface);
    wgpuCommandBufferRelease(cb);
    wgpuCommandEncoderRelease(ce);
    wgpuTextureViewRelease(v);
    wgpuTextureRelease(st.texture);
    return 0;
  }
}

void tn_window_close(int64_t h) {
  TN *t = (TN *)(intptr_t)h;
  @autoreleasepool {
    glyph_atlas_reset(t);
    free(t->glyph_table);
    wgpuBindGroupRelease(t->glyph_bind);
    wgpuSamplerRelease(t->atlas_sampler);
    wgpuTextureRelease(t->atlas_tex);
    wgpuBufferRelease(t->glyph_buf);
    wgpuRenderPipelineRelease(t->glyph_pipe);
    wgpuBufferRelease(t->probe_buf);
    wgpuBindGroupRelease(t->rect_bind);
    wgpuBufferRelease(t->rects);
    wgpuBufferRelease(t->globals);
    wgpuRenderPipelineRelease(t->rect_pipe);
    wgpuSurfaceUnconfigure(t->surface);
    wgpuQueueRelease(t->queue);
    wgpuDeviceRelease(t->device);
    wgpuAdapterRelease(t->adapter);
    wgpuSurfaceRelease(t->surface);
    wgpuInstanceRelease(t->instance);
    [t->window orderOut:nil];
    t->window.delegate = nil;
    [t->window close];
  }
  free(t);
}
