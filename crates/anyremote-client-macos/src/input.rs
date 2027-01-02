//! macOS `LocalInputAdapter` using CoreGraphics physical key state queries,
//! Accessibility permission verification, and `CGEventTap`-backed system shortcut
//! grabbing for full-desktop sessions.

use crate::keymap::{ModifierPolicy, hid_to_macos_keycode};
use anyremote_client_core::platform::{LocalInputAdapter, PhysicalKey, PlatformError};

#[cfg(target_os = "macos")]
mod native {
    use std::{
        ffi::c_void,
        ptr,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread::{self, JoinHandle},
    };

    // kCGEventSourceStateCombinedSessionState = 0
    const COMBINED_SESSION_STATE: i32 = 0;
    const K_CG_SESSION_EVENT_TAP: u32 = 1;
    const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
    const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;

    const K_CG_EVENT_KEY_DOWN: u32 = 10;
    const K_CG_EVENT_KEY_UP: u32 = 11;
    const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;

    const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
    const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
    const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

    // macOS virtual keycodes for system shortcuts to suppress in full-desktop mode.
    const KVK_TAB: i64 = 0x30;
    const KVK_SPACE: i64 = 0x31;
    const KVK_ANSI_H: i64 = 0x04;
    const KVK_ANSI_M: i64 = 0x2E;
    const KVK_LEFT_ARROW: i64 = 0x7B;
    const KVK_RIGHT_ARROW: i64 = 0x7C;
    const KVK_DOWN_ARROW: i64 = 0x7D;
    const KVK_UP_ARROW: i64 = 0x7E;

    type CFMachPortRef = *mut c_void;
    type CFRunLoopSourceRef = *mut c_void;
    type CFRunLoopRef = *mut c_void;
    type CFStringRef = *const c_void;
    type CGEventTapProxy = *mut c_void;
    type CGEventRef = *mut c_void;

