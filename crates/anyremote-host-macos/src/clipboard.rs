//! macOS host bidirectional clipboard bridge backed by `NSPasteboard` and
//! `anyremote-session::clipboard_sync` (`ARC1`).

use anyremote_host_core::HostError;
use anyremote_session::{
    clipboard_sync::{
        ClipboardFormat, ClipboardOffer, MAX_VIRTUAL_FILE_BYTES, MAX_VIRTUAL_FILES, OfferMessage,
        VirtualFileEntry,
    },
    exchange::valid_relative_path,
};
use bytes::Bytes;
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::UNIX_EPOCH,
};

/// Callback invoked lazily when a macOS app pastes a promised remote file.
pub type HostFilePromiseFetcher = std::sync::Arc<dyn Fn(u64, u32, &Path) -> bool + Send + Sync>;

/// Abstraction over the host OS pasteboard so production uses `NSPasteboard`
/// while tests can run without mutating the developer's macOS clipboard.
pub trait HostPasteboard: Send + Sync + 'static {
    fn change_count(&self) -> isize;
    fn available_formats(&self) -> Vec<ClipboardFormat>;
    fn read_format(&self, format: ClipboardFormat) -> Result<Bytes, HostError>;
    fn write_format(&self, format: ClipboardFormat, bytes: &[u8]) -> Result<isize, HostError>;
    fn read_file_paths(&self) -> Vec<PathBuf> {
        Vec::new()
    }
    fn write_file_paths(&self, _paths: &[PathBuf]) -> Result<isize, HostError> {
        Ok(self.change_count())
    }
    fn write_file_promises(
        &self,
        _generation: u64,
        _items: &[(u32, String)],
        _fetcher: HostFilePromiseFetcher,
    ) -> Result<isize, HostError> {
        Ok(self.change_count())
    }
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

        fn read_file_paths(&self) -> Vec<PathBuf> {
            let _pool = AutoreleasePool::push();
            // SAFETY: Standard `NSPasteboard` `propertyListForType:@"NSFilenamesPboardType"` read.
            unsafe {
                let pb = msg_0(cls(c"NSPasteboard") as Id, sel(c"generalPasteboard"));
                if pb.is_null() {
                    return Vec::new();
                }
                let ns_type = nsstring_owned("NSFilenamesPboardType");
                let plist = msg_1_id(pb, sel(c"propertyListForType:"), ns_type);
                objc_release(ns_type);
                if plist.is_null() {
                    return Vec::new();
                }
                let is_kind_fn: unsafe extern "C" fn(Id, Sel, Class) -> u8 =
                    transmute(objc_msgSend as *const ());
                if is_kind_fn(plist, sel(c"isKindOfClass:"), cls(c"NSArray")) == 0 {
                    return Vec::new();
                }
                let count_fn: unsafe extern "C" fn(Id, Sel) -> NSUInteger =
                    transmute(objc_msgSend as *const ());
                let item_fn: unsafe extern "C" fn(Id, Sel, NSUInteger) -> Id =
                    transmute(objc_msgSend as *const ());
                let utf8_fn: unsafe extern "C" fn(Id, Sel) -> *const c_char =
                    transmute(objc_msgSend as *const ());

                let count = count_fn(plist, sel(c"count"));
                let mut paths = Vec::with_capacity(count.min(MAX_VIRTUAL_FILES));
                for i in 0..count.min(MAX_VIRTUAL_FILES) {
                    let item = item_fn(plist, sel(c"objectAtIndex:"), i);
                    if item.is_null() {
                        continue;
                    }
                    let cstr = utf8_fn(item, sel(c"UTF8String"));
                    if cstr.is_null() {
                        continue;
                    }
                    if let Ok(s) = CStr::from_ptr(cstr).to_str()
                        && !s.is_empty()
                    {
                        paths.push(PathBuf::from(s));
                    }
                }
                paths
            }
        }

        fn write_file_paths(&self, paths: &[PathBuf]) -> Result<isize, HostError> {
            let _pool = AutoreleasePool::push();
            // SAFETY: Standard `NSPasteboard` `clearContents` + `writeObjects:` with `NSURL`s.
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

                let arr = msg_0(cls(c"NSMutableArray") as Id, sel(c"array"));
                let add_fn: unsafe extern "C" fn(Id, Sel, Id) =
                    transmute(objc_msgSend as *const ());
                let url_cls = cls(c"NSURL") as Id;
                for path in paths {
                    let Some(s) = path.to_str() else {
                        continue;
                    };
                    let ns_str = nsstring_owned(s);
                    let ns_url = msg_1_id(url_cls, sel(c"fileURLWithPath:"), ns_str);
                    objc_release(ns_str);
                    if !ns_url.is_null() {
                        add_fn(arr, sel(c"addObject:"), ns_url);
                    }
                }
                let write_fn: unsafe extern "C" fn(Id, Sel, Id) -> u8 =
                    transmute(objc_msgSend as *const ());
                let ok = write_fn(pb, sel(c"writeObjects:"), arr) != 0;
                if !ok {
                    return Err(HostError::Native(
                        "NSPasteboard writeObjects: failed".into(),
                    ));
                }
                let count_fn: unsafe extern "C" fn(Id, Sel) -> isize =
                    transmute(objc_msgSend as *const ());
                Ok(count_fn(pb, sel(c"changeCount")))
            }
        }

        fn write_file_promises(
            &self,
            generation: u64,
            items: &[(u32, String)],
            fetcher: HostFilePromiseFetcher,
        ) -> Result<isize, HostError> {
            use std::ffi::CString;

            unsafe extern "C" fn fetch_trampoline(
                ctx: *mut c_void,
                generation: u64,
                entry_index: u32,
                dest_path_utf8: *const c_char,
            ) -> bool {
                if ctx.is_null() || dest_path_utf8.is_null() {
                    return false;
                }
                // SAFETY: `ctx` is a heap-allocated `Box<HostFilePromiseFetcher>` alive until `release_trampoline`.
                let fetcher = unsafe { &*(ctx as *const HostFilePromiseFetcher) };
                // SAFETY: Objective-C passes a valid NUL-terminated UTF-8 path string.
                let Ok(path_str) = unsafe { CStr::from_ptr(dest_path_utf8) }.to_str() else {
                    return false;
                };
                fetcher(generation, entry_index, Path::new(path_str))
            }

            unsafe extern "C" fn release_trampoline(ctx: *mut c_void) {
                if !ctx.is_null() {
                    // SAFETY: Matches `Box::into_raw(Box::new(fetcher))` below.
                    unsafe {
                        let _ = Box::from_raw(ctx as *mut HostFilePromiseFetcher);
                    }
                }
            }

            unsafe extern "C" {
                fn anyremote_host_write_file_promises(
                    generation: u64,
                    names_utf8: *const *const c_char,
                    entry_indices: *const u32,
                    count: usize,
                    ctx: *mut c_void,
                    fetch_cb: unsafe extern "C" fn(*mut c_void, u64, u32, *const c_char) -> bool,
                    release_cb: unsafe extern "C" fn(*mut c_void),
                ) -> isize;
            }

            let mut c_names = Vec::with_capacity(items.len());
            let mut indices = Vec::with_capacity(items.len());
            for (idx, name) in items {
                if let Ok(cstr) = CString::new(name.as_str()) {
                    c_names.push(cstr);
                    indices.push(*idx);
                }
            }
            if c_names.is_empty() {
                return Err(HostError::Native(
                    "no valid file promise names to publish".into(),
                ));
            }
            let ptrs: Vec<*const c_char> = c_names.iter().map(|s| s.as_ptr()).collect();
            let ctx = Box::into_raw(Box::new(fetcher)) as *mut c_void;
            // SAFETY: Synchronous FFI call; Objective-C owns `ctx` and invokes `release_trampoline`.
            let new_count = unsafe {
                anyremote_host_write_file_promises(
                    generation,
                    ptrs.as_ptr(),
                    indices.as_ptr(),
                    ptrs.len(),
                    ctx,
                    fetch_trampoline,
                    release_trampoline,
                )
            };
            if new_count < 0 {
                return Err(HostError::Native(
                    "NSPasteboard writeObjects(NSFilePromiseProvider) failed".into(),
                ));
            }
            Ok(new_count)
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

/// Converts a local filesystem `SystemTime` into a Windows `FILETIME` (100-ns since 1601).
fn system_time_to_filetime(time: std::time::SystemTime) -> u64 {
    const EPOCH_DIFF_SECS: u64 = 11_644_473_600;
    time.duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| (d.as_secs().saturating_add(EPOCH_DIFF_SECS)).saturating_mul(10_000_000))
        .unwrap_or(0)
}

