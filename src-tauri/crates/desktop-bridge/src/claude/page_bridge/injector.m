#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <Carbon/Carbon.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#include <string.h>

// Return codes:
// 0 = injected and restored cleanly
// 1 = macOS Accessibility permission missing
// 2 = screen locked or Claude Desktop not running / no open window
// 3 = DevTools window did not open (Developer Mode disabled or restart required)
// 4 = DevTools Console AXTextArea could not be focused or paste-unlocked safely
// 5 = invalid script input

static BOOL ck_is_screen_locked(void) {
    CFDictionaryRef session = CGSessionCopyCurrentDictionary();
    if (!session) return YES;
    CFBooleanRef locked = CFDictionaryGetValue(session, CFSTR("CGSSessionScreenIsLocked"));
    CFBooleanRef onConsole = CFDictionaryGetValue(session, CFSTR("kCGSessionOnConsoleKey"));
    BOOL result = (locked == kCFBooleanTrue) || (onConsole == kCFBooleanFalse);
    CFRelease(session);
    return result;
}

static NSRunningApplication *ck_find_claude_app(void) {
    NSArray<NSRunningApplication *> *byId =
        [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.anthropic.claudefordesktop"];
    if (byId.count > 0) return byId.firstObject;
    for (NSRunningApplication *app in [NSWorkspace sharedWorkspace].runningApplications) {
        if ([app.localizedName isEqualToString:@"Claude"]) return app;
    }
    return nil;
}

static id ck_ax_attr(AXUIElementRef el, CFStringRef attr) {
    CFTypeRef val = NULL;
    if (AXUIElementCopyAttributeValue(el, attr, &val) != kAXErrorSuccess || !val) return nil;
    return CFBridgingRelease(val);
}

static AXUIElementRef ck_find_web_area(AXUIElementRef el, int depth, BOOL (^match)(NSURL *url)) {
    NSString *role = ck_ax_attr(el, kAXRoleAttribute);
    if ([role isKindOfClass:[NSString class]] && [role isEqualToString:@"AXWebArea"]) {
        id urlObj = ck_ax_attr(el, CFSTR("AXURL"));
        NSURL *url = [urlObj isKindOfClass:[NSURL class]] ? (NSURL *)urlObj
                   : ([urlObj isKindOfClass:[NSString class]] ? [NSURL URLWithString:(NSString *)urlObj] : nil);
        if (url && match(url)) {
            CFRetain(el);
            return el;
        }
    }
    if (depth >= 12) return NULL;
    NSArray *children = ck_ax_attr(el, kAXChildrenAttribute);
    if (![children isKindOfClass:[NSArray class]]) return NULL;
    for (id c in children) {
        AXUIElementRef hit = ck_find_web_area((__bridge AXUIElementRef)c, depth + 1, match);
        if (hit) return hit;
    }
    return NULL;
}

static BOOL ck_is_devtools_win(AXUIElementRef win) {
    NSString *title = ck_ax_attr(win, kAXTitleAttribute);
    if ([title isKindOfClass:[NSString class]] &&
        ([title hasPrefix:@"Developer Tools"] || [title hasPrefix:@"DevTools"])) {
        return YES;
    }
    AXUIElementRef dtArea = ck_find_web_area(win, 0, ^BOOL(NSURL *url) {
        return [url.scheme isEqualToString:@"devtools"];
    });
    if (dtArea) {
        CFRelease(dtArea);
        return YES;
    }
    return NO;
}

static AXUIElementRef ck_find_devtools_window(AXUIElementRef appEl) {
    NSArray *windows = ck_ax_attr(appEl, kAXWindowsAttribute);
    if (![windows isKindOfClass:[NSArray class]]) return NULL;
    for (id w in windows) {
        AXUIElementRef win = (__bridge AXUIElementRef)w;
        if (ck_is_devtools_win(win)) {
            CFRetain(win);
            return win;
        }
    }
    return NULL;
}

static void ck_move_offscreen_1x1(AXUIElementRef win) {
    NSRect frame = NSScreen.screens.firstObject ? NSScreen.screens.firstObject.frame : NSMakeRect(0, 0, 1440, 900);
    CGPoint pt = CGPointMake(NSMaxX(frame) - 4.0, NSHeight(frame) - 4.0);
    CGSize sz = CGSizeMake(1.0, 1.0);
    AXValueRef szVal = AXValueCreate(kAXValueCGSizeType, &sz);
    AXValueRef posVal = AXValueCreate(kAXValueCGPointType, &pt);
    if (szVal) { AXUIElementSetAttributeValue(win, kAXSizeAttribute, szVal); CFRelease(szVal); }
    if (posVal) { AXUIElementSetAttributeValue(win, kAXPositionAttribute, posVal); CFRelease(posVal); }
}

static void ck_focus_window(AXUIElementRef appEl, AXUIElementRef win) {
    AXUIElementSetAttributeValue(win, kAXMainAttribute, kCFBooleanTrue);
    AXUIElementSetAttributeValue(appEl, kAXFocusedWindowAttribute, win);
    AXUIElementPerformAction(win, kAXRaiseAction);
}

static void ck_post_key(pid_t pid, CGKeyCode code, CGEventFlags flags) {
    CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStateHIDSystemState);
    CGEventRef down = CGEventCreateKeyboardEvent(src, code, true);
    CGEventRef up = CGEventCreateKeyboardEvent(src, code, false);
    if (down && up) {
        CGEventSetFlags(down, flags);
        CGEventSetFlags(up, flags);
        CGEventPostToPid(pid, down);
        [NSThread sleepForTimeInterval:0.025];
        CGEventPostToPid(pid, up);
    }
    if (down) CFRelease(down);
    if (up) CFRelease(up);
    if (src) CFRelease(src);
}