    type CGEventTapCallBack = unsafe extern "C" fn(
        proxy: CGEventTapProxy,
        event_type: u32,
        event: CGEventRef,
        user_info: *mut c_void,
    ) -> CGEventRef;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
        fn CGEventTapCreate(
            tap: u32,
            place: u32,
            options: u32,
            events_of_interest: u64,
            callback: CGEventTapCallBack,
            user_info: *mut c_void,
        ) -> CFMachPortRef;
        fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
        fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
        fn CGEventGetFlags(event: CGEventRef) -> u64;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopCommonModes: CFStringRef;
        fn CFMachPortCreateRunLoopSource(
            allocator: *const c_void,
            port: CFMachPortRef,
            order: isize,
        ) -> CFRunLoopSourceRef;
        fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRun();
        fn CFRunLoopStop(rl: CFRunLoopRef);
        fn CFMachPortInvalidate(port: CFMachPortRef);
        fn CFRetain(cf: *const c_void) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }

    pub(super) fn is_keycode_down(keycode: u16) -> bool {
        // SAFETY: `CGEventSourceKeyState` is a thread-safe read-only CoreGraphics query.
        unsafe { CGEventSourceKeyState(COMBINED_SESSION_STATE, keycode) }
    }

    pub(super) fn is_accessibility_trusted() -> bool {
        // SAFETY: `AXIsProcessTrusted` is a read-only Accessibility trust check.
        unsafe { AXIsProcessTrusted() }
    }

    pub(super) type GrabKeyCallback = Arc<dyn Fn(u16, bool) + Send + Sync>;

    struct TapContext {
        tap: *mut c_void,
        active: Arc<AtomicBool>,
        on_key: Option<GrabKeyCallback>,
    }

    fn is_system_shortcut(keycode: i64, flags: u64) -> bool {
        let cmd = (flags & K_CG_EVENT_FLAG_MASK_COMMAND) != 0;
        let ctrl = (flags & K_CG_EVENT_FLAG_MASK_CONTROL) != 0;
        if cmd && matches!(keycode, KVK_TAB | KVK_SPACE | KVK_ANSI_H | KVK_ANSI_M) {
            return true;
        }
        if ctrl
            && matches!(
                keycode,
                KVK_LEFT_ARROW | KVK_RIGHT_ARROW | KVK_UP_ARROW | KVK_DOWN_ARROW
            )
        {
            return true;
        }
        false
    }

    unsafe extern "C" fn tap_callback(
        _proxy: CGEventTapProxy,
        event_type: u32,
        event: CGEventRef,
        user_info: *mut c_void,
    ) -> CGEventRef {
        if user_info.is_null() {
            return event;
        }
        // SAFETY: `user_info` points to the pinned `TapContext` alive for the runloop lifetime.
        let ctx = unsafe { &*(user_info as *const TapContext) };
        if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT {
            if ctx.active.load(Ordering::Acquire) && !ctx.tap.is_null() {
                // SAFETY: Re-enable the active tap after a transient WindowServer timeout.
                unsafe { CGEventTapEnable(ctx.tap, true) };
            }
            return event;
        }
        if !ctx.active.load(Ordering::Acquire) {
            return event;
        }
        if event_type == K_CG_EVENT_KEY_DOWN || event_type == K_CG_EVENT_KEY_UP {
            // SAFETY: Valid keyboard CGEventRef passed by CoreGraphics.
            let keycode =
                unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) };
            // SAFETY: Valid CGEventRef passed by CoreGraphics.
            let flags = unsafe { CGEventGetFlags(event) };
            if is_system_shortcut(keycode, flags) {
                // Forward the intercepted shortcut to the remote desktop session while
                // suppressing local macOS handling (Cmd+Tab, Spotlight, Mission Control).
                if let Some(cb) = &ctx.on_key
                    && let Ok(kc) = u16::try_from(keycode)
                {
                    cb(kc, event_type == K_CG_EVENT_KEY_DOWN);
                }
                return ptr::null_mut();
            }
        }
        event
    }

    struct SendRunLoop(CFRunLoopRef);
    // SAFETY: `CFRunLoopStop` and `CFRelease` are explicitly thread-safe in CoreFoundation.
    unsafe impl Send for SendRunLoop {}

    pub(super) struct SystemKeyGrabHandle {
        active: Arc<AtomicBool>,
        run_loop: Arc<Mutex<Option<SendRunLoop>>>,
        thread: Option<JoinHandle<()>>,
    }

    impl std::fmt::Debug for SystemKeyGrabHandle {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("SystemKeyGrabHandle")
                .field("active", &self.active.load(Ordering::Acquire))
                .finish()
        }
    }

    impl SystemKeyGrabHandle {
        pub(super) fn start(on_key: Option<GrabKeyCallback>) -> Result<Self, &'static str> {
            let active = Arc::new(AtomicBool::new(true));
            let active_bg = active.clone();
            let run_loop_slot: Arc<Mutex<Option<SendRunLoop>>> = Arc::new(Mutex::new(None));
            let run_loop_bg = run_loop_slot.clone();
            let (ready_tx, ready_rx) = mpsc::channel::<Result<(), &'static str>>();

            let thread = thread::Builder::new()
                .name("anyremote-macos-key-grab".into())
                .spawn(move || {
                    let mut ctx = Box::new(TapContext {
                        tap: ptr::null_mut(),
                        active: active_bg,
                        on_key,
                    });
                    let mask = (1u64 << K_CG_EVENT_KEY_DOWN) | (1u64 << K_CG_EVENT_KEY_UP);
                    // SAFETY: Creates a session-level event tap with our callback and context pointer.
                    let tap = unsafe {
                        CGEventTapCreate(
                            K_CG_SESSION_EVENT_TAP,
                            K_CG_HEAD_INSERT_EVENT_TAP,
                            K_CG_EVENT_TAP_OPTION_DEFAULT,
                            mask,
                            tap_callback,
                            (&mut *ctx as *mut TapContext).cast(),
                        )
                    };
                    if tap.is_null() {
                        let _ = ready_tx.send(Err("CGEventTapCreate returned null"));
                        return;
                    }
                    ctx.tap = tap;
                    // SAFETY: Valid CFMachPortRef returned by CGEventTapCreate.
                    let source = unsafe { CFMachPortCreateRunLoopSource(ptr::null(), tap, 0) };
                    if source.is_null() {
                        // SAFETY: Release tap on setup failure.
                        unsafe {
                            CFMachPortInvalidate(tap);
                            CFRelease(tap);
                        }
                        let _ = ready_tx.send(Err("CFMachPortCreateRunLoopSource returned null"));
                        return;
                    }
                    // SAFETY: Attach source to this dedicated thread's CFRunLoop and retain handle for stop.
                    let rl = unsafe {
                        let rl = CFRunLoopGetCurrent();
                        CFRetain(rl);
                        CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
                        CGEventTapEnable(tap, true);
                        rl
                    };
                    *run_loop_bg.lock().unwrap_or_else(|e| e.into_inner()) = Some(SendRunLoop(rl));
                    let _ = ready_tx.send(Ok(()));

                    // SAFETY: Runs until `CFRunLoopStop` is invoked by `Drop`.
                    unsafe {
                        CFRunLoopRun();
                        CGEventTapEnable(tap, false);
                        CFRunLoopRemoveSource(rl, source, kCFRunLoopCommonModes);
                        CFMachPortInvalidate(tap);
                        CFRelease(source);
                        CFRelease(tap);
                    }
                    if let Some(SendRunLoop(held)) =
                        run_loop_bg.lock().unwrap_or_else(|e| e.into_inner()).take()
                    {
                        // SAFETY: Matches `CFRetain(rl)` above.
                        unsafe { CFRelease(held) };
                    }
                })
                .map_err(|_| "spawn key-grab thread failed")?;

            match ready_rx.recv() {
                Ok(Ok(())) => Ok(Self {
                    active,
                    run_loop: run_loop_slot,
                    thread: Some(thread),
                }),
                Ok(Err(msg)) => {
                    let _ = thread.join();
                    Err(msg)
                }
                Err(_) => {
                    let _ = thread.join();
                    Err("key-grab thread exited during startup")
                }
            }
        }
    }

    impl Drop for SystemKeyGrabHandle {
        fn drop(&mut self) {
            self.active.store(false, Ordering::Release);
            if let Some(SendRunLoop(rl)) = self
                .run_loop
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                // SAFETY: `CFRunLoopStop` is thread-safe and wakes the runloop thread to exit cleanly.
                unsafe { CFRunLoopStop(*rl) };
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }
}

