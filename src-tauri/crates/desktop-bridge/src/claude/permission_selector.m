// Operate the Code tab's public macOS accessibility controls. Restrict every
// press to the web area whose URL identifies the exact native session, and
// snapshot/restore the user's active window, session, and composer focus around
// desktop navigation.
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreGraphics/CoreGraphics.h>
#import "foreground.h"

static BOOL screenIsLocked(void) {
    NSDictionary *session = CFBridgingRelease(CGSessionCopyCurrentDictionary());
    if ([session isKindOfClass:[NSDictionary class]]) {
        id locked = session[@"CGSSessionScreenIsLocked"];
        if ([locked respondsToSelector:@selector(boolValue)] && [locked boolValue]) return YES;
        id onConsole = session[@"kCGSSessionOnConsoleKey"];
        if ([onConsole respondsToSelector:@selector(boolValue)] && ![onConsole boolValue]) return YES;
    }
    NSString *frontBundle = [NSRunningApplication runningApplicationWithProcessIdentifier:ckFrontPid()].bundleIdentifier;
    return [frontBundle isEqual:@"com.apple.loginwindow"] ||
           [frontBundle isEqual:@"com.apple.ScreenSaver.Engine"];
}

static id attribute(AXUIElementRef element, CFStringRef key) {
    if (!element) return nil;
    CFTypeRef value = NULL;
    return AXUIElementCopyAttributeValue(element, key, &value) == kAXErrorSuccess
        ? CFBridgingRelease(value) : nil;
}

static BOOL roleIs(AXUIElementRef element, NSString *role) {
    return [attribute(element, kAXRoleAttribute) isEqual:role];
}

static NSArray *matches(NSArray *roots, BOOL (^predicate)(AXUIElementRef)) {
    NSMutableArray *queue = [roots mutableCopy];
    NSMutableArray *found = [NSMutableArray array];
    for (NSUInteger i = 0; i < queue.count && i < 20000; i++) {
        AXUIElementRef element = (__bridge AXUIElementRef)queue[i];
        NSString *role = attribute(element, kAXRoleAttribute);
        if (i > 0 && ([role isEqual:@"AXApplication"] || [role isEqual:@"AXMenuBar"] || [role isEqual:@"AXMenuBarItem"])) {
            continue;
        }
        if (predicate(element)) [found addObject:queue[i]];
        if ([role isEqual:@"AXStaticText"] || [role isEqual:@"AXImage"]) continue;
        NSArray *children = attribute(element, kAXChildrenAttribute);
        if (children) [queue addObjectsFromArray:children];
    }
    return found;
}

static BOOL hasTitle(AXUIElementRef element, NSArray *titles) {
    NSString *name = attribute(element, kAXTitleAttribute);
    return name && [titles containsObject:name];
}

static BOOL hasTitleOrDesc(AXUIElementRef element, NSArray *titles) {
    if (hasTitle(element, titles)) return YES;
    NSString *desc = attribute(element, kAXDescriptionAttribute);
    return desc && [titles containsObject:desc];
}

static BOOL isBypassOption(AXUIElementRef element, NSArray *titles) {
    if (!roleIs(element, @"AXMenuItem")) return NO;
    NSString *name = attribute(element, kAXTitleAttribute);
    for (NSString *title in titles) {
        if ([name isEqual:title] || [name hasPrefix:[title stringByAppendingString:@" "]] || [name hasPrefix:[title stringByAppendingString:@"\n"]]) return YES;
    }
    return NO;
}

static NSArray *claudeWindows(AXUIElementRef app) {
    NSArray *raw = attribute(app, kAXWindowsAttribute);
    NSMutableArray *wins = [NSMutableArray array];
    for (id obj in raw ?: @[]) {
        if (roleIs((__bridge AXUIElementRef)obj, @"AXWindow")) [wins addObject:obj];
    }
    return wins;
}

