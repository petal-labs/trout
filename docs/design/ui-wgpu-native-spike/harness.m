#import <Cocoa/Cocoa.h>
#import <QuartzCore/CAMetalLayer.h>
#import <Metal/Metal.h>
#include <mach/mach.h>
#include <stdio.h>
#include <stdlib.h>
#include <math.h>
#include "webgpu/webgpu.h"
#include "webgpu/wgpu.h"
static WGPUAdapter ad; static WGPUDevice dev;
static void on_ad(WGPURequestAdapterStatus s, WGPUAdapter a, WGPUStringView m, void*u1, void*u2){ ad=a; }
static void on_dev(WGPURequestDeviceStatus s, WGPUDevice d, WGPUStringView m, void*u1, void*u2){ dev=d; if(!d) printf("dev fail %.*s\n",(int)m.length,m.data);}
static double rss_mb(void){ mach_task_basic_info_data_t i; mach_msg_type_number_t c=MACH_TASK_BASIC_INFO_COUNT; task_info(mach_task_self(),MACH_TASK_BASIC_INFO,(task_info_t)&i,&c); return i.resident_size/1048576.0; }
static double footprint_mb(void){ task_vm_info_data_t i; mach_msg_type_number_t c=TASK_VM_INFO_COUNT; task_info(mach_task_self(),TASK_VM_INFO,(task_info_t)&i,&c); return i.phys_footprint/1048576.0; }
static double now(void){ return CACurrentMediaTime()*1000; }
static int cmp(const void*a,const void*b){ double x=*(double*)a,y=*(double*)b; return x<y?-1:x>y; }
int main(int argc,char**argv){ @autoreleasepool{
  [NSApplication sharedApplication]; [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
  NSWindow*w=[[NSWindow alloc] initWithContentRect:NSMakeRect(100,100,800,600) styleMask:NSWindowStyleMaskTitled|NSWindowStyleMaskResizable backing:NSBackingStoreBuffered defer:NO];
  CAMetalLayer*ml=[CAMetalLayer layer]; [w.contentView setWantsLayer:YES]; [w.contentView setLayer:ml];
  [w makeKeyAndOrderFront:nil];
  printf("rss_start=%.1f footprint=%.1f\n",rss_mb(),footprint_mb());
  WGPUInstance inst=wgpuCreateInstance(NULL);
  WGPUSurfaceSourceMetalLayer src={.chain={.sType=WGPUSType_SurfaceSourceMetalLayer},.layer=(__bridge void*)ml};
  WGPUSurfaceDescriptor sd={.nextInChain=(WGPUChainedStruct*)&src};
  WGPUSurface surf=wgpuInstanceCreateSurface(inst,&sd);
  WGPURequestAdapterOptions ao={.compatibleSurface=surf};
  wgpuInstanceRequestAdapter(inst,&ao,(WGPURequestAdapterCallbackInfo){.callback=on_ad});
  wgpuAdapterRequestDevice(ad,NULL,(WGPURequestDeviceCallbackInfo){.callback=on_dev});
  if(!dev){puts("no device");return 1;}
  WGPUQueue q=wgpuDeviceGetQueue(dev);
  printf("rss_device=%.1f footprint=%.1f\n",rss_mb(),footprint_mb());
  // first block: small buffer + 512x512 texture
  WGPUBufferDescriptor bd={.size=65536,.usage=WGPUBufferUsage_Vertex|WGPUBufferUsage_CopyDst};
  WGPUBuffer b=wgpuDeviceCreateBuffer(dev,&bd);
  WGPUTextureDescriptor td={.size={1024,1024,1},.mipLevelCount=1,.sampleCount=1,.dimension=WGPUTextureDimension_2D,.format=WGPUTextureFormat_RGBA8Unorm,.usage=WGPUTextureUsage_TextureBinding|WGPUTextureUsage_CopyDst};
  WGPUTexture t=wgpuDeviceCreateTexture(dev,&td);
  wgpuDevicePoll(dev,1,NULL);
  printf("rss_block=%.1f footprint=%.1f\n",rss_mb(),footprint_mb());
  id<MTLDevice> md=MTLCreateSystemDefaultDevice();
  printf("mtl_current_allocated_MiB(own device,informational)=%.1f\n",md.currentAllocatedSize/1048576.0);
  WGPUSurfaceCapabilities caps={0}; wgpuSurfaceGetCapabilities(surf,ad,&caps);
  WGPUSurfaceConfiguration cfg={.device=dev,.usage=WGPUTextureUsage_RenderAttachment,.format=caps.formats[0],.presentMode=WGPUPresentMode_Fifo,.alphaMode=caps.alphaModes[0],.width=800,.height=600};
  wgpuSurfaceConfigure(surf,&cfg);
  int N=atoi(argc>1?argv[1]:"240"); double ft[N]; int reconf=0; double prev=now();
  for(int i=0;i<N;i++){
    // live-resize: oscillating size
    int ww=800+(int)(300*sin(i*0.1)), hh=600+(int)(200*sin(i*0.13));
    [w setContentSize:NSMakeSize(ww,hh)];
    NSEvent*e; while((e=[NSApp nextEventMatchingMask:NSEventMaskAny untilDate:nil inMode:NSDefaultRunLoopMode dequeue:YES])) [NSApp sendEvent:e];
    CGFloat sc=w.backingScaleFactor; ml.drawableSize=CGSizeMake(ww*sc,hh*sc);
    cfg.width=ww*sc; cfg.height=hh*sc; wgpuSurfaceConfigure(surf,&cfg); reconf++;
    WGPUSurfaceTexture st; wgpuSurfaceGetCurrentTexture(surf,&st);
    if(!st.texture){continue;}
    WGPUTextureView v=wgpuTextureCreateView(st.texture,NULL);
    WGPUCommandEncoder ce=wgpuDeviceCreateCommandEncoder(dev,NULL);
    WGPURenderPassColorAttachment ca={.view=v,.loadOp=WGPULoadOp_Clear,.storeOp=WGPUStoreOp_Store,.depthSlice=WGPU_DEPTH_SLICE_UNDEFINED,.clearValue={0.1,0.2,0.3,1}};
    WGPURenderPassDescriptor rd={.colorAttachmentCount=1,.colorAttachments=&ca};
    WGPURenderPassEncoder rp=wgpuCommandEncoderBeginRenderPass(ce,&rd); wgpuRenderPassEncoderEnd(rp); wgpuRenderPassEncoderRelease(rp);
    WGPUCommandBuffer cb=wgpuCommandEncoderFinish(ce,NULL); wgpuQueueSubmit(q,1,&cb);
    wgpuSurfacePresent(surf);
    wgpuCommandBufferRelease(cb); wgpuCommandEncoderRelease(ce); wgpuTextureViewRelease(v); wgpuTextureRelease(st.texture);
    double n=now(); ft[i]=n-prev; prev=n;
  }
  qsort(ft,N,sizeof(double),cmp);
  printf("frames=%d reconfigs=%d p50=%.2fms p95=%.2fms p99=%.2fms max=%.2fms\n",N,reconf,ft[N/2],ft[N*95/100],ft[N*99/100],ft[N-1]);
  printf("rss_end=%.1f footprint=%.1f\n",rss_mb(),footprint_mb());
  return 0; } }
