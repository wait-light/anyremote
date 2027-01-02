#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#include <math.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

static bool render_nsimage_to_straight_rgba(NSImage *image, uint32_t size, uint8_t *out_rgba) {
    if (image == nil || out_rgba == NULL || size == 0 || size > 128) {
        return false;
    }
    const size_t width = (size_t)size;
    const size_t height = (size_t)size;
    const size_t bytes_per_row = width * 4;
    const size_t total_bytes = bytes_per_row * height;

    uint8_t *premul = (uint8_t *)calloc(total_bytes, 1);
    if (premul == NULL) {
        return false;
    }

    CGColorSpaceRef cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    if (cs == NULL) {
        free(premul);
        return false;
    }

    CGContextRef ctx = CGBitmapContextCreate(
        premul,
        width,
        height,
        8,
        bytes_per_row,
        cs,
        (CGBitmapInfo)kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big
    );
    CGColorSpaceRelease(cs);
    if (ctx == NULL) {
        free(premul);
        return false;
    }

    CGContextSetInterpolationQuality(ctx, kCGInterpolationHigh);
    NSRect rect = NSMakeRect(0.0, 0.0, (CGFloat)size, (CGFloat)size);
    CGImageRef cg_img = [image CGImageForProposedRect:&rect context:nil hints:nil];
    if (cg_img != NULL) {
        CGContextDrawImage(ctx, CGRectMake(0.0, 0.0, (CGFloat)size, (CGFloat)size), cg_img);
    } else {
        NSGraphicsContext *prev = [NSGraphicsContext currentContext];
        NSGraphicsContext *ns_ctx = [NSGraphicsContext graphicsContextWithCGContext:ctx flipped:NO];
        [NSGraphicsContext setCurrentContext:ns_ctx];
        [image drawInRect:rect fromRect:NSZeroRect operation:NSCompositingOperationCopy fraction:1.0];
        [NSGraphicsContext setCurrentContext:prev];
    }
    CGContextRelease(ctx);

    // Unpremultiply RGB into straight alpha as required by WindowBitmap.
    bool any_opaque = false;
    for (size_t i = 0; i < total_bytes; i += 4) {
        uint8_t a = premul[i + 3];
        if (a == 0) {
            out_rgba[i] = 0;
            out_rgba[i + 1] = 0;
            out_rgba[i + 2] = 0;
            out_rgba[i + 3] = 0;
        } else if (a == 255) {
            any_opaque = true;
            out_rgba[i] = premul[i];
            out_rgba[i + 1] = premul[i + 1];
            out_rgba[i + 2] = premul[i + 2];
            out_rgba[i + 3] = 255;
        } else {
            any_opaque = true;
            uint32_t r = ((uint32_t)premul[i] * 255u + (a / 2u)) / a;
            uint32_t g = ((uint32_t)premul[i + 1] * 255u + (a / 2u)) / a;
            uint32_t b = ((uint32_t)premul[i + 2] * 255u + (a / 2u)) / a;
            out_rgba[i] = (uint8_t)(r > 255u ? 255u : r);
            out_rgba[i + 1] = (uint8_t)(g > 255u ? 255u : g);
            out_rgba[i + 2] = (uint8_t)(b > 255u ? 255u : b);
            out_rgba[i + 3] = a;
        }
    }
    free(premul);
    return any_opaque;
}

bool anyremote_macos_render_file_icon_rgba(const char *path_utf8, uint32_t size, uint8_t *out_rgba) {
    if (path_utf8 == NULL || out_rgba == NULL) {
        return false;
    }
    @autoreleasepool {
        NSString *path = [NSString stringWithUTF8String:path_utf8];
        if (path == nil || path.length == 0) {
            return false;
        }
        NSImage *icon = [[NSWorkspace sharedWorkspace] iconForFile:path];
        return render_nsimage_to_straight_rgba(icon, size, out_rgba);
    }
}

