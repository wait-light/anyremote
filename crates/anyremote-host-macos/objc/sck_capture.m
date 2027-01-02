#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreAudio/CoreAudioTypes.h>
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
                                       onScreenWindowsOnly:NO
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
            SCWindow *matchedWindow = nil;
            SCDisplay *popupOwnerDisplay = nil;
            BOOL usingDisplayFilterForWindow = NO;
            if (target_kind == 1) {
                for (SCWindow *w in contentOut.windows) {
                    if (w.windowID == target_id) {
                        matchedWindow = w;
                        break;
                    }
                }
                if (matchedWindow == nil) {
                    return NULL;
                }
                // Check if this application currently owns any elevated visible popup/sheet
                // windows on the same display. If so, capture the application family on that
                // display (excluding other layer-0 main windows) so popups/menus remain visible;
                // otherwise use `initWithDesktopIndependentWindow:` for zero-shadow 1:1 capture.
                SCRunningApplication *ownerApp = matchedWindow.owningApplication;
                BOOL hasActivePopup = NO;
                NSMutableArray<SCWindow *> *exceptWindows = [NSMutableArray array];
                if (ownerApp != nil) {
                    for (SCWindow *w in contentOut.windows) {
                        if (w.owningApplication.processID != ownerApp.processID) {
                            continue;
                        }
                        if (w.windowID == matchedWindow.windowID) {
                            continue;
                        }
                        if (w.windowLayer > 0 && w.windowLayer < 1000 && w.isOnScreen &&
                            w.frame.size.width > 1.0 && w.frame.size.height > 1.0) {
                            hasActivePopup = YES;
                        } else if (w.windowLayer == 0) {
                            [exceptWindows addObject:w];
                        }
                    }
                }
                SCDisplay *ownerDisplay = nil;
                if (hasActivePopup) {
                    CGPoint center = CGPointMake(
                        CGRectGetMidX(matchedWindow.frame),
                        CGRectGetMidY(matchedWindow.frame)
                    );
                    for (SCDisplay *d in contentOut.displays) {
                        if (CGRectContainsPoint(d.frame, center)) {
                            ownerDisplay = d;
                            break;
                        }
                    }
                }
                if (hasActivePopup && ownerApp != nil && ownerDisplay != nil) {
                    filter = [[SCContentFilter alloc]
                             initWithDisplay:ownerDisplay
                       includingApplications:@[ownerApp]
                            exceptingWindows:exceptWindows];
                    popupOwnerDisplay = ownerDisplay;
                    usingDisplayFilterForWindow = YES;
                } else {
                    filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:matchedWindow];
                }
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
            if (matchedWindow == nil) {
                if (@available(macOS 14.0, *)) {
                    // On exact 1:1 Retina display capture, disable SCK resampling so
                    // GPU pixels blit straight into the 420v buffer without 1px subpixel shimmer.
                    const CGFloat expectedW = filter.contentRect.size.width * (CGFloat)filter.pointPixelScale;
                    const CGFloat expectedH = filter.contentRect.size.height * (CGFloat)filter.pointPixelScale;
                    if (fabs(expectedW - (CGFloat)cfg.width) <= 1.0 &&
                        fabs(expectedH - (CGFloat)cfg.height) <= 1.0) {
                        cfg.scalesToFit = NO;
                    }
                }
            }
            if (matchedWindow != nil) {
                // `SCStreamConfiguration.sourceRect` on a desktop-independent window
                // filter is in window-local coordinates rooted at (0, 0), NOT screen-global
                // coordinates (`filter.contentRect.origin` is the window's screen origin,
                // e.g. y=38 below the menu bar). Always anchor `sourceRect` at (0, 0) and
                // pin its size to `matchedWindow.frame.size` so owned menus cannot expand
                // the capture bounds and no top/left offset is ever cropped off.
                CGFloat srcW = matchedWindow.frame.size.width;
                CGFloat srcH = matchedWindow.frame.size.height;
                if (srcW <= 0.0 || srcH <= 0.0) {
                    if (@available(macOS 14.0, *)) {
                        srcW = filter.contentRect.size.width;
                        srcH = filter.contentRect.size.height;
                    }
                }
                if (srcW > 0.0 && srcH > 0.0) {
                    const CGFloat outputWidth = (CGFloat)cfg.width;
                    const CGFloat outputHeight = (CGFloat)cfg.height;
                    const BOOL exactOneToOne =
                        fabs(srcW - outputWidth) <= 1.0 &&
                        fabs(srcH - outputHeight) <= 1.0;
                    CGFloat srcX = 0.0;
                    CGFloat srcY = 0.0;
                    if (usingDisplayFilterForWindow && popupOwnerDisplay != nil) {
                        // Display-level `SCContentFilter` coordinates are relative to
                        // `ownerDisplay.frame.origin`, NOT window-local (0, 0).
                        srcX = matchedWindow.frame.origin.x - popupOwnerDisplay.frame.origin.x;
                        srcY = matchedWindow.frame.origin.y - popupOwnerDisplay.frame.origin.y;
                    }
                    cfg.sourceRect = CGRectMake(
                        srcX,
                        srcY,
                        exactOneToOne ? fmin(srcW, outputWidth) : srcW,
                        exactOneToOne ? fmin(srcH, outputHeight) : srcH
                    );
                    cfg.destinationRect = CGRectMake(0.0, 0.0, outputWidth, outputHeight);
                    cfg.scalesToFit = !exactOneToOne;
                    if (@available(macOS 14.0, *)) {
                        cfg.preservesAspectRatio = NO;
                    }
                }
            }
            cfg.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
            // Convert macOS Display P3 to sRGB and encode YCbCr with Rec.709 so
            // Windows D3D11 / Media Foundation NV12->RGB rendering matches macOS colors.
            cfg.colorSpaceName = kCGColorSpaceSRGB;
            cfg.colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2;
            // Do not bake the macOS cursor into the video stream; the client renders its own cursor.
            cfg.showsCursor = NO;
            if (@available(macOS 14.0, *)) {
                // Exclude macOS single-window drop shadow so opaque 420v frames have no black halo.
                cfg.ignoreShadowsSingleWindow = YES;
            }
            // Match the system window chrome background color so any unclipped corner pixels
            // under a framed Windows titlebar blend naturally instead of showing stark black.
            CGColorRef bgColor = [NSColor windowBackgroundColor].CGColor;
            if (bgColor != NULL) {
                cfg.backgroundColor = bgColor;
            }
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