static void ck_type_ascii(pid_t pid, const char *text) {
    CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStateHIDSystemState);
    size_t len = strlen(text);
    for (size_t i = 0; i < len; i++) {
        UniChar ch = (UniChar)(unsigned char)text[i];
        CGEventRef down = CGEventCreateKeyboardEvent(src, 0, true);
        CGEventRef up = CGEventCreateKeyboardEvent(src, 0, false);
        if (down && up) {
            CGEventKeyboardSetUnicodeString(down, 1, &ch);
            CGEventKeyboardSetUnicodeString(up, 1, &ch);
            CGEventPostToPid(pid, down);
            CGEventPostToPid(pid, up);
        }
        if (down) CFRelease(down);
        if (up) CFRelease(up);
    }
    if (src) CFRelease(src);
}

static NSString *ck_focused_role_in_win(AXUIElementRef appEl, AXUIElementRef dtWin) {
    id focusedWin = ck_ax_attr(appEl, kAXFocusedWindowAttribute);
    if (!focusedWin || !CFEqual((__bridge CFTypeRef)focusedWin, dtWin)) return nil;
    id focusedObj = ck_ax_attr(appEl, kAXFocusedUIElementAttribute);
    if (!focusedObj) return nil;
    NSString *role = ck_ax_attr((__bridge AXUIElementRef)focusedObj, kAXRoleAttribute);
    return [role isKindOfClass:[NSString class]] ? role : nil;
}

static BOOL ck_wait_role(AXUIElementRef appEl, AXUIElementRef dtWin, NSString *want, NSTimeInterval secs) {
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:secs];
    while ([deadline timeIntervalSinceNow] > 0) {
        if ([ck_focused_role_in_win(appEl, dtWin) isEqualToString:want]) return YES;
        [NSThread sleepForTimeInterval:0.04];
    }
    return [ck_focused_role_in_win(appEl, dtWin) isEqualToString:want];
}

static BOOL ck_focus_console(AXUIElementRef appEl, AXUIElementRef dtWin, pid_t pid) {
    for (int attempt = 0; attempt < 3; attempt++) {
        ck_focus_window(appEl, dtWin);
        [NSThread sleepForTimeInterval:(attempt == 0 ? 0.20 : 0.28)];
        if ([ck_focused_role_in_win(appEl, dtWin) isEqualToString:@"AXTextArea"]) return YES;
        // Shift+Command+P opens Chromium DevTools Command Menu reliably regardless of active panel.
        ck_post_key(pid, kVK_ANSI_P, kCGEventFlagMaskCommand | kCGEventFlagMaskShift);
        if (!ck_wait_role(appEl, dtWin, @"AXTextField", 1.5)) continue;
        ck_type_ascii(pid, "Show Console");
        [NSThread sleepForTimeInterval:0.16];
        ck_post_key(pid, kVK_Return, 0);
        if (ck_wait_role(appEl, dtWin, @"AXTextArea", 1.8)) return YES;
    }
    return NO;
}

