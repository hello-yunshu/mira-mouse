// SPDX-License-Identifier: AGPL-3.0-or-later
#import <AppKit/AppKit.h>
#import <QuartzCore/QuartzCore.h>
#import <objc/runtime.h>

// Clip only the label. Its siblings and the header hit targets never move.
@interface MiraDeviceName : NSView
@property(strong) NSTextField *label;
@property CGFloat overflow;
- (instancetype)initWithFrame:(NSRect)frame name:(NSString *)name;
@end

@implementation MiraDeviceName
- (instancetype)initWithFrame:(NSRect)frame name:(NSString *)name {
    if (!(self = [super initWithFrame:frame])) return nil;
    self.wantsLayer = YES;
    self.layer.masksToBounds = YES;
    _label = [NSTextField labelWithString:[[name componentsSeparatedByCharactersInSet:
        NSCharacterSet.newlineCharacterSet] componentsJoinedByString:@" "]];
    _label.font = [NSFont systemFontOfSize:14 weight:NSFontWeightSemibold];
    _label.usesSingleLineMode = YES;
    _label.lineBreakMode = NSLineBreakByTruncatingTail;
    _label.wantsLayer = YES;
    _overflow = ceil(_label.intrinsicContentSize.width) - NSWidth(frame);
    _label.frame = self.bounds;
    [self addSubview:_label];
    if (_overflow > 0) {
        if (NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion) {
            _label.toolTip = name;
        } else {
            [self addTrackingArea:[[NSTrackingArea alloc] initWithRect:NSZeroRect
                options:NSTrackingInVisibleRect | NSTrackingMouseEnteredAndExited | NSTrackingActiveAlways
                owner:self userInfo:nil]];
        }
    }
    return self;
}
- (void)mouseEntered:(NSEvent *)event {
    if (_overflow <= 0 || NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion) return;
    _label.frame = NSMakeRect(0, 0, NSWidth(self.bounds) + _overflow, NSHeight(self.bounds));
    CFTimeInterval duration = MAX(.45, _overflow / 32.) + .65;
    CAKeyframeAnimation *slide = [CAKeyframeAnimation animationWithKeyPath:@"transform.translation.x"];
    slide.values = @[@0, @0, @(-_overflow), @(-_overflow)];
    slide.keyTimes = @[@0, @(.325 / duration), @(1 - .325 / duration), @1];
    slide.duration = duration;
    slide.autoreverses = YES;
    slide.repeatCount = HUGE_VALF;
    [_label.layer addAnimation:slide forKey:@"nameSlide"];
}
- (void)mouseExited:(NSEvent *)event {
    [_label.layer removeAnimationForKey:@"nameSlide"];
    _label.frame = self.bounds;
}
@end

// Keep shadow pixels outside the interactive window and out of the glass.
@interface MiraShadowView : NSView
@property BOOL tile, hovered;
@end
@implementation MiraShadowView
- (NSView *)hitTest:(NSPoint)point { return nil; }
- (void)viewDidChangeEffectiveAppearance {
    [super viewDidChangeEffectiveAppearance];
    self.needsDisplay = YES;
}
- (void)drawRect:(NSRect)dirty {
    CGFloat pad = _tile ? 12 : 32;
    CGFloat radius = _tile ? 16 : 24;
    NSBezierPath *shape = [NSBezierPath bezierPathWithRoundedRect:NSInsetRect(self.bounds, pad, pad)
                                                        xRadius:radius yRadius:radius];
    NSBezierPath *outside = [NSBezierPath bezierPathWithRect:self.bounds];
    [outside appendBezierPath:shape];
    outside.windingRule = NSWindingRuleEvenOdd;
    [NSGraphicsContext saveGraphicsState];
    [outside addClip];
    NSShadow *shadow = [NSShadow new];
    shadow.shadowOffset = NSMakeSize(0, -5);
    shadow.shadowBlurRadius = 15;
    shadow.shadowColor = [NSColor colorWithWhite:0 alpha:.23];
    if (_tile) {
        BOOL dark = [[self.effectiveAppearance bestMatchFromAppearancesWithNames:
            @[NSAppearanceNameAqua, NSAppearanceNameDarkAqua]] isEqual:NSAppearanceNameDarkAqua];
        shadow.shadowOffset = NSMakeSize(0, -2);
        shadow.shadowBlurRadius = 6;
        shadow.shadowColor = [NSColor colorWithWhite:0 alpha:(dark ? .16 : .08) * (_hovered ? 1.35 : 1)];
    }
    [shadow set];
    [NSColor.blackColor setFill];
    [shape fill];
    [NSGraphicsContext restoreGraphicsState];
}
@end

@interface MiraTrayPanel : NSPanel
@end
@implementation MiraTrayPanel
- (BOOL)canBecomeKeyWindow { return YES; }
@end

@interface MiraTrayIcon : NSImageView
@property(strong) NSImage *lightIcon, *darkIcon;
@end
@implementation MiraTrayIcon
- (void)viewDidChangeEffectiveAppearance {
    [super viewDidChangeEffectiveAppearance];
    [self refreshImage];
}
- (void)refreshImage {
    NSString *mode = [self.effectiveAppearance bestMatchFromAppearancesWithNames:
                       @[NSAppearanceNameAqua, NSAppearanceNameDarkAqua]];
    self.image = [mode isEqual:NSAppearanceNameDarkAqua] ? self.darkIcon : self.lightIcon;
}
@end