static id findWebArea(id window, BOOL (^urlPredicate)(NSURL *)) {
    if (!window) return nil;
    NSMutableArray *queue = [NSMutableArray arrayWithObject:window];
    for (NSUInteger i = 0; i < queue.count && i < 20000; i++) {
        AXUIElementRef element = (__bridge AXUIElementRef)queue[i];
        NSString *role = attribute(element, kAXRoleAttribute);
        if ([role isEqual:@"AXWebArea"]) {
            NSURL *url = attribute(element, kAXURLAttribute);
            if ([url isKindOfClass:[NSURL class]] && urlPredicate(url)) return queue[i];
        }
        if ([role isEqual:@"AXStaticText"] || [role isEqual:@"AXImage"] || [role isEqual:@"AXMenuBar"] ||
            [role isEqual:@"AXApplication"]) continue;
        NSArray *children = attribute(element, kAXChildrenAttribute);
        if (children) [queue addObjectsFromArray:children];
    }
    return nil;
}

static BOOL claudeIsFrontmost(void) {
    return !screenIsLocked() && ckClaudeIsFront();
}

static id targetPage(AXUIElementRef app, NSString *path) {
    BOOL (^matchPath)(NSURL *) = ^BOOL(NSURL *url) {
        return [url.scheme isEqual:@"app"] && [url.host isEqual:@"localhost"] && [url.path isEqual:path];
    };
    id focused = attribute(app, kAXFocusedWindowAttribute);
    if (!claudeIsFrontmost()) return nil;
    id page = [attribute((__bridge AXUIElementRef)focused, kAXMinimizedAttribute) boolValue] ? nil : findWebArea(focused, matchPath);
    if (page) return page;
    for (id win in claudeWindows(app)) {
        if (focused && CFEqual((__bridge CFTypeRef)win, (__bridge CFTypeRef)focused)) continue;
        if ([attribute((__bridge AXUIElementRef)win, kAXMinimizedAttribute) boolValue]) continue;
        page = findWebArea(win, matchPath);
        if (page) return page;
    }
    return nil;
}

static void enableElectronAccessibility(AXUIElementRef app) {
    if (!app) return;
    AXUIElementSetAttributeValue(app, CFSTR("AXManualAccessibility"), kCFBooleanTrue);
}

static BOOL hasVisibleWindow(AXUIElementRef app) {
    for (id win in claudeWindows(app)) {
        if (![attribute((__bridge AXUIElementRef)win, kAXMinimizedAttribute) boolValue]) {
            return YES;
        }
    }
    return NO;
}

static id findMainAppWebArea(AXUIElementRef app, id *outWindow) {
    BOOL (^isAppPage)(NSURL *) = ^BOOL(NSURL *url) {
        return [url.scheme isEqual:@"app"] && [url.host isEqual:@"localhost"] && url.path.length > 0;
    };
    id focused = attribute(app, kAXFocusedWindowAttribute);
    NSMutableOrderedSet *windows = [NSMutableOrderedSet orderedSet];
    if (focused) [windows addObject:focused];
    [windows addObjectsFromArray:claudeWindows(app)];
    for (id win in windows) {
        NSNumber *minimized = attribute((__bridge AXUIElementRef)win, kAXMinimizedAttribute);
        if (!minimized || minimized.boolValue) continue;
        id page = findWebArea(win, isAppPage);
        if (page) {
            if (outWindow) *outWindow = win;
            return page;
        }
    }
    return nil;
}

