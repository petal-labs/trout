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

#define EVENT_CAP 256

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
  int64_t events[EVENT_CAP][4];
  uint32_t ev_head, ev_tail;
  int64_t cur[4];
  int64_t last_w_q64, last_h_q64, last_scale_q64;
  int close_sent;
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

// Input events are queued as four words: kind, a, b, c. Coordinates are logical pixels in
// Q64 fixed point with the origin at the top-left of the content area.
enum { EV_POINTER = 1, EV_KEY = 2, EV_CHAR = 3, EV_RESIZE = 4, EV_CLOSE = 5 };
enum { PTR_MOVE = 1, PTR_DOWN = 2, PTR_UP = 3 };

static void push_event(TN *t, int64_t kind, int64_t a, int64_t b, int64_t c) {
  if (t->ev_head - t->ev_tail >= EVENT_CAP) return;
  int64_t *e = t->events[t->ev_head++ % EVENT_CAP];
  e[0] = kind; e[1] = a; e[2] = b; e[3] = c;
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

static void queue_event(TN *t, NSEvent *e) {
  switch (e.type) {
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

// Drains pending OS events into the input queue. Returns 1 while the window is open, 0 once
// it closed.
int64_t tn_window_pump(int64_t h) {
  TN *t = (TN *)(intptr_t)h;
  @autoreleasepool {
    t->window.acceptsMouseMovedEvents = YES;
    NSEvent *e;
    while ((e = [NSApp nextEventMatchingMask:NSEventMaskAny
                                   untilDate:nil
                                      inMode:NSDefaultRunLoopMode
                                     dequeue:YES])) {
      if (e.window == t->window) queue_event(t, e);
      // Key presses are ours; forwarding them would only beep.
      if (e.type != NSEventTypeKeyDown) [NSApp sendEvent:e];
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

// Pops the next event and returns its kind (0 when the queue is empty); read its words with
// `tn_event_word`.
int64_t tn_event_next(int64_t h) {
  TN *t = (TN *)(intptr_t)h;
  if (t->ev_head == t->ev_tail) return 0;
  int64_t *e = t->events[t->ev_tail++ % EVENT_CAP];
  for (int i = 0; i < 4; i++) t->cur[i] = e[i];
  return t->cur[0];
}

int64_t tn_event_word(int64_t h, int64_t i) { return ((TN *)(intptr_t)h)->cur[i & 3]; }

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