/// Builds validated `ARC1` virtual file descriptors and matching local paths
/// from a list of copied filesystem paths (files and/or directories).
pub fn build_virtual_file_entries(paths: &[PathBuf]) -> (Vec<VirtualFileEntry>, Vec<PathBuf>) {
    let mut entries = Vec::new();
    let mut local_paths = Vec::new();
    let mut seen_upper = HashSet::new();

    for root in paths {
        if entries.len() >= MAX_VIRTUAL_FILES {
            break;
        }
        let Ok(meta) = fs::metadata(root) else {
            continue;
        };
        let Some(name) = root.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let rel = name.replace('\\', "/");
        collect_entry(
            root,
            &rel,
            &meta,
            &mut seen_upper,
            &mut entries,
            &mut local_paths,
        );
    }
    (entries, local_paths)
}

fn collect_entry(
    path: &Path,
    rel: &str,
    meta: &fs::Metadata,
    seen_upper: &mut HashSet<String>,
    entries: &mut Vec<VirtualFileEntry>,
    local_paths: &mut Vec<PathBuf>,
) {
    if entries.len() >= MAX_VIRTUAL_FILES {
        return;
    }
    if !valid_relative_path(rel) || rel.encode_utf16().count() >= 260 {
        return;
    }
    let upper = rel.to_uppercase();
    if !seen_upper.insert(upper) {
        return;
    }
    let modified_filetime = meta.modified().map(system_time_to_filetime).unwrap_or(0);
    if meta.is_dir() {
        entries.push(VirtualFileEntry {
            rel_path: rel.to_owned(),
            is_dir: true,
            size: 0,
            modified_filetime,
            attributes: 0x10,
        });
        local_paths.push(path.to_path_buf());
        if let Ok(rd) = fs::read_dir(path) {
            for child in rd.flatten() {
                if entries.len() >= MAX_VIRTUAL_FILES {
                    break;
                }
                let child_path = child.path();
                let Ok(child_meta) = fs::metadata(&child_path) else {
                    continue;
                };
                let Some(child_name) = child_path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                let child_rel = format!("{rel}/{}", child_name.replace('\\', "/"));
                collect_entry(
                    &child_path,
                    &child_rel,
                    &child_meta,
                    seen_upper,
                    entries,
                    local_paths,
                );
            }
        }
    } else if meta.is_file() && meta.len() <= MAX_VIRTUAL_FILE_BYTES {
        entries.push(VirtualFileEntry {
            rel_path: rel.to_owned(),
            is_dir: false,
            size: meta.len(),
            modified_filetime,
            attributes: 0x20,
        });
        local_paths.push(path.to_path_buf());
    }
}