// Electron lazily disables Blink's accessibility tree on every fresh launch
// until a client sets AXManualAccessibility=true, and AXManualAccessibility
// still reads back 0 afterward. Try the fast path first; only bootstrap when a
// visible window exposes no AXWebArea yet, rate-limited per Claude PID.
static id waitForMainAppWebArea(AXUIElementRef app, NSRunningApplication *claudeApp, id *outWindow, BOOL allowBootstrap) {
    id page = findMainAppWebArea(app, outWindow);
    if (!claudeApp || ckFrontPid() != claudeApp.processIdentifier || !ckAppVisible(app) || screenIsLocked()) return nil;
    if (page || !allowBootstrap) return page;
    if (!hasVisibleWindow(app)) {
        return nil;
    }
    static NSObject *bootstrapLock = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{ bootstrapLock = [[NSObject alloc] init]; });
    static pid_t lastPid = 0;
    static CFAbsoluteTime lastAt = 0;
    BOOL shouldPoll = NO;
    pid_t pid = claudeApp.processIdentifier;
    CFAbsoluteTime now = NSProcessInfo.processInfo.systemUptime;
    @synchronized(bootstrapLock) {
        if (pid != lastPid || (now - lastAt) >= 15.0) {
            lastPid = pid;
            lastAt = now;
            shouldPoll = YES;
        }
    }
    if (!shouldPoll) {
        return nil;
    }
    enableElectronAccessibility(app);
    NSTimeInterval deadline = NSProcessInfo.processInfo.systemUptime + 2.5;
    while (NSProcessInfo.processInfo.systemUptime < deadline) {
        [NSThread sleepForTimeInterval:0.1];
        if (screenIsLocked() || ckFrontPid() != claudeApp.processIdentifier || !ckAppVisible(app)) {
            return nil;
        }
        page = findMainAppWebArea(app, outWindow);
        if (page) return page;
    }
    return nil;
}

static id findPromptField(id window) {
    if (!window) return nil;
    NSArray *fields = matches(@[window], ^BOOL(AXUIElementRef e) {
        return roleIs(e, @"AXTextArea") && hasTitleOrDesc(e, @[@"Prompt", @"提示"]);
    });
    if (fields.count == 1) return fields.firstObject;
    NSMutableArray *focused = [NSMutableArray array];
    for (id obj in fields) {
        if ([attribute((__bridge AXUIElementRef)obj, kAXFocusedAttribute) boolValue]) [focused addObject:obj];
    }
    return focused.count == 1 ? focused.firstObject : nil;
}

static BOOL readRange(AXUIElementRef field, CFRange *outRange) {
    id raw = attribute(field, kAXSelectedTextRangeAttribute);
    return raw && CFGetTypeID((__bridge CFTypeRef)raw) == AXValueGetTypeID() &&
           AXValueGetType((__bridge AXValueRef)raw) == kAXValueCFRangeType &&
           AXValueGetValue((__bridge AXValueRef)raw, kAXValueCFRangeType, outRange);
}

static BOOL isBlankDraft(NSString *text) {
    return !text || [text stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]].length == 0;
}

@interface ClawKitUiSnapshot : NSObject
@property (nonatomic) pid_t frontmostPid;
@property (nonatomic, strong) id mainWindow;
@property (nonatomic, strong) id focusedWindow;
@property (nonatomic, copy) NSString *mainSessionPath;
@property (nonatomic) BOOL hasPrompt;
@property (nonatomic) BOOL promptFocused;
@property (nonatomic, copy) NSString *promptValue;
@property (nonatomic) BOOL hasRange;
@property (nonatomic) CFRange promptRange;
@end

@implementation ClawKitUiSnapshot
@end