bool anyremote_macos_render_pid_icon_rgba(int32_t pid, uint32_t size, uint8_t *out_rgba) {
    if (pid <= 0 || out_rgba == NULL) {
        return false;
    }
    @autoreleasepool {
        NSRunningApplication *app =
            [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
        if (app == nil) {
            return false;
        }
        NSImage *icon = app.icon;
        if (icon == nil && app.bundleURL.path != nil) {
            icon = [[NSWorkspace sharedWorkspace] iconForFile:app.bundleURL.path];
        }
        return render_nsimage_to_straight_rgba(icon, size, out_rgba);
    }
}

static AXUIElementRef find_ax_window(int32_t pid, double x, double y, double w, double h) {
    if (pid <= 0 || !AXIsProcessTrusted()) {
        return NULL;
    }
    AXUIElementRef app = AXUIElementCreateApplication((pid_t)pid);
    if (app == NULL) {
        return NULL;
    }
    CFTypeRef windows_val = NULL;
    AXError err = AXUIElementCopyAttributeValue(app, kAXWindowsAttribute, &windows_val);
    CFRelease(app);
    if (err != kAXErrorSuccess || windows_val == NULL) {
        return NULL;
    }
    if (CFGetTypeID(windows_val) != CFArrayGetTypeID()) {
        CFRelease(windows_val);
        return NULL;
    }

    CFArrayRef arr = (CFArrayRef)windows_val;
    CFIndex count = CFArrayGetCount(arr);
    AXUIElementRef best = NULL;
    double best_dist = 1e18;

    for (CFIndex i = 0; i < count; i++) {
        AXUIElementRef win = (AXUIElementRef)CFArrayGetValueAtIndex(arr, i);
        if (win == NULL) {
            continue;
        }
        CFTypeRef pos_val = NULL;
        CFTypeRef size_val = NULL;
        CGPoint pos = CGPointZero;
        CGSize sz = CGSizeZero;
        bool has_pos = (AXUIElementCopyAttributeValue(win, kAXPositionAttribute, &pos_val) == kAXErrorSuccess)
                       && pos_val != NULL
                       && AXValueGetValue((AXValueRef)pos_val, kAXValueTypeCGPoint, &pos);
        bool has_size = (AXUIElementCopyAttributeValue(win, kAXSizeAttribute, &size_val) == kAXErrorSuccess)
                        && size_val != NULL
                        && AXValueGetValue((AXValueRef)size_val, kAXValueTypeCGSize, &sz);
        if (pos_val != NULL) CFRelease(pos_val);
        if (size_val != NULL) CFRelease(size_val);

        if (w <= 0.0 || h <= 0.0) {
            best = win;
            break;
        }
        if (has_pos && has_size) {
            double dist = fabs(pos.x - x) + fabs(pos.y - y) + fabs(sz.width - w) + fabs(sz.height - h);
            if (dist < best_dist) {
                best_dist = dist;
                best = win;
            }
        } else if (best == NULL) {
            best = win;
        }
    }

    if (best != NULL) {
        CFRetain(best);
    }
    CFRelease(windows_val);
    return best;
}

bool anyremote_macos_ax_close_window(int32_t pid, double x, double y, double w, double h) {
    @autoreleasepool {
        AXUIElementRef win = find_ax_window(pid, x, y, w, h);
        if (win == NULL) {
            return false;
        }
        CFTypeRef btn_val = NULL;
        bool ok = false;
        if (AXUIElementCopyAttributeValue(win, kAXCloseButtonAttribute, &btn_val) == kAXErrorSuccess
            && btn_val != NULL) {
            ok = (AXUIElementPerformAction((AXUIElementRef)btn_val, kAXPressAction) == kAXErrorSuccess);
            CFRelease(btn_val);
        }
        CFRelease(win);
        return ok;
    }
}

/// mode: 0 = Normal/Restore, 1 = Minimize, 2 = Maximize/Zoom
bool anyremote_macos_ax_set_window_mode(
    int32_t pid,
    double x,
    double y,
    double w,
    double h,
    int32_t mode
) {
    @autoreleasepool {
        AXUIElementRef win = find_ax_window(pid, x, y, w, h);
        if (win == NULL) {
            return false;
        }
        bool ok = false;
        if (mode == 1) {
            ok = (AXUIElementSetAttributeValue(win, kAXMinimizedAttribute, kCFBooleanTrue) == kAXErrorSuccess);
        } else if (mode == 0) {
            AXError unmin = AXUIElementSetAttributeValue(win, kAXMinimizedAttribute, kCFBooleanFalse);
            AXError raised = AXUIElementPerformAction(win, kAXRaiseAction);
            ok = (unmin == kAXErrorSuccess || raised == kAXErrorSuccess);
        } else if (mode == 2) {
            CFTypeRef btn_val = NULL;
            if (AXUIElementCopyAttributeValue(win, kAXZoomButtonAttribute, &btn_val) == kAXErrorSuccess
                && btn_val != NULL) {
                ok = (AXUIElementPerformAction((AXUIElementRef)btn_val, kAXPressAction) == kAXErrorSuccess);
                CFRelease(btn_val);
            }
        }
        CFRelease(win);
        return ok;
    }
}

bool anyremote_macos_terminate_pid(int32_t pid) {
    if (pid <= 0) {
        return false;
    }
    @autoreleasepool {
        NSRunningApplication *app =
            [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
        if (app == nil) {
            return false;
        }
        return [app terminate];
    }
}

static uint64_t fnv1a64(const uint8_t *data, size_t len) {
    uint64_t h = 0xcbf29ce484222325ULL;
    for (size_t i = 0; i < len; i++) {
        h ^= (uint64_t)data[i];
        h *= 0x100000001b3ULL;
    }
    return h;
}

/// Reads the current system cursor on macOS.
///
/// Sets `*out_standard_code` to:
///   1 = Arrow, 2 = IBeam, 3 = Cross, 4 = SizeWe, 5 = SizeNs, 6 = Hand, 7 = No, 8 = SizeAll,
///   0 = Custom BGRA bitmap written into `out_bgra` (<= 64x64).
/// Returns false if cursor information is unavailable.
bool anyremote_macos_read_current_cursor(
    uint32_t *out_standard_code,
    uint32_t *out_w,
    uint32_t *out_h,
    uint32_t *out_hot_x,
    uint32_t *out_hot_y,
    uint8_t *out_bgra,
    size_t max_bgra_bytes,
    uint64_t *out_hash
) {
    if (!out_standard_code || !out_w || !out_h || !out_hot_x || !out_hot_y || !out_hash) {
        return false;
    }
    @autoreleasepool {
        NSCursor *cur = [NSCursor currentSystemCursor];
        if (cur == nil) {
            *out_standard_code = 1;
            *out_w = 0;
            *out_h = 0;
            *out_hot_x = 0;
            *out_hot_y = 0;
            *out_hash = 0x1000000000000001ULL;
            return true;
        }

        // Fast-path: match known standard macOS system cursors by TIFF representation or identity.
        NSData *cur_tiff = cur.image.TIFFRepresentation;
        struct {
            NSCursor *std_cur;
            uint32_t code;
        } candidates[] = {
            { [NSCursor arrowCursor], 1 },
            { [NSCursor IBeamCursor], 2 },
            { [NSCursor crosshairCursor], 3 },
            { [NSCursor resizeLeftRightCursor], 4 },
            { [NSCursor resizeUpDownCursor], 5 },
            { [NSCursor pointingHandCursor], 6 },
            { [NSCursor operationNotAllowedCursor], 7 },
            { [NSCursor openHandCursor], 8 },
            { [NSCursor closedHandCursor], 8 },
        };
        for (size_t i = 0; i < sizeof(candidates) / sizeof(candidates[0]); i++) {
            NSCursor *cand = candidates[i].std_cur;
            if (cand == nil) continue;
            if ([cur isEqual:cand] ||
                (cur_tiff != nil && cand.image != nil &&
                 [cur_tiff isEqualToData:cand.image.TIFFRepresentation])) {
                *out_standard_code = candidates[i].code;
                *out_w = 0;
                *out_h = 0;
                *out_hot_x = 0;
                *out_hot_y = 0;
                *out_hash = 0x1000000000000000ULL | (uint64_t)candidates[i].code;
                return true;
            }
        }

        NSImage *img = cur.image;
        if (img == nil || out_bgra == NULL) {
            *out_standard_code = 1;
            *out_w = 0;
            *out_h = 0;
            *out_hot_x = 0;
            *out_hot_y = 0;
            *out_hash = 0x1000000000000001ULL;
            return true;
        }

        NSSize pt_size = img.size;
        uint32_t w = (uint32_t)lround(pt_size.width > 0.0 ? pt_size.width : 24.0);
        uint32_t h = (uint32_t)lround(pt_size.height > 0.0 ? pt_size.height : 24.0);
        if (w < 1) w = 1;
        if (h < 1) h = 1;
        if (w > 64) w = 64;
        if (h > 64) h = 64;

        size_t needed = (size_t)w * (size_t)h * 4;
        if (needed > max_bgra_bytes) {
            *out_standard_code = 1;
            *out_hash = 0x1000000000000001ULL;
            return true;
        }

        memset(out_bgra, 0, needed);
        CGColorSpaceRef cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        if (cs == NULL) {
            return false;
        }
        CGContextRef ctx = CGBitmapContextCreate(
            out_bgra,
            (size_t)w,
            (size_t)h,
            8,
            (size_t)w * 4,
            cs,
            (CGBitmapInfo)kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little
        );
        CGColorSpaceRelease(cs);
        if (ctx == NULL) {
            return false;
        }
        CGContextSetInterpolationQuality(ctx, kCGInterpolationHigh);
        NSRect rect = NSMakeRect(0.0, 0.0, (CGFloat)w, (CGFloat)h);
        CGImageRef cg_img = [img CGImageForProposedRect:&rect context:nil hints:nil];
        if (cg_img != NULL) {
            CGContextDrawImage(ctx, CGRectMake(0.0, 0.0, (CGFloat)w, (CGFloat)h), cg_img);
        } else {
            NSGraphicsContext *prev = [NSGraphicsContext currentContext];
            NSGraphicsContext *ns_ctx = [NSGraphicsContext graphicsContextWithCGContext:ctx flipped:NO];
            [NSGraphicsContext setCurrentContext:ns_ctx];
            [img drawInRect:rect fromRect:NSZeroRect operation:NSCompositingOperationCopy fraction:1.0];
            [NSGraphicsContext setCurrentContext:prev];
        }
        CGContextRelease(ctx);

        NSPoint hot = cur.hotSpot;
        double sx = pt_size.width > 0.0 ? ((double)w / pt_size.width) : 1.0;
        double sy = pt_size.height > 0.0 ? ((double)h / pt_size.height) : 1.0;
        uint32_t hx = hot.x > 0.0 ? (uint32_t)lround(hot.x * sx) : 0;
        uint32_t hy = hot.y > 0.0 ? (uint32_t)lround(hot.y * sy) : 0;
        if (hx >= w) hx = w - 1;
        if (hy >= h) hy = h - 1;

        *out_standard_code = 0;
        *out_w = w;
        *out_h = h;
        *out_hot_x = hx;
        *out_hot_y = hy;
        *out_hash = fnv1a64(out_bgra, needed) ^ (((uint64_t)w << 48) | ((uint64_t)h << 32) | ((uint64_t)hx << 16) | (uint64_t)hy);
        return true;
    }
}

typedef void (*anyremote_sys_event_cb)(void *ctx);

@interface AnyRemoteSystemMonitor : NSObject
@property (nonatomic, assign) void *ctx;
@property (nonatomic, assign) anyremote_sys_event_cb displayCb;
@property (nonatomic, assign) anyremote_sys_event_cb wakeCb;
@property (nonatomic, assign) BOOL stopped;
@end

@implementation AnyRemoteSystemMonitor

- (void)handleWakeOrUnlock:(NSNotification *)note {
    (void)note;
    if (!self.stopped && self.wakeCb != NULL) {
        self.wakeCb(self.ctx);
    }
}

@end

static void anyremote_display_reconfig_cb(
    CGDirectDisplayID display,
    CGDisplayChangeSummaryFlags flags,
    void *userInfo
) {
    (void)display;
    if ((flags & kCGDisplayBeginConfigurationFlag) != 0) {
        return;
    }
    if (userInfo == NULL) {
        return;
    }
    AnyRemoteSystemMonitor *mon = (__bridge AnyRemoteSystemMonitor *)userInfo;
    if (!mon.stopped && mon.displayCb != NULL) {
        mon.displayCb(mon.ctx);
    }
}

void *anyremote_macos_start_system_monitor(
    void *ctx,
    anyremote_sys_event_cb on_display_change,
    anyremote_sys_event_cb on_wake
) {
    @autoreleasepool {
        AnyRemoteSystemMonitor *mon = [[AnyRemoteSystemMonitor alloc] init];
        mon.ctx = ctx;
        mon.displayCb = on_display_change;
        mon.wakeCb = on_wake;
        mon.stopped = NO;

        void *raw = (__bridge_retained void *)mon;
        CGDisplayRegisterReconfigurationCallback(anyremote_display_reconfig_cb, raw);

        NSNotificationCenter *ws_nc = [[NSWorkspace sharedWorkspace] notificationCenter];
        [ws_nc addObserver:mon
                  selector:@selector(handleWakeOrUnlock:)
                      name:NSWorkspaceDidWakeNotification
                    object:nil];
        [ws_nc addObserver:mon
                  selector:@selector(handleWakeOrUnlock:)
                      name:NSWorkspaceScreensDidWakeNotification
                    object:nil];

        NSDistributedNotificationCenter *dist_nc = [NSDistributedNotificationCenter defaultCenter];
        [dist_nc addObserver:mon
                    selector:@selector(handleWakeOrUnlock:)
                        name:@"com.apple.screenIsUnlocked"
                      object:nil];

        return raw;
    }
}

void anyremote_macos_stop_system_monitor(void *raw_handle) {
    if (raw_handle == NULL) {
        return;
    }
    @autoreleasepool {
        AnyRemoteSystemMonitor *mon = (__bridge_transfer AnyRemoteSystemMonitor *)raw_handle;
        mon.stopped = YES;
        mon.displayCb = NULL;
        mon.wakeCb = NULL;
        CGDisplayRemoveReconfigurationCallback(anyremote_display_reconfig_cb, raw_handle);
        [[[NSWorkspace sharedWorkspace] notificationCenter] removeObserver:mon];
        [[NSDistributedNotificationCenter defaultCenter] removeObserver:mon];
    }
}

typedef bool (*anyremote_host_promise_fetch_cb)(
    void *ctx,
    uint64_t generation,
    uint32_t entry_index,
    const char *dest_path_utf8
);

typedef void (*anyremote_host_promise_release_cb)(void *ctx);

@interface AnyRemoteHostPromiseBatch : NSObject
@property (nonatomic, assign) void *ctx;
@property (nonatomic, assign) anyremote_host_promise_fetch_cb fetchCb;
@property (nonatomic, assign) anyremote_host_promise_release_cb releaseCb;
@end

@implementation AnyRemoteHostPromiseBatch
- (void)dealloc {
    if (self.ctx != NULL && self.releaseCb != NULL) {
        self.releaseCb(self.ctx);
        self.ctx = NULL;
    }
}
@end

@interface AnyRemoteHostPromiseDelegate : NSObject <NSFilePromiseProviderDelegate>
@property (nonatomic, strong) AnyRemoteHostPromiseBatch *batch;
@property (nonatomic, assign) uint64_t generation;
@property (nonatomic, assign) uint32_t entryIndex;
@property (nonatomic, copy) NSString *fileName;
@end

@implementation AnyRemoteHostPromiseDelegate

+ (NSOperationQueue *)sharedQueue {
    static NSOperationQueue *queue = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        queue = [[NSOperationQueue alloc] init];
        queue.name = @"dev.anyremote.host.filePromiseQueue";
        queue.maxConcurrentOperationCount = 2;
    });
    return queue;
}