static char meterColorKey;
void mira_tray_meter_color(NSMenuItem *item, uint8_t r, uint8_t g, uint8_t b) {
    NSColor *color = [NSColor colorWithSRGBRed:r/255. green:g/255. blue:b/255. alpha:1];
    objc_setAssociatedObject(item, &meterColorKey, color, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
}

// Switch inset material with the live appearance, including while open.
@interface MiraInsetSurface : NSView
@end
@implementation MiraInsetSurface
- (void)viewDidChangeEffectiveAppearance {
    [super viewDidChangeEffectiveAppearance];
    BOOL dark = [[self.effectiveAppearance bestMatchFromAppearancesWithNames:
        @[NSAppearanceNameAqua, NSAppearanceNameDarkAqua]] isEqual:NSAppearanceNameDarkAqua];
    self.hidden = dark;
}
@end

@interface MiraTrayRow : NSButton
@property(strong) NSMenuItem *entry;
@property(strong) NSTrackingArea *hover;
@property(nonatomic) BOOL inside;
@property(weak) MiraShadowView *tileShadow;
@end
@implementation MiraTrayRow
- (void)updateTrackingAreas {
    [super updateTrackingAreas];
    if (_hover) [self removeTrackingArea:_hover];
    _hover = [[NSTrackingArea alloc] initWithRect:NSZeroRect options:NSTrackingInVisibleRect |
        NSTrackingMouseEnteredAndExited | NSTrackingActiveAlways owner:self userInfo:nil];
    [self addTrackingArea:_hover];
}
- (void)setInside:(BOOL)inside {
    _inside = inside;
    _tileShadow.hovered = inside;
    _tileShadow.needsDisplay = YES;
    self.needsDisplay = YES;
}
- (void)mouseEntered:(NSEvent *)event { self.inside = YES; }
- (void)mouseExited:(NSEvent *)event { self.inside = NO; }
- (void)drawRect:(NSRect)dirty {
    NSColor *meterColor = objc_getAssociatedObject(_entry, &meterColorKey) ?: NSColor.systemGreenColor;
    if (_entry.tag) {
        BOOL dark = [[self.effectiveAppearance bestMatchFromAppearancesWithNames:
            @[NSAppearanceNameAqua, NSAppearanceNameDarkAqua]] isEqual:NSAppearanceNameDarkAqua];
        NSBezierPath *tile = [NSBezierPath bezierPathWithRoundedRect:NSInsetRect(self.bounds, .25, .25)
                                                           xRadius:16 yRadius:16];
        NSColor *surface = dark ? [NSColor colorWithWhite:0 alpha:.29]
                                : [NSColor colorWithSRGBRed:.15 green:.21 blue:.28 alpha:.065];
        [surface setFill];
        [tile fill];
        // Keep the tint below the text and hover feedback, using the same
        // battery colour as the meter even when charging or below threshold.
        CGFloat strength = dark ? .08 : .05;
        NSGradient *tint = [[NSGradient alloc]
            initWithStartingColor:[meterColor colorWithAlphaComponent:strength]
                      endingColor:[meterColor colorWithAlphaComponent:strength * .25]];
        [NSGraphicsContext saveGraphicsState];
        [tile addClip];
        [tint drawFromPoint:NSMakePoint(0, 0)
                    toPoint:NSMakePoint(NSWidth(self.bounds), NSHeight(self.bounds))
                    options:0];
        [NSGraphicsContext restoreGraphicsState];
    }
    BOOL hot = _inside || self.highlighted;
    if (hot) {
        [[NSColor.labelColor colorWithAlphaComponent:self.highlighted ? .13 : .07] setFill];
        [[NSBezierPath bezierPathWithRoundedRect:self.bounds xRadius:16 yRadius:16] fill];
    }
    if (!_entry.tag) {
        [super drawRect:dirty];
        return;
    }
    NSInteger percent = (labs(_entry.tag) - 1) % 128;
    NSColor *ink = NSColor.labelColor;
    CGFloat width = NSWidth(self.bounds);
    BOOL wide = width > 200;
    [self.cell drawWithFrame:NSMakeRect(10, wide ? 10 : 8, width - (wide ? 111 : 20), 19) inView:self];
    NSString *digits = [NSString stringWithFormat:@"%ld", (long)percent];
    NSDictionary *attrs = @{NSFontAttributeName:[NSFont monospacedDigitSystemFontOfSize:wide ? 22 : 28 weight:NSFontWeightMedium],
                            NSForegroundColorAttributeName:ink};
    CGFloat digitWidth = [digits sizeWithAttributes:attrs].width;
    CGFloat x = wide ? width - digitWidth - (_entry.tag > 128 ? 41 : 27) : 10;
    [digits drawAtPoint:NSMakePoint(x, wide ? 5 : 26) withAttributes:attrs];
    NSString *suffix = _entry.tag > 128 ? @"% ϟ" : @"%";
    [suffix drawAtPoint:NSMakePoint(x + 2 + digitWidth, wide ? 12 : 37)
         withAttributes:@{NSFontAttributeName:[NSFont systemFontOfSize:14 weight:NSFontWeightMedium],
                          NSForegroundColorAttributeName:ink}];

    // A single continuous fill clipped to the ticks preserves 1% differences.
    NSBezierPath *meter = [NSBezierPath bezierPath];
    NSUInteger ticks = wide ? 50 : 25;
    CGFloat pitch = (width - 18) / ticks;
    CGFloat meterY = wide ? 42 : 65;
    for (NSUInteger i = 0; i < ticks; ++i) {
        [meter appendBezierPathWithRoundedRect:NSMakeRect(10 + pitch*i, meterY, pitch - 2, 9)
                                       xRadius:1.4 yRadius:1.4];
    }
    [[NSColor.labelColor colorWithAlphaComponent:.13] setFill];
    [meter fill];
    [NSGraphicsContext saveGraphicsState];
    [meter addClip];
    [meterColor setFill];
    NSRectFill(NSMakeRect(10, meterY, (width - 20)*percent/100., 9));
    [NSGraphicsContext restoreGraphicsState];
}
@end

static NSRect MiraPanelFrame(NSRect anchor, NSRect visible, NSSize size) {
    CGFloat x = MIN(MAX(NSMidX(anchor) - size.width / 2, NSMinX(visible) + 6),
                    NSMaxX(visible) - size.width - 6);
    CGFloat top = MIN(NSMinY(anchor), NSMaxY(visible)) - 5;
    return NSMakeRect(round(x), round(top - size.height), size.width, size.height);
}

typedef NS_ENUM(NSUInteger, MiraTrayPhase) {
    MiraTrayIdle, MiraTrayHover, MiraTrayExpanded, MiraTrayClosing
};

@interface MiraTrayChevron : NSView
@end
@implementation MiraTrayChevron
- (NSView *)hitTest:(NSPoint)point { return nil; }
- (void)drawRect:(NSRect)dirty {
    NSPoint c = NSMakePoint(NSMidX(self.bounds), NSMidY(self.bounds));

    NSBezierPath *arrow = [NSBezierPath bezierPath];
    [arrow moveToPoint:NSMakePoint(c.x - 5, c.y - 2.5)];
    [arrow lineToPoint:NSMakePoint(c.x, c.y + 2.5)];
    [arrow lineToPoint:NSMakePoint(c.x + 5, c.y - 2.5)];
    arrow.lineWidth = 1.8;
    arrow.lineCapStyle = NSLineCapStyleRound;
    arrow.lineJoinStyle = NSLineJoinStyleRound;
    [NSColor.labelColor setStroke];
    [arrow stroke];
}
@end

@protocol MiraTrayTooltipHost <NSObject>
- (void)refreshTooltip;
@end

@interface MiraTrayAccessory : NSView
@property(nonatomic) MiraTrayPhase phase;
@property(weak) NSStatusBarButton *button;
@property(weak) id<MiraTrayTooltipHost> presenter;
@property(strong) MiraTrayChevron *arrow;
@property(strong) NSTrackingArea *area;
- (void)restoreIdle;
@end

@implementation MiraTrayAccessory
- (NSView *)hitTest:(NSPoint)point { return nil; }
- (void)restoreIdle {
    NSPoint p = [self convertPoint:self.window.mouseLocationOutsideOfEventStream fromView:nil];
    self.phase = NSPointInRect(p, self.bounds) ? MiraTrayHover : MiraTrayIdle;
}
- (void)updateTrackingAreas {
    [super updateTrackingAreas];
    if (_area) [self removeTrackingArea:_area];
    _area = [[NSTrackingArea alloc] initWithRect:NSZeroRect
        options:NSTrackingInVisibleRect | NSTrackingMouseEnteredAndExited | NSTrackingActiveAlways
        owner:self userInfo:nil];
    [self addTrackingArea:_area];
    if (_phase == MiraTrayIdle || _phase == MiraTrayHover) [self restoreIdle];
}
- (void)mouseEntered:(NSEvent *)event {
    if (_phase == MiraTrayIdle) self.phase = MiraTrayHover;
}
- (void)mouseExited:(NSEvent *)event {
    if (_phase == MiraTrayHover) self.phase = MiraTrayIdle;
}
- (void)setPhase:(MiraTrayPhase)phase {
    _phase = phase;
    _arrow.hidden = phase == MiraTrayIdle || phase == MiraTrayHover;
    [self.presenter refreshTooltip];
}

@end

@interface MiraTrayPresenter : NSObject <NSWindowDelegate, MiraTrayTooltipHost>
@property(weak) NSStatusBarButton *button;
@property(copy) NSString *tooltipText;
@property(strong) NSMenu *menu;
@property(copy) NSString *name, *subtitle;
@property(strong) NSImage *light, *dark;
@property(strong) MiraTrayPanel *panel;
@property(strong) NSPanel *shade;
@property(strong) id localMonitor, globalMonitor;
@property(readonly) BOOL closing;
@property(strong) NSPanel *bridge;
@property NSTimeInterval lastMouseUp;
@property BOOL consumeStatusRelease;
@property(weak) NSStatusItem *statusItem;
@property(strong) id contextMonitor;
@property uint16_t dpi, hz;
@property(weak) NSView *sourceIcon;
@property(strong) MiraTrayAccessory *accessory;
@end

@implementation MiraTrayPresenter
- (BOOL)closing { return _accessory.phase == MiraTrayClosing; }
// The chevron replaces the mouse icon while the panel is open; the button's
// explanatory tooltip belongs to the mouse status, not to that collapse arrow.
- (void)refreshTooltip {
    if (!_button) return;
    BOOL expanded = _accessory.phase == MiraTrayExpanded || _accessory.phase == MiraTrayClosing;
    _button.toolTip = expanded ? nil : _tooltipText;
}
- (void)installAccessory {
    NSView *root = _button.window.contentView;
    if (!root) return;
    if (!_accessory) {
        _accessory = [[MiraTrayAccessory alloc] initWithFrame:root.bounds];
        _accessory.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
        _accessory.button = _button;
        _accessory.presenter = self;
        _accessory.wantsLayer = YES;
        _accessory.arrow = [[MiraTrayChevron alloc] initWithFrame:NSZeroRect];
        _accessory.arrow.wantsLayer = YES;
        _accessory.arrow.hidden = YES;
        [_accessory addSubview:_accessory.arrow];
    }
    if (_accessory.superview != root) {
        [_accessory removeFromSuperview];
        _accessory.frame = root.bounds;
        [root addSubview:_accessory];
    }
    NSRect slot = NSMakeRect(NSMinX(_sourceIcon.frame), 0, NSWidth(_sourceIcon.frame), NSHeight(_button.bounds));
    _accessory.arrow.frame = [_accessory convertRect:slot fromView:_button];
}
- (void)statusGeometryChanged:(NSNotification *)notification {
    NSWindow *host = _button.window;
    if (!_panel || self.closing || !host.screen) return;
    NSRect anchor = [host convertRectToScreen:[_button convertRect:_button.bounds toView:nil]];
    NSRect frame = MiraPanelFrame(anchor, host.screen.visibleFrame, _panel.frame.size);
    if (!NSEqualRects(frame, _panel.frame)) {
        [_panel setFrameOrigin:frame.origin];
        [_shade setFrameOrigin:NSInsetRect(frame, -32, -32).origin];
    }
    [self installAccessory];
}
- (void)stopMonitoring {
    for (NSString *name in @[NSWindowDidResizeNotification, NSWindowDidMoveNotification]) {
        [NSNotificationCenter.defaultCenter removeObserver:self name:name object:nil];
    }
    if (_localMonitor) [NSEvent removeMonitor:_localMonitor];
    if (_globalMonitor) [NSEvent removeMonitor:_globalMonitor];
    _localMonitor = _globalMonitor = nil;
}
- (void)dealloc {
    [self stopMonitoring];
    if (_contextMonitor) [NSEvent removeMonitor:_contextMonitor];
    [_accessory removeFromSuperview];
    [_bridge orderOut:nil];
    [_panel orderOut:nil];
}
- (void)cancelSession {
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
    if (@available(macOS 27.0, *)) [_statusItem.expandedInterfaceSession cancel];
#endif
}
- (void)reset:(NSNotification *)note {
    [self resetPanelForReopen];
    [self cancelSession];
}
- (void)resetPanelForReopen {
    [self stopMonitoring];
    [_bridge orderOut:nil];
    _bridge = nil;
    [_sourceIcon.layer removeAnimationForKey:@"handoff"];
    _sourceIcon.alphaValue = 1;
    [_accessory.arrow.layer removeAnimationForKey:@"reveal"];
    [_accessory restoreIdle];
    if (_shade) [_panel removeChildWindow:_shade];
    [_shade orderOut:nil];
    _shade = nil;
    _panel.delegate = nil;
    [_panel orderOut:nil];
    _panel = nil;
}
- (void)animateOpening:(BOOL)opening {
    NSView *card = _panel.contentView.subviews.firstObject;
    MiraTrayIcon *icon = (id)_panel.contentView.subviews.lastObject;
    NSRect anchor = [_button.window convertRectToScreen:[_sourceIcon convertRect:_sourceIcon.bounds toView:nil]];
    NSRect target = [_panel convertRectToScreen:icon.frame];
    NSRect source = NSMakeRect(NSMidX(anchor) - 10, NSMidY(anchor) - 10, 20, 20);
    NSString *mode = [_sourceIcon.effectiveAppearance bestMatchFromAppearancesWithNames:
                      @[NSAppearanceNameAqua, NSAppearanceNameDarkAqua]];
    NSImage *trayImage = [mode isEqual:NSAppearanceNameDarkAqua] ? _dark : _light;

    // A temporary click-through window bridges the gap between AppKit's
    // status window and the popover without extending the panel hit area.
    NSRect bounds = NSInsetRect(NSUnionRect(source, target), -3, -3);
    BOOL reversing = _bridge != nil;
    NSPanel *bridge = _bridge;
    if (!bridge) {
        bridge = [[NSPanel alloc] initWithContentRect:bounds styleMask:NSWindowStyleMaskBorderless |
                  NSWindowStyleMaskNonactivatingPanel backing:NSBackingStoreBuffered defer:NO];
        bridge.backgroundColor = NSColor.clearColor;
        bridge.opaque = NO;
        bridge.hasShadow = NO;
        bridge.ignoresMouseEvents = YES;
        bridge.hidesOnDeactivate = NO;
        bridge.level = NSPopUpMenuWindowLevel + 1;
        bridge.collectionBehavior = _panel.collectionBehavior;
        bridge.contentView.wantsLayer = YES;
        CALayer *sprite = [CALayer layer];
        sprite.frame = NSOffsetRect(target, -NSMinX(bounds), -NSMinY(bounds));
        sprite.contentsScale = _button.window.backingScaleFactor;
        sprite.contentsGravity = kCAGravityResizeAspect;
        [bridge.contentView.layer addSublayer:sprite];
        _bridge = bridge;
    }
    CALayer *layer = bridge.contentView.layer.sublayers.lastObject;
    // Both images are rendered by Mira. Crossfade their actual pixel data
    // while moving between independently themed AppKit surfaces.
    id barPixels = (__bridge id)[trayImage CGImageForProposedRect:NULL context:nil hints:nil];
    id cardPixels = (__bridge id)[icon.image CGImageForProposedRect:NULL context:nil hints:nil];
    CABasicAnimation *color = [CABasicAnimation animationWithKeyPath:@"contents"];
    color.fromValue = layer.presentationLayer.contents ?: (opening ? barPixels : cardPixels);
    color.toValue = opening ? cardPixels : barPixels;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    layer.contents = color.toValue;
    [CATransaction commit];
    CATransform3D small = CATransform3DMakeTranslation(NSMidX(source) - NSMidX(target),
                                                       NSMidY(source) - NSMidY(target), 0);
    small = CATransform3DScale(small, NSWidth(source)/NSWidth(target), NSHeight(source)/NSHeight(target), 1);
    // Sample a shallow arc. The same progress drives size and position,
    // with zero velocity at both endpoints. Reverse from the rendered frame.
    CATransform3D start = opening ? small : (layer.presentationLayer ?: layer).transform;
    CATransform3D end = opening ? CATransform3DIdentity : small;
    CAKeyframeAnimation *travel = [CAKeyframeAnimation animationWithKeyPath:@"transform"];
    NSMutableArray *frames = [NSMutableArray arrayWithCapacity:37];
    CGFloat arc = MIN(10, fabs(end.m41 - start.m41) * .08);
    for (NSUInteger i = 0; i <= 36; ++i) {
        CGFloat t = i / 36.;
        CGFloat u = t*t*(6 - 8*t + 3*t*t);
        CGFloat scale = start.m11 + (end.m11 - start.m11)*u;
        CATransform3D frame = CATransform3DMakeScale(scale, scale, 1);
        frame.m41 = start.m41 + (end.m41 - start.m41)*u;
        frame.m42 = start.m42 + (end.m42 - start.m42)*u - 4*arc*u*(1-u);
        [frames addObject:[NSValue valueWithCATransform3D:frame]];
    }
    travel.values = frames;
    travel.duration = opening ? .285 : .25;
    if (reversing) {
        CGFloat fraction = hypot(end.m41-start.m41, end.m42-start.m42) /
                           MAX(1, hypot(small.m41, small.m42));
        travel.duration *= MAX(.4, MIN(1, fraction));
    }
    NSInteger fps = _button.window.screen.maximumFramesPerSecond;
    if (fps > 60) travel.preferredFrameRateRange = CAFrameRateRangeMake(60, fps, fps);
    travel.fillMode = kCAFillModeBoth;
    travel.removedOnCompletion = NO;
    color.duration = travel.duration * .85;
    color.timingFunction = [CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionEaseInEaseOut];
    icon.hidden = NO;
    NSView *landing = opening ? icon : _sourceIcon;
    landing.alphaValue = 1;
    CABasicAnimation *handoff = [CABasicAnimation animationWithKeyPath:@"opacity"];
    handoff.fromValue = @0;
    handoff.toValue = @1;
    // Fade in the stationary image *under* the moving one before retiring
    // the latter. Simultaneous opposite fades dim opaque strokes midway.
    CFTimeInterval now = CACurrentMediaTime();
    handoff.beginTime = now + travel.duration - .028;
    handoff.duration = .03;
    handoff.fillMode = kCAFillModeBackwards;
    [landing.layer addAnimation:handoff forKey:@"handoff"];
    if (!opening) icon.hidden = YES;
    [bridge orderFront:nil];
    __weak MiraTrayPresenter *owner = self;
    [CATransaction begin];
    [CATransaction setCompletionBlock:^{
        if (owner.bridge != bridge || owner.closing == opening) return;
        if (opening) {
            owner.panel.contentView.subviews.lastObject.hidden = NO;
        }
        else owner.sourceIcon.alphaValue = 1;
        [bridge orderOut:nil];
        owner.bridge = nil;
    }];
    [layer addAnimation:travel forKey:@"travel"];
    [layer addAnimation:color forKey:@"outline"];
    handoff.beginTime = now + travel.duration - .004;
    handoff.duration = .036;
    handoff.fromValue = @1;
    handoff.toValue = @0;
    handoff.fillMode = kCAFillModeBoth;
    handoff.removedOnCompletion = NO;
    [layer addAnimation:handoff forKey:@"handoff"];
    [CATransaction commit];

    CABasicAnimation *fade = [CABasicAnimation animationWithKeyPath:@"opacity"];
    fade.fromValue = opening ? @0 : @((card.layer.presentationLayer ?: card.layer).opacity);
    fade.toValue = opening ? @1 : @0;
    fade.fillMode = kCAFillModeBoth;
    fade.removedOnCompletion = opening;
    fade.duration = opening ? .23 : travel.duration + .04;
    if (!opening) {
        // AppKit layer anchors are not necessarily centred. Convert the same
        // screen point into each layer, including the shadow's extra padding.
        NSPoint destination = NSMakePoint(NSMidX(source), NSMidY(source));
        CGFloat scale = .72;
        for (NSView *surface in @[card, _shade.contentView]) {
            CALayer *layer = surface.layer;
            NSPoint windowPoint = [surface.window convertPointFromScreen:destination];
            NSPoint point = [surface convertPoint:windowPoint fromView:nil];
            CGPoint pivot = [surface convertPointToLayer:point];
            CGRect bounds = layer.bounds;
            CGFloat ax = CGRectGetMinX(bounds) + layer.anchorPoint.x * CGRectGetWidth(bounds);
            CGFloat ay = CGRectGetMinY(bounds) + layer.anchorPoint.y * CGRectGetHeight(bounds);
            CATransform3D folded = CATransform3DMakeScale(scale, scale, 1);
            folded.m41 = (pivot.x - ax) * (1 - scale);
            folded.m42 = (pivot.y - ay) * (1 - scale);
            CABasicAnimation *fold = [CABasicAnimation animationWithKeyPath:@"transform"];
            fold.fromValue = [NSValue valueWithCATransform3D:CATransform3DIdentity];
            fold.toValue = [NSValue valueWithCATransform3D:folded];
            fold.duration = fade.duration;
            fold.timingFunction = [CAMediaTimingFunction functionWithControlPoints:.18 :.72 :.25 :1];
            fold.fillMode = kCAFillModeForwards;
            fold.removedOnCompletion = NO;
            if (fps > 60) fold.preferredFrameRateRange = travel.preferredFrameRateRange;
            [layer addAnimation:fold forKey:@"fold"];
        }
        fade.timingFunction = [CAMediaTimingFunction functionWithControlPoints:.28 :.48 :.45 :1];
    }
    [card.layer addAnimation:fade forKey:@"surface"];
    [_shade.contentView.layer addAnimation:fade forKey:@"surface"];
    CALayer *arrow = _accessory.arrow.layer;
    CALayer *current = arrow.presentationLayer ?: arrow;
    CGFloat factor = .76;
    CATransform3D tucked = CATransform3DMakeScale(factor, factor, 1);
    tucked.m41 = (.5 - arrow.anchorPoint.x) * NSWidth(arrow.bounds) * (1 - factor);
    tucked.m42 = (.5 - arrow.anchorPoint.y) * NSHeight(arrow.bounds) * (1 - factor) - 3;
    CABasicAnimation *lift = [CABasicAnimation animationWithKeyPath:@"transform"];
    lift.fromValue = [NSValue valueWithCATransform3D:opening ? tucked : current.transform];
    lift.toValue = [NSValue valueWithCATransform3D:opening ? CATransform3DIdentity : tucked];
    CABasicAnimation *opacity = [CABasicAnimation animationWithKeyPath:@"opacity"];
    opacity.fromValue = opening ? @0 : @(current.opacity);
    opacity.toValue = opening ? @1 : @0;
    CAAnimationGroup *reveal = [CAAnimationGroup animation];
    reveal.animations = @[lift, opacity];
    reveal.beginTime = now + travel.duration * (opening ? .13 : .25);
    reveal.duration = travel.duration * (opening ? .78 : .69);
    reveal.timingFunction = [CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionEaseInEaseOut];
    reveal.fillMode = kCAFillModeBoth;
    reveal.removedOnCompletion = opening;
    if (fps > 60) reveal.preferredFrameRateRange = travel.preferredFrameRateRange;
    [arrow addAnimation:reveal forKey:@"reveal"];
}
- (void)dismiss {
    if (!_panel || _accessory.phase != MiraTrayExpanded) return;
    if (NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion) {
        [self reset:nil];
        return;
    }
    _accessory.phase = MiraTrayClosing;
    [self cancelSession];
    [self stopMonitoring];
    _panel.ignoresMouseEvents = YES;
    __weak MiraTrayPresenter *owner = self;
    NSPanel *old = _panel;
    [CATransaction begin];
    [CATransaction setCompletionBlock:^{
        if (owner.panel == old) [owner reset:nil];
    }];
    [self animateOpening:NO];
    [CATransaction commit];
}
- (BOOL)isStatusEvent:(NSEvent *)event {
    // AppKit forwards clicks in the status window padding to its button.
    // Use the original event position, even if the pointer has since moved.
    NSWindow *host = _button.window;
    if (!host || !event) return NO;
    if (event.window == host) return YES;
    NSPoint point = event.window ? [event.window convertPointToScreen:event.locationInWindow]
                                 : event.locationInWindow;
    return NSPointInRect(point, host.frame);
}
- (void)windowDidResignKey:(NSNotification *)note {
    // AppKit may resign key on mouse-down, before the status button's
    // mouse-up action. Leave that click to the button so it cannot reopen.
    if (note.object != _panel) return;
    NSEvent *event = NSApp.currentEvent;
    // Mouse-down is already classified by the click monitors. Do not toggle
    // again when the status window takes focus during the same gesture.
    if (event.type == NSEventTypeLeftMouseDown || event.type == NSEventTypeRightMouseDown ||
        [self isStatusEvent:event]) return;
    [self dismiss];
}
- (void)choose:(MiraTrayRow *)sender {
    NSMenuItem *item = sender.entry;
    [self dismiss];
    [NSApp sendAction:item.action to:item.target from:item];
}
- (void)monitor {
    for (NSString *name in @[NSWindowDidResizeNotification, NSWindowDidMoveNotification]) {
        [NSNotificationCenter.defaultCenter addObserver:self selector:@selector(statusGeometryChanged:)
            name:name object:_button.window];
    }
    __weak MiraTrayPresenter *owner = self;
    __weak MiraTrayPanel *watched = _panel;
    NSEventMask clicks = NSEventMaskLeftMouseDown | NSEventMaskRightMouseDown | NSEventMaskOtherMouseDown;
    NSTimeInterval openedAt = NSProcessInfo.processInfo.systemUptime;
    _globalMonitor = [NSEvent addGlobalMonitorForEventsMatchingMask:clicks handler:^(NSEvent *e) {
        if (!watched || owner.panel != watched) return;
        // Menu-bar clicks can be delivered through the system menu host.
        if (![owner isStatusEvent:e] || (e.type == NSEventTypeLeftMouseDown && e.timestamp > openedAt)) {
            [owner dismiss];
        }
    }];
    _localMonitor = [NSEvent addLocalMonitorForEventsMatchingMask:clicks | NSEventMaskKeyDown
        handler:^NSEvent *(NSEvent *e) {
            if (!watched || owner.panel != watched) return e;
            if (e.type == NSEventTypeKeyDown) {
                if (e.keyCode == 53) { [owner dismiss]; return nil; }
                if (e.modifierFlags & NSEventModifierFlagCommand) {
                    for (NSMenuItem *entry in owner.menu.itemArray) {
                        if (entry.action && entry.keyEquivalent.length &&
                            [entry.keyEquivalent isEqual:e.charactersIgnoringModifiers] &&
                            (e.modifierFlags & NSEventModifierFlagDeviceIndependentFlagsMask) ==
                                entry.keyEquivalentModifierMask) {
                            [owner reset:nil];
                            [NSApp sendAction:entry.action to:entry.target from:entry];
                            return nil;
                        }
                    }
                }
            } else if (e.window != owner.panel && ![owner isStatusEvent:e]) {
                [owner dismiss];
            }
            return e;
        }];
}
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
- (void)statusItem:(NSStatusItem *)item didBeginExpandedInterfaceSession:(NSStatusItemExpandedInterfaceSession *)session API_AVAILABLE(macos(27.0)) {
    if (self.closing) [self resetPanelForReopen];
    if (![self present]) {
        [session cancel];
        [_menu popUpMenuPositioningItem:nil atLocation:NSZeroPoint inView:item.button];
    }
}
- (void)statusItemDidEndExpandedInterfaceSession:(NSStatusItem *)item animated:(BOOL)animated API_AVAILABLE(macos(27.0)) {
    if (self.closing) return;
    if (animated) [self dismiss]; else [self resetPanelForReopen];
}
#endif
- (void)toggle:(NSStatusBarButton *)sender {
    [self routeButtonEvent:NSApp.currentEvent sender:sender];
}
- (void)routeButtonEvent:(NSEvent *)event sender:(NSStatusBarButton *)sender {
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
    if (@available(macOS 27.0, *)) {
        // Ignore any trailing left-button action even after AppKit clears
        // expandedInterfaceSession. Only the delegate owns this gesture.
        if (_statusItem.expandedInterfaceDelegate && event.type == NSEventTypeLeftMouseUp) return;
    }
#endif
    [self handleClick:event sender:sender];
}
- (void)handleClick:(NSEvent *)event sender:(NSStatusBarButton *)sender {
    // Only suppress a repeated delivery of the same physical mouse-up.
    if (event.type == NSEventTypeLeftMouseUp && event.timestamp > 0) {
        if (_lastMouseUp == event.timestamp) return;
        _lastMouseUp = event.timestamp;
    }
    BOOL nativeMenu = event.type == NSEventTypeRightMouseUp ||
                      (event.modifierFlags & NSEventModifierFlagControl);
    // Each mouse-up toggles, including later clicks in an AppKit multi-click.
    // A closing panel is already logically closed even while it remains visible.
    if (!nativeMenu && _accessory.phase == MiraTrayExpanded) { [self dismiss]; return; }
    [self reset:nil];
    if (nativeMenu || ![self present]) {
        [_menu popUpMenuPositioningItem:nil atLocation:NSMakePoint(0, NSMinY(sender.bounds)) inView:sender];
    }
}
- (BOOL)present {
    NSWindow *host = _button.window;
    if (!host.screen) return NO;
    // Centre the panel on the complete item. The flying icon still uses
    // sourceIcon's own frame, independently of the percentage title.
    NSRect anchor = [host convertRectToScreen:[_button convertRect:_button.bounds toView:nil]];
    NSRect visible = host.screen.visibleFrame;
    CGFloat width = MIN(320, visible.size.width - 12);
    NSUInteger count = 0;
    for (NSMenuItem *item in _menu.itemArray) if (item.tag) ++count;
    NSUInteger columns = width >= 280 && count > 1 ? 2 : 1;
    BOOL metrics = _dpi || _hz;
    CGFloat height = count ? 68 + 96 * ((count + columns - 1) / columns) : 66;
    if (count == 1) height -= 24;
    if (metrics) height += 34;
    NSRect frame = MiraPanelFrame(anchor, visible, NSMakeSize(width, height));
    if (width < 240 || NSMinY(frame) < NSMinY(visible) + 6) return NO;

    BOOL opening = !_panel;
    if (opening) {
        _panel = [[MiraTrayPanel alloc] initWithContentRect:frame
            styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel
            backing:NSBackingStoreBuffered defer:NO];
        _panel.opaque = NO;
        _panel.backgroundColor = NSColor.clearColor;
        // The system glass supplies its own edge lighting. A second window
        // shadow can outline the rectangular backdrop at the corners.
        _panel.hasShadow = NO;
        _panel.level = NSPopUpMenuWindowLevel;
        _panel.collectionBehavior = NSWindowCollectionBehaviorMoveToActiveSpace |
                                    NSWindowCollectionBehaviorFullScreenAuxiliary;
        _panel.hidesOnDeactivate = NO;
        _panel.delegate = self;
        _panel.contentView.wantsLayer = YES;
    }
    [_panel setFrame:frame display:NO];
    NSRect shadowFrame = NSInsetRect(frame, -32, -32);
    if (opening) {
        _shade = [[NSPanel alloc] initWithContentRect:shadowFrame
            styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel
            backing:NSBackingStoreBuffered defer:NO];
        _shade.backgroundColor = NSColor.clearColor;
        _shade.opaque = NO;
        _shade.hasShadow = NO;
        _shade.ignoresMouseEvents = YES;
        _shade.hidesOnDeactivate = NO;
        _shade.collectionBehavior = _panel.collectionBehavior;
        _shade.level = _panel.level;
        _shade.contentView = [[MiraShadowView alloc] initWithFrame:_shade.contentView.bounds];
        _shade.contentView.wantsLayer = YES;
    }
    [_shade setFrame:shadowFrame display:NO];
    _shade.contentView.needsDisplay = YES;
    // Clip the host too: the glass backdrop can otherwise leave a rectangular
    // fringe outside its visible corners in the window shadow.
    CALayer *hostLayer = _panel.contentView.layer;
    hostLayer.cornerRadius = 24;
    hostLayer.cornerCurve = kCACornerCurveContinuous;
    hostLayer.masksToBounds = YES;
    // Keep the material behind the controls. Fading the text or rendering
    // it into the glass itself would also change its contrast.
    NSView *card = [[NSView alloc] initWithFrame:_panel.contentView.bounds];
    card.wantsLayer = YES;
    BOOL hasGlass = NO;
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 260000
    if (@available(macOS 26.0, *)) {
        if (!NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceTransparency) {
            NSGlassEffectView *glass = [[NSGlassEffectView alloc] initWithFrame:card.bounds];
            glass.style = NSGlassEffectViewStyleRegular;
            glass.cornerRadius = 24;
            [card addSubview:glass];
            hasGlass = YES;
        }
    }
#endif
    if (!hasGlass) {
        NSVisualEffectView *blur = [[NSVisualEffectView alloc] initWithFrame:card.bounds];
        blur.material = NSVisualEffectMaterialSidebar;
        blur.blendingMode = NSVisualEffectBlendingModeBehindWindow;
        blur.state = NSVisualEffectStateActive;
        blur.wantsLayer = YES;
        blur.layer.cornerRadius = 24;
        blur.layer.cornerCurve = kCACornerCurveContinuous;
        blur.layer.masksToBounds = YES;
        [card addSubview:blur];
    }
    _panel.contentView.subviews = @[card];

    MiraTrayIcon *icon = [[MiraTrayIcon alloc] initWithFrame:NSMakeRect(15, height - 49, 32, 32)];
    icon.lightIcon = _light;
    icon.darkIcon = _dark;
    icon.imageFrameStyle = NSImageFrameNone;
    icon.imageScaling = NSImageScaleProportionallyUpOrDown;
    icon.wantsLayer = YES;
    [_panel.contentView addSubview:icon];
    [icon refreshImage];
    icon.hidden = _bridge != nil;

    NSRect titleFrame = NSMakeRect(55, height - (_subtitle.length ? 34 : 43), width - 102, 20);
    [card addSubview:[[MiraDeviceName alloc] initWithFrame:titleFrame name:_name]];
    if (_subtitle.length) {
        NSTextField *detail = [NSTextField labelWithString:_subtitle];
        detail.font = [NSFont systemFontOfSize:12];
        detail.textColor = NSColor.secondaryLabelColor;
        detail.frame = NSMakeRect(55, height - 51, width - 102, 17);
        [card addSubview:detail];
    }
    if (metrics) {
        NSMutableArray<NSString *> *values = [NSMutableArray array];
        if (_dpi) [values addObject:[NSString stringWithFormat:@"%u DPI", _dpi]];
        if (_hz) [values addObject:[NSString stringWithFormat:@"%u Hz", _hz]];
        CGFloat slot = (width - 16) / values.count;
        id delegate = nil;
        for (NSMenuItem *action in _menu.itemArray) {
            if ([action.keyEquivalent isEqual:@"o"]) delegate = action.target;
        }
        for (NSUInteger i = 0; i < values.count; ++i) {
            BOOL dpi = i == 0 && _dpi;
            NSString *symbol = dpi ? @"scope" : @"waveform.path.ecg";
            SEL action = NSSelectorFromString(dpi ? @"openDpi:" : @"openPollingRate:");
            NSMenuItem *entry = [[NSMenuItem alloc] initWithTitle:values[i] action:action keyEquivalent:@""];
            entry.target = delegate;
            NSTextField *value = [NSTextField labelWithString:values[i]];
            value.font = [NSFont monospacedDigitSystemFontOfSize:13 weight:NSFontWeightMedium];
            value.textColor = NSColor.secondaryLabelColor;
            CGFloat labelWidth = MIN(ceil(value.intrinsicContentSize.width), slot - 40);
            CGFloat buttonWidth = labelWidth + 40;
            CGFloat left = dpi ? 8 : width - 8 - buttonWidth;
            MiraTrayRow *button = [[MiraTrayRow alloc] initWithFrame:NSMakeRect(left, 5, buttonWidth, 32)];
            button.entry = entry;
            button.bordered = NO;
            CGFloat x = left + 10;
            NSImage *image = [NSImage imageWithSystemSymbolName:symbol accessibilityDescription:nil];
            NSImageView *glyph = [NSImageView imageViewWithImage:image];
            glyph.contentTintColor = NSColor.secondaryLabelColor;
            glyph.frame = NSMakeRect(x, 13, 16, 16);
            glyph.accessibilityElement = NO;
            [card addSubview:glyph];
            value.frame = NSMakeRect(x + 20, 10, labelWidth, 20);
            value.accessibilityElement = NO;
            [card addSubview:value];
            button.title = @"";
            button.accessibilityLabel = values[i];
            button.target = self;
            button.action = @selector(choose:);
            [card addSubview:button];
        }
    }
    CGFloat cellWidth = (width - 16) / columns;
    NSUInteger index = 0;
    for (NSMenuItem *item in _menu.itemArray) {
        if (!item.tag && ![item.keyEquivalent isEqual:@"o"]) continue;
        NSRect rect = NSMakeRect(width - 46, height - 49, 32, 32);
        MiraShadowView *tileShadow = nil;
        if (item.tag) {
            BOOL lastSingle = index + 1 == count && index % columns == 0;
            rect = NSMakeRect(12 + (index % columns)*cellWidth, height - 152 - 96*(index / columns),
                              lastSingle ? width - 24 : cellWidth - 8, 88);
            if (count == 1) {
                rect.origin.y += 24;
                rect.size.height -= 24;
            }

            tileShadow = [[MiraShadowView alloc] initWithFrame:NSInsetRect(rect, -12, -12)];
            tileShadow.tile = YES;
            [card addSubview:tileShadow];
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 260000
            if (@available(macOS 26.0, *)) {
                if (hasGlass) {
                    MiraInsetSurface *inset = [[MiraInsetSurface alloc] initWithFrame:rect];
                    NSGlassEffectView *glass = [[NSGlassEffectView alloc] initWithFrame:inset.bounds];
                    glass.style = NSGlassEffectViewStyleClear;
                    glass.cornerRadius = 16;
                    [inset addSubview:glass];
                    [card addSubview:inset];
                }
            }
#endif
            ++index;
        }
        MiraTrayRow *row = [[MiraTrayRow alloc] initWithFrame:rect];
        row.entry = item;
        row.tileShadow = tileShadow;
        row.bordered = NO;
        row.title = item.tag ? (item.representedObject ?: item.title) : @"";
        row.toolTip = item.title;
        row.accessibilityLabel = item.title;
        if (!item.tag) {
            NSView *disc = nil;
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 260000
            if (@available(macOS 26.0, *)) {
                if (hasGlass) {
                    NSGlassEffectView *glass = [[NSGlassEffectView alloc] initWithFrame:rect];
                    glass.style = NSGlassEffectViewStyleRegular;
                    glass.cornerRadius = NSWidth(rect)/2;
                    disc = glass;
                }
            }
#endif
            if (!disc) {
                disc = [[NSVisualEffectView alloc] initWithFrame:rect];
                disc.wantsLayer = YES;
                disc.layer.cornerRadius = NSWidth(rect)/2;
                disc.layer.masksToBounds = YES;
                disc.layer.backgroundColor = [NSColor.whiteColor colorWithAlphaComponent:.14].CGColor;
            }
            [card addSubview:disc];
            NSImage *arrow = [NSImage imageWithSystemSymbolName:@"arrow.up.right" accessibilityDescription:item.title];
            row.image = [arrow imageWithSymbolConfiguration:
                [NSImageSymbolConfiguration configurationWithPointSize:13 weight:NSFontWeightSemibold]];
            row.contentTintColor = NSColor.labelColor;
            row.imagePosition = NSImageOnly;
        }
        row.alignment = item.tag ? NSTextAlignmentLeft : NSTextAlignmentCenter;
        row.font = [NSFont systemFontOfSize:12 weight:NSFontWeightMedium];
        row.cell.lineBreakMode = NSLineBreakByTruncatingMiddle;
        row.target = self;
        row.action = @selector(choose:);
        [card addSubview:row];
    }
    if (opening) {
        [self installAccessory];
        _accessory.phase = MiraTrayExpanded;
        _sourceIcon.wantsLayer = YES;
        _sourceIcon.alphaValue = 0;
        [_panel makeKeyAndOrderFront:nil];
        [_panel addChildWindow:_shade ordered:NSWindowBelow];
        [self monitor];
        if (!NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion)
            [self animateOpening:YES];
    }
    return YES;
}
@end

static char presenterKey;

// AppKit owns the presenter through the status button. No persistent event taps.
void mira_tray_panel_update(NSStatusItem *item, NSView *source, NSMenu *menu, NSString *name, NSString *subtitle, uint16_t dpi, uint16_t hz,
                            NSImage *light, NSImage *dark) {
    NSStatusBarButton *button = item.button;
    if (!button) { item.menu = menu; return; }
    MiraTrayPresenter *owner = objc_getAssociatedObject(button, &presenterKey);
    if (!owner) {
        owner = [MiraTrayPresenter new];
        objc_setAssociatedObject(button, &presenterKey, owner, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
        owner.button = button;
        owner.statusItem = item;
        owner.sourceIcon = source;
        [owner installAccessory];
        // The host may still be detached during Tauri's first tray update.
        dispatch_async(dispatch_get_main_queue(), ^{ [owner installAccessory]; });
        button.target = owner;
        button.action = @selector(toggle:);
        [button sendActionOn:NSEventMaskLeftMouseUp | NSEventMaskRightMouseUp];
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
        if (@available(macOS 27.0, *)) {
            // AppKit starts the session. Do not reopen on a trailing mouse-up.
            [button sendActionOn:NSEventMaskRightMouseUp];
            item.expandedInterfaceDelegate = (id<NSStatusItemExpandedInterfaceDelegate>)owner;
            __weak MiraTrayPresenter *weakOwner = owner;
            owner.contextMonitor = [NSEvent addLocalMonitorForEventsMatchingMask:
                NSEventMaskRightMouseDown | NSEventMaskLeftMouseDown | NSEventMaskLeftMouseUp
                handler:^NSEvent *(NSEvent *event) {
                MiraTrayPresenter *presenter = weakOwner;
                if (event.type == NSEventTypeLeftMouseUp) {
                    if (!presenter.consumeStatusRelease) return event;
                    presenter.consumeStatusRelease = NO;
                    return nil;
                }
                presenter.consumeStatusRelease = NO;
                if (event.type == NSEventTypeLeftMouseDown &&
                    !(event.modifierFlags & NSEventModifierFlagControl) &&
                    presenter.accessory.phase == MiraTrayExpanded && [presenter isStatusEvent:event]) {
                    // Consume the closing gesture before the status button starts
                    // another tracking loop. AppKit still owns opening and highlight.
                    presenter.consumeStatusRelease = YES;
                    [presenter dismiss];
                    return nil;
                }
                if ((event.type == NSEventTypeRightMouseDown || (event.modifierFlags & NSEventModifierFlagControl))
                    && [presenter isStatusEvent:event]) {
                    [presenter reset:nil];
                    [presenter.menu popUpMenuPositioningItem:nil atLocation:NSZeroPoint inView:presenter.button];
                    return nil;
                }
                return event;
            }];
        }
#endif
        [NSNotificationCenter.defaultCenter addObserver:owner selector:@selector(reset:)
            name:NSApplicationDidChangeScreenParametersNotification object:nil];
        for (NSString *notification in @[NSWorkspaceActiveSpaceDidChangeNotification, NSWorkspaceWillSleepNotification]) {
            [NSWorkspace.sharedWorkspace.notificationCenter addObserver:owner selector:@selector(reset:)
                name:notification object:nil];
        }
    }
    owner.light = light;
    owner.dark = dark;
    if (!menu) {
        MiraTrayIcon *icon = (id)owner.panel.contentView.subviews.lastObject;
        icon.lightIcon = light;
        icon.darkIcon = dark;
        [icon refreshImage];
        return;
    }
    owner.menu = menu;
    owner.name = name.length ? name : @"Mira";
    owner.subtitle = subtitle;
    owner.dpi = dpi;
    owner.hz = hz;
    if (owner.panel && !owner.closing && ![owner present]) [owner reset:nil];
}

// Store the tooltip on the presenter so an open arrow hides it and a later
// Rust-side tooltip refresh still lands once the status icon returns.
void mira_tray_set_tooltip(NSStatusItem *item, NSString *tooltip) {
    NSStatusBarButton *button = item.button;
    if (!button) return;
    MiraTrayPresenter *owner = objc_getAssociatedObject(button, &presenterKey);
    if (!owner) { button.toolTip = tooltip; return; }
    owner.tooltipText = tooltip;
    [owner refreshTooltip];
}
