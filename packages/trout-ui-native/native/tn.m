// Flat scalar C ABI over wgpu-native and AppKit for `trout-ui-native`.
// Every function takes and returns scalars so Trout's `trusted extern "C"`
// block needs no struct or callback support. A window is an opaque i64 handle.
#import <Cocoa/Cocoa.h>
#import <QuartzCore/CAMetalLayer.h>
#include <stdint.h>
#include <math.h>
#include <stdlib.h>
#include "webgpu/webgpu.h"
#include "webgpu/wgpu.h"
#include "rect_wgsl.h"

@interface TNDelegate : NSObject <NSWindowDelegate>
@property(nonatomic) BOOL closed;
@end
@implementation TNDelegate
- (void)windowWillClose:(NSNotification *)n { self.closed = YES; }
@end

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
  WGPUBuffer probe_buf;
  int64_t probe_x, probe_y, probe_value;
} TN;

#define MAX_RECTS 8192
#define RECT_FLOATS 12
#define DRAW_CMD_STRIDE 12
#define Q64 64.0
enum { CMD_RECT = 1, CMD_BORDER = 2, CMD_CLIP_PUSH = 3, CMD_CLIP_POP = 4 };
#define MAX_CLIPS 64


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

// Reads back the pixel set by `tn_probe_pixel` into `probe_value` as 0xRRGGBBAA.
static void read_probe(TN *t) {
  int done = 0;
  wgpuBufferMapAsync(t->probe_buf, WGPUMapMode_Read, 0, 256,
                     (WGPUBufferMapCallbackInfo){.mode = WGPUCallbackMode_AllowProcessEvents, .callback = on_map, .userdata1 = &done});
  while (!done) wgpuDevicePoll(t->device, 1, NULL);
  if (done > 0) {
    const uint8_t *p = wgpuBufferGetConstMappedRange(t->probe_buf, 0, 256);
    // The surface format is BGRA8; report RGBA.
    t->probe_value = ((int64_t)p[2] << 24) | ((int64_t)p[1] << 16) | ((int64_t)p[0] << 8) | p[3];
    wgpuBufferUnmap(t->probe_buf);
  }
  t->probe_x = -1;
}

// Asks the next presented frame to capture the framebuffer pixel at (x, y) in physical pixels.
void tn_probe_pixel(int64_t h, int64_t x, int64_t y) {
  TN *t = (TN *)(intptr_t)h;
  t->probe_x = x;
  t->probe_y = y;
  t->probe_value = -1;
}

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
  WGPUBufferDescriptor pb = {.size = 256, .usage = WGPUBufferUsage_MapRead | WGPUBufferUsage_CopyDst};
  t->probe_buf = wgpuDeviceCreateBuffer(t->device, &pb);
  t->probe_x = -1;
  t->probe_value = -1;
  return t->rect_bind != NULL;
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
    [t->window.contentView setWantsLayer:YES];
    [t->window.contentView setLayer:t->layer];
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
    if (!create_rect_pipeline(t)) { free(t); return 0; }
    return (int64_t)(intptr_t)t;
  }
}

// Drains pending events. Returns 1 while the window is open, 0 once it closed.
int64_t tn_window_pump(int64_t h) {
  TN *t = (TN *)(intptr_t)h;
  @autoreleasepool {
    NSEvent *e;
    while ((e = [NSApp nextEventMatchingMask:NSEventMaskAny
                                   untilDate:nil
                                      inMode:NSDefaultRunLoopMode
                                     dequeue:YES]))
      [NSApp sendEvent:e];
  }
  return t->delegate.closed ? 0 : 1;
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
// colour. Rects and borders use the shared SDF shader; text and images are skipped for now.
// Returns 0 when presented, 1 when the surface was lost or outdated and has been
// reconfigured (the frame is skipped), 2 on a fatal error, 3 when the window is occluded
// (nothing to draw; try again later).
int64_t tn_frame_draw(int64_t h, const int64_t *cmds, int64_t n, double r, double g, double b) {
  TN *t = (TN *)(intptr_t)h;
  @autoreleasepool {
    CGFloat sc = t->window.backingScaleFactor;
    NSSize sz = content_size(t);
    if ((uint32_t)(sz.width * sc) != t->config.width || (uint32_t)(sz.height * sc) != t->config.height)
      configure(t);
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
      return 2;
    }

    // Rect/border instances in command order, with the active clip rect baked in.
    static float inst[MAX_RECTS * RECT_FLOATS];
    uint32_t *inst_u = (uint32_t *)inst;
    float clips[MAX_CLIPS][4] = {{-1e9f, -1e9f, 1e9f, 1e9f}};
    int top = 0;
    uint32_t count = 0;
    for (int64_t i = 0; cmds && i + DRAW_CMD_STRIDE <= n; i += DRAW_CMD_STRIDE) {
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
        count++;
      } else if (op == CMD_CLIP_PUSH && top + 1 < MAX_CLIPS) {
        const float *c = clips[top];
        float nc[4] = {fmaxf(c[0], x), fmaxf(c[1], y), fminf(c[2], x + w), fminf(c[3], y + hh)};
        top++;
        for (int k = 0; k < 4; k++) clips[top][k] = nc[k];
      } else if (op == CMD_CLIP_POP && top > 0) {
        top--;
      }
    }
    float globals[4] = {(float)(t->config.width / sc), (float)(t->config.height / sc), (float)sc, 0};
    wgpuQueueWriteBuffer(t->queue, t->globals, 0, globals, sizeof globals);
    if (count) wgpuQueueWriteBuffer(t->queue, t->rects, 0, inst, count * RECT_FLOATS * 4);

    WGPUTextureView v = wgpuTextureCreateView(st.texture, NULL);
    WGPUCommandEncoder ce = wgpuDeviceCreateCommandEncoder(t->device, NULL);
    WGPURenderPassColorAttachment ca = {.view = v,
                                        .loadOp = WGPULoadOp_Clear,
                                        .storeOp = WGPUStoreOp_Store,
                                        .depthSlice = WGPU_DEPTH_SLICE_UNDEFINED,
                                        .clearValue = {r, g, b, 1.0}};
    WGPURenderPassDescriptor rd = {.colorAttachmentCount = 1, .colorAttachments = &ca};
    WGPURenderPassEncoder rp = wgpuCommandEncoderBeginRenderPass(ce, &rd);
    if (count) {
      wgpuRenderPassEncoderSetPipeline(rp, t->rect_pipe);
      wgpuRenderPassEncoderSetBindGroup(rp, 0, t->rect_bind, 0, NULL);
      wgpuRenderPassEncoderDraw(rp, 6, count, 0, 0);
    }
    wgpuRenderPassEncoderEnd(rp);
    wgpuRenderPassEncoderRelease(rp);
    int probing = t->probe_x >= 0 && t->probe_x < t->config.width && t->probe_y >= 0 && t->probe_y < t->config.height;
    if (probing) {
      WGPUTexelCopyTextureInfo src = {.texture = st.texture, .origin = {(uint32_t)t->probe_x, (uint32_t)t->probe_y, 0}};
      WGPUTexelCopyBufferInfo dst = {.layout = {.bytesPerRow = 256, .rowsPerImage = 1}, .buffer = t->probe_buf};
      WGPUExtent3D one = {1, 1, 1};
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
