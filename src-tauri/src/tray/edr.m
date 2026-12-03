// SPDX-License-Identifier: AGPL-3.0-or-later
#import <AppKit/AppKit.h>
#import <Metal/Metal.h>
#import <QuartzCore/CAMetalLayer.h>

@interface MiraTrayEDRView : NSView
@property(nonatomic, strong) id<MTLCommandQueue> queue;
@property(nonatomic, strong) id<MTLRenderPipelineState> pipeline;
@end

@implementation MiraTrayEDRView
- (NSView *)hitTest:(NSPoint)point { return nil; }
@end

static NSString *const shader =
    @"#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "vertex float4 mira_vertex(uint i [[vertex_id]]) {\n"
    "  const float2 p[] = {{-1,-1},{3,-1},{-1,3}};\n"
    "  return float4(p[i],0,1);\n"
    "}\n"
    "fragment float4 mira_fragment(float4 p [[position]], texture2d<float> icon [[texture(0)]],\n"
    "                              constant float4 &params [[buffer(0)]]) {\n"
    "  constexpr sampler sample(coord::normalized, address::clamp_to_edge, filter::linear);\n"
    "  float4 c = icon.sample(sample,p.xy/params.xy);\n"
    "  float chroma = max(c.r,max(c.g,c.b))-min(c.r,min(c.g,c.b));\n"
    "  return float4(c.rgb*c.a*mix(1.0,params.z,smoothstep(0.0,0.25,chroma)),c.a);\n"
    "}\n";

static MiraTrayEDRView *overlay_for(NSView *host) {
    for (NSView *child in host.subviews) {
        if ([child isKindOfClass:MiraTrayEDRView.class]) return (MiraTrayEDRView *)child;
    }
    return nil;
}

static MiraTrayEDRView *make_overlay(NSView *host) {
    id<MTLDevice> device = MTLCreateSystemDefaultDevice();
    if (!device) return nil;
    id<MTLCommandQueue> queue = [device newCommandQueue];
    id<MTLLibrary> library = [device newLibraryWithSource:shader options:nil error:nil];
    if (!queue || !library) return nil;
    MTLRenderPipelineDescriptor *descriptor = [MTLRenderPipelineDescriptor new];
    descriptor.vertexFunction = [library newFunctionWithName:@"mira_vertex"];
    descriptor.fragmentFunction = [library newFunctionWithName:@"mira_fragment"];
    descriptor.colorAttachments[0].pixelFormat = MTLPixelFormatRGBA16Float;
    id<MTLRenderPipelineState> pipeline = [device newRenderPipelineStateWithDescriptor:descriptor error:nil];
    if (!pipeline) return nil;

    CAMetalLayer *layer = [CAMetalLayer layer];
    layer.device = device;
    layer.pixelFormat = MTLPixelFormatRGBA16Float;
    layer.opaque = NO;
    CGColorSpaceRef colorSpace = CGColorSpaceCreateWithName(kCGColorSpaceExtendedLinearSRGB);
    layer.colorspace = colorSpace;
    CGColorSpaceRelease(colorSpace);
    MiraTrayEDRView *view = [[MiraTrayEDRView alloc] initWithFrame:NSZeroRect];
    view.queue = queue;
    view.pipeline = pipeline;
    view.hidden = YES;
    view.wantsLayer = YES;
    view.layer = layer;
    [host addSubview:view];
    return view;
}

// Returns YES when Metal presented the icon. The existing AppKit drawing is the fallback.
bool mira_tray_edr_draw(void *host_ptr, const uint8_t *rgba) {
    if (@available(macOS 10.15, *)) {
        NSView *host = (__bridge NSView *)host_ptr;
        MiraTrayEDRView *view = overlay_for(host);
        NSScreen *screen = host.window.screen;
        if (!rgba || screen.maximumPotentialExtendedDynamicRangeColorComponentValue <= 1.0) {
            if (view) {
                view.hidden = YES;
                ((CAMetalLayer *)view.layer).wantsExtendedDynamicRangeContent = NO;
            }
            return false;
        }
        if (!view) view = make_overlay(host);
        if (!view) return false;

        NSRect bounds = host.bounds;
        CGFloat side = MIN(20.0, MIN(bounds.size.width,bounds.size.height));
        if (side <= 0) return false;
        view.frame = NSMakeRect(NSMidX(bounds)-side/2, NSMidY(bounds)-side/2, side, side);
        CAMetalLayer *layer = (CAMetalLayer *)view.layer;
        CGFloat scale = host.window.backingScaleFactor;
        layer.contentsScale = scale;
        layer.drawableSize = CGSizeMake(side*scale,side*scale);
        layer.wantsExtendedDynamicRangeContent = YES;
        view.hidden = NO;

        MTLTextureDescriptor *descriptor = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm_sRGB width:64 height:64 mipmapped:NO];
        id<MTLTexture> texture = [layer.device newTextureWithDescriptor:descriptor];
        id<CAMetalDrawable> drawable = layer.nextDrawable;
        id<MTLCommandBuffer> buffer = [view.queue commandBuffer];
        if (!texture || !drawable || !buffer) {
            view.hidden = YES;
            layer.wantsExtendedDynamicRangeContent = NO;
            return false;
        }
        [texture replaceRegion:MTLRegionMake2D(0,0,64,64) mipmapLevel:0 withBytes:rgba bytesPerRow:256];
        MTLRenderPassDescriptor *pass = [MTLRenderPassDescriptor renderPassDescriptor];
        pass.colorAttachments[0].texture = drawable.texture;
        pass.colorAttachments[0].loadAction = MTLLoadActionClear;
        pass.colorAttachments[0].storeAction = MTLStoreActionStore;
        pass.colorAttachments[0].clearColor = MTLClearColorMake(0,0,0,0);
        id<MTLRenderCommandEncoder> encoder = [buffer renderCommandEncoderWithDescriptor:pass];
        if (!encoder) {
            view.hidden = YES;
            layer.wantsExtendedDynamicRangeContent = NO;
            return false;
        }
        float params[4] = {
            drawable.texture.width, drawable.texture.height,
            MIN(2.6, MAX(1.0,screen.maximumExtendedDynamicRangeColorComponentValue))
        };
        [encoder setRenderPipelineState:view.pipeline];
        [encoder setFragmentTexture:texture atIndex:0];
        [encoder setFragmentBytes:&params length:sizeof(params) atIndex:0];
        [encoder drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
        [encoder endEncoding];
        [buffer presentDrawable:drawable];
        [buffer commit];
        return true;
    }
    return false;
}
