// SPDX-License-Identifier: AGPL-3.0-or-later
#import <AppKit/AppKit.h>
#import <MetalKit/MetalKit.h>
#import <QuartzCore/CAMetalLayer.h>
#import <QuartzCore/CATransaction.h>

@interface MiraTrayEDRView : MTKView <MTKViewDelegate>
@property(nonatomic, strong) id<MTLCommandQueue> queue;
@property(nonatomic, strong) id<MTLRenderPipelineState> pipeline;
@property(nonatomic, strong) id<MTLTexture> texture;
@property(nonatomic, strong) id<MTLCommandBuffer> inFlight;
@property(nonatomic, strong) NSData *pixels;
@property(nonatomic) BOOL alertActive;
@property(nonatomic) BOOL presented;
@property(nonatomic) BOOL redrawAfterCompletion;
@end

@implementation MiraTrayEDRView
- (NSView *)hitTest:(NSPoint)point { return nil; }
- (void)mtkView:(MTKView *)view drawableSizeWillChange:(CGSize)size {}

- (void)drawInMTKView:(MTKView *)view {
    if (!self.pixels) return;
    if (self.inFlight && self.inFlight.status < MTLCommandBufferStatusCompleted) {
        self.redrawAfterCompletion = YES;
        return;
    }
    MTLRenderPassDescriptor *pass = view.currentRenderPassDescriptor;
    id<CAMetalDrawable> drawable = view.currentDrawable;
    id<MTLCommandBuffer> buffer = [self.queue commandBuffer];
    if (!pass || !drawable || !buffer) return;

    [self.texture replaceRegion:MTLRegionMake2D(0,0,64,64) mipmapLevel:0
                      withBytes:self.pixels.bytes bytesPerRow:256];
    id<MTLRenderCommandEncoder> encoder = [buffer renderCommandEncoderWithDescriptor:pass];
    if (!encoder) return;
    float params[4] = {
        drawable.texture.width, drawable.texture.height,
        self.alertActive
            ? MIN(2.6f, MAX(1.0f, view.window.screen.maximumExtendedDynamicRangeColorComponentValue))
            : 1.0f
    };
    [encoder setRenderPipelineState:self.pipeline];
    [encoder setFragmentTexture:self.texture atIndex:0];
    [encoder setFragmentBytes:params length:sizeof(params) atIndex:0];
    [encoder drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
    [encoder endEncoding];

    __weak MiraTrayEDRView *weakView = self;
    if (!self.presented) {
        [drawable addPresentedHandler:^(id<MTLDrawable> presented) {
            dispatch_async(dispatch_get_main_queue(), ^{
                MiraTrayEDRView *strongView = weakView;
                if (!strongView.superview || strongView.presented) return;
                strongView.presented = YES;
                [strongView.superview setNeedsDisplay:YES];
            });
        }];
    }
    [buffer addCompletedHandler:^(id<MTLCommandBuffer> completed) {
        dispatch_async(dispatch_get_main_queue(), ^{
            MiraTrayEDRView *strongView = weakView;
            if (!strongView.redrawAfterCompletion) return;
            strongView.redrawAfterCompletion = NO;
            [strongView setNeedsDisplay:YES];
        });
    }];
    self.redrawAfterCompletion = NO;
    self.inFlight = buffer;
    [buffer presentDrawable:drawable];
    [buffer commit];
}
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

static MiraTrayEDRView *make_overlay(NSView *host, NSRect frame) {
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
    MTLTextureDescriptor *textureDescriptor = [MTLTextureDescriptor
        texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm_sRGB
        width:64 height:64 mipmapped:NO];
    id<MTLTexture> texture = [device newTextureWithDescriptor:textureDescriptor];
    if (!pipeline || !texture) return nil;

    MiraTrayEDRView *view = [[MiraTrayEDRView alloc] initWithFrame:frame device:device];
    view.paused = YES;
    view.enableSetNeedsDisplay = YES;
    view.colorPixelFormat = MTLPixelFormatRGBA16Float;
    view.clearColor = MTLClearColorMake(0,0,0,0);
    view.queue = queue;
    view.pipeline = pipeline;
    view.texture = texture;
    CAMetalLayer *layer = (CAMetalLayer *)view.layer;
    layer.opaque = NO;
    layer.wantsExtendedDynamicRangeContent = YES;
    CGColorSpaceRef colorSpace = CGColorSpaceCreateWithName(kCGColorSpaceExtendedLinearSRGB);
    layer.colorspace = colorSpace;
    CGColorSpaceRelease(colorSpace);
    view.delegate = view;
    [host addSubview:view];
    return view;
}

// Feed native pixels to a single MTKView throughout the connected session.
bool mira_tray_edr_draw(void *host_ptr, const uint8_t *rgba, bool alert_active) {
    NSView *host = (__bridge NSView *)host_ptr;
    MiraTrayEDRView *view = overlay_for(host);
    NSScreen *screen = host.window.screen;
    const NSRect bounds = host.bounds;
    const CGFloat side = MIN(20.0, MIN(bounds.size.width,bounds.size.height));
    if (!rgba || side <= 0 || screen.maximumPotentialExtendedDynamicRangeColorComponentValue <= 1.0) {
        [view removeFromSuperview];
        return false;
    }
    const NSRect frame = NSMakeRect(NSMidX(bounds)-side/2, NSMidY(bounds)-side/2, side, side);
    if (!view) view = make_overlay(host, frame);
    if (!view) return false;
    if (!NSEqualRects(view.frame, frame)) {
        [CATransaction begin];
        [CATransaction setDisableActions:YES];
        view.frame = frame;
        [CATransaction commit];
    }
    view.pixels = [NSData dataWithBytes:rgba length:64*64*4];
    view.alertActive = alert_active;
    [view setNeedsDisplay:YES];
    return view.presented;
}
