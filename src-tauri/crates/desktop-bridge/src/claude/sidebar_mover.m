// Move a newly imported Claude Desktop session into a requested manual sidebar
// section through macOS Accessibility, restricted to the target session's
// web area so other sessions are never touched.
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>

static id smAttribute(AXUIElementRef element, CFStringRef key) {
    if (!element) return nil;
    CFTypeRef value = NULL;
    return AXUIElementCopyAttributeValue(element, key, &value) == kAXErrorSuccess
        ? CFBridgingRelease(value) : nil;
}

static BOOL smRoleIs(AXUIElementRef element, NSString *role) {
    return [smAttribute(element, kAXRoleAttribute) isEqual:role];
}

static NSArray *smMatches(NSArray *roots, BOOL (^predicate)(AXUIElementRef)) {
    NSMutableArray *queue = [roots mutableCopy];
    NSMutableArray *found = [NSMutableArray array];
    for (NSUInteger i = 0; i < queue.count && i < 6500; i++) {
        AXUIElementRef element = (__bridge AXUIElementRef)queue[i];
        NSString *role = smAttribute(element, kAXRoleAttribute);
        if (i > 0 && ([role isEqual:@"AXApplication"] || [role isEqual:@"AXMenuBar"] || [role isEqual:@"AXMenuBarItem"])) {
            continue;
        }
        if (predicate(element)) [found addObject:queue[i]];
        NSArray *children = smAttribute(element, kAXChildrenAttribute);
        if (children) [queue addObjectsFromArray:children];
    }
    return found;
}

static id smTargetPage(AXUIElementRef app, NSString *path) {
    BOOL (^matchPath)(NSURL *) = ^BOOL(NSURL *url) {
        return [url.scheme isEqual:@"app"] && [url.host isEqual:@"localhost"] && [url.path isEqual:path];
    };
    id focused = smAttribute(app, kAXFocusedWindowAttribute);
    NSMutableArray *windows = [NSMutableArray array];
    if (focused && smRoleIs((__bridge AXUIElementRef)focused, @"AXWindow")) [windows addObject:focused];
    for (id obj in smAttribute(app, kAXWindowsAttribute) ?: @[]) {
        if (!smRoleIs((__bridge AXUIElementRef)obj, @"AXWindow")) continue;
        if (focused && CFEqual((__bridge CFTypeRef)obj, (__bridge CFTypeRef)focused)) continue;
        [windows addObject:obj];
    }
    for (id win in windows) {
        NSArray *pages = smMatches(@[win], ^BOOL(AXUIElementRef element) {
            if (!smRoleIs(element, @"AXWebArea")) return NO;
            NSURL *url = smAttribute(element, kAXURLAttribute);
            return [url isKindOfClass:[NSURL class]] && matchPath(url);
        });
        if (pages.count == 1) return pages.firstObject;
    }
    return nil;
}

static NSString *smLabel(AXUIElementRef element) {
    NSString *title = smAttribute(element, kAXTitleAttribute);
    if ([title isKindOfClass:[NSString class]] && title.length > 0) return title;
    NSString *desc = smAttribute(element, kAXDescriptionAttribute);
    return [desc isKindOfClass:[NSString class]] ? desc : @"";
}

static BOOL smMatchesMoreOptions(AXUIElementRef element, NSString *sessionTitle) {
    if (!smRoleIs(element, @"AXPopUpButton")) return NO;
    if (![smAttribute(element, kAXEnabledAttribute) boolValue]) return NO;
    NSString *label = smLabel(element);
    if (label.length == 0 || sessionTitle.length == 0) return NO;
    NSArray *prefixes = @[
        @"More options for ", @"Plus d’options pour ", @"Weitere Optionen für ",
        @"Más opciones para ", @"Altre opzioni per ", @"Mais opções para ",
        @"Opsi lainnya untuk ", @"更多选项：", @"更多选项 "
    ];
    for (NSString *prefix in prefixes) {
        if ([label isEqual:[prefix stringByAppendingString:sessionTitle]]) return YES;
    }
    NSArray *suffixes = @[@"のその他のオプション", @"에 대한 더 많은 옵션", @" के लिए अधिक विकल्प"];
    for (NSString *suffix in suffixes) {
        if ([label isEqual:[sessionTitle stringByAppendingString:suffix]]) return YES;
    }
    return NO;
}

static BOOL smIsMoveToSection(AXUIElementRef element) {
    if (!smRoleIs(element, @"AXMenuItem")) return NO;
    if (![smAttribute(element, kAXEnabledAttribute) boolValue]) return NO;
    NSString *label = smLabel(element);
    NSArray *titles = @[
        @"Move to section", @"Déplacer vers une section", @"In Abschnitt verschieben",
        @"Mover a la sección", @"Mover a sección", @"Mover para a seção",
        @"Pindahkan ke bagian", @"Sposta nella sezione", @"सेक्शन में ले जाएं",
        @"セクションに移動", @"섹션으로 이동", @"移动到分组", @"移至分组", @"移至分区"
    ];
    return [titles containsObject:label];
}

