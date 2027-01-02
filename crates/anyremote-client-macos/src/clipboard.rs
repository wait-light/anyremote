//! macOS `ClipboardBackend` backed by `NSPasteboard` and chunked virtual file streaming.

#![cfg(target_os = "macos")]

use anyremote_client_core::platform::{ClipboardBackend, ClipboardChunkReader, PlatformError};
use anyremote_session::clipboard_sync::{
    ClipboardFormat, ClipboardOffer, MAX_VIRTUAL_FILES, OfferMessage, build_virtual_file_entries,
};
use bytes::Bytes;
use std::{
    collections::HashMap,
    ffi::{CStr, c_char, c_void},
    fs::File,
    io::Read,
    mem::transmute,
    path::{Path, PathBuf},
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

/// Converts Windows `CF_HTML` clipboard payload (`Version:0.9\r\nStartHTML:...`)
/// into clean UTF-8 HTML suitable for macOS `NSPasteboard` (`public.html`).
/// Plain HTML payloads (without a `Version:` header) are returned unchanged.
pub(crate) fn cf_html_to_html(bytes: &[u8]) -> &[u8] {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return bytes;
    };
    if !text.starts_with("Version:") {
        return bytes;
    }
    let parse_offset = |key: &str| -> Option<usize> {
        text.lines()
            .find_map(|line| line.trim().strip_prefix(key))
            .and_then(|val| val.trim().parse::<usize>().ok())
    };
    if let (Some(start), Some(end)) = (parse_offset("StartHTML:"), parse_offset("EndHTML:"))
        && start < end
        && end <= bytes.len()
    {
        return &bytes[start..end];
    }
    if let (Some(start), Some(end)) = (parse_offset("StartFragment:"), parse_offset("EndFragment:"))
        && start < end
        && end <= bytes.len()
    {
        return &bytes[start..end];
    }
    bytes
}

/// Wraps plain UTF-8 HTML from macOS `public.html` into Windows `CF_HTML`
/// clipboard format so Windows apps recognize it as rich HTML. Payloads that
/// already start with `Version:` are returned unchanged.
pub(crate) fn html_to_cf_html(html: &[u8]) -> Vec<u8> {
    if html.starts_with(b"Version:") {
        return html.to_vec();
    }
    // Fixed-width 10-digit byte offsets make the header length constant (105 bytes).
    const HEADER_LEN: usize = 105;
    const PREFIX: &[u8] = b"<html><body><!--StartFragment-->";
    const SUFFIX: &[u8] = b"<!--EndFragment--></body></html>";
    let start_html = HEADER_LEN;
    let start_fragment = start_html + PREFIX.len();
    let end_fragment = start_fragment + html.len();
    let end_html = end_fragment + SUFFIX.len();
    let header = format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n"
    );
    debug_assert_eq!(header.len(), HEADER_LEN);
    let mut out = Vec::with_capacity(end_html);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(PREFIX);
    out.extend_from_slice(html);
    out.extend_from_slice(SUFFIX);
    out
}

/// Returns `true` iff the pasteboard's current `changeCount` matches our own
/// last remote-offer write, so `OfferMessage::Clear` never deletes local copies.
fn should_clear_pasteboard_for_remote(
    suppressed_change_count: Option<isize>,
    current: isize,
) -> bool {
    suppressed_change_count == Some(current)
}

/// Callback invoked lazily when a macOS app pastes a promised remote file.
pub type ClientFilePromiseFetcher = std::sync::Arc<dyn Fn(u64, u32, &Path) -> bool + Send + Sync>;

/// macOS `ClipboardBackend` reading/writing `NSPasteboard` formats and serving
/// locally offered virtual files in bounded streaming chunks.
pub struct MacClipboardBackend {
    last_remote_offer: Option<ClipboardOffer>,
    local_virtual_files: HashMap<String, PathBuf>,
    local_generation: u64,
    last_seen_change_count: isize,
    suppressed_change_count: Option<isize>,
    cached_local_formats: HashMap<ClipboardFormat, Bytes>,
    cached_local_files: Vec<PathBuf>,
}

impl Default for MacClipboardBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MacClipboardBackend {
    pub fn new() -> Self {
        let mut backend = Self {
            last_remote_offer: None,
            local_virtual_files: HashMap::new(),
            local_generation: 0,
            last_seen_change_count: 0,
            suppressed_change_count: None,
            cached_local_formats: HashMap::new(),
            cached_local_files: Vec::new(),
        };
        backend.last_seen_change_count = backend.change_count();
        backend
    }

