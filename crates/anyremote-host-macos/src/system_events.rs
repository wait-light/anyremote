//! Event-driven macOS display hotplug, sleep/wake, and screen-unlock monitor.
//!
//! Registers `CGDisplayRegisterReconfigurationCallback`, `NSWorkspaceDidWakeNotification`,
//! `NSWorkspaceScreensDidWakeNotification`, and `com.apple.screenIsUnlocked` so active
//! `SCStream` pipelines and display catalogs self-heal immediately without polling.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::Notify;

#[cfg(target_os = "macos")]
mod native {
    use super::*;
    use std::{ffi::c_void, ptr::NonNull};

    unsafe extern "C" {
        fn anyremote_macos_start_system_monitor(
            ctx: *mut c_void,
            on_display_change: unsafe extern "C" fn(*mut c_void),
            on_wake: unsafe extern "C" fn(*mut c_void),
        ) -> *mut c_void;
        fn anyremote_macos_stop_system_monitor(raw_handle: *mut c_void);
    }

    pub(super) struct MonitorCtx {
        pub(super) display_notify: Arc<Notify>,
        pub(super) wake_notify: Arc<Notify>,
        pub(super) display_events: Arc<AtomicU64>,
        pub(super) wake_events: Arc<AtomicU64>,
    }

    unsafe extern "C" fn on_display_trampoline(ctx: *mut c_void) {
        if ctx.is_null() {
            return;
        }
        // SAFETY: `ctx` is heap-pinned by `Box<MonitorCtx>` and stays valid until
        // `anyremote_macos_stop_system_monitor` completes in `Drop`.
        let holder = unsafe { &*(ctx as *const MonitorCtx) };
        holder.display_events.fetch_add(1, Ordering::Relaxed);
        holder.display_notify.notify_one();
    }

    unsafe extern "C" fn on_wake_trampoline(ctx: *mut c_void) {
        if ctx.is_null() {
            return;
        }
        // SAFETY: `ctx` is heap-pinned by `Box<MonitorCtx>` and stays valid until
        // `anyremote_macos_stop_system_monitor` completes in `Drop`.
        let holder = unsafe { &*(ctx as *const MonitorCtx) };
        holder.wake_events.fetch_add(1, Ordering::Relaxed);
        holder.wake_notify.notify_one();
    }

    pub(super) struct NativeMonitor {
        handle: Option<NonNull<c_void>>,
        _ctx: Box<MonitorCtx>,
    }

    // SAFETY: Objective-C handle is created once and destroyed strictly in `Drop`;
    // callbacks only touch atomic counters and `tokio::sync::Notify`.
    unsafe impl Send for NativeMonitor {}
    // SAFETY: All shared access is read-only or atomic/synchronized.
    unsafe impl Sync for NativeMonitor {}

    impl NativeMonitor {
        pub(super) fn start(
            display_notify: Arc<Notify>,
            wake_notify: Arc<Notify>,
            display_events: Arc<AtomicU64>,
            wake_events: Arc<AtomicU64>,
        ) -> Self {
            let mut ctx = Box::new(MonitorCtx {
                display_notify,
                wake_notify,
                display_events,
                wake_events,
            });
            // SAFETY: `ctx` is heap-pinned and dropped strictly AFTER `stop_system_monitor`.
            let raw = unsafe {
                anyremote_macos_start_system_monitor(
                    (ctx.as_mut() as *mut MonitorCtx).cast(),
                    on_display_trampoline,
                    on_wake_trampoline,
                )
            };
            Self {
                handle: NonNull::new(raw),
                _ctx: ctx,
            }
        }
    }

    impl Drop for NativeMonitor {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                // SAFETY: Unregisters CGDisplay and NSWorkspace observers before `_ctx` drops.
                unsafe { anyremote_macos_stop_system_monitor(handle.as_ptr()) };
            }
        }
    }
}

/// RAII macOS system event monitor emitting async notifications on display
/// hotplug/reconfiguration and sleep-wake/screen-unlock transitions.
pub struct MacSystemMonitor {
    display_notify: Arc<Notify>,
    wake_notify: Arc<Notify>,
    display_events: Arc<AtomicU64>,
    wake_events: Arc<AtomicU64>,
    #[cfg(target_os = "macos")]
    _native: native::NativeMonitor,
}

impl MacSystemMonitor {
    pub fn start() -> Self {
        let display_notify = Arc::new(Notify::new());
        let wake_notify = Arc::new(Notify::new());
        let display_events = Arc::new(AtomicU64::new(0));
        let wake_events = Arc::new(AtomicU64::new(0));
        #[cfg(target_os = "macos")]
        let _native = native::NativeMonitor::start(
            display_notify.clone(),
            wake_notify.clone(),
            display_events.clone(),
            wake_events.clone(),
        );
        Self {
            display_notify,
            wake_notify,
            display_events,
            wake_events,
            #[cfg(target_os = "macos")]
            _native,
        }
    }

    pub fn display_changed(&self) -> &Arc<Notify> {
        &self.display_notify
    }

    pub fn woke_or_unlocked(&self) -> &Arc<Notify> {
        &self.wake_notify
    }

    pub fn display_event_count(&self) -> u64 {
        self.display_events.load(Ordering::Relaxed)
    }

    pub fn wake_event_count(&self) -> u64 {
        self.wake_events.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_monitor_starts_and_stops_cleanly() {
        let mon = MacSystemMonitor::start();
        let _ = (mon.display_event_count(), mon.wake_event_count());
        drop(mon);
    }
}
