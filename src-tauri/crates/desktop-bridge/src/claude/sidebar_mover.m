// Move a newly imported Claude Desktop session into a requested manual sidebar
// section through macOS Accessibility, restricted to the target session's
// web area so other sessions are never touched.
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreGraphics/CoreGraphics.h>

static BOOL smScreenIsLocked(void) {
    NSDictionary *session = CFBridgingRelease(CGSessionCopyCurrentDictionary());
    if ([session isKindOfClass:[NSDictionary class]]) {
        id locked = session[@"CGSSessionScreenIsLocked"];
        if ([locked respondsToSelector:@selector(boolValue)] && [locked boolValue]) return YES;
        id onConsole = session[@"kCGSSessionOnConsoleKey"];
        if ([onConsole respondsToSelector:@selector(boolValue)] && ![onConsole boolValue]) return YES;
    }
    NSString *frontBundle = NSWorkspace.sharedWorkspace.frontmostApplication.bundleIdentifier;
    return [frontBundle isEqual:@"com.apple.loginwindow"] ||
           [frontBundle isEqual:@"com.apple.ScreenSaver.Engine"];
}

static id smAttribute(AXUIElementRef element, CFStringRef key) {
    if (!element) return nil;
    CFTypeRef value = NULL;
    return AXUIElementCopyAttributeValue(element, key, &value) == kAXErrorSuccess
        ? CFBridgingRelease(value) : nil;
}

static BOOL smCanInteract(void) {
    return !smScreenIsLocked() && [NSWorkspace.sharedWorkspace.frontmostApplication.bundleIdentifier isEqual:@"com.anthropic.claudefordesktop"];
}

static AXError smAction(AXUIElementRef e, CFStringRef action) {
    return smCanInteract() ? AXUIElementPerformAction(e, action) : kAXErrorCannotComplete;
}

static NSString *smNormalize(NSString *s) {
    return [[[s componentsSeparatedByCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]]
        filteredArrayUsingPredicate:[NSPredicate predicateWithFormat:@"length > 0"]] componentsJoinedByString:@" "];
}

static BOOL smRoleIs(AXUIElementRef element, NSString *role) {
    return [smAttribute(element, kAXRoleAttribute) isEqual:role];
}

static NSString *smLabel(AXUIElementRef element) {
    NSString *title = smAttribute(element, kAXTitleAttribute);
    if ([title isKindOfClass:[NSString class]] && title.length > 0) return title;
    NSString *desc = smAttribute(element, kAXDescriptionAttribute);
    return [desc isKindOfClass:[NSString class]] ? desc : @"";
}

static NSArray *smMatches(NSArray *roots, BOOL (^predicate)(AXUIElementRef)) {
    NSMutableArray *queue = [roots mutableCopy];
    NSMutableArray *found = [NSMutableArray array];
    for (NSUInteger i = 0; i < queue.count && i < 20000; i++) {
        AXUIElementRef element = (__bridge AXUIElementRef)queue[i];
        NSString *role = smAttribute(element, kAXRoleAttribute);
        if (i > 0 && ([role isEqual:@"AXApplication"] || [role isEqual:@"AXMenuBar"] || [role isEqual:@"AXMenuBarItem"])) {
            continue;
        }
        if (predicate(element)) [found addObject:queue[i]];
        if ([role isEqual:@"AXStaticText"] || [role isEqual:@"AXImage"]) continue;
        NSArray *children = smAttribute(element, kAXChildrenAttribute);
        if (children) [queue addObjectsFromArray:children];
    }
    return found;
}

static void smEnableElectronAccessibility(AXUIElementRef app) {
    if (!app) return;
    AXUIElementSetAttributeValue(app, CFSTR("AXManualAccessibility"), kCFBooleanTrue);
}

static id smTargetWindowAndPage(AXUIElementRef app, NSString *path, id *outWin) {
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
        if ([smAttribute((__bridge AXUIElementRef)win, kAXMinimizedAttribute) boolValue]) continue;
        NSArray *pages = smMatches(@[win], ^BOOL(AXUIElementRef element) {
            if (!smRoleIs(element, @"AXWebArea")) return NO;
            NSURL *url = smAttribute(element, kAXURLAttribute);
            return [url isKindOfClass:[NSURL class]] && matchPath(url);
        });
        if (pages.count >= 1) {
            if (outWin) *outWin = win;
            return pages.firstObject;
        }
    }
    return nil;
}

static BOOL smIsShowSidebar(AXUIElementRef element) {
    if (!smRoleIs(element, @"AXButton")) return NO;
    if (![smAttribute(element, kAXEnabledAttribute) boolValue]) return NO;
    NSString *label = smLabel(element);
    NSArray *titles = @[@"Show sidebar", @"Afficher la barre latérale", @"Seitenleiste einblenden", @"显示侧边栏", @"サイドバーを表示"];
    return [titles containsObject:label];
}