static BOOL ck_probe_paste_gate(AXUIElementRef appEl, AXUIElementRef dtWin, pid_t pid) {
    NSPasteboard *pb = [NSPasteboard generalPasteboard];
    NSString *sentinel = @"__CLAWKIT_PB_PROBE__";
    for (int pass = 0; pass < 2; pass++) {
        if (![ck_focused_role_in_win(appEl, dtWin) isEqualToString:@"AXTextArea"]) return NO;
        [pb clearContents];
        [pb setString:@"copy(\"ck_ok\")" forType:NSPasteboardTypeString];
        ck_post_key(pid, kVK_ANSI_V, kCGEventFlagMaskCommand);
        [NSThread sleepForTimeInterval:0.20];
        [pb clearContents];
        [pb setString:sentinel forType:NSPasteboardTypeString];
        ck_post_key(pid, kVK_Return, 0);
        NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:1.2];
        while ([deadline timeIntervalSinceNow] > 0) {
            NSString *cur = [pb stringForType:NSPasteboardTypeString];
            if ([cur isEqualToString:@"ck_ok"]) return YES;
            [NSThread sleepForTimeInterval:0.04];
        }
        if (pass == 0) {
            // Unlock Chromium Self-XSS paste gate once if blocked on a fresh profile.
            ck_post_key(pid, kVK_ANSI_A, kCGEventFlagMaskCommand);
            [NSThread sleepForTimeInterval:0.04];
            ck_post_key(pid, kVK_Delete, 0);
            [NSThread sleepForTimeInterval:0.06];
            ck_type_ascii(pid, "allow pasting");
            [NSThread sleepForTimeInterval:0.12];
            ck_post_key(pid, kVK_Return, 0);
            [NSThread sleepForTimeInterval:0.22];
            ck_post_key(pid, kVK_ANSI_A, kCGEventFlagMaskCommand);
            [NSThread sleepForTimeInterval:0.04];
            ck_post_key(pid, kVK_Delete, 0);
            [NSThread sleepForTimeInterval:0.06];
        }
    }
    return NO;
}

static void ck_close_window(AXUIElementRef win) {
    id closeBtn = ck_ax_attr(win, kAXCloseButtonAttribute);
    if (closeBtn) AXUIElementPerformAction((__bridge AXUIElementRef)closeBtn, kAXPressAction);
}

static NSArray<NSDictionary<NSPasteboardType, NSData *> *> *ck_snapshot_pasteboard(void) {
    NSPasteboard *pb = [NSPasteboard generalPasteboard];
    NSMutableArray *items = [NSMutableArray array];
    for (NSPasteboardItem *item in pb.pasteboardItems) {
        NSMutableDictionary *dict = [NSMutableDictionary dictionary];
        for (NSPasteboardType type in item.types) {
            NSData *data = [item dataForType:type];
            if (data) dict[type] = data;
        }
        if (dict.count > 0) [items addObject:dict];
    }
    return items;
}

static void ck_restore_pasteboard(NSArray<NSDictionary<NSPasteboardType, NSData *> *> *snap) {
    NSPasteboard *pb = [NSPasteboard generalPasteboard];
    [pb clearContents];
    if (snap.count == 0) return;
    NSMutableArray<NSPasteboardItem *> *restored = [NSMutableArray array];
    for (NSDictionary<NSPasteboardType, NSData *> *dict in snap) {
        NSPasteboardItem *item = [[NSPasteboardItem alloc] init];
        for (NSPasteboardType type in dict) [item setData:dict[type] forType:type];
        [restored addObject:item];
    }
    [pb writeObjects:restored];
}

