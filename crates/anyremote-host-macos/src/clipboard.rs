//! macOS host bidirectional clipboard bridge backed by `NSPasteboard` and
//! `anyremote-session::clipboard_sync` (`ARC1`).

use anyremote_host_core::HostError;
use anyremote_session::clipboard_sync::{ClipboardFormat, ClipboardOffer, OfferMessage};
use bytes::Bytes;
use std::{collections::HashMap, sync::Mutex};

/// Abstraction over the host OS pasteboard so production uses `NSPasteboard`
/// while tests can run without mutating the developer's macOS clipboard.
pub trait HostPasteboard: Send + Sync + 'static {
    fn change_count(&self) -> isize;
    fn available_formats(&self) -> Vec<ClipboardFormat>;
    fn read_format(&self, format: ClipboardFormat) -> Result<Bytes, HostError>;
    fn write_format(&self, format: ClipboardFormat, bytes: &[u8]) -> Result<isize, HostError>;
}

#[cfg(target_os = "macos")]
mod native_pasteboard {
    use super::*;
    use std::{
        ffi::{CStr, c_char, c_void},
        mem::transmute,
    };

    type Id = *mut c_void;
    type Sel = *const c_void;
    type Class = *const c_void;
    type NSUInteger = usize;

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "objc", kind = "dylib")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Class;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
        fn objc_release(obj: Id);
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    struct AutoreleasePool(*mut c_void);

    impl AutoreleasePool {
        fn push() -> Self {
            // SAFETY: Paired with `objc_autoreleasePoolPop` in `Drop`.
            Self(unsafe { objc_autoreleasePoolPush() })
        }
    }

    impl Drop for AutoreleasePool {
        fn drop(&mut self) {
            // SAFETY: Matches the pool pushed in `AutoreleasePool::push`.
            unsafe { objc_autoreleasePoolPop(self.0) };
        }
    }

    unsafe fn sel(name: &CStr) -> Sel {
        // SAFETY: `name` is a valid NUL-terminated selector name.
        unsafe { sel_registerName(name.as_ptr()) }
    }

    unsafe fn cls(name: &CStr) -> Class {
        // SAFETY: `name` is a valid NUL-terminated Objective-C class name.
        unsafe { objc_getClass(name.as_ptr()) }
    }

    unsafe fn msg_0(obj: Id, selector: Sel) -> Id {
        // SAFETY: Caller matches Objective-C signature `id (id, SEL)`.
        unsafe {
            let f: unsafe extern "C" fn(Id, Sel) -> Id = transmute(objc_msgSend as *const ());
            f(obj, selector)
        }
    }

    unsafe fn msg_1_id(obj: Id, selector: Sel, arg1: Id) -> Id {
        // SAFETY: Caller matches Objective-C signature `id (id, SEL, id)`.
        unsafe {
            let f: unsafe extern "C" fn(Id, Sel, Id) -> Id = transmute(objc_msgSend as *const ());
            f(obj, selector, arg1)
        }
    }

    fn nsstring_owned(text: &str) -> Id {
        let bytes = text.as_bytes();
        // SAFETY: `NSString alloc` + `initWithBytes:length:encoding:` (NSUTF8StringEncoding = 4).
        unsafe {
            let alloc = msg_0(cls(c"NSString") as Id, sel(c"alloc"));
            let init: unsafe extern "C" fn(Id, Sel, *const c_void, NSUInteger, NSUInteger) -> Id =
                transmute(objc_msgSend as *const ());
            init(
                alloc,
                sel(c"initWithBytes:length:encoding:"),
                bytes.as_ptr().cast(),
                bytes.len(),
                4,
            )
        }
    }

    fn pasteboard_type_for(format: ClipboardFormat) -> &'static str {
        match format {
            ClipboardFormat::Text => "public.utf8-plain-text",
            ClipboardFormat::Image => "public.png",
            ClipboardFormat::Html => "public.html",
            ClipboardFormat::Rtf => "public.rtf",
        }
    }

    /// Production macOS pasteboard adapter using `[NSPasteboard generalPasteboard]`.
    #[derive(Default)]
    pub struct MacHostClipboard;

    impl MacHostClipboard {
        pub const fn new() -> Self {
            Self
        }
    }

    impl HostPasteboard for MacHostClipboard {
        fn change_count(&self) -> isize {
            let _pool = AutoreleasePool::push();
            // SAFETY: Standard `[NSPasteboard generalPasteboard] changeCount` query.
            unsafe {
                let pb = msg_0(cls(c"NSPasteboard") as Id, sel(c"generalPasteboard"));
                if pb.is_null() {
                    return 0;
                }
                let f: unsafe extern "C" fn(Id, Sel) -> isize =
                    transmute(objc_msgSend as *const ());
                f(pb, sel(c"changeCount"))
            }
        }

        fn available_formats(&self) -> Vec<ClipboardFormat> {
            let mut formats = Vec::new();
            for fmt in [
                ClipboardFormat::Text,
                ClipboardFormat::Image,
                ClipboardFormat::Html,
                ClipboardFormat::Rtf,
            ] {
                if let Ok(bytes) = self.read_format(fmt)
                    && !bytes.is_empty()
                {
                    formats.push(fmt);
                }
            }
            formats
        }

        fn read_format(&self, format: ClipboardFormat) -> Result<Bytes, HostError> {
            let _pool = AutoreleasePool::push();
            // SAFETY: Read `[NSPasteboard generalPasteboard] dataForType:` and copy bounded bytes.
            unsafe {
                let pb = msg_0(cls(c"NSPasteboard") as Id, sel(c"generalPasteboard"));
                if pb.is_null() {
                    return Ok(Bytes::new());
                }
                let ns_type = nsstring_owned(pasteboard_type_for(format));
                let data = msg_1_id(pb, sel(c"dataForType:"), ns_type);
                objc_release(ns_type);
                if data.is_null() {
                    return Ok(Bytes::new());
                }
                let len_fn: unsafe extern "C" fn(Id, Sel) -> NSUInteger =
                    transmute(objc_msgSend as *const ());
                let len = len_fn(data, sel(c"length"));
                if len == 0 {
                    return Ok(Bytes::new());
                }
                if len as u64 > format.max_bytes() {
                    return Err(HostError::Native(
                        format!("clipboard format exceeds max bytes ({len})").into(),
                    ));
                }
                let bytes_fn: unsafe extern "C" fn(Id, Sel) -> *const u8 =
                    transmute(objc_msgSend as *const ());
                let ptr = bytes_fn(data, sel(c"bytes"));
                if ptr.is_null() {
                    return Ok(Bytes::new());
                }
                Ok(Bytes::copy_from_slice(std::slice::from_raw_parts(ptr, len)))
            }
        }

        fn write_format(&self, format: ClipboardFormat, bytes: &[u8]) -> Result<isize, HostError> {
            if bytes.len() as u64 > format.max_bytes() {
                return Err(HostError::Native(
                    format!("clipboard payload exceeds max bytes ({})", bytes.len()).into(),
                ));
            }
            let _pool = AutoreleasePool::push();
            // SAFETY: Standard `NSPasteboard` `clearContents` + `setData:forType:` write sequence.
            unsafe {
                let pb = msg_0(cls(c"NSPasteboard") as Id, sel(c"generalPasteboard"));
                if pb.is_null() {
                    return Err(HostError::Native(
                        "NSPasteboard generalPasteboard returned null".into(),
                    ));
                }
                let clear_fn: unsafe extern "C" fn(Id, Sel) -> isize =
                    transmute(objc_msgSend as *const ());
                let _ = clear_fn(pb, sel(c"clearContents"));

                let data_alloc = msg_0(cls(c"NSData") as Id, sel(c"alloc"));
                let init_data: unsafe extern "C" fn(Id, Sel, *const c_void, NSUInteger) -> Id =
                    transmute(objc_msgSend as *const ());
                let ns_data = init_data(
                    data_alloc,
                    sel(c"initWithBytes:length:"),
                    bytes.as_ptr().cast(),
                    bytes.len(),
                );
                let ns_type = nsstring_owned(pasteboard_type_for(format));
                let set_fn: unsafe extern "C" fn(Id, Sel, Id, Id) -> u8 =
                    transmute(objc_msgSend as *const ());
                let ok = set_fn(pb, sel(c"setData:forType:"), ns_data, ns_type) != 0;
                objc_release(ns_data);
                objc_release(ns_type);
                if !ok {
                    return Err(HostError::Native(
                        "NSPasteboard setData:forType: failed".into(),
                    ));
                }
                let count_fn: unsafe extern "C" fn(Id, Sel) -> isize =
                    transmute(objc_msgSend as *const ());
                Ok(count_fn(pb, sel(c"changeCount")))
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub use native_pasteboard::MacHostClipboard;

#[cfg(not(target_os = "macos"))]
#[derive(Default)]
pub struct MacHostClipboard;

#[cfg(not(target_os = "macos"))]
impl MacHostClipboard {
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(not(target_os = "macos"))]
impl HostPasteboard for MacHostClipboard {
    fn change_count(&self) -> isize {
        0
    }
    fn available_formats(&self) -> Vec<ClipboardFormat> {
        Vec::new()
    }
    fn read_format(&self, _format: ClipboardFormat) -> Result<Bytes, HostError> {
        Ok(Bytes::new())
    }
    fn write_format(&self, _format: ClipboardFormat, _bytes: &[u8]) -> Result<isize, HostError> {
        Ok(0)
    }
}

struct SyncInner {
    local_generation: u64,
    last_seen_change_count: isize,
    suppressed_change_count: Option<isize>,
    cached_formats: HashMap<ClipboardFormat, Bytes>,
}

/// Echo-safe bidirectional clipboard sync coordinator for a single host connection.
pub struct ClipboardSyncState {
    pasteboard: Box<dyn HostPasteboard>,
    inner: Mutex<SyncInner>,
}

impl ClipboardSyncState {
    pub fn new(pasteboard: Box<dyn HostPasteboard>) -> Self {
        let initial_count = pasteboard.change_count();
        Self {
            pasteboard,
            inner: Mutex::new(SyncInner {
                local_generation: 0,
                last_seen_change_count: initial_count,
                suppressed_change_count: None,
                cached_formats: HashMap::new(),
            }),
        }
    }

    /// Checks whether the local host pasteboard changed since the last observation.
    /// Suppresses changes written by [`Self::apply_remote_format`] to prevent echo loops.
    pub fn poll_local_change(&self) -> Option<OfferMessage> {
        let count = self.pasteboard.change_count();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if count == guard.last_seen_change_count {
            return None;
        }
        guard.last_seen_change_count = count;
        if guard.suppressed_change_count == Some(count) {
            guard.suppressed_change_count = None;
            return None;
        }

        let mut cached = HashMap::new();
        let mut formats = Vec::new();
        for fmt in self.pasteboard.available_formats() {
            if let Ok(bytes) = self.pasteboard.read_format(fmt)
                && !bytes.is_empty()
            {
                formats.push(fmt);
                cached.insert(fmt, bytes);
            }
        }
        guard.cached_formats = cached;
        if formats.is_empty() {
            Some(OfferMessage::Clear)
        } else {
            guard.local_generation += 1;
            Some(OfferMessage::Offer(ClipboardOffer {
                generation: guard.local_generation,
                formats,
                files: Vec::new(),
            }))
        }
    }

    /// Returns the offered bytes for `generation` and `format` on client `FetchFormat`.
    pub fn fetch_local_format(&self, generation: u64, format: ClipboardFormat) -> Option<Bytes> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if generation == 0 || generation != guard.local_generation {
            return None;
        }
        guard.cached_formats.get(&format).cloned()
    }

    /// Applies a remotely fetched format into the host pasteboard and suppresses
    /// the resulting local `changeCount` bump so it is not echoed back.
    pub fn apply_remote_format(
        &self,
        format: ClipboardFormat,
        bytes: &[u8],
    ) -> Result<(), HostError> {
        let new_count = self.pasteboard.write_format(format, bytes)?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.last_seen_change_count = new_count;
        guard.suppressed_change_count = Some(new_count);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockPasteboard {
        inner: Mutex<(isize, HashMap<ClipboardFormat, Bytes>)>,
    }

    impl MockPasteboard {
        fn set_local(&self, format: ClipboardFormat, data: &[u8]) {
            let mut g = self.inner.lock().unwrap();
            g.0 += 1;
            g.1.clear();
            g.1.insert(format, Bytes::copy_from_slice(data));
        }
    }

    impl HostPasteboard for MockPasteboard {
        fn change_count(&self) -> isize {
            self.inner.lock().unwrap().0
        }
        fn available_formats(&self) -> Vec<ClipboardFormat> {
            self.inner.lock().unwrap().1.keys().copied().collect()
        }
        fn read_format(&self, format: ClipboardFormat) -> Result<Bytes, HostError> {
            Ok(self
                .inner
                .lock()
                .unwrap()
                .1
                .get(&format)
                .cloned()
                .unwrap_or_default())
        }
        fn write_format(&self, format: ClipboardFormat, bytes: &[u8]) -> Result<isize, HostError> {
            let mut g = self.inner.lock().unwrap();
            g.0 += 1;
            g.1.clear();
            g.1.insert(format, Bytes::copy_from_slice(bytes));
            Ok(g.0)
        }
    }

    #[test]
    fn clipboard_sync_state_suppresses_remote_echo_and_serves_local_offers() {
        let mock = std::sync::Arc::new(MockPasteboard::default());
        struct ArcPasteboard(std::sync::Arc<MockPasteboard>);
        impl HostPasteboard for ArcPasteboard {
            fn change_count(&self) -> isize {
                self.0.change_count()
            }
            fn available_formats(&self) -> Vec<ClipboardFormat> {
                self.0.available_formats()
            }
            fn read_format(&self, format: ClipboardFormat) -> Result<Bytes, HostError> {
                self.0.read_format(format)
            }
            fn write_format(
                &self,
                format: ClipboardFormat,
                bytes: &[u8],
            ) -> Result<isize, HostError> {
                self.0.write_format(format, bytes)
            }
        }

        let state = ClipboardSyncState::new(Box::new(ArcPasteboard(mock.clone())));
        assert!(state.poll_local_change().is_none());

        // Remote write must NOT trigger a local offer echo.
        state
            .apply_remote_format(ClipboardFormat::Text, b"from-client")
            .unwrap();
        assert!(state.poll_local_change().is_none());
        assert_eq!(
            mock.read_format(ClipboardFormat::Text).unwrap().as_ref(),
            b"from-client"
        );

        // Local user copy MUST emit a new generation offer and serve bytes on fetch.
        mock.set_local(ClipboardFormat::Text, b"from-macos-host");
        let offer = state.poll_local_change().expect("local offer emitted");
        let OfferMessage::Offer(offer) = offer else {
            panic!("expected Offer, got {offer:?}");
        };
        assert_eq!(offer.generation, 1);
        assert_eq!(offer.formats, vec![ClipboardFormat::Text]);
        assert_eq!(
            state
                .fetch_local_format(1, ClipboardFormat::Text)
                .unwrap()
                .as_ref(),
            b"from-macos-host"
        );
        assert!(
            state
                .fetch_local_format(999, ClipboardFormat::Text)
                .is_none()
        );
    }

    #[test]
    fn native_macos_pasteboard_change_count_is_readable() {
        let pb = MacHostClipboard::new();
        let _ = pb.change_count();
    }
}