/// macOS local input adapter implementing release-only key reconciliation and
/// full-desktop system-shortcut grabbing via `CGEventTap`.
#[derive(Default)]
pub struct MacInputAdapter {
    policy: ModifierPolicy,
    system_key_grab: bool,
    #[cfg(target_os = "macos")]
    grab_handle: Option<native::SystemKeyGrabHandle>,
    #[cfg(target_os = "macos")]
    grab_callback: Option<native::GrabKeyCallback>,
}

impl std::fmt::Debug for MacInputAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacInputAdapter")
            .field("policy", &self.policy)
            .field("system_key_grab", &self.system_key_grab)
            .finish()
    }
}

impl MacInputAdapter {
    pub fn new(policy: ModifierPolicy) -> Self {
        Self {
            policy,
            system_key_grab: false,
            #[cfg(target_os = "macos")]
            grab_handle: None,
            #[cfg(target_os = "macos")]
            grab_callback: None,
        }
    }

    /// Registers a callback invoked whenever `CGEventTap` intercepts a local
    /// macOS system shortcut (`Cmd+Tab`, `Cmd+Space`, etc.) so the caller can
    /// forward the physical key transition directly to the remote host.
    pub fn set_grab_key_listener(&mut self, cb: impl Fn(u16, bool) + Send + Sync + 'static) {
        #[cfg(target_os = "macos")]
        {
            self.grab_callback = Some(std::sync::Arc::new(cb));
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = cb;
        }
    }

    pub const fn policy(&self) -> ModifierPolicy {
        self.policy
    }

    pub const fn system_key_grab_enabled(&self) -> bool {
        self.system_key_grab
    }
}

impl LocalInputAdapter for MacInputAdapter {
    fn is_key_physically_down(&self, key: PhysicalKey) -> bool {
        // Reverse the modifier policy so reconciliation queries the true local
        // physical key on the macOS keyboard.
        let local_hid = self.policy.map_physical(key);
        let Some(keycode) = hid_to_macos_keycode(local_hid) else {
            return false;
        };
        #[cfg(target_os = "macos")]
        {
            native::is_keycode_down(keycode)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = keycode;
            false
        }
    }

    fn set_system_key_grab(&mut self, enabled: bool) -> Result<(), PlatformError> {
        if !enabled {
            #[cfg(target_os = "macos")]
            {
                self.grab_handle = None;
            }
            self.system_key_grab = false;
            return Ok(());
        }
        if self.system_key_grab {
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        {
            if !native::is_accessibility_trusted() {
                return Err(PlatformError::PermissionDenied {
                    capability: "macos_accessibility",
                    source: None,
                });
            }
            match native::SystemKeyGrabHandle::start(self.grab_callback.clone()) {
                Ok(handle) => {
                    self.grab_handle = Some(handle);
                    self.system_key_grab = true;
                    Ok(())
                }
                Err(msg) => Err(PlatformError::PermissionDenied {
                    capability: "macos_input_monitoring",
                    source: Some(msg.into()),
                }),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(PlatformError::Unsupported("macos_system_key_grab"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabling_system_key_grab_always_succeeds() {
        let mut adapter = MacInputAdapter::new(ModifierPolicy::SwapCommandAndControl);
        adapter.set_system_key_grab(false).unwrap();
        assert!(!adapter.system_key_grab_enabled());
    }

    #[test]
    fn physical_key_query_handles_unknown_hid_without_panicking() {
        let adapter = MacInputAdapter::default();
        assert!(!adapter.is_key_physically_down(PhysicalKey(0xFFFF)));
    }
}