// ============================================================================
// ScreenCaptureKit System & Per-App Audio Capture (48 kHz Stereo PCM16)
// ============================================================================

typedef void (*anyremote_sck_audio_cb)(
    void *ctx,
    const int16_t *interleaved_s16,
    uint32_t frame_count,
    uint64_t pts_100ns,
    bool silent
);

@interface AnyRemoteSckAudioDelegate : NSObject <SCStreamOutput, SCStreamDelegate>
@property (nonatomic, assign) void *ctx;
@property (nonatomic, assign) anyremote_sck_audio_cb audioCb;
@property (nonatomic, assign) anyremote_sck_error_cb errorCb;
@property (nonatomic, strong) SCStream *stream;
@property (nonatomic, strong) dispatch_queue_t queue;
@end

static inline int16_t float_to_s16(float v) {
    if (v >= 1.0f) return 32767;
    if (v <= -1.0f) return -32768;
    return (int16_t)(v * 32767.0f);
}

@implementation AnyRemoteSckAudioDelegate

- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type {
    if (type != SCStreamOutputTypeAudio || !sampleBuffer || !self.audioCb) {
        return;
    }
    if (!CMSampleBufferIsValid(sampleBuffer) || !CMSampleBufferDataIsReady(sampleBuffer)) {
        return;
    }

    CMItemCount numSamples = CMSampleBufferGetNumSamples(sampleBuffer);
    if (numSamples <= 0) {
        return;
    }

    CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sampleBuffer);
    const AudioStreamBasicDescription *asbd =
        fmt ? CMAudioFormatDescriptionGetStreamBasicDescription(fmt) : NULL;
    if (!asbd || asbd->mFormatID != kAudioFormatLinearPCM) {
        return;
    }

    // Reserve enough space for AudioBufferList with up to 2 buffers (stereo non-interleaved).
    uint8_t ablStorage[sizeof(AudioBufferList) + sizeof(AudioBuffer) * 2];
    AudioBufferList *abl = (AudioBufferList *)ablStorage;
    CMBlockBufferRef blockBuffer = NULL;
    OSStatus status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer,
        NULL,
        abl,
        sizeof(ablStorage),
        NULL,
        NULL,
        kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
        &blockBuffer
    );
    if (status != noErr || !blockBuffer) {
        if (blockBuffer) CFRelease(blockBuffer);
        return;
    }

    CMTime pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer);
    uint64_t pts_100ns = 0;
    if (CMTIME_IS_VALID(pts) && pts.timescale > 0 && pts.value > 0) {
        pts_100ns = (uint64_t)(((__int128)pts.value * 10000000) / pts.timescale);
    }

    uint32_t frames = (uint32_t)numSamples;
    if (frames > 4096) {
        frames = 4096;
    }
    int16_t pcm[4096 * 2];
    bool allSilent = true;
    bool isFloat = (asbd->mFormatFlags & kAudioFormatFlagIsFloat) != 0;
    bool isNonInterleaved = (asbd->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;

    if (isFloat && asbd->mBitsPerChannel == 32) {
        if (isNonInterleaved && abl->mNumberBuffers >= 2 &&
            abl->mBuffers[0].mData && abl->mBuffers[1].mData) {
            const float *left = (const float *)abl->mBuffers[0].mData;
            const float *right = (const float *)abl->mBuffers[1].mData;
            for (uint32_t i = 0; i < frames; i++) {
                int16_t l = float_to_s16(left[i]);
                int16_t r = float_to_s16(right[i]);
                if (l != 0 || r != 0) allSilent = false;
                pcm[i * 2] = l;
                pcm[i * 2 + 1] = r;
            }
        } else if (!isNonInterleaved && abl->mNumberBuffers >= 1 && abl->mBuffers[0].mData) {
            const float *src = (const float *)abl->mBuffers[0].mData;
            uint32_t ch = asbd->mChannelsPerFrame > 0 ? asbd->mChannelsPerFrame : 2;
            for (uint32_t i = 0; i < frames; i++) {
                int16_t l = float_to_s16(src[i * ch]);
                int16_t r = (ch >= 2) ? float_to_s16(src[i * ch + 1]) : l;
                if (l != 0 || r != 0) allSilent = false;
                pcm[i * 2] = l;
                pcm[i * 2 + 1] = r;
            }
        } else {
            CFRelease(blockBuffer);
            return;
        }
    } else if (!isFloat && asbd->mBitsPerChannel == 16 && !isNonInterleaved &&
               abl->mNumberBuffers >= 1 && abl->mBuffers[0].mData) {
        const int16_t *src = (const int16_t *)abl->mBuffers[0].mData;
        uint32_t ch = asbd->mChannelsPerFrame > 0 ? asbd->mChannelsPerFrame : 2;
        for (uint32_t i = 0; i < frames; i++) {
            int16_t l = src[i * ch];
            int16_t r = (ch >= 2) ? src[i * ch + 1] : l;
            if (l != 0 || r != 0) allSilent = false;
            pcm[i * 2] = l;
            pcm[i * 2 + 1] = r;
        }
    } else {
        CFRelease(blockBuffer);
        return;
    }

    CFRelease(blockBuffer);
    self.audioCb(self.ctx, pcm, frames, pts_100ns, allSilent);
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    if (self.errorCb) {
        int32_t code = error ? (int32_t)error.code : -1;
        self.errorCb(self.ctx, code);
    }
}