    pub fn last_remote_offer(&self) -> Option<&ClipboardOffer> {
        self.last_remote_offer.as_ref()
    }

    /// Queries `[NSPasteboard generalPasteboard] changeCount`.
    pub fn change_count(&self) -> isize {
        let _pool = AutoreleasePool::push();
        // SAFETY: Standard read-only `NSPasteboard changeCount` query.
        unsafe {
            let pb = msg_0(cls(c"NSPasteboard") as Id, sel(c"generalPasteboard"));
            if pb.is_null() {
                return 0;
            }
            let f: unsafe extern "C" fn(Id, Sel) -> isize = transmute(objc_msgSend as *const ());
            f(pb, sel(c"changeCount"))
        }
    }

    /// Returns currently populated synchronized formats on `[NSPasteboard generalPasteboard]`.
    pub fn available_formats(&self) -> Vec<ClipboardFormat> {
        let mut formats = Vec::new();
        for fmt in [
            ClipboardFormat::Text,
            ClipboardFormat::Image,
            ClipboardFormat::Html,
            ClipboardFormat::Rtf,
        ] {
            if let Ok(bytes) = self.read_local_format(fmt)
                && !bytes.is_empty()
            {
                formats.push(fmt);
            }
        }
        formats
    }

    /// Registers a local file path under a relative path key for on-demand streaming.
    pub fn register_local_virtual_file(&mut self, rel_path: String, path: PathBuf) {
        self.local_virtual_files.insert(rel_path, path);
    }