struct SyncInner {
    local_generation: u64,
    last_seen_change_count: isize,
    suppressed_change_count: Option<isize>,
    cached_formats: HashMap<ClipboardFormat, Bytes>,
    cached_files: Vec<PathBuf>,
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
                cached_files: Vec::new(),
            }),
        }
    }

    /// Checks whether the local host pasteboard changed since the last observation.
    /// Suppresses changes written by [`Self::apply_remote_format`] / [`Self::apply_remote_files`].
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

        let file_paths = self.pasteboard.read_file_paths();
        if !file_paths.is_empty() {
            let (entries, local_paths) = build_virtual_file_entries(&file_paths);
            if !entries.is_empty() {
                guard.cached_formats.clear();
                guard.cached_files = local_paths;
                guard.local_generation += 1;
                return Some(OfferMessage::Offer(ClipboardOffer {
                    generation: guard.local_generation,
                    formats: Vec::new(),
                    files: entries,
                }));
            }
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
        guard.cached_files.clear();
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

    /// Returns the local filesystem path for `generation` and file entry `index` on `FetchFile`.
    pub fn fetch_local_file(&self, generation: u64, index: u32) -> Option<PathBuf> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if generation == 0 || generation != guard.local_generation {
            return None;
        }
        guard.cached_files.get(index as usize).cloned()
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

    /// Applies remotely downloaded file URLs into the host pasteboard and suppresses echo.
    pub fn apply_remote_files(&self, paths: &[PathBuf]) -> Result<(), HostError> {
        let new_count = self.pasteboard.write_file_paths(paths)?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.last_seen_change_count = new_count;
        guard.suppressed_change_count = Some(new_count);
        Ok(())
    }

    /// Publishes lazy `NSFilePromiseProvider` promises for large remote files and suppresses echo.
    pub fn apply_remote_file_promises(
        &self,
        generation: u64,
        items: &[(u32, String)],
        fetcher: HostFilePromiseFetcher,
    ) -> Result<(), HostError> {
        let new_count = self
            .pasteboard
            .write_file_promises(generation, items, fetcher)?;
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