static BOOL smIsHideSidebar(AXUIElementRef element) {
    if (!smRoleIs(element, @"AXButton")) return NO;
    if (![smAttribute(element, kAXEnabledAttribute) boolValue]) return NO;
    NSString *label = smLabel(element);
    NSArray *titles = @[@"Hide sidebar", @"Masquer la barre latérale", @"Seitenleiste ausblenden", @"隐藏侧边栏", @"サイドバーを非表示"];
    return [titles containsObject:label];
}

static BOOL smIsRecentsButton(AXUIElementRef element) {
    if (!smRoleIs(element, @"AXButton")) return NO;
    NSString *label = smLabel(element);
    NSArray *titles = @[@"Recents", @"Récents", @"Neueste", @"Recientes", @"Recenti", @"Recentes", @"最近", @"履歴", @"최근"];
    return [titles containsObject:label];
}

static BOOL smMatchesMoreOptions(AXUIElementRef element, NSString *sessionTitle) {
    if (!smRoleIs(element, @"AXPopUpButton") && !smRoleIs(element, @"AXButton") && !smRoleIs(element, @"AXMenuButton")) return NO;
    if (![smAttribute(element, kAXEnabledAttribute) boolValue]) return NO;
    NSString *label = smNormalize(smLabel(element));
    sessionTitle = smNormalize(sessionTitle);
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
        @"Move to section", @"Move to group", @"Move to folder",
        @"Déplacer vers une section", @"In Abschnitt verschieben",
        @"Mover a la sección", @"Mover a sección", @"Mover para a seção",
        @"Pindahkan ke bagian", @"Sposta nella sezione", @"सेक्शन में ले जाएं",
        @"セクションに移動", @"섹션으로 이동", @"移动到分组", @"移至分组", @"移至分区", @"移动到文件夹"
    ];
    return [titles containsObject:label];
}

static BOOL smIsTargetSection(AXUIElementRef element, NSString *sectionName) {
    if (!smRoleIs(element, @"AXMenuItem")) return NO;
    if (![smAttribute(element, kAXEnabledAttribute) boolValue]) return NO;
    NSString *label = smLabel(element);
    return [smNormalize(label) isEqual:smNormalize(sectionName)];
}

static id smFindMenuItem(AXUIElementRef app, NSString *path, BOOL (^predicate)(AXUIElementRef), NSUInteger polls) {
    for (NSUInteger i = 0; i < polls; i++) {
        @autoreleasepool {
            if (!smCanInteract()) return nil;
            id win = nil;
            id page = smTargetWindowAndPage(app, path, &win);
            if (!page || !win) return nil;
            NSArray *items = smMatches(@[win], predicate);
            if (items.count == 1) return items.firstObject;
        }
        [NSThread sleepForTimeInterval:0.08];
    }
    return nil;
}

static NSArray *smRecentsRows(id page) {
    NSArray *buttons = smMatches(@[page], ^BOOL(AXUIElementRef e) { return smIsRecentsButton(e); });
    if (buttons.count == 0) return @[];
    AXUIElementRef btn = (__bridge AXUIElementRef)buttons.firstObject;
    smAction(btn, CFSTR("AXScrollToVisible"));
    id expanded = smAttribute(btn, kAXExpandedAttribute);
    if (expanded && ![expanded boolValue]) {
        smAction(btn, kAXPressAction);
        [NSThread sleepForTimeInterval:0.15];
    } else {
        [NSThread sleepForTimeInterval:0.12];
    }
    NSMutableArray *rows = [NSMutableArray array];
    id node = buttons.firstObject;
    for (NSUInteger depth = 0; depth < 4 && node; depth++) {
        id parent = smAttribute((__bridge AXUIElementRef)node, kAXParentAttribute);
        if (!parent || smRoleIs((__bridge AXUIElementRef)parent, @"AXWebArea")) break;
        NSArray *siblings = smAttribute((__bridge AXUIElementRef)parent, kAXChildrenAttribute);
        if (siblings.count > 1) {
            BOOL afterNode = NO;
            for (id child in siblings) {
                if (CFEqual((__bridge CFTypeRef)child, (__bridge CFTypeRef)node)) {
                    afterNode = YES;
                    continue;
                }
                if (!afterNode) continue;
                if (smRoleIs((__bridge AXUIElementRef)child, @"AXHeading")) break;
                [rows addObject:child];
            }
        }
        node = parent;
    }
    return rows;
}

