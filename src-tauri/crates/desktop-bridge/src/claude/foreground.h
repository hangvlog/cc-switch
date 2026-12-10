// A launchd worker does not pump AppKit's main run loop. NSWorkspace and
// NSRunningApplication cache foreground/hidden state until that loop runs.
#import <Carbon/Carbon.h>
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>

static inline pid_t ckFrontPid(void) {
    ProcessSerialNumber psn = {0, 0};
    pid_t pid = 0;
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    if (GetFrontProcess(&psn) != noErr || GetProcessPID(&psn, &pid) != noErr) return 0;
#pragma clang diagnostic pop
    return pid;
}

static inline BOOL ckClaudeIsFront(void) {
    pid_t pid = ckFrontPid();
    if (pid <= 0) return NO;
    NSRunningApplication *front = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
    return [front.bundleIdentifier isEqual:@"com.anthropic.claudefordesktop"];
}

static inline BOOL ckAppVisible(AXUIElementRef app) {
    CFTypeRef hidden = NULL;
    if (!app || AXUIElementCopyAttributeValue(app, kAXHiddenAttribute, &hidden) != kAXErrorSuccess) return NO;
    BOOL visible = CFEqual(hidden, kCFBooleanFalse);
    CFRelease(hidden);
    return visible;
}