// A successful press only means AX accepted the action. The Rust caller
// verifies persistence in Claude's own session record before sending.
static int pickMode(AXUIElementRef app, NSString *path) {
    NSArray *bypass = @[@"Bypass permissions", @"Bypass", @"Skip all approvals", @"Skip", @"绕过权限", @"跳过权限", @"略過權限"];
    NSArray *modes = @[@"Accept edits", @"Accept", @"Ask permissions", @"Manual", @"Manually approve", @"Auto",
                       @"Automatically approve", @"Plan", @"Plan mode", @"Don’t ask", @"Don't ask",
                       @"接受编辑", @"自动接受编辑", @"手动", @"自动", @"计划", @"接受編輯", @"手動", @"自動", @"計畫"];
    BOOL opened = NO, selected = NO, confirmed = NO, enabledAx = NO;
    for (NSUInteger attempt = 0; attempt < 34; attempt++) {
        @autoreleasepool {
            if (!claudeIsFrontmost()) return 2;
            id page = targetPage(app, path);
            if (!page) {
                if (opened) return 2;
                if (!enabledAx) {
                    enableElectronAccessibility(app);
                    enabledAx = YES;
                }
            } else {
                NSArray *controls = matches(@[page], ^BOOL(AXUIElementRef e) {
                    return roleIs(e, @"AXPopUpButton") || roleIs(e, @"AXMenuButton") || roleIs(e, @"AXMenuItem") ||
                           roleIs(e, @"AXHeading") || roleIs(e, @"AXButton");
                });
                NSMutableArray *candidates = [NSMutableArray array];
                BOOL question = NO;
                for (id obj in controls) {
                    AXUIElementRef e = (__bridge AXUIElementRef)obj;
                    if ((roleIs(e, @"AXPopUpButton") || roleIs(e, @"AXMenuButton")) && hasTitle(e, bypass)) return 0;
                    if (roleIs(e, @"AXHeading") && hasTitle(e, @[@"Bypass all permissions?", @"Skip all approvals?", @"绕过所有权限？", @"略過所有權限？"])) question = YES;
                }
                for (id obj in controls) {
                    AXUIElementRef e = (__bridge AXUIElementRef)obj;
                    if (![attribute(e, kAXEnabledAttribute) boolValue]) continue;
                    if ((!opened && (roleIs(e, @"AXPopUpButton") || roleIs(e, @"AXMenuButton")) && hasTitle(e, modes)) ||
                        (opened && !selected && isBypassOption(e, bypass)) ||
                        (selected && !confirmed && question && roleIs(e, @"AXButton") && hasTitle(e, bypass))) {
                        [candidates addObject:obj];
                    }
                }
                if (candidates.count > 1) return 3;
                if (candidates.count == 1) {
                    if (!claudeIsFrontmost() || ![page isEqual:targetPage(app, path)]) return 2;
                    if (AXUIElementPerformAction((__bridge AXUIElementRef)candidates.firstObject, kAXPressAction) != kAXErrorSuccess) return 3;
                    if (!opened) opened = YES;
                    else if (!selected) selected = YES;
                    else confirmed = YES;
                }
            }
        }
        [NSThread sleepForTimeInterval:0.09];
    }
    return opened ? 3 : 2;
}

static BOOL pressBackButton(AXUIElementRef app, id mainWin, NSString *importedPath) {
    NSArray *backNames = @[@"Back", @"返回"];
    id page = targetPage(app, importedPath);
    if (!page) return NO;
    for (id root in page ? @[page, mainWin ?: page] : (mainWin ? @[mainWin] : @[])) {
        NSArray *btns = matches(@[root], ^BOOL(AXUIElementRef e) {
            return roleIs(e, @"AXButton") && hasTitleOrDesc(e, backNames) &&
                   [attribute(e, kAXEnabledAttribute) boolValue];
        });
        if (btns.count == 1 && claudeIsFrontmost() && [attribute(app, kAXFocusedWindowAttribute) isEqual:mainWin] && [targetPage(app, importedPath) isEqual:page] &&
            AXUIElementPerformAction((__bridge AXUIElementRef)btns.firstObject, kAXPressAction) == kAXErrorSuccess) {
            return YES;
        }
    }
    return NO;
}

static BOOL waitForMainPath(AXUIElementRef app, NSString *expectedPath) {
    for (NSUInteger i = 0; i < 16; i++) {
        [NSThread sleepForTimeInterval:0.06];
        if (!claudeIsFrontmost()) return NO;
        id p = findMainAppWebArea(app, NULL);
        NSURL *u = p ? attribute((__bridge AXUIElementRef)p, kAXURLAttribute) : nil;
        if ([u.path isEqual:expectedPath]) return YES;
    }
    return NO;
}

static void openDeepLinkBackground(NSString *url) {
    NSTask *task = [[NSTask alloc] init];
    task.launchPath = @"/usr/bin/open";
    task.arguments = @[@"-g", url];
    task.standardInput = task.standardOutput = task.standardError = [NSFileHandle fileHandleWithNullDevice];
    @try { [task launch]; [task waitUntilExit]; } @catch (NSException *ex) { (void)ex; }
}