static BOOL smIsTargetSection(AXUIElementRef element, NSString *sectionName) {
    if (!smRoleIs(element, @"AXMenuItem")) return NO;
    if (![smAttribute(element, kAXEnabledAttribute) boolValue]) return NO;
    NSString *label = smLabel(element);
    if ([label isEqual:sectionName]) return YES;
    return [label hasPrefix:[sectionName stringByAppendingString:@" "]] ||
           [label hasPrefix:[sectionName stringByAppendingString:@"\n"]];
}

static id smFindMenuItem(AXUIElementRef app, NSString *path, BOOL (^predicate)(AXUIElementRef), NSUInteger polls) {
    for (NSUInteger i = 0; i < polls; i++) {
        @autoreleasepool {
            id page = smTargetPage(app, path);
            if (!page) return nil;
            NSArray *items = smMatches(@[page], predicate);
            if (items.count == 1) return items.firstObject;
        }
        [NSThread sleepForTimeInterval:0.08];
    }
    return nil;
}

static BOOL smTryTrigger(AXUIElementRef app, NSString *path, id trigger, NSString *sectionName) {
    if (AXUIElementPerformAction((__bridge AXUIElementRef)trigger, kAXPressAction) != kAXErrorSuccess) {
        return NO;
    }
    id moveItem = smFindMenuItem(app, path, ^BOOL(AXUIElementRef e) {
        return smIsMoveToSection(e);
    }, 10);
    if (!moveItem) {
        // Close the opened menu cleanly before falling back to another trigger.
        AXUIElementPerformAction((__bridge AXUIElementRef)trigger, kAXPressAction);
        [NSThread sleepForTimeInterval:0.08];
        return NO;
    }
    AXUIElementRef moveRef = (__bridge AXUIElementRef)moveItem;
    AXUIElementSetAttributeValue(moveRef, kAXFocusedAttribute, kCFBooleanTrue);
    AXUIElementPerformAction(moveRef, kAXPressAction);
    id targetItem = smFindMenuItem(app, path, ^BOOL(AXUIElementRef e) {
        return smIsTargetSection(e, sectionName);
    }, 12);
    if (!targetItem) {
        AXUIElementPerformAction(moveRef, kAXShowMenuAction);
        targetItem = smFindMenuItem(app, path, ^BOOL(AXUIElementRef e) {
            return smIsTargetSection(e, sectionName);
        }, 8);
    }
    if (!targetItem) {
        AXUIElementPerformAction((__bridge AXUIElementRef)trigger, kAXPressAction);
        return NO;
    }
    return AXUIElementPerformAction((__bridge AXUIElementRef)targetItem, kAXPressAction) == kAXErrorSuccess;
}

int clawkit_claude_ax_trusted(void) {
    @autoreleasepool {
        return AXIsProcessTrusted() ? 1 : 0;
    }
}

int clawkit_claude_move_to_section(const char *sessionId, const char *sessionTitle, const char *sectionName) {
    @autoreleasepool {
        if (!AXIsProcessTrusted()) return 1;
        if (!sessionId || !sessionTitle || !sectionName) return 3;
        NSString *sid = [NSString stringWithUTF8String:sessionId];
        NSString *title = [NSString stringWithUTF8String:sessionTitle];
        NSString *section = [NSString stringWithUTF8String:sectionName];
        if (sid.length == 0 || title.length == 0 || section.length == 0) return 3;
        NSArray *apps = [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.anthropic.claudefordesktop"];
        if (apps.count != 1) return 2;
        AXUIElementRef app = AXUIElementCreateApplication([apps.firstObject processIdentifier]);
        AXUIElementSetMessagingTimeout(app, 0.5);
        NSString *path = [@"/epitaxy/" stringByAppendingString:sid];
        int code = 2;
        for (NSUInteger attempt = 0; attempt < 16; attempt++) {
            id page = smTargetPage(app, path);
            if (!page) {
                [NSThread sleepForTimeInterval:0.09];
                continue;
            }
            NSArray *triggers = smMatches(@[page], ^BOOL(AXUIElementRef e) {
                return smMatchesMoreOptions(e, title);
            });
            if (triggers.count == 0) {
                code = 3;
                [NSThread sleepForTimeInterval:0.09];
                continue;
            }
            // Prefer the last match (active session header menu, visible even with collapsed sidebar),
            // then fall back to the first match (sidebar session row menu).
            NSMutableArray *order = [NSMutableArray array];
            [order addObject:triggers.lastObject];
            if (triggers.count > 1) [order addObject:triggers.firstObject];
            BOOL moved = NO;
            for (id trigger in order) {
                if (smTryTrigger(app, path, trigger, section)) {
                    moved = YES;
                    break;
                }
            }
            code = moved ? 0 : 3;
            if (moved) break;
            [NSThread sleepForTimeInterval:0.1];
        }
        CFRelease(app);
        return code;
    }
}
