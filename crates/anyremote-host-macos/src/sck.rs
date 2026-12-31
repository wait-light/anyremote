//! Event-driven zero-copy `ScreenCaptureKit` (`SCStream`) capture bridge.
//!
//! Delivers IOSurface-backed `420v` (NV12) `CVPixelBuffer` frames directly from
//! `SCStream` into a bounded size-1 latest-frame mailbox (never accumulating
//! stale frames), ready for zero-copy ingestion by VideoToolbox.

#![cfg(target_os = "macos")]

use std::{
    ffi::c_void,
    ptr::NonNull,
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

unsafe extern "C" {
    fn anyremote_sck_start(
        target_kind: u32,
        target_id: u32,
        width: u32,
        height: u32,
        max_fps: u32,
        ctx: *mut c_void,
        frame_cb: unsafe extern "C" fn(*mut c_void, *mut c_void, i64),
        error_cb: unsafe extern "C" fn(*mut c_void, i32),
    ) -> *mut c_void;
    fn anyremote_sck_stop_and_destroy(raw_handle: *mut c_void);
}

/// Capture target kind passed to `ScreenCaptureKit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SckTarget {
    Display(u32),
    Window(u32),
}

/// RAII wrapper around an IOSurface-backed `CVPixelBufferRef` retained by
/// `ScreenCaptureKit`. Dropping releases the `CVPixelBuffer` without any CPU
/// copy or pixel lock.
pub struct RetainedPixelBuffer {
    raw: NonNull<c_void>,
    pts_100ns: i64,
}

// SAFETY: `CVPixelBufferRef` is a thread-safe CoreFoundation reference-counted object.
unsafe impl Send for RetainedPixelBuffer {}

impl RetainedPixelBuffer {
    pub fn as_ptr(&self) -> *mut c_void {
        self.raw.as_ptr()
    }

    pub const fn pts_100ns(&self) -> i64 {
        self.pts_100ns
    }
}

impl Drop for RetainedPixelBuffer {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was retained via `CVPixelBufferRetain` in `objc/sck_capture.m`.
        unsafe {
            CFRelease(self.raw.as_ptr().cast());
        }
    }
}

struct FrameMailbox {
    latest: Mutex<Option<RetainedPixelBuffer>>,
    ready: Condvar,
    stopped: AtomicBool,
}

unsafe extern "C" fn sck_frame_trampoline(ctx: *mut c_void, pixel_buffer: *mut c_void, pts: i64) {
    if ctx.is_null() {
        if !pixel_buffer.is_null() {
            // SAFETY: Release retained buffer if context is missing.
            unsafe { CFRelease(pixel_buffer.cast()) };
        }
        return;
    }
    let Some(raw) = NonNull::new(pixel_buffer) else {
        return;
    };
    // SAFETY: `ctx` points to the heap-pinned `Box<FrameMailbox>` outliving `SCStream`.
    let mailbox = unsafe { &*(ctx as *const FrameMailbox) };
    let buf = RetainedPixelBuffer {
        raw,
        pts_100ns: pts,
    };
    {
        let mut guard = mailbox.latest.lock().unwrap_or_else(|e| e.into_inner());
        // Bounded queue of size 1: drop any older unconsumed frame to keep latency minimal.
        *guard = Some(buf);
    }
    mailbox.ready.notify_one();
}

unsafe extern "C" fn sck_error_trampoline(ctx: *mut c_void, _code: i32) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: `ctx` points to the heap-pinned `Box<FrameMailbox>` outliving `SCStream`.
    let mailbox = unsafe { &*(ctx as *const FrameMailbox) };
    mailbox.stopped.store(true, Ordering::Release);
    mailbox.ready.notify_all();
}

/// Active `ScreenCaptureKit` zero-copy capture stream.
pub struct SckCaptureStream {
    handle: NonNull<c_void>,
    mailbox: Box<FrameMailbox>,
}

// SAFETY: `SckCaptureStream` owns its opaque Objective-C stream handle and thread-safe mailbox.
unsafe impl Send for SckCaptureStream {}

impl SckCaptureStream {
    /// Attempts to start a zero-copy `SCStream` for `target`.
    ///
    /// Returns `None` if Screen Recording permission is not granted, the target
    /// is unavailable, or `ScreenCaptureKit` cannot start (allowing graceful
    /// fallback on headless/unpermitted hosts).
    pub fn try_start(target: SckTarget, width: u32, height: u32, max_fps: u32) -> Option<Self> {
        let mut mailbox = Box::new(FrameMailbox {
            latest: Mutex::new(None),
            ready: Condvar::new(),
            stopped: AtomicBool::new(false),
        });
        let (kind, id) = match target {
            SckTarget::Display(d) => (0u32, d),
            SckTarget::Window(w) => (1u32, w),
        };
        // SAFETY: `mailbox` is heap-pinned by `Box` and is dropped AFTER
        // `anyremote_sck_stop_and_destroy` completes in `Drop`.
        let raw = unsafe {
            anyremote_sck_start(
                kind,
                id,
                width,
                height,
                max_fps,
                (mailbox.as_mut() as *mut FrameMailbox).cast(),
                sck_frame_trampoline,
                sck_error_trampoline,
            )
        };
        let handle = NonNull::new(raw)?;
        Some(Self { handle, mailbox })
    }

    /// Blocks event-driven until a new IOSurface-backed `CVPixelBuffer` arrives
    /// from `SCStream` or `deadline` expires.
    pub fn wait_next_frame(&self, deadline: Instant) -> Option<RetainedPixelBuffer> {
        let mut guard = self
            .mailbox
            .latest
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(frame) = guard.take() {
                return Some(frame);
            }
            if self.mailbox.stopped.load(Ordering::Acquire) {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait = deadline.saturating_duration_since(now);
            let (next_guard, timeout) = self
                .mailbox
                .ready
                .wait_timeout(guard, wait.min(Duration::from_millis(250)))
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
            if let Some(frame) = guard.take() {
                return Some(frame);
            }
            if timeout.timed_out() && Instant::now() >= deadline {
                return None;
            }
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.mailbox.stopped.load(Ordering::Acquire)
    }
}

impl Drop for SckCaptureStream {
    fn drop(&mut self) {
        self.mailbox.stopped.store(true, Ordering::Release);
        self.mailbox.ready.notify_all();
        // SAFETY: Stops `SCStream` and clears callbacks before `self.mailbox` is dropped.
        unsafe {
            anyremote_sck_stop_and_destroy(self.handle.as_ptr());
        }
    }
}