int clawkit_claude_inject_devtools(const char *script_utf8) {
    @autoreleasepool {
        if (!script_utf8 || script_utf8[0] == '\0') return 5;
        if (!AXIsProcessTrusted()) return 1;
        if (ck_is_screen_locked()) return 2;

        NSRunningApplication *claude = ck_find_claude_app();
        if (!claude) return 2;
        pid_t pid = claude.processIdentifier;
        AXUIElementRef appEl = AXUIElementCreateApplication(pid);
        if (!appEl) return 2;

        AXUIElementSetAttributeValue(appEl, CFSTR("AXManualAccessibility"), kCFBooleanTrue);
        NSArray *windows = ck_ax_attr(appEl, kAXWindowsAttribute);
        if (![windows isKindOfClass:[NSArray class]] || windows.count == 0) {
            CFRelease(appEl);
            return 2;
        }

        NSRunningApplication *prevApp = [NSWorkspace sharedWorkspace].frontmostApplication;
        NSArray *pbSnap = ck_snapshot_pasteboard();

        [claude activateWithOptions:NSApplicationActivateAllWindows];
        AXUIElementSetAttributeValue(appEl, kAXFrontmostAttribute, kCFBooleanTrue);
        NSDate *actDeadline = [NSDate dateWithTimeIntervalSinceNow:1.5];
        while ([actDeadline timeIntervalSinceNow] > 0) {
            if ([NSWorkspace sharedWorkspace].frontmostApplication.processIdentifier == pid) break;
            [NSThread sleepForTimeInterval:0.04];
        }

        BOOL existedBefore = NO;
        AXUIElementRef dtWin = ck_find_devtools_window(appEl);
        if (dtWin) {
            existedBefore = YES;
        } else {
            // Focus Claude's main app://localhost or claude.ai web area so Option+Command+I targets it.
            NSDate *webDeadline = [NSDate dateWithTimeIntervalSinceNow:2.0];
            AXUIElementRef mainPage = NULL;
            while (!mainPage && [webDeadline timeIntervalSinceNow] > 0) {
                NSArray *curWins = ck_ax_attr(appEl, kAXWindowsAttribute);
                if ([curWins isKindOfClass:[NSArray class]]) {
                    for (id w in curWins) {
                        mainPage = ck_find_web_area((__bridge AXUIElementRef)w, 0, ^BOOL(NSURL *url) {
                            return ([url.scheme isEqualToString:@"app"] && [url.host isEqualToString:@"localhost"]) ||
                                   [url.host isEqualToString:@"claude.ai"];
                        });
                        if (mainPage) break;
                    }
                }
                if (!mainPage) [NSThread sleepForTimeInterval:0.08];
            }
            if (mainPage) {
                AXUIElementSetAttributeValue(mainPage, kAXFocusedAttribute, kCFBooleanTrue);
                CFRelease(mainPage);
            }
            ck_post_key(pid, kVK_ANSI_I, kCGEventFlagMaskCommand | kCGEventFlagMaskAlternate);
            NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:5.0];
            while (!dtWin && [deadline timeIntervalSinceNow] > 0) {
                [NSThread sleepForTimeInterval:0.06];
                dtWin = ck_find_devtools_window(appEl);
            }
        }

        if (!dtWin) {
            ck_restore_pasteboard(pbSnap);
            if (prevApp && prevApp.processIdentifier != pid) {
                [prevApp activateWithOptions:NSApplicationActivateAllWindows];
            }
            CFRelease(appEl);
            return 3;
        }

        ck_move_offscreen_1x1(dtWin);
        ck_focus_window(appEl, dtWin);
        [NSThread sleepForTimeInterval:0.20];

        int rc = 4;
        BOOL consoleOk = ck_focus_console(appEl, dtWin, pid);
        BOOL pasteOk = consoleOk ? ck_probe_paste_gate(appEl, dtWin, pid) : NO;
        if (consoleOk && pasteOk) {
            NSString *script = [NSString stringWithUTF8String:script_utf8];
            if (script.length > 0 && [ck_focused_role_in_win(appEl, dtWin) isEqualToString:@"AXTextArea"]) {
                NSPasteboard *pb = [NSPasteboard generalPasteboard];
                [pb clearContents];
                [pb setString:script forType:NSPasteboardTypeString];
                [NSThread sleepForTimeInterval:0.04];
                ck_post_key(pid, kVK_ANSI_V, kCGEventFlagMaskCommand);
                [NSThread sleepForTimeInterval:0.22];
                if ([ck_focused_role_in_win(appEl, dtWin) isEqualToString:@"AXTextArea"]) {
                    ck_post_key(pid, kVK_Return, 0);
                    [NSThread sleepForTimeInterval:0.25];
                    rc = 0;
                }
            }
        } else {
            NSString *role = ck_focused_role_in_win(appEl, dtWin);
            id fw = ck_ax_attr(appEl, kAXFocusedWindowAttribute);
            NSString *fwTitle = fw ? ck_ax_attr((__bridge AXUIElementRef)fw, kAXTitleAttribute) : nil;
            fprintf(stderr, "[clawkit-page-bridge] inject failed consoleOk=%d pasteOk=%d role=%s fwTitle=%s\n",
                    consoleOk, pasteOk, role ? role.UTF8String : "(nil)", fwTitle ? fwTitle.UTF8String : "(nil)");
        }

        ck_restore_pasteboard(pbSnap);
        if (!existedBefore) ck_close_window(dtWin);
        CFRelease(dtWin);

        if (prevApp && prevApp.processIdentifier != pid) {
            [prevApp activateWithOptions:NSApplicationActivateAllWindows];
            AXUIElementRef prevEl = AXUIElementCreateApplication(prevApp.processIdentifier);
            if (prevEl) {
                AXUIElementSetAttributeValue(prevEl, kAXFrontmostAttribute, kCFBooleanTrue);
                CFRelease(prevEl);
            }
        }
        CFRelease(appEl);
        return rc;
    }
}
