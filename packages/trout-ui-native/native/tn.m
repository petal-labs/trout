// Flat scalar C ABI over wgpu-native and AppKit for `trout-ui-native`.
// Every function takes and returns scalars so Trout's `trusted extern "C"`
// block needs no struct or callback support. A window is an opaque i64 handle.
#import <Cocoa/Cocoa.h>
#import <QuartzCore/CAMetalLayer.h>
#include <stdint.h>
#include <stdlib.h>
#include "webgpu/webgpu.h"
#include "webgpu/wgpu.h"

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
} TN;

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
                                           .usage = WGPUTextureUsage_RenderAttachment,
                                           .format = t->format,
                                           .presentMode = WGPUPresentMode_Fifo,
                                           .alphaMode = caps.alphaModes[0]};
    wgpuSurfaceCapabilitiesFreeMembers(caps);
    configure(t);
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

// Clears the surface. Returns 0 when presented, 1 when the surface was lost or
// outdated and has been reconfigured (the frame is skipped), 2 on a fatal error, 3 when
// the window is occluded (nothing to draw; try again later).
int64_t tn_frame_clear(int64_t h, double r, double g, double b) {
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
    WGPUTextureView v = wgpuTextureCreateView(st.texture, NULL);
    WGPUCommandEncoder ce = wgpuDeviceCreateCommandEncoder(t->device, NULL);
    WGPURenderPassColorAttachment ca = {.view = v,
                                        .loadOp = WGPULoadOp_Clear,
                                        .storeOp = WGPUStoreOp_Store,
                                        .depthSlice = WGPU_DEPTH_SLICE_UNDEFINED,
                                        .clearValue = {r, g, b, 1.0}};
    WGPURenderPassDescriptor rd = {.colorAttachmentCount = 1, .colorAttachments = &ca};
    WGPURenderPassEncoder rp = wgpuCommandEncoderBeginRenderPass(ce, &rd);
    wgpuRenderPassEncoderEnd(rp);
    wgpuRenderPassEncoderRelease(rp);
    WGPUCommandBuffer cb = wgpuCommandEncoderFinish(ce, NULL);
    wgpuQueueSubmit(t->queue, 1, &cb);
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