- (NSString *)filePromiseProvider:(NSFilePromiseProvider *)filePromiseProvider
                  fileNameForType:(NSString *)fileType {
    (void)filePromiseProvider;
    (void)fileType;
    return self.fileName ?: @"remote-file";
}

- (NSOperationQueue *)operationQueueForFilePromiseProvider:(NSFilePromiseProvider *)filePromiseProvider {
    (void)filePromiseProvider;
    return [AnyRemoteHostPromiseDelegate sharedQueue];
}

- (void)filePromiseProvider:(NSFilePromiseProvider *)filePromiseProvider
          writePromiseToURL:(NSURL *)url
          completionHandler:(void (^)(NSError * _Nullable))completionHandler {
    (void)filePromiseProvider;
    const char *destPath = url.path.UTF8String;
    if (destPath == NULL || self.batch == nil || self.batch.fetchCb == NULL) {
        NSError *err = [NSError errorWithDomain:@"dev.anyremote.clipboard"
                                           code:-1
                                       userInfo:@{ NSLocalizedDescriptionKey: @"Invalid file promise target" }];
        completionHandler(err);
        return;
    }
    BOOL ok = self.batch.fetchCb(self.batch.ctx, self.generation, self.entryIndex, destPath);
    if (ok) {
        completionHandler(nil);
    } else {
        NSError *err = [NSError errorWithDomain:@"dev.anyremote.clipboard"
                                           code:-2
                                       userInfo:@{ NSLocalizedDescriptionKey: @"Remote ARC1 file transfer failed" }];
        completionHandler(err);
    }
}

