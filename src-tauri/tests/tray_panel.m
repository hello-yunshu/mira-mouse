// SPDX-License-Identifier: AGPL-3.0-or-later
// Run in a macOS desktop session from the repository root:
// clang -fobjc-arc -framework AppKit -framework QuartzCore src-tauri/tests/tray_panel.m -o /tmp/tray-panel-test && /tmp/tray-panel-test
#import "../src/tray/panel.m"
#include <assert.h>

int main(void) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        NSRect second = NSMakeRect(-1440, -300, 1440, 880);
        for (int x = -1440; x <= -28; x += 4) {
            NSRect frame = MiraPanelFrame(NSMakeRect(x, 580, 28, 22), second, NSMakeSize(306, 292));
            assert(NSContainsRect(second, frame));
            assert(NSMaxY(frame) == 575);
        }

        NSStatusItem *item = [NSStatusBar.systemStatusBar statusItemWithLength:22];
        NSMenu *menu = [NSMenu new];
        menu.autoenablesItems = NO;
        NSMenuItem *battery = [menu addItemWithTitle:@"Mouse battery: 0%" action:@selector(description) keyEquivalent:@""];
        battery.tag = -1;
        [menu addItem:NSMenuItem.separatorItem];
        [menu addItemWithTitle:@"Open Mira" action:@selector(description) keyEquivalent:@"o"];
        NSImage *image = [NSImage imageWithSystemSymbolName:@"computermouse" accessibilityDescription:nil];
        NSView *source = [[NSView alloc] initWithFrame:item.button.bounds];
        [item.button addSubview:source];
        mira_tray_panel_update(item, source, menu, @"Mira", @"USB", 1850, 1000, image, image);
        MiraTrayPresenter *owner = item.button.target;
        assert([owner isKindOfClass:MiraTrayPresenter.class]);
        mira_tray_set_tooltip(item, @"Mira 已连接");
        assert([item.button.toolTip isEqual:@"Mira 已连接"]);
        // The status bar attaches its window asynchronously.
        for (int i = 0; i < 100 && (!item.button.window.screen || NSMinY(item.button.window.frame) < NSMaxY(item.button.window.screen.visibleFrame) - 5); ++i) {
            [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:.02]];
        }
        for (NSInteger count = 1; count <= 15; count++) {
            NSEvent *click = [NSEvent mouseEventWithType:NSEventTypeLeftMouseUp location:NSZeroPoint
                modifierFlags:0 timestamp:0 windowNumber:item.button.window.windowNumber
                context:nil eventNumber:count clickCount:count pressure:0];
            [owner handleClick:click sender:item.button];
            BOOL expectedOpen = (count % 2) == 1;
            assert((owner.panel.visible && !owner.closing) == expectedOpen);
            // Open panel shows a collapse arrow instead of the mouse icon,
            // so the status tooltip must stay hidden until the panel closes.
            assert((expectedOpen || owner.closing) ? item.button.toolTip == nil
                                                   : [item.button.toolTip isEqual:@"Mira 已连接"]);
            [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:count % 3 == 0 ? .08 : .025]];
        }
        // Old close completions must not tear down the last open panel.
        [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:.4]];
        assert(owner.panel.visible && owner.accessory.arrow && source.alphaValue == 0);
        assert(!owner.bridge && !owner.closing);
        NSRect slot = NSMakeRect(55, 10, 180, 20);
        MiraDeviceName *shortName = [[MiraDeviceName alloc] initWithFrame:slot name:@"Mira"];
        [shortName mouseEntered:[NSEvent new]];
        assert(shortName.overflow <= 0 && ![shortName.label.layer animationForKey:@"nameSlide"]);
        MiraDeviceName *longName = [[MiraDeviceName alloc] initWithFrame:slot
            name:@"AM INFINITY MOUSE .100 Special Edition 无线鼠标"];
        [owner.panel.contentView addSubview:longName];
        assert(longName.overflow > 0 && longName.layer.masksToBounds && longName.label.usesSingleLineMode);
        [longName mouseEntered:[NSEvent new]];
        if (NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion) {
            assert(longName.label.toolTip.length);
        } else {
            CAKeyframeAnimation *slide = (id)[longName.label.layer animationForKey:@"nameSlide"];
            assert(slide.autoreverses && [slide.values.lastObject doubleValue] == -longName.overflow);
            assert(NSWidth(longName.label.frame) > NSWidth(slot));
        }
        [longName mouseExited:[NSEvent new]];
        assert(NSEqualRects(longName.label.frame, longName.bounds));
        assert(![longName.label.layer animationForKey:@"nameSlide"]);
        [owner reset:nil];
        assert([item.button.toolTip isEqual:@"Mira 已连接"]);
        source.frame = NSMakeRect(0, 0, 22, NSHeight(item.button.bounds));
        assert([owner present]);
        assert(item.button.toolTip == nil);
        // A tooltip refresh from Rust while expanded must not attach it to the arrow.
        mira_tray_set_tooltip(item, @"Mira 已连接 · 65%");
        assert(item.button.toolTip == nil);
        assert(NSWidth(owner.accessory.arrow.frame) == 22);
        assert(NSHeight(owner.accessory.arrow.frame) == NSHeight(item.button.bounds));
        assert([owner.accessory.arrow hitTest:NSMakePoint(1, 10)] == nil);
        if (!NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion) {
            CAAnimationGroup *reveal = (id)[owner.accessory.arrow.layer animationForKey:@"reveal"];
            assert(reveal.animations.count == 2 && reveal.duration > .2);
        }
        assert(NSContainsRect(item.button.window.screen.visibleFrame, owner.panel.frame));
        assert(NSHeight(owner.panel.frame) == 174);
        assert(!owner.panel.hasShadow);
        assert(owner.shade.ignoresMouseEvents && owner.shade.parentWindow == owner.panel);
        assert(NSEqualRects(NSInsetRect(owner.shade.frame, 32, 32), owner.panel.frame));
        assert(owner.panel.contentView.layer.masksToBounds);
        assert(owner.panel.contentView.layer.cornerRadius == 24);
        assert(NSEqualSizes(owner.panel.contentView.subviews.lastObject.frame.size, NSMakeSize(32, 32)));
        NSMenuItem *receiver = battery.copy;
        [menu addItem:receiver];
        mira_tray_panel_update(item, source, menu, @"Mira", @"USB", 1850, 1000, image, image);
        assert(NSHeight(owner.panel.frame) == 198);
        int tiles = 0, actions = 0;
        NSMutableArray *labels = [NSMutableArray array];
        for (NSView *view in owner.panel.contentView.subviews.firstObject.subviews) {
            if ([view isKindOfClass:MiraTrayRow.class]) {
                MiraTrayRow *row = (id)view;
                if (row.entry.tag) {
                    assert(row.tileShadow.tile);
                    row.inside = YES;
                    assert(row.tileShadow.hovered);
                    row.inside = NO;
                    ++tiles;
                } else {
                    assert(row.action == @selector(choose:));
                    if (row.entry.keyEquivalent.length) ++actions;
                    else {
                        assert([row.accessibilityLabel isEqual:row.entry.title]);
                        NSArray *views = row.superview.subviews;
                        NSUInteger index = [views indexOfObject:row];
                        NSView *glyph = views[index - 2], *value = views[index - 1];
                        assert(NSMinY(glyph.frame) == 13 && NSMinY(value.frame) == 10);
                        assert(NSMinX(value.frame) == NSMaxX(glyph.frame) + 4);
                        assert(NSMinX(glyph.frame) == NSMinX(row.frame) + 10);
                        assert(NSMaxX(value.frame) == NSMaxX(row.frame) - 10);
                        assert(!NSPointInRect(NSMakePoint(NSMidX(row.superview.bounds), 21), row.frame));
                        assert(row.entry.action == NSSelectorFromString([row.entry.title hasSuffix:@"DPI"] ? @"openDpi:" : @"openPollingRate:"));
                    }
                }
            }
            if ([view isKindOfClass:NSTextField.class]) [labels addObject:((NSTextField *)view).stringValue];
        }
        assert(tiles == 2 && actions == 1);
        assert([labels containsObject:@"1850 DPI"] && [labels containsObject:@"1000 Hz"]);
        mira_tray_panel_update(item, source, menu, @"Mira", @"USB", 0, 0, image, image);
        assert(NSHeight(owner.panel.frame) == 164);
        [menu removeItem:receiver];
        mira_tray_panel_update(item, source, menu, @"Mira", @"USB", 0, 0, image, image);
        assert(NSHeight(owner.panel.frame) == 140);
        // Wired devices may expose controls without reporting any batteries.
        [menu removeItem:battery];
        for (int mask = 0; mask < 4; ++mask) {
            mira_tray_panel_update(item, source, menu, @"Mira", @"USB", mask & 1 ? 800 : 0,
                mask & 2 ? 1000 : 0, image, image);
            assert(NSHeight(owner.panel.frame) == (mask ? 100 : 66));
            int found = 0;
            for (NSView *view in owner.panel.contentView.subviews.firstObject.subviews) {
                if (![view isKindOfClass:MiraTrayRow.class]) continue;
                MiraTrayRow *row = (id)view;
                if (row.entry.action == NSSelectorFromString(@"openDpi:")) found |= 1;
                if (row.entry.action == NSSelectorFromString(@"openPollingRate:")) found |= 2;
            }
            assert(found == mask);
        }
        [menu insertItem:battery atIndex:0];
        mira_tray_panel_update(item, source, menu, @"Mira", @"USB", 0, 0, image, image);
        NSView *before = owner.panel.contentView.subviews.firstObject;
        mira_tray_panel_update(item, source, nil, @"Mira", @"USB", 1850, 1000, image, image);
        assert(before == owner.panel.contentView.subviews.firstObject);
        [owner dismiss];
        [owner reset:nil];
        assert([owner present]);
        [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:.35]];
        assert(owner.panel.visible);
        assert(!owner.bridge && !owner.panel.contentView.subviews.lastObject.hidden);
        NSEvent *single = [NSEvent mouseEventWithType:NSEventTypeLeftMouseUp location:NSZeroPoint
            modifierFlags:0 timestamp:0 windowNumber:item.button.window.windowNumber
            context:nil eventNumber:3 clickCount:1 pressure:0];
        [owner handleClick:single sender:item.button];
        if (!NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion) {
            CALayer *card = owner.panel.contentView.subviews.firstObject.layer;
            CABasicAnimation *fold = (id)[card animationForKey:@"fold"];
            CABasicAnimation *shadow = (id)[owner.shade.contentView.layer animationForKey:@"fold"];
            assert(fold && shadow && fold.duration == shadow.duration);
            CATransform3D end = [fold.toValue CATransform3DValue];
            assert(end.m11 < 1 && end.m22 == end.m11);
            NSRect anchor = [source.window convertRectToScreen:[source convertRect:source.bounds toView:nil]];
            [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:.09]];
            NSRect mid = card.presentationLayer.frame;
            NSRect initial = card.frame;
            CGFloat ratio = NSWidth(mid) / NSWidth(initial);
            assert(ratio < 1 && ratio >= end.m11 - .001);
            CGFloat dx = NSMidX(anchor) - NSMidX(owner.panel.frame);
            CGFloat dy = NSMidY(anchor) - NSMidY(owner.panel.frame);
            assert(fabs(NSMidX(mid) - NSMidX(initial) - dx*(1-ratio)) < 1);
            assert(fabs(NSMidY(mid) - NSMidY(initial) - dy*(1-ratio)) < 1);
            assert(NSMaxY(mid) > NSMaxY(initial) && NSMinY(mid) > NSMinY(initial));
            CATransform3D shadowEnd = [shadow.toValue CATransform3DValue];
            assert(fabs(shadowEnd.m41 - end.m41 - 32*(1-end.m11)) < .01);
            assert(fabs(shadowEnd.m42 - end.m42 - 32*(1-end.m22)) < .01);
        }
        [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:.35]];
        assert(!owner.shade && !owner.bridge && !owner.panel && !owner.localMonitor && !owner.globalMonitor);
        assert(owner.accessory.arrow.hidden && source.alphaValue == 1);
        // Losing key before mouse-up must not turn a close into a new open.
        assert([owner present]);
        NSRect hostFrame = item.button.window.frame;
        for (int side = 0; side < 2; ++side) {
            NSPoint point = NSMakePoint(side ? NSMaxX(hostFrame)-1 : NSMinX(hostFrame)+1, NSMidY(hostFrame));
            NSEvent *edge = [NSEvent mouseEventWithType:NSEventTypeLeftMouseDown location:point
                modifierFlags:0 timestamp:1 windowNumber:0 context:nil eventNumber:41 clickCount:1 pressure:1];
            assert([owner isStatusEvent:edge]);
        }
        assert(owner.accessory.phase == MiraTrayExpanded);
        [owner handleClick:single sender:item.button];
        assert(!owner.panel || owner.closing);
        [owner reset:nil];
        NSEvent *up = [NSEvent mouseEventWithType:NSEventTypeLeftMouseUp location:NSZeroPoint
            modifierFlags:0 timestamp:2 windowNumber:item.button.window.windowNumber
            context:nil eventNumber:42 clickCount:1 pressure:0];
        [owner handleClick:up sender:item.button];
        [owner handleClick:up sender:item.button];
        assert(owner.panel.visible && !owner.closing && owner.accessory.window == item.button.window);
        MiraTrayAccessory *selection = owner.accessory;
        assert(NSWidth(selection.bounds) >= NSWidth(item.button.bounds));
        assert([selection hitTest:NSMakePoint(5, 5)] == nil);
        NSButtonCell *cell = (NSButtonCell *)item.button.cell;
        NSCellStyleMask nativeHighlight = cell.highlightsBy;
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
        if (@available(macOS 27.0, *)) assert((id)item.expandedInterfaceDelegate == owner);