static BOOL smTryTrigger(AXUIElementRef app, NSString *path, id trigger, NSString *sectionName) {
    AXUIElementRef trigRef = (__bridge AXUIElementRef)trigger;
    smAction(trigRef, CFSTR("AXScrollToVisible"));
    [NSThread sleepForTimeInterval:0.06];
    if (smAction(trigRef, kAXPressAction) != kAXErrorSuccess) {
        return NO;
    }
    id moveItem = smFindMenuItem(app, path, ^BOOL(AXUIElementRef e) {
        return smIsMoveToSection(e);
    }, 10);
    if (!moveItem) {
        smAction(trigRef, kAXPressAction);
        [NSThread sleepForTimeInterval:0.08];
        return NO;
    }
    AXUIElementRef moveRef = (__bridge AXUIElementRef)moveItem;
    if (!smCanInteract()) return NO;
    AXUIElementSetAttributeValue(moveRef, kAXFocusedAttribute, kCFBooleanTrue);
    smAction(moveRef, kAXPressAction);
    id targetItem = smFindMenuItem(app, path, ^BOOL(AXUIElementRef e) {
        return smIsTargetSection(e, sectionName);
    }, 12);
    if (!targetItem) {
        smAction(moveRef, kAXShowMenuAction);
        targetItem = smFindMenuItem(app, path, ^BOOL(AXUIElementRef e) {
            return smIsTargetSection(e, sectionName);
        }, 8);
    }
    if (!targetItem) {
        smAction(trigRef, kAXPressAction);
        return NO;
    }
    return smAction((__bridge AXUIElementRef)targetItem, kAXPressAction) == kAXErrorSuccess;
}

int clawkit_claude_ax_trusted(void) {
    @autoreleasepool {
        return AXIsProcessTrusted() ? 1 : 0;
    }
}

int clawkit_claude_move_to_section(const char *sessionId, const char *sessionTitle, const char *sectionName) {
    @autoreleasepool {
        if (!AXIsProcessTrusted()) return 1;
        if (!smCanInteract()) return 2;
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
        BOOL openedSidebar = NO;
        BOOL enabledAx = NO;
        for (NSUInteger attempt = 0; attempt < 26; attempt++) {
            if (!smCanInteract()) { code = 2; break; }
            id win = nil;
            id page = smTargetWindowAndPage(app, path, &win);
            if (!page) {
                if (!enabledAx) {
                    smEnableElectronAccessibility(app);
                    enabledAx = YES;
                }
                [NSThread sleepForTimeInterval:0.1];
                continue;
            }
            if (!openedSidebar) {
                NSArray *showBtns = smMatches(@[page], ^BOOL(AXUIElementRef e) { return smIsShowSidebar(e); });
                if (showBtns.count == 1) {
                    smAction((__bridge AXUIElementRef)showBtns.firstObject, kAXPressAction);
                    openedSidebar = YES;
                    [NSThread sleepForTimeInterval:0.18];
                    page = smTargetWindowAndPage(app, path, &win);
                    if (!page) continue;
                }
            }
            // Newly adopted sessions appear at the top of Recents; scroll Recents into view so
            // the virtualized sidebar mounts the row and prefer Recents matches over older
            // sessions in other sections that might share the same title.
            NSArray *recentRows = smRecentsRows(page);
            NSMutableArray *candidates = [NSMutableArray array];
            if (recentRows.count > 0) {
                [candidates addObjectsFromArray:smMatches(recentRows, ^BOOL(AXUIElementRef e) {
                    return smMatchesMoreOptions(e, title);
                })];
            }
            if (candidates.count == 0) {
                [candidates addObjectsFromArray:smMatches(@[page], ^BOOL(AXUIElementRef e) {
                    return smMatchesMoreOptions(e, title);
                })];
            }
            if (candidates.count == 0) {
                code = 3;
                [NSThread sleepForTimeInterval:0.12];
                continue;
            }
            NSOrderedSet *unique = [NSOrderedSet orderedSetWithArray:candidates];
            if (unique.count != 1) { code = 3; break; }
            BOOL moved = smTryTrigger(app, path, unique.firstObject, section);
            code = moved ? 0 : 3;
            if (moved) break;
            [NSThread sleepForTimeInterval:0.1];
        }
        if (openedSidebar && smCanInteract()) {
            id win = nil;
            id page = smTargetWindowAndPage(app, path, &win);
            if (page) {
                NSArray *hideBtns = smMatches(@[page], ^BOOL(AXUIElementRef e) { return smIsHideSidebar(e); });
                if (hideBtns.count == 1) {
                    smAction((__bridge AXUIElementRef)hideBtns.firstObject, kAXPressAction);
                }
            }
        }
        CFRelease(app);
        return code;
    }
}
