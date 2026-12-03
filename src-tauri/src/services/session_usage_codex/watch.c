#include <CoreServices/CoreServices.h>
#include <dispatch/dispatch.h>
#include <stdlib.h>

extern void codex_changed(void *, const char *, bool);
extern const void *codex_watch_retain(const void *);
extern void codex_watch_release(const void *);

static void changed(ConstFSEventStreamRef stream, void *info, size_t count,
                    void *paths, const FSEventStreamEventFlags flags[],
                    const FSEventStreamEventId ids[]) {
    (void)stream;
    (void)ids;
    const char **names = paths;
    const unsigned invalid = kFSEventStreamEventFlagMustScanSubDirs |
        kFSEventStreamEventFlagUserDropped | kFSEventStreamEventFlagKernelDropped |
        kFSEventStreamEventFlagEventIdsWrapped | kFSEventStreamEventFlagRootChanged |
        kFSEventStreamEventFlagMount | kFSEventStreamEventFlagUnmount;
    for (size_t i = 0; i < count; ++i) {
        if (flags[i] & invalid) {
            codex_changed(info, NULL, true);
            return;
        }
        if (flags[i] == kFSEventStreamEventFlagHistoryDone) continue;
        bool directory = flags[i] & kFSEventStreamEventFlagItemIsDir;
        // A pure directory metadata notification accompanies ordinary child writes.
        // Renames/creates/removals may represent an entire previously unseen tree.
        if (directory && !(flags[i] & (kFSEventStreamEventFlagItemCreated |
                kFSEventStreamEventFlagItemRemoved | kFSEventStreamEventFlagItemRenamed))) continue;
        codex_changed(info, names[i], directory || (flags[i] & kFSEventStreamEventFlagItemIsSymlink));
    }
}

// The stream retains the Rust Arc for all callbacks, including queued deliveries.
FSEventStreamRef codex_watch_create(const char *root, void *info) {
    CFStringRef home = CFStringCreateWithFileSystemRepresentation(NULL, root);
    if (!home) return NULL;
    CFStringRef dirs[] = {
        CFStringCreateWithFormat(NULL, NULL, CFSTR("%@/sessions"), home),
        CFStringCreateWithFormat(NULL, NULL, CFSTR("%@/archived_sessions"), home),
    };
    CFRelease(home);
    CFArrayRef paths = CFArrayCreate(NULL, (const void **)dirs, 2, &kCFTypeArrayCallBacks);
    CFRelease(dirs[0]); CFRelease(dirs[1]);
    FSEventStreamContext context = {0, info, codex_watch_retain, codex_watch_release, NULL};
    FSEventStreamRef stream = FSEventStreamCreate(NULL, changed, &context, paths,
        kFSEventStreamEventIdSinceNow, 0.3,
        kFSEventStreamCreateFlagFileEvents | kFSEventStreamCreateFlagWatchRoot);
    CFRelease(paths);
    if (!stream) return NULL;
    dispatch_queue_t queue = dispatch_queue_create("chat.clawkit.session-changes", DISPATCH_QUEUE_SERIAL);
    FSEventStreamSetDispatchQueue(stream, queue);
    dispatch_release(queue);
    if (FSEventStreamStart(stream)) return stream;
    FSEventStreamInvalidate(stream);
    FSEventStreamRelease(stream);
    return NULL;
}

void codex_watch_stop(FSEventStreamRef stream) {
    FSEventStreamStop(stream);
    FSEventStreamInvalidate(stream);
    FSEventStreamRelease(stream);
}