#endif
        assert(NSEqualRects(selection.frame, item.button.window.contentView.bounds));
        assert(selection.subviews.count == 1 && selection.subviews.firstObject == selection.arrow);
        [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:.4]];
        for (int hover = 0; hover <= 1; ++hover) {
            if (hover) [selection mouseEntered:up]; else [selection mouseExited:up];
            assert(selection.phase == MiraTrayExpanded);
            NSView *root = selection;
            NSBitmapImageRep *rep = [root bitmapImageRepForCachingDisplayInRect:root.bounds];
            [root cacheDisplayInRect:root.bounds toBitmapImageRep:rep];
            for (NSInteger side = 1; side <= 3; side += 2) {
                CGFloat alpha = [rep colorAtX:rep.pixelsWide*side/4 y:rep.pixelsHigh/2].alphaComponent;
                NSLog(@"hover=%d side=%ld backdrop alpha=%.3f",hover,(long)side,alpha);
                assert(alpha == 0);
            }
        }
        [owner reset:nil];
        assert([item.button.toolTip isEqual:@"Mira 已连接 · 65%"]);
        assert(owner.accessory == selection && selection.superview);
        assert(cell.highlightsBy == nativeHighlight);
        assert(selection.arrow.hidden);
        [selection mouseEntered:up];
        assert(selection.phase == MiraTrayHover && selection.arrow.hidden);
        [selection mouseExited:up];
        assert(selection.phase == MiraTrayIdle && selection.arrow.hidden);
        assert([owner present]);
        assert(owner.accessory == selection && !selection.arrow.hidden);
        NSPanel *previous = owner.panel;
        [owner dismiss];
        [owner handleClick:single sender:item.button];
        [owner windowDidResignKey:[NSNotification notificationWithName:NSWindowDidResignKeyNotification object:previous]];
        [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:.4]];
        assert(owner.panel != previous && owner.panel.visible && owner.accessory.phase == MiraTrayExpanded);
        assert(owner.localMonitor && owner.globalMonitor);
        [owner reset:nil];
        assert([item.button.toolTip isEqual:@"Mira 已连接 · 65%"]);
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
        if (@available(macOS 27.0, *)) {
            // Exercise real status bar layout, including a live title-width change.
            item.button.image = [[NSImage alloc] initWithSize:NSMakeSize(22, 20)];
            item.button.imagePosition = NSImageLeft;
            item.button.imageHugsTitle = NO;
            item.button.alignment = NSTextAlignmentRight;
            for (NSString *title in @[@"", @"96%", @"鼠标 96% · 接收器 100%"]) {
                item.button.title = title;
                item.length = title.length ? 30 + item.button.attributedTitle.size.width : 22;
                [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:.35]];
                assert([owner present]);
                NSWindow *window = item.button.window;
                NSRect bounds = [window convertRectToScreen:[item.button convertRect:item.button.bounds toView:nil]];
                NSRect visible = window.screen.visibleFrame;
                CGFloat center = MIN(MAX(NSMidX(bounds), NSMinX(visible)+166), NSMaxX(visible)-166);
                NSLog(@"title=%@ width=%.1f center error=%.2f", title, NSWidth(bounds), NSMidX(owner.panel.frame)-center);
                assert(fabs(NSMidX(owner.panel.frame)-center) <= .5);
                assert([title isEqual:item.button.title]);
                assert(NSEqualRects([source convertRect:source.bounds toView:nil],
                    [owner.accessory.arrow convertRect:owner.accessory.arrow.bounds toView:nil]));
                if (title.length) {
                    NSPoint point = [item.button convertPoint:NSMakePoint(NSWidth(bounds)-10, 11) toView:nil];
                    for (NSNumber *type in @[@(NSEventTypeLeftMouseDown), @(NSEventTypeLeftMouseUp)]) {
                        [NSApp sendEvent:[NSEvent mouseEventWithType:type.integerValue location:point
                            modifierFlags:0 timestamp:NSProcessInfo.processInfo.systemUptime
                            windowNumber:window.windowNumber context:nil eventNumber:70 clickCount:1 pressure:1]];
                    }
                    [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:.4]];
                    assert(!owner.panel && [item.button.title isEqual:title]);
                } else [owner reset:nil];
            }
            assert([owner present]);
            item.button.title = @"100%";
            item.length = 30 + item.button.attributedTitle.size.width;
            [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:.45]];
            NSWindow *host = item.button.window;
            NSRect buttonRect = [host convertRectToScreen:[item.button convertRect:item.button.bounds toView:nil]];
            NSRect expectedFrame = MiraPanelFrame(buttonRect, host.screen.visibleFrame, owner.panel.frame.size);
            assert(NSEqualRects(owner.panel.frame, expectedFrame));
            assert(NSEqualRects(NSInsetRect(owner.shade.frame, 32, 32), expectedFrame));
            [owner reset:nil];
            // Dispatch both edges through AppKit's actual local event monitors.
            for (int edge = 0; edge < 3; ++edge) {
                assert([owner present]);
                NSWindow *host = item.button.window;
                CGFloat x = edge == 0 ? 1 : edge == 1 ? NSMidX(host.contentView.bounds) : NSWidth(host.frame)-1;
                NSPoint location = NSMakePoint(x, NSMidY(host.contentView.bounds));
                for (NSNumber *type in @[@(NSEventTypeLeftMouseDown), @(NSEventTypeLeftMouseUp)]) {
                    NSEvent *click = [NSEvent mouseEventWithType:type.integerValue location:location
                        modifierFlags:0 timestamp:NSProcessInfo.processInfo.systemUptime
                        windowNumber:host.windowNumber context:nil eventNumber:80+edge clickCount:1 pressure:1];
                    [NSApp postEvent:click atStart:NO];
                }
                NSEvent *queued;
                while ((queued = [NSApp nextEventMatchingMask:NSEventMaskLeftMouseDown | NSEventMaskLeftMouseUp
                    untilDate:NSDate.distantPast inMode:NSDefaultRunLoopMode dequeue:YES])) {
                    [NSApp sendEvent:queued];
                }
                [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:.4]];
                assert(!owner.panel && owner.accessory.arrow.hidden);
            }
            // Simulate delegate delivery followed by the same gesture's
            // trailing button action, including a reopen during animation.
            for (int i = 0; i < 3; ++i) {
                [owner statusItem:item didBeginExpandedInterfaceSession:nil];
                [owner routeButtonEvent:up sender:item.button];
                assert(owner.panel.visible && !owner.closing);
                [owner statusItemDidEndExpandedInterfaceSession:item animated:i != 0];
                [owner routeButtonEvent:single sender:item.button];
                assert(!owner.panel || owner.closing);
            }
            [[NSRunLoop currentRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:.4]];
            assert(!owner.panel && !owner.shade && !owner.bridge && owner.accessory.arrow.hidden);
        }
#endif
        for (int i = 0; i < 100; i++) [menu addItem:battery.copy];
        assert(![owner present]);
        [NSStatusBar.systemStatusBar removeStatusItem:item];
    }
}
