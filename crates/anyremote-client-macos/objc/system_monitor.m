// Event-driven macOS display hotplug, sleep/wake, and screen-unlock monitor
// for `anyremote-client-macos`. Uses client-scoped symbol and class names so
// linking alongside `anyremote-host-macos` has zero Objective-C/C collisions.

#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>

typedef void (*anyremote_client_sys_event_cb)(void *ctx);

@interface AnyRemoteClientSystemMonitor : NSObject
@property (nonatomic, assign) void *ctx;
@property (nonatomic, assign) anyremote_client_sys_event_cb displayCb;
@property (nonatomic, assign) anyremote_client_sys_event_cb wakeCb;
@property (nonatomic, assign) BOOL stopped;
@end

@implementation AnyRemoteClientSystemMonitor
- (void)handleWakeOrUnlock:(NSNotification *)note {
    (void)note;
    @synchronized(self) {
        if (!self.stopped && self.wakeCb != NULL && self.ctx != NULL) {
            self.wakeCb(self.ctx);
        }
    }
}
@end

static void anyremote_client_display_reconfig_cb(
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
    AnyRemoteClientSystemMonitor *mon = (__bridge AnyRemoteClientSystemMonitor *)userInfo;
    @synchronized(mon) {
        if (!mon.stopped && mon.displayCb != NULL && mon.ctx != NULL) {
            mon.displayCb(mon.ctx);
        }
    }
}

void *anyremote_client_macos_start_system_monitor(
    void *ctx,
    anyremote_client_sys_event_cb on_display_change,
    anyremote_client_sys_event_cb on_wake
) {
    @autoreleasepool {
        AnyRemoteClientSystemMonitor *mon = [[AnyRemoteClientSystemMonitor alloc] init];
        mon.ctx = ctx;
        mon.displayCb = on_display_change;
        mon.wakeCb = on_wake;
        mon.stopped = NO;

        void *raw = (__bridge_retained void *)mon;
        CGDisplayRegisterReconfigurationCallback(anyremote_client_display_reconfig_cb, raw);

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

void anyremote_client_macos_stop_system_monitor(void *raw_handle) {
    if (raw_handle == NULL) {
        return;
    }
    @autoreleasepool {
        AnyRemoteClientSystemMonitor *mon =
            (__bridge_transfer AnyRemoteClientSystemMonitor *)raw_handle;
        // Unregister first, then synchronize with any in-flight callback before
        // returning so Rust can safely drop `MonitorCtx` with zero UAF window.
        CGDisplayRemoveReconfigurationCallback(anyremote_client_display_reconfig_cb, raw_handle);
        [[[NSWorkspace sharedWorkspace] notificationCenter] removeObserver:mon];
        [[NSDistributedNotificationCenter defaultCenter] removeObserver:mon];
        @synchronized(mon) {
            mon.stopped = YES;
            mon.ctx = NULL;
            mon.displayCb = NULL;
            mon.wakeCb = NULL;
        }
    }
}