@end

static NSArray<AnyRemoteHostPromiseDelegate *> *gHostActivePromiseDelegates = nil;

intptr_t anyremote_host_write_file_promises(
    uint64_t generation,
    const char *const *names_utf8,
    const uint32_t *entry_indices,
    size_t count,
    void *ctx,
    anyremote_host_promise_fetch_cb fetch_cb,
    anyremote_host_promise_release_cb release_cb
) {
    if (names_utf8 == NULL || entry_indices == NULL || count == 0 || fetch_cb == NULL) {
        if (ctx != NULL && release_cb != NULL) {
            release_cb(ctx);
        }
        return -1;
    }
    @autoreleasepool {
        AnyRemoteHostPromiseBatch *batch = [[AnyRemoteHostPromiseBatch alloc] init];
        batch.ctx = ctx;
        batch.fetchCb = fetch_cb;
        batch.releaseCb = release_cb;

        NSMutableArray<NSFilePromiseProvider *> *providers = [NSMutableArray arrayWithCapacity:count];
        NSMutableArray<AnyRemoteHostPromiseDelegate *> *delegates = [NSMutableArray arrayWithCapacity:count];

        for (size_t i = 0; i < count; i++) {
            if (names_utf8[i] == NULL) {
                continue;
            }
            NSString *name = [NSString stringWithUTF8String:names_utf8[i]];
            if (name == nil || name.length == 0) {
                continue;
            }
            AnyRemoteHostPromiseDelegate *del = [[AnyRemoteHostPromiseDelegate alloc] init];
            del.batch = batch;
            del.generation = generation;
            del.entryIndex = entry_indices[i];
            del.fileName = name;

            NSFilePromiseProvider *provider =
                [[NSFilePromiseProvider alloc] initWithFileType:@"public.data" delegate:del];
            [delegates addObject:del];
            [providers addObject:provider];
        }

        if (providers.count == 0) {
            return -1;
        }

        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        if (pb == nil) {
            return -1;
        }
        [pb clearContents];
        BOOL ok = [pb writeObjects:providers];
        if (!ok) {
            return -1;
        }
        gHostActivePromiseDelegates = [delegates copy];
        return (intptr_t)[pb changeCount];
    }
}