    /// Writes any supported clipboard format (`Text`, `Image`, `Html`, `Rtf`) to
    /// `[NSPasteboard generalPasteboard]` and suppresses the resulting local
    /// `changeCount` bump so it is never echoed back to the remote host.
    pub fn write_local_format(
        &mut self,
        format: ClipboardFormat,
        bytes: &[u8],
    ) -> Result<isize, PlatformError> {
        let payload = if format == ClipboardFormat::Html {
            cf_html_to_html(bytes)
        } else {
            bytes
        };
        if payload.len() as u64 > format.max_bytes() {
            return Err(PlatformError::Native(
                format!("clipboard payload exceeds max bytes ({})", payload.len()).into(),
            ));
        }
        let _pool = AutoreleasePool::push();
        // SAFETY: Standard `NSPasteboard` `clearContents` + `setData:forType:` write sequence.
        let new_count = unsafe {
            let pb = msg_0(cls(c"NSPasteboard") as Id, sel(c"generalPasteboard"));
            if pb.is_null() {
                return Err(PlatformError::Native(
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
                payload.as_ptr().cast(),
                payload.len(),
            );
            let ns_type = nsstring_owned(pasteboard_type_for(format));
            let set_fn: unsafe extern "C" fn(Id, Sel, Id, Id) -> u8 =
                transmute(objc_msgSend as *const ());
            let ok = set_fn(pb, sel(c"setData:forType:"), ns_data, ns_type) != 0;
            objc_release(ns_data);
            objc_release(ns_type);
            if !ok {
                return Err(PlatformError::Native(
                    "NSPasteboard setData:forType: failed".into(),
                ));
            }
            let count_fn: unsafe extern "C" fn(Id, Sel) -> isize =
                transmute(objc_msgSend as *const ());
            count_fn(pb, sel(c"changeCount"))
        };
        self.last_seen_change_count = new_count;
        self.suppressed_change_count = Some(new_count);
        Ok(new_count)
    }

    /// Clears `[NSPasteboard generalPasteboard]` in response to a remote
    /// `OfferMessage::Clear`, only if the current pasteboard contents came from
    /// a remote offer (so local user copies are never clobbered).
    pub fn clear_remote_offer(&mut self) {
        self.last_remote_offer = None;
        let current = self.change_count();
        if !should_clear_pasteboard_for_remote(self.suppressed_change_count, current) {
            return;
        }
        let _pool = AutoreleasePool::push();
        // SAFETY: Clears pasteboard contents and suppresses the resulting changeCount bump.
        let new_count = unsafe {
            let pb = msg_0(cls(c"NSPasteboard") as Id, sel(c"generalPasteboard"));
            if pb.is_null() {
                return;
            }
            let clear_fn: unsafe extern "C" fn(Id, Sel) -> isize =
                transmute(objc_msgSend as *const ());
            clear_fn(pb, sel(c"clearContents"))
        };
        self.last_seen_change_count = new_count;
        self.suppressed_change_count = Some(new_count);
    }

    /// Reads local file paths copied in Finder from `NSFilenamesPboardType`.
    pub fn read_local_file_paths(&self) -> Vec<PathBuf> {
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

    /// Writes downloaded file URLs to `[NSPasteboard generalPasteboard]` and
    /// optionally suppresses the resulting `changeCount` bump to prevent echo loops.
    pub fn write_local_file_paths(&mut self, paths: &[PathBuf]) -> Result<isize, PlatformError> {
        self.write_local_file_paths_inner(paths, true)
    }

    /// Publishes locally dropped file URLs to `[NSPasteboard generalPasteboard]`
    /// WITHOUT suppressing the `changeCount` bump so `poll_local_offer()` picks
    /// them up and shares them over `ARC1` with the remote host.
    pub fn publish_local_file_paths(&mut self, paths: &[PathBuf]) -> Result<isize, PlatformError> {
        self.write_local_file_paths_inner(paths, false)
    }

    fn write_local_file_paths_inner(
        &mut self,
        paths: &[PathBuf],
        suppress_echo: bool,
    ) -> Result<isize, PlatformError> {
        let _pool = AutoreleasePool::push();
        // SAFETY: Standard `NSPasteboard` `clearContents` + `writeObjects:` with `NSURL`s.
        let new_count = unsafe {
            let pb = msg_0(cls(c"NSPasteboard") as Id, sel(c"generalPasteboard"));
            if pb.is_null() {
                return Err(PlatformError::Native(
                    "NSPasteboard generalPasteboard returned null".into(),
                ));
            }
            let clear_fn: unsafe extern "C" fn(Id, Sel) -> isize =
                transmute(objc_msgSend as *const ());
            let _ = clear_fn(pb, sel(c"clearContents"));

            let arr = msg_0(cls(c"NSMutableArray") as Id, sel(c"array"));
            let add_fn: unsafe extern "C" fn(Id, Sel, Id) = transmute(objc_msgSend as *const ());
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
                return Err(PlatformError::Native(
                    "NSPasteboard writeObjects: failed".into(),
                ));
            }
            let count_fn: unsafe extern "C" fn(Id, Sel) -> isize =
                transmute(objc_msgSend as *const ());
            count_fn(pb, sel(c"changeCount"))
        };
        if suppress_echo {
            self.last_seen_change_count = new_count;
            self.suppressed_change_count = Some(new_count);
        } else {
            self.suppressed_change_count = None;
        }
        Ok(new_count)
    }

    /// Writes lazy `NSFilePromiseProvider` entries to `[NSPasteboard generalPasteboard]`
    /// so gigabyte-scale files are streamed over QUIC (`ARC1`) on demand only when the
    /// user actually pastes them in Finder or another macOS app.
    pub fn write_local_file_promises(
        &mut self,
        generation: u64,
        items: &[(u32, String)],
        fetcher: ClientFilePromiseFetcher,
    ) -> Result<isize, PlatformError> {
        use std::ffi::CString;

        type FetcherBox = ClientFilePromiseFetcher;

        unsafe extern "C" fn fetch_trampoline(
            ctx: *mut c_void,
            generation: u64,
            entry_index: u32,
            dest_path_utf8: *const c_char,
        ) -> bool {
            if ctx.is_null() || dest_path_utf8.is_null() {
                return false;
            }
            // SAFETY: `ctx` is a heap-allocated `Box<FetcherBox>` alive until `release_trampoline`.
            let fetcher = unsafe { &*(ctx as *const FetcherBox) };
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
                    let _ = Box::from_raw(ctx as *mut FetcherBox);
                }
            }
        }

        unsafe extern "C" {
            fn anyremote_client_write_file_promises(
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
            return Err(PlatformError::Native(
                "no valid file promise names to publish".into(),
            ));
        }
        let ptrs: Vec<*const c_char> = c_names.iter().map(|s| s.as_ptr()).collect();
        let ctx = Box::into_raw(Box::new(fetcher)) as *mut c_void;

        // SAFETY: `ptrs` and `indices` stay valid for the synchronous FFI call;
        // Objective-C takes ownership of `ctx` and invokes `release_trampoline` on dealloc.
        let new_count = unsafe {
            anyremote_client_write_file_promises(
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
            return Err(PlatformError::Native(
                "NSPasteboard writeObjects(NSFilePromiseProvider) failed".into(),
            ));
        }
        self.last_seen_change_count = new_count;
        self.suppressed_change_count = Some(new_count);
        Ok(new_count)
    }

    /// Checks whether the local client pasteboard changed since the last observation,
    /// suppressing changes written by [`Self::write_local_format`] / [`Self::write_local_file_paths`].
    pub fn poll_local_offer(&mut self) -> Option<OfferMessage> {
        let count = self.change_count();
        if count == self.last_seen_change_count {
            return None;
        }
        self.last_seen_change_count = count;
        if self.suppressed_change_count == Some(count) {
            self.suppressed_change_count = None;
            return None;
        }
        self.suppressed_change_count = None;

        let file_paths = self.read_local_file_paths();
        if !file_paths.is_empty() {
            let (entries, local_paths) = build_virtual_file_entries(&file_paths);
            if !entries.is_empty() {
                self.cached_local_formats.clear();
                self.cached_local_files = local_paths;
                self.local_generation += 1;
                return Some(OfferMessage::Offer(ClipboardOffer {
                    generation: self.local_generation,
                    formats: Vec::new(),
                    files: entries,
                }));
            }
        }

        let mut cached = HashMap::new();
        let mut formats = Vec::new();
        // Read each format at most once (avoid calling `available_formats()` +
        // `read_local_format()` back-to-back, which previously double-read up to 32 MB).
        for fmt in [
            ClipboardFormat::Text,
            ClipboardFormat::Image,
            ClipboardFormat::Html,
            ClipboardFormat::Rtf,
        ] {
            if let Ok(bytes) = self.read_local_format(fmt)
                && !bytes.is_empty()
            {
                formats.push(fmt);
                cached.insert(fmt, bytes);
            }
        }
        self.cached_local_formats = cached;
        self.cached_local_files.clear();
        if formats.is_empty() {
            Some(OfferMessage::Clear)
        } else {
            self.local_generation += 1;
            Some(OfferMessage::Offer(ClipboardOffer {
                generation: self.local_generation,
                formats,
                files: Vec::new(),
            }))
        }
    }

    /// Returns cached bytes for `generation` and `format` when serving host `FetchFormat`.
    pub fn cached_local_format(&self, generation: u64, format: ClipboardFormat) -> Option<Bytes> {
        if generation != 0 && generation == self.local_generation {
            self.cached_local_formats.get(&format).cloned()
        } else {
            None
        }
    }

    /// Returns the local path for `generation` and `index` when serving host `FetchFile`.
    pub fn cached_local_file(&self, generation: u64, index: u32) -> Option<PathBuf> {
        if generation != 0 && generation == self.local_generation {
            self.cached_local_files.get(index as usize).cloned()
        } else {
            None
        }
    }

    /// Writes UTF-8 text directly to `[NSPasteboard generalPasteboard]`.
    pub fn write_local_text(&mut self, text: &str) -> Result<(), PlatformError> {
        self.write_local_format(ClipboardFormat::Text, text.as_bytes())
            .map(|_| ())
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
            let raw = std::slice::from_raw_parts(ptr, len);
            if format == ClipboardFormat::Html {
                let wrapped = html_to_cf_html(raw);
                if wrapped.len() as u64 > format.max_bytes() {
                    return Err(PlatformError::Native(
                        format!("wrapped CF_HTML exceeds max bytes ({})", wrapped.len()).into(),
                    ));
                }
                Ok(Bytes::from(wrapped))
            } else {
                Ok(Bytes::copy_from_slice(raw))
            }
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

    #[test]
    fn cf_html_roundtrip_preserves_html_and_windows_offsets() {
        let html = b"<p>Hello <b>AnyRemote</b></p>";
        let cf = html_to_cf_html(html);
        let text = std::str::from_utf8(&cf).unwrap();
        assert!(text.starts_with("Version:0.9\r\n"));
        assert!(
            text.contains("<!--StartFragment--><p>Hello <b>AnyRemote</b></p><!--EndFragment-->")
        );
        // Converting CF_HTML back to HTML yields clean valid HTML without header lines.
        let extracted = cf_html_to_html(&cf);
        assert_eq!(
            extracted,
            b"<html><body><!--StartFragment--><p>Hello <b>AnyRemote</b></p><!--EndFragment--></body></html>"
        );
        // Plain HTML without Version: header passes through unchanged.
        assert_eq!(cf_html_to_html(html), html);
        // Already-wrapped CF_HTML is not double-wrapped.
        assert_eq!(html_to_cf_html(&cf), cf);
    }

    #[test]
    fn remote_clear_only_clears_pasteboard_when_remote_offer_still_owns_change_count() {
        // Pasteboard holds our remote write at changeCount 10 -> allow clear.
        assert!(should_clear_pasteboard_for_remote(Some(10), 10));
        // Local user copied something (changeCount moved to 11, or suppressed is None) -> never clear!
        assert!(!should_clear_pasteboard_for_remote(Some(10), 11));
        assert!(!should_clear_pasteboard_for_remote(None, 11));
    }
}
