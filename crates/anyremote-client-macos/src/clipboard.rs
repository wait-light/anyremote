//! macOS `ClipboardBackend` backed by `NSPasteboard` and chunked virtual file streaming.

#![cfg(target_os = "macos")]

use anyremote_client_core::platform::{ClipboardBackend, ClipboardChunkReader, PlatformError};
use anyremote_session::clipboard_sync::{ClipboardFormat, ClipboardOffer};
use bytes::Bytes;
use std::{
    collections::HashMap,
    ffi::{CStr, c_char, c_void},
    fs::File,
    io::Read,
    mem::transmute,
    path::PathBuf,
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

struct FileChunkReader {
    file: File,
}

impl ClipboardChunkReader for FileChunkReader {
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, PlatformError> {
        self.file.read(buf).map_err(PlatformError::native)
    }
}

/// macOS `ClipboardBackend` reading/writing `NSPasteboard` formats and serving
/// locally offered virtual files in bounded streaming chunks.
#[derive(Default)]
pub struct MacClipboardBackend {
    last_remote_offer: Option<ClipboardOffer>,
    local_virtual_files: HashMap<String, PathBuf>,
}

impl MacClipboardBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn last_remote_offer(&self) -> Option<&ClipboardOffer> {
        self.last_remote_offer.as_ref()
    }

    /// Registers a local file path under a relative path key for on-demand streaming.
    pub fn register_local_virtual_file(&mut self, rel_path: String, path: PathBuf) {
        self.local_virtual_files.insert(rel_path, path);
    }

    /// Writes UTF-8 text directly to `[NSPasteboard generalPasteboard]`.
    pub fn write_local_text(&self, text: &str) -> Result<(), PlatformError> {
        let _pool = AutoreleasePool::push();
        // SAFETY: Standard `NSPasteboard generalPasteboard` write sequence.
        unsafe {
            let pb = msg_0(cls(c"NSPasteboard") as Id, sel(c"generalPasteboard"));
            if pb.is_null() {
                return Err(PlatformError::Native(
                    "NSPasteboard generalPasteboard returned null".into(),
                ));
            }
            let clear_fn: unsafe extern "C" fn(Id, Sel) -> isize =
                transmute(objc_msgSend as *const ());
            let _ = clear_fn(pb, sel(c"clearContents"));

            let ns_text = nsstring_owned(text);
            let ns_type = nsstring_owned(pasteboard_type_for(ClipboardFormat::Text));
            let set_fn: unsafe extern "C" fn(Id, Sel, Id, Id) -> u8 =
                transmute(objc_msgSend as *const ());
            let ok = set_fn(pb, sel(c"setString:forType:"), ns_text, ns_type) != 0;
            objc_release(ns_text);
            objc_release(ns_type);
            if !ok {
                return Err(PlatformError::Native(
                    "NSPasteboard setString:forType: failed".into(),
                ));
            }
            Ok(())
        }
    }
}

impl ClipboardBackend for MacClipboardBackend {
    fn publish_remote_offer(&mut self, offer: ClipboardOffer) -> Result<(), PlatformError> {
        self.last_remote_offer = Some(offer);
        Ok(())
    }

    fn read_local_format(&self, format: ClipboardFormat) -> Result<Bytes, PlatformError> {
        let _pool = AutoreleasePool::push();
        // SAFETY: Read `[NSPasteboard generalPasteboard] dataForType:` and copy bounded bytes.
        unsafe {
            let pb = msg_0(cls(c"NSPasteboard") as Id, sel(c"generalPasteboard"));
            if pb.is_null() {
                return Err(PlatformError::Native(
                    "NSPasteboard generalPasteboard returned null".into(),
                ));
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
                return Err(PlatformError::Native(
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

    fn open_local_virtual_file(
        &self,
        rel_path: &str,
    ) -> Result<Box<dyn ClipboardChunkReader>, PlatformError> {
        let path = self.local_virtual_files.get(rel_path).ok_or_else(|| {
            PlatformError::Native(format!("unregistered virtual file: {rel_path}").into())
        })?;
        let file = File::open(path).map_err(PlatformError::native)?;
        Ok(Box::new(FileChunkReader { file }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_local_virtual_file_in_chunks_without_full_buffering() {
        let dir = std::env::temp_dir().join("anyremote-macos-clip-test");
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("sample.bin");
        let payload = vec![0xABu8; 200_000];
        std::fs::write(&file_path, &payload).unwrap();

        let mut backend = MacClipboardBackend::new();
        backend.register_local_virtual_file("sample.bin".into(), file_path.clone());
        let mut reader = backend.open_local_virtual_file("sample.bin").unwrap();

        let mut collected = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = reader.read_chunk(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            collected.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(collected, payload);
        let _ = std::fs::remove_file(&file_path);
        let _ = std::fs::remove_dir(&dir);
    }
}
