#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>

#include <stdint.h>

typedef void (*anyremote_sck_frame_cb)(
    void *ctx,
    CVPixelBufferRef pixel_buffer,
    int64_t pts_100ns
);

typedef void (*anyremote_sck_error_cb)(
    void *ctx,
    int32_t code
);

@interface AnyRemoteSckDelegate : NSObject <SCStreamOutput, SCStreamDelegate>
@property (nonatomic, assign) void *ctx;
@property (nonatomic, assign) anyremote_sck_frame_cb frameCb;
@property (nonatomic, assign) anyremote_sck_error_cb errorCb;
@property (nonatomic, strong) SCStream *stream;
@property (nonatomic, strong) dispatch_queue_t queue;
@end

@implementation AnyRemoteSckDelegate

- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type {
    if (type != SCStreamOutputTypeScreen || !sampleBuffer || !self.frameCb) {
        return;
    }
    if (!CMSampleBufferIsValid(sampleBuffer) || !CMSampleBufferDataIsReady(sampleBuffer)) {
        return;
    }

    // Filter out ScreenCaptureKit idle / blank status frames so only complete
    // IOSurface-backed frames reach the VideoToolbox hardware encoder.
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    if (attachments && CFArrayGetCount(attachments) > 0) {
        CFDictionaryRef dict = (CFDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
        if (dict) {
            NSNumber *status =
                (__bridge NSNumber *)CFDictionaryGetValue(dict, (__bridge const void *)SCStreamFrameInfoStatus);
            if (status != nil && status.integerValue != SCFrameStatusComplete) {
                return;
            }
        }
    }

    CVImageBufferRef imageBuffer = CMSampleBufferGetImageBuffer(sampleBuffer);
    if (!imageBuffer) {
        return;
    }

    CMTime pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer);
    int64_t pts_100ns = 0;
    if (CMTIME_IS_VALID(pts) && pts.timescale > 0) {
        pts_100ns = (int64_t)(((__int128)pts.value * 10000000) / pts.timescale);
    }

    // Retain the IOSurface-backed CVPixelBuffer for zero-copy handoff to Rust / VideoToolbox.
    CVPixelBufferRetain(imageBuffer);
    self.frameCb(self.ctx, imageBuffer, pts_100ns);
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    if (self.errorCb) {
        int32_t code = error ? (int32_t)error.code : -1;
        self.errorCb(self.ctx, code);
    }
}

@end

/// Starts an event-driven ScreenCaptureKit SCStream delivering IOSurface-backed
/// 420v (NV12) CVPixelBuffers directly to `frame_cb`.
///
/// `target_kind`: 0 = display (`target_id` is CGDirectDisplayID),
///                1 = single window (`target_id` is CGWindowID).
/// Returns an opaque retained handle on success, or NULL on failure/unpermitted.
void *anyremote_sck_start(
    uint32_t target_kind,
    uint32_t target_id,
    uint32_t width,
    uint32_t height,
    uint32_t max_fps,
    void *ctx,
    anyremote_sck_frame_cb frame_cb,
    anyremote_sck_error_cb error_cb
) {
    @autoreleasepool {
        if (!CGPreflightScreenCaptureAccess()) {
            return NULL;
        }
        if (@available(macOS 12.3, *)) {
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            __block SCShareableContent *contentOut = nil;
            __block NSError *contentErr = nil;

            [SCShareableContent
                getShareableContentExcludingDesktopWindows:NO
                                       onScreenWindowsOnly:YES
                                         completionHandler:^(SCShareableContent *content, NSError *error) {
                contentOut = content;
                contentErr = error;
                dispatch_semaphore_signal(sem);
            }];

            dispatch_time_t timeout = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC));
            if (dispatch_semaphore_wait(sem, timeout) != 0 || contentErr != nil || contentOut == nil) {
                return NULL;
            }

            SCContentFilter *filter = nil;
            if (target_kind == 1) {
                SCWindow *matchedWindow = nil;
                for (SCWindow *w in contentOut.windows) {
                    if (w.windowID == target_id) {
                        matchedWindow = w;
                        break;
                    }
                }
                if (matchedWindow == nil) {
                    return NULL;
                }
                filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:matchedWindow];
            } else {
                SCDisplay *matchedDisplay = nil;
                for (SCDisplay *d in contentOut.displays) {
                    if (d.displayID == target_id) {
                        matchedDisplay = d;
                        break;
                    }
                }
                if (matchedDisplay == nil) {
                    matchedDisplay = contentOut.displays.firstObject;
                }
                if (matchedDisplay == nil) {
                    return NULL;
                }
                filter = [[SCContentFilter alloc] initWithDisplay:matchedDisplay excludingWindows:@[]];
            }

            SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
            cfg.width = width > 16 ? width : 16;
            cfg.height = height > 16 ? height : 16;
            cfg.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
            cfg.showsCursor = YES;
            cfg.queueDepth = 3;
            uint32_t fps = max_fps > 0 ? max_fps : 60;
            cfg.minimumFrameInterval = CMTimeMake(1, (int32_t)fps);

            AnyRemoteSckDelegate *delegate = [[AnyRemoteSckDelegate alloc] init];
            delegate.ctx = ctx;
            delegate.frameCb = frame_cb;
            delegate.errorCb = error_cb;
            delegate.queue = dispatch_queue_create("com.anyremote.sck.capture", DISPATCH_QUEUE_SERIAL);

            SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:delegate];
            NSError *addErr = nil;
            BOOL added = [stream addStreamOutput:delegate
                                            type:SCStreamOutputTypeScreen
                              sampleHandlerQueue:delegate.queue
                                           error:&addErr];
            if (!added || addErr != nil) {
                return NULL;
            }
            delegate.stream = stream;

            dispatch_semaphore_t startSem = dispatch_semaphore_create(0);
            __block NSError *startErr = nil;
            [stream startCaptureWithCompletionHandler:^(NSError *error) {
                startErr = error;
                dispatch_semaphore_signal(startSem);
            }];

            dispatch_time_t startTimeout = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC));
            if (dispatch_semaphore_wait(startSem, startTimeout) != 0 || startErr != nil) {
                return NULL;
            }

            return (__bridge_retained void *)delegate;
        }
        return NULL;
    }
}

void anyremote_sck_stop_and_destroy(void *raw_handle) {
    if (!raw_handle) {
        return;
    }
    @autoreleasepool {
        AnyRemoteSckDelegate *delegate = (__bridge_transfer AnyRemoteSckDelegate *)raw_handle;
        delegate.frameCb = NULL;
        delegate.errorCb = NULL;
        if (delegate.stream != nil) {
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            [delegate.stream stopCaptureWithCompletionHandler:^(NSError * _Nullable error) {
                (void)error;
                dispatch_semaphore_signal(sem);
            }];
            dispatch_time_t timeout = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1 * NSEC_PER_SEC));
            dispatch_semaphore_wait(sem, timeout);
            delegate.stream = nil;
        }
    }
}