@end

/// Starts an event-driven ScreenCaptureKit audio capture stream (48 kHz stereo).
/// `target_pid == 0` captures system-wide audio (excluding current process);
/// `target_pid > 0` captures audio for the specified application PID.
void *anyremote_sck_audio_start(
    uint32_t target_pid,
    void *ctx,
    anyremote_sck_audio_cb audio_cb,
    anyremote_sck_error_cb error_cb
) {
    @autoreleasepool {
        if (!CGPreflightScreenCaptureAccess()) {
            return NULL;
        }
        if (@available(macOS 13.0, *)) {
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            __block SCShareableContent *contentOut = nil;
            __block NSError *contentErr = nil;

            [SCShareableContent
                getShareableContentExcludingDesktopWindows:NO
                                       onScreenWindowsOnly:NO
                                         completionHandler:^(SCShareableContent *content, NSError *error) {
                contentOut = content;
                contentErr = error;
                dispatch_semaphore_signal(sem);
            }];

            dispatch_time_t timeout = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC));
            if (dispatch_semaphore_wait(sem, timeout) != 0 || contentErr != nil || contentOut == nil) {
                return NULL;
            }

            SCDisplay *mainDisplay = contentOut.displays.firstObject;
            if (mainDisplay == nil) {
                return NULL;
            }

            SCContentFilter *filter = nil;
            if (target_pid != 0) {
                SCRunningApplication *matchedApp = nil;
                for (SCRunningApplication *app in contentOut.applications) {
                    if (app.processID == (pid_t)target_pid) {
                        matchedApp = app;
                        break;
                    }
                }
                if (matchedApp == nil) {
                    return NULL;
                }
                filter = [[SCContentFilter alloc] initWithDisplay:mainDisplay
                                             includingApplications:@[matchedApp]
                                                  exceptingWindows:@[]];
            } else {
                filter = [[SCContentFilter alloc] initWithDisplay:mainDisplay excludingWindows:@[]];
            }

            SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
            cfg.capturesAudio = YES;
            cfg.excludesCurrentProcessAudio = YES;
            cfg.sampleRate = 48000;
            cfg.channelCount = 2;
            // Minimal dummy video config since we only attach SCStreamOutputTypeAudio.
            cfg.width = 2;
            cfg.height = 2;
            cfg.minimumFrameInterval = CMTimeMake(1, 1);

            AnyRemoteSckAudioDelegate *delegate = [[AnyRemoteSckAudioDelegate alloc] init];
            delegate.ctx = ctx;
            delegate.audioCb = audio_cb;
            delegate.errorCb = error_cb;
            delegate.queue = dispatch_queue_create("com.anyremote.sck.audio", DISPATCH_QUEUE_SERIAL);

            SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:delegate];
            NSError *addErr = nil;
            BOOL added = [stream addStreamOutput:delegate
                                            type:SCStreamOutputTypeAudio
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

void anyremote_sck_audio_stop_and_destroy(void *raw_handle) {
    if (!raw_handle) {
        return;
    }
    @autoreleasepool {
        AnyRemoteSckAudioDelegate *delegate = (__bridge_transfer AnyRemoteSckAudioDelegate *)raw_handle;
        delegate.audioCb = NULL;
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

void anyremote_macos_activate_window(int32_t pid, int32_t origin_x, int32_t origin_y, bool has_origin) {
    if (pid <= 0) {
        return;
    }
    @autoreleasepool {
        // Use Accessibility API (`kAXFrontmostAttribute` + `kAXRaiseAction`) which
        // reliably brings background/covered windows and apps to the foreground on
        // macOS 14–27 even when AnyRemote itself is not the frontmost process.
        if (AXIsProcessTrusted()) {
            AXUIElementRef appElem = AXUIElementCreateApplication((pid_t)pid);
            if (appElem != NULL) {
                AXUIElementSetAttributeValue(appElem, kAXFrontmostAttribute, kCFBooleanTrue);

                CFTypeRef windowsVal = NULL;
                if (AXUIElementCopyAttributeValue(appElem, kAXWindowsAttribute, &windowsVal) == kAXErrorSuccess
                    && windowsVal != NULL
                    && CFGetTypeID(windowsVal) == CFArrayGetTypeID()) {
                    CFArrayRef windows = (CFArrayRef)windowsVal;
                    CFIndex count = CFArrayGetCount(windows);
                    AXUIElementRef bestWin = NULL;
                    double bestDist = 1e18;
                    for (CFIndex i = 0; i < count; i++) {
                        AXUIElementRef win = (AXUIElementRef)CFArrayGetValueAtIndex(windows, i);
                        if (win == NULL) {
                            continue;
                        }
                        if (!has_origin) {
                            bestWin = win;
                            break;
                        }
                        CFTypeRef posVal = NULL;
                        if (AXUIElementCopyAttributeValue(win, kAXPositionAttribute, &posVal) == kAXErrorSuccess
                            && posVal != NULL) {
                            CGPoint pos = CGPointZero;
                            if (AXValueGetValue((AXValueRef)posVal, kAXValueCGPointType, &pos)) {
                                double dx = pos.x - (double)origin_x;
                                double dy = pos.y - (double)origin_y;
                                double dist = dx * dx + dy * dy;
                                if (dist < bestDist) {
                                    bestDist = dist;
                                    bestWin = win;
                                }
                            }
                            CFRelease(posVal);
                        } else if (bestWin == NULL) {
                            bestWin = win;
                        }
                    }
                    if (bestWin != NULL) {
                        AXUIElementSetAttributeValue(bestWin, kAXMinimizedAttribute, kCFBooleanFalse);
                        AXUIElementSetAttributeValue(bestWin, kAXMainAttribute, kCFBooleanTrue);
                        AXUIElementPerformAction(bestWin, kAXRaiseAction);
                    }
                    CFRelease(windowsVal);
                }
                CFRelease(appElem);
            }
        }
    }
    dispatch_async(dispatch_get_main_queue(), ^{
        @autoreleasepool {
            NSRunningApplication *app =
                [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
            if (app != nil) {
                [app activateWithOptions:NSApplicationActivateIgnoringOtherApps];
            }
        }
    });
}

bool anyremote_macos_resize_window(
    int32_t pid,
    int32_t origin_x,
    int32_t origin_y,
    bool has_origin,
    uint32_t width,
    uint32_t height,
    uint32_t *actual_width,
    uint32_t *actual_height
) {
    if (pid <= 0 || width < 16 || height < 16) {
        return false;
    }
    __block bool resized = false;
    @autoreleasepool {
        if (!AXIsProcessTrusted()) {
            return false;
        }
        AXUIElementRef appElem = AXUIElementCreateApplication((pid_t)pid);
        if (appElem == NULL) {
            return false;
        }
        CFTypeRef windowsVal = NULL;
        if (AXUIElementCopyAttributeValue(appElem, kAXWindowsAttribute, &windowsVal) == kAXErrorSuccess
            && windowsVal != NULL
            && CFGetTypeID(windowsVal) == CFArrayGetTypeID()) {
            CFArrayRef windows = (CFArrayRef)windowsVal;
            CFIndex count = CFArrayGetCount(windows);
            AXUIElementRef bestWin = NULL;
            double bestDist = 1e18;
            for (CFIndex i = 0; i < count; i++) {
                AXUIElementRef win = (AXUIElementRef)CFArrayGetValueAtIndex(windows, i);
                if (win == NULL) {
                    continue;
                }
                if (!has_origin) {
                    bestWin = win;
                    break;
                }
                CFTypeRef posVal = NULL;
                if (AXUIElementCopyAttributeValue(win, kAXPositionAttribute, &posVal) == kAXErrorSuccess
                    && posVal != NULL) {
                    CGPoint pos = CGPointZero;
                    if (AXValueGetValue((AXValueRef)posVal, kAXValueCGPointType, &pos)) {
                        double dx = pos.x - (double)origin_x;
                        double dy = pos.y - (double)origin_y;
                        double dist = dx * dx + dy * dy;
                        if (dist < bestDist) {
                            bestDist = dist;
                            bestWin = win;
                        }
                    }
                    CFRelease(posVal);
                } else if (bestWin == NULL) {
                    bestWin = win;
                }
            }
            if (bestWin != NULL) {
                CGSize targetSize = CGSizeMake((CGFloat)width, (CGFloat)height);
                AXValueRef sizeVal = AXValueCreate(kAXValueCGSizeType, &targetSize);
                if (sizeVal != NULL) {
                    AXError err = AXUIElementSetAttributeValue(bestWin, kAXSizeAttribute, sizeVal);
                    CFRelease(sizeVal);
                    if (err == kAXErrorSuccess) {
                        resized = true;
                        uint32_t outW = width;
                        uint32_t outH = height;
                        CFTypeRef readVal = NULL;
                        if (AXUIElementCopyAttributeValue(bestWin, kAXSizeAttribute, &readVal) == kAXErrorSuccess
                            && readVal != NULL) {
                            CGSize readSize = CGSizeZero;
                            if (AXValueGetValue((AXValueRef)readVal, kAXValueCGSizeType, &readSize)
                                && readSize.width >= 16.0
                                && readSize.height >= 16.0) {
                                outW = (((uint32_t)llround(readSize.width)) & ~1u);
                                outH = (((uint32_t)llround(readSize.height)) & ~1u);
                                if (outW < 16) outW = 16;
                                if (outH < 16) outH = 16;
                            }
                            CFRelease(readVal);
                        }
                        if (actual_width != NULL) *actual_width = outW;
                        if (actual_height != NULL) *actual_height = outH;
                    }
                }
            }
            CFRelease(windowsVal);
        }
        CFRelease(appElem);
    }
    return resized;
}