void *clawkit_claude_capture_ui(void) {
    @autoreleasepool {
        if (!AXIsProcessTrusted() || screenIsLocked()) return NULL;
        NSRunningApplication *front = [NSRunningApplication runningApplicationWithProcessIdentifier:ckFrontPid()];
        NSString *frontBundle = front.bundleIdentifier;
        NSArray *apps = [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.anthropic.claudefordesktop"];
        if (apps.count != 1) return NULL;
        NSRunningApplication *claudeApp = apps.firstObject;
        ClawKitUiSnapshot *snap = [[ClawKitUiSnapshot alloc] init];
        snap.frontmostPid = front ? front.processIdentifier : 0;
        if (![frontBundle isEqual:@"com.anthropic.claudefordesktop"] || ckFrontPid() != claudeApp.processIdentifier) return NULL;
        AXUIElementRef ax = AXUIElementCreateApplication(claudeApp.processIdentifier);
        AXUIElementSetMessagingTimeout(ax, 1.0);
        id focusedWin = attribute(ax, kAXFocusedWindowAttribute);
        id mainWin = nil, mainPage = waitForMainAppWebArea(ax, claudeApp, &mainWin, YES);
        snap.mainWindow = mainWin;
        snap.focusedWindow = focusedWin;
        if (mainPage) {
            NSURL *url = attribute((__bridge AXUIElementRef)mainPage, kAXURLAttribute);
            if ([url isKindOfClass:[NSURL class]] && url.path.length > 0) snap.mainSessionPath = url.path;
        }
        id prompt = findPromptField(focusedWin ?: mainWin);
        if (prompt) {
            AXUIElementRef field = (__bridge AXUIElementRef)prompt;
            snap.hasPrompt = YES;
            snap.promptFocused = [attribute(field, kAXFocusedAttribute) boolValue];
            NSString *val = attribute(field, kAXValueAttribute);
            if ([val isKindOfClass:[NSString class]]) snap.promptValue = val;
            CFRange range = CFRangeMake(0, 0);
            if (readRange(field, &range)) { snap.hasRange = YES; snap.promptRange = range; }
        }
        CFRelease(ax);
        if (!snap.mainSessionPath || !snap.mainWindow || ![snap.mainWindow isEqual:snap.focusedWindow] || !claudeIsFrontmost()) return NULL;
        return (__bridge_retained void *)snap;
    }
}

void clawkit_claude_free_ui(void *rawSnapshot) {
    if (!rawSnapshot) return;
    @autoreleasepool { ClawKitUiSnapshot *snap = (__bridge_transfer ClawKitUiSnapshot *)rawSnapshot; (void)snap; }
}

int clawkit_claude_restore_ui(void *rawSnapshot, const char *importedSessionId) {
    if (!rawSnapshot) return 0;
    @autoreleasepool {
        ClawKitUiSnapshot *snap = (__bridge_transfer ClawKitUiSnapshot *)rawSnapshot;
        if (!AXIsProcessTrusted() || !claudeIsFrontmost()) return 1;
        NSRunningApplication *active = [NSRunningApplication runningApplicationWithProcessIdentifier:ckFrontPid()];
        if (active.processIdentifier != snap.frontmostPid || !importedSessionId) return 2;
        AXUIElementRef ax = AXUIElementCreateApplication(active.processIdentifier);
        AXUIElementSetMessagingTimeout(ax, 1.0);
        NSString *importedPath = [@"/epitaxy/" stringByAppendingString:[NSString stringWithUTF8String:importedSessionId]];
        id mainWin = nil;
        id page = findMainAppWebArea(ax, &mainWin);
        NSURL *url = page ? attribute((__bridge AXUIElementRef)page, kAXURLAttribute) : nil;
        // Only undo navigation that we can still attribute to this import.
        // A new window, process, foreground app or third path belongs to the user.
        if (![mainWin isEqual:snap.mainWindow] || ![attribute(ax, kAXFocusedWindowAttribute) isEqual:mainWin]
            || ![url.path isEqual:importedPath] || [url.path isEqual:snap.mainSessionPath] || !claudeIsFrontmost()) {
            CFRelease(ax);
            return 2;
        }
        BOOL restored = pressBackButton(ax, mainWin, importedPath) && waitForMainPath(ax, snap.mainSessionPath);
        if (!restored && claudeIsFrontmost() && [attribute(ax, kAXFocusedWindowAttribute) isEqual:mainWin]
            && [targetPage(ax, importedPath) isEqual:page] &&
            ([snap.mainSessionPath isEqual:@"/epitaxy"] || [snap.mainSessionPath hasPrefix:@"/epitaxy/"])) {
            openDeepLinkBackground([@"claude://claude.ai" stringByAppendingString:snap.mainSessionPath]);
            restored = waitForMainPath(ax, snap.mainSessionPath);
        }
        if (restored && claudeIsFrontmost() && [attribute(ax, kAXFocusedWindowAttribute) isEqual:mainWin] && snap.hasPrompt) {
            id prompt = findPromptField(mainWin);
            if (prompt && claudeIsFrontmost()) {
                AXUIElementRef field = (__bridge AXUIElementRef)prompt;
                NSString *cur = attribute(field, kAXValueAttribute);
                if (isBlankDraft(cur) && !isBlankDraft(snap.promptValue)) {
                    AXUIElementSetAttributeValue(field, kAXValueAttribute, (__bridge CFTypeRef)snap.promptValue);
                    cur = attribute(field, kAXValueAttribute);
                }
                if ([cur isEqual:snap.promptValue] && snap.promptFocused && claudeIsFrontmost()) {
                    AXUIElementSetAttributeValue(field, kAXFocusedAttribute, kCFBooleanTrue);
                    if (snap.hasRange && snap.promptRange.location >= 0 && snap.promptRange.length >= 0 && NSMaxRange(NSMakeRange(snap.promptRange.location,snap.promptRange.length)) <= cur.length) {
                        CFRange selection = snap.promptRange;
                        AXValueRef range = AXValueCreate(kAXValueCFRangeType, &selection);
                        if (range) { AXUIElementSetAttributeValue(field,kAXSelectedTextRangeAttribute,range); CFRelease(range); }
                    }
                }
            }
        }
        CFRelease(ax);
        return 0;
    }
}

int clawkit_claude_ui_ready(void) {
    @autoreleasepool {
        if (!AXIsProcessTrusted() || screenIsLocked()) return 0;
        NSArray *apps = [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.anthropic.claudefordesktop"];
        if (apps.count != 1) return 0;
        NSRunningApplication *claudeApp = apps.firstObject;
        if (ckFrontPid() != claudeApp.processIdentifier) return 0;
        AXUIElementRef ax = AXUIElementCreateApplication(claudeApp.processIdentifier);
        AXUIElementSetMessagingTimeout(ax, 1.0);
        id mainWin = nil;
        id page = waitForMainAppWebArea(ax, claudeApp, &mainWin, YES);
        BOOL ready = page && mainWin && claudeIsFrontmost() && [attribute(ax, kAXFocusedWindowAttribute) isEqual:mainWin];
        CFRelease(ax);
        return ready ? 1 : 0;
    }
}

int clawkit_claude_select_bypass(const char *sessionId) {
    @autoreleasepool {
        if (!AXIsProcessTrusted()) return 1;
        if (!claudeIsFrontmost()) return 2;
        NSArray *apps = [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.anthropic.claudefordesktop"];
        if (apps.count != 1) return 2;
        AXUIElementRef app = AXUIElementCreateApplication([apps.firstObject processIdentifier]);
        AXUIElementSetMessagingTimeout(app, 1.0);
        int result = pickMode(app, [@"/epitaxy/" stringByAppendingString:[NSString stringWithUTF8String:sessionId]]);
        CFRelease(app);
        return result;
    }
}
