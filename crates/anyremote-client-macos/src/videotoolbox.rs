//! Real macOS VideoToolbox H.264 hardware decoder producing zero-copy,
//! IOSurface-backed, Metal-compatible `CVPixelBuffer` (`420v` NV12) frames.

#![cfg(target_os = "macos")]

use crate::nal::{parse_h264_annex_b, parse_hevc_annex_b};
use anyremote_client_core::platform::PlatformError;
use std::{
    ffi::c_void,
    fmt,
    ptr::{self, NonNull},
    sync::Mutex,
};

type OSStatus = i32;
type Boolean = u8;
type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFStringRef = *const c_void;
type CFNumberRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;
type CVPixelBufferRef = *mut c_void;
type IOSurfaceRef = *mut c_void;
type CMVideoFormatDescriptionRef = *mut c_void;
type CMBlockBufferRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type VTDecompressionSessionRef = *mut c_void;

const K_CF_NUMBER_SINT32_TYPE: isize = 3;
/// `420v` — BT.709 / video-range bi-planar NV12 (`Y` R8Unorm + `CbCr` RG8Unorm).
pub const K_CV_PIXEL_FORMAT_420_BIPLANAR_VIDEO_RANGE: u32 = u32::from_be_bytes(*b"420v");

#[repr(C)]
struct VTDecompressionOutputCallbackRecord {
    callback: unsafe extern "C" fn(
        decompression_output_refcon: *mut c_void,
        source_frame_refcon: *mut c_void,
        status: OSStatus,
        info_flags: u32,
        image_buffer: CVPixelBufferRef,
        presentation_timestamp: CMTime,
        presentation_duration: CMTime,
    ),
    refcon: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFNumberCreate(
        allocator: CFAllocatorRef,
        the_type: isize,
        value_ptr: *const c_void,
    ) -> CFNumberRef;
    fn CFDictionaryCreateMutable(
        allocator: CFAllocatorRef,
        capacity: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFMutableDictionaryRef;
    fn CFDictionarySetValue(
        the_dict: CFMutableDictionaryRef,
        key: *const c_void,
        value: *const c_void,
    );
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    static kCVPixelBufferMetalCompatibilityKey: CFStringRef;
    static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;

    fn CVPixelBufferGetWidth(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetHeight(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetWidthOfPlane(pixel_buffer: CVPixelBufferRef, plane_index: usize) -> usize;
    fn CVPixelBufferGetHeightOfPlane(pixel_buffer: CVPixelBufferRef, plane_index: usize) -> usize;
    fn CVPixelBufferGetPixelFormatType(pixel_buffer: CVPixelBufferRef) -> u32;
    fn CVPixelBufferIsPlanar(pixel_buffer: CVPixelBufferRef) -> Boolean;
    fn CVPixelBufferGetIOSurface(pixel_buffer: CVPixelBufferRef) -> IOSurfaceRef;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        format_description_out: *mut CMVideoFormatDescriptionRef,
    ) -> OSStatus;

    fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        extensions: CFDictionaryRef,
        format_description_out: *mut CMVideoFormatDescriptionRef,
    ) -> OSStatus;

    fn CMBlockBufferCreateWithMemoryBlock(
        structure_allocator: CFAllocatorRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CFAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CMBlockBufferRef,
    ) -> OSStatus;

    fn CMBlockBufferReplaceDataBytes(
        source_bytes: *const c_void,
        destination_buffer: CMBlockBufferRef,
        offset_into_destination: usize,
        data_length: usize,
    ) -> OSStatus;

    fn CMSampleBufferCreateReady(
        allocator: CFAllocatorRef,
        data_buffer: CMBlockBufferRef,
        format_description: CMVideoFormatDescriptionRef,
        num_samples: isize,
        num_sample_timing_entries: isize,
        sample_timing_array: *const c_void,
        num_sample_size_entries: isize,
        sample_size_array: *const usize,
        sample_buffer_out: *mut CMSampleBufferRef,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTDecompressionPropertyKey_RealTime: CFStringRef;

    fn VTDecompressionSessionCreate(
        allocator: CFAllocatorRef,
        video_format_description: CMVideoFormatDescriptionRef,
        video_decoder_specification: CFDictionaryRef,
        destination_image_buffer_attributes: CFDictionaryRef,
        output_callback: *const VTDecompressionOutputCallbackRecord,
        decompression_session_out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;

    fn VTSessionSetProperty(
        session: CFTypeRef,
        property_key: CFStringRef,
        property_value: CFTypeRef,
    ) -> OSStatus;

    fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample_buffer: CMSampleBufferRef,
        decode_flags: u32,
        source_frame_refcon: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;

    fn VTDecompressionSessionWaitForAsynchronousFrames(
        session: VTDecompressionSessionRef,
    ) -> OSStatus;

    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
}

#[derive(Debug)]
struct OsStatusError {
    op: &'static str,
    status: OSStatus,
}

impl fmt::Display for OsStatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} failed with OSStatus {}", self.op, self.status)
    }
}

impl std::error::Error for OsStatusError {}

fn check_status(op: &'static str, status: OSStatus) -> Result<(), PlatformError> {
    if status == 0 {
        Ok(())
    } else {
        Err(PlatformError::native(OsStatusError { op, status }))
    }
}

/// Owned, retained `CVPixelBuffer` handle safe to transfer from the decode
/// worker thread to the Metal presentation thread without CPU readback.
pub struct CvPixelBuffer {
    raw: NonNull<c_void>,
}

// SAFETY: `CVPixelBuffer` is reference-counted via `CFRetain`/`CFRelease` and
// its underlying `IOSurface` is safe to pass across threads to Metal.
unsafe impl Send for CvPixelBuffer {}
// SAFETY: Shared references only perform immutable CoreVideo metadata queries
// or create read-only Metal texture views via `CVMetalTextureCache`.
unsafe impl Sync for CvPixelBuffer {}

impl CvPixelBuffer {
    /// Retains a borrowed `CVPixelBufferRef`.
    ///
    /// # Safety
    /// `raw` must be a valid non-null `CVPixelBufferRef`.
    pub unsafe fn retain_from_raw(raw: CVPixelBufferRef) -> Option<Self> {
        let ptr = NonNull::new(raw)?;
        // SAFETY: Caller guarantees `raw` is a valid CoreVideo pixel buffer.
        unsafe { CFRetain(ptr.as_ptr().cast()) };
        Some(Self { raw: ptr })
    }

    /// Takes ownership of an already-retained `CVPixelBufferRef` (create rule).
    ///
    /// # Safety
    /// `raw` must be a valid owned `CVPixelBufferRef`.
    pub unsafe fn from_owned_raw(raw: CVPixelBufferRef) -> Option<Self> {
        NonNull::new(raw).map(|raw| Self { raw })
    }

    pub fn as_raw(&self) -> CVPixelBufferRef {
        self.raw.as_ptr()
    }

    pub fn width(&self) -> usize {
        // SAFETY: `self.raw` is a live retained `CVPixelBufferRef`.
        unsafe { CVPixelBufferGetWidth(self.raw.as_ptr()) }
    }

    pub fn height(&self) -> usize {
        // SAFETY: `self.raw` is a live retained `CVPixelBufferRef`.
        unsafe { CVPixelBufferGetHeight(self.raw.as_ptr()) }
    }

    pub fn plane_width(&self, plane: usize) -> usize {
        // SAFETY: `self.raw` is a live retained `CVPixelBufferRef`.
        unsafe { CVPixelBufferGetWidthOfPlane(self.raw.as_ptr(), plane) }
    }

    pub fn plane_height(&self, plane: usize) -> usize {
        // SAFETY: `self.raw` is a live retained `CVPixelBufferRef`.
        unsafe { CVPixelBufferGetHeightOfPlane(self.raw.as_ptr(), plane) }
    }

    pub fn pixel_format(&self) -> u32 {
        // SAFETY: `self.raw` is a live retained `CVPixelBufferRef`.
        unsafe { CVPixelBufferGetPixelFormatType(self.raw.as_ptr()) }
    }

    pub fn is_planar(&self) -> bool {
        // SAFETY: `self.raw` is a live retained `CVPixelBufferRef`.
        unsafe { CVPixelBufferIsPlanar(self.raw.as_ptr()) != 0 }
    }

    pub fn has_io_surface(&self) -> bool {
        // SAFETY: `self.raw` is a live retained `CVPixelBufferRef`.
        unsafe { !CVPixelBufferGetIOSurface(self.raw.as_ptr()).is_null() }
    }
}

impl Clone for CvPixelBuffer {
    fn clone(&self) -> Self {
        // SAFETY: `self.raw` is a live retained `CVPixelBufferRef`.
        unsafe { CFRetain(self.raw.as_ptr().cast()) };
        Self { raw: self.raw }
    }
}

impl Drop for CvPixelBuffer {
    fn drop(&mut self) {
        // SAFETY: Matches the retain count owned by `self`.
        unsafe { CFRelease(self.raw.as_ptr().cast()) };
    }
}

impl fmt::Debug for CvPixelBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CvPixelBuffer")
            .field("width", &self.width())
            .field("height", &self.height())
            .field(
                "pixel_format",
                &format_args!("0x{:08x}", self.pixel_format()),
            )
            .field("io_surface", &self.has_io_surface())
            .finish()
    }
}

struct CallbackSlot {
    last_frame: Mutex<Result<Option<CvPixelBuffer>, OSStatus>>,
}

unsafe extern "C" fn vt_decode_callback(
    decompression_output_refcon: *mut c_void,
    _source_frame_refcon: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    image_buffer: CVPixelBufferRef,
    _pts: CMTime,
    _duration: CMTime,
) {
    if decompression_output_refcon.is_null() {
        return;
    }
    // SAFETY: `decompression_output_refcon` points to the `Box<CallbackSlot>`
    // owned by `VtH264Decoder` for the entire lifetime of the VT session.
    let slot = unsafe { &*(decompression_output_refcon as *const CallbackSlot) };
    let mut guard = slot.last_frame.lock().unwrap_or_else(|e| e.into_inner());
    if status != 0 {
        *guard = Err(status);
    } else if !image_buffer.is_null() {
        // SAFETY: VideoToolbox guarantees `image_buffer` is a valid CVPixelBufferRef during callback.
        *guard = Ok(unsafe { CvPixelBuffer::retain_from_raw(image_buffer) });
    }
}

/// Real VideoToolbox H.264 hardware decoder producing Metal-compatible NV12
/// `CvPixelBuffer` frames.
pub struct VtH264Decoder {
    sps: Vec<u8>,
    pps: Vec<u8>,
    format_desc: Option<NonNull<c_void>>,
    session: Option<NonNull<c_void>>,
    slot: Box<CallbackSlot>,
}

// SAFETY: `VtH264Decoder` owns its `VTDecompressionSession` and `CMFormatDescription`
// exclusively and is used by a single decode worker thread at a time (`&mut self`).
unsafe impl Send for VtH264Decoder {}

impl VtH264Decoder {
    pub fn new() -> Self {
        Self {
            sps: Vec::new(),
            pps: Vec::new(),
            format_desc: None,
            session: None,
            slot: Box::new(CallbackSlot {
                last_frame: Mutex::new(Ok(None)),
            }),
        }
    }

    pub fn reset(&mut self) {
        self.destroy_session();
        self.sps.clear();
        self.pps.clear();
    }

    fn destroy_session(&mut self) {
        if let Some(session) = self.session.take() {
            // SAFETY: Valid owned `VTDecompressionSessionRef`; invalidate before release.
            unsafe {
                VTDecompressionSessionInvalidate(session.as_ptr());
                CFRelease(session.as_ptr().cast());
            }
        }
        if let Some(fmt) = self.format_desc.take() {
            // SAFETY: Valid owned `CMVideoFormatDescriptionRef`.
            unsafe { CFRelease(fmt.as_ptr().cast()) };
        }
    }

    fn ensure_session(&mut self, sps: &[u8], pps: &[u8]) -> Result<(), PlatformError> {
        if self.session.is_some() && self.sps == sps && self.pps == pps {
            return Ok(());
        }
        self.destroy_session();

        let param_ptrs = [sps.as_ptr(), pps.as_ptr()];
        let param_sizes = [sps.len(), pps.len()];
        let mut format_desc: CMVideoFormatDescriptionRef = ptr::null_mut();
        // SAFETY: Both pointers and sizes arrays have length 2 and remain valid across the call.
        let status = unsafe {
            CMVideoFormatDescriptionCreateFromH264ParameterSets(
                ptr::null(),
                2,
                param_ptrs.as_ptr(),
                param_sizes.as_ptr(),
                4,
                &mut format_desc,
            )
        };
        check_status(
            "CMVideoFormatDescriptionCreateFromH264ParameterSets",
            status,
        )?;
        let format_desc = NonNull::new(format_desc)
            .ok_or_else(|| PlatformError::Native("null CMVideoFormatDescription".into()))?;

        // Configure Metal-compatible IOSurface-backed NV12 (`420v`) destination attributes.
        // SAFETY: All CoreFoundation objects created here are released before returning.
        let attrs = unsafe {
            let dict = CFDictionaryCreateMutable(
                ptr::null(),
                3,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            let fmt_val = K_CV_PIXEL_FORMAT_420_BIPLANAR_VIDEO_RANGE as i32;
            let fmt_num = CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                (&fmt_val as *const i32).cast(),
            );
            let io_props = CFDictionaryCreateMutable(
                ptr::null(),
                0,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            CFDictionarySetValue(dict, kCVPixelBufferPixelFormatTypeKey, fmt_num);
            CFDictionarySetValue(dict, kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue);
            CFDictionarySetValue(dict, kCVPixelBufferIOSurfacePropertiesKey, io_props.cast());
            CFRelease(fmt_num);
            CFRelease(io_props.cast());
            dict
        };

        let callback_record = VTDecompressionOutputCallbackRecord {
            callback: vt_decode_callback,
            refcon: (self.slot.as_mut() as *mut CallbackSlot).cast(),
        };
        let mut session: VTDecompressionSessionRef = ptr::null_mut();
        // SAFETY: `format_desc`, `attrs`, and `callback_record` are valid for the call;
        // `self.slot` is heap-pinned by `Box` and outlives the session.
        let create_status = unsafe {
            let s = VTDecompressionSessionCreate(
                ptr::null(),
                format_desc.as_ptr(),
                ptr::null(),
                attrs.cast(),
                &callback_record,
                &mut session,
            );
            CFRelease(attrs.cast());
            s
        };
        if create_status != 0 {
            // SAFETY: Release `format_desc` on session creation failure.
            unsafe { CFRelease(format_desc.as_ptr().cast()) };
            return check_status("VTDecompressionSessionCreate", create_status);
        }
        let session = NonNull::new(session)
            .ok_or_else(|| PlatformError::Native("null VTDecompressionSession".into()))?;

        // Hint low-latency real-time decoding (best-effort; ignore unsupported OSStatus).
        // SAFETY: `session` is a valid `VTDecompressionSessionRef`.
        unsafe {
            let _ = VTSessionSetProperty(
                session.as_ptr().cast(),
                kVTDecompressionPropertyKey_RealTime,
                kCFBooleanTrue,
            );
        }

        self.sps = sps.to_vec();
        self.pps = pps.to_vec();
        self.format_desc = Some(format_desc);
        self.session = Some(session);
        Ok(())
    }

    /// Decodes one Annex-B H.264 access unit synchronously into a zero-copy `CvPixelBuffer`.
    pub fn decode_annex_b(
        &mut self,
        annex_b: &[u8],
    ) -> Result<Option<CvPixelBuffer>, PlatformError> {
        let parsed = parse_h264_annex_b(annex_b);
        if let (Some(sps), Some(pps)) = (parsed.sps, parsed.pps) {
            self.ensure_session(sps, pps)?;
        }
        if parsed.avcc_payload.is_empty() {
            return Ok(None);
        }
        let (Some(session), Some(format_desc)) = (self.session, self.format_desc) else {
            return Ok(None);
        };

        let len = parsed.avcc_payload.len();
        let mut block_buf: CMBlockBufferRef = ptr::null_mut();
        // SAFETY: Passing null `memory_block` allocates an owned CoreMedia memory block of `len` bytes.
        let status = unsafe {
            CMBlockBufferCreateWithMemoryBlock(
                ptr::null(),
                ptr::null_mut(),
                len,
                ptr::null(),
                ptr::null(),
                0,
                len,
                0,
                &mut block_buf,
            )
        };
        check_status("CMBlockBufferCreateWithMemoryBlock", status)?;

        // SAFETY: `block_buf` has capacity `len` and `parsed.avcc_payload` has length `len`.
        let copy_status = unsafe {
            CMBlockBufferReplaceDataBytes(parsed.avcc_payload.as_ptr().cast(), block_buf, 0, len)
        };
        if copy_status != 0 {
            // SAFETY: Release `block_buf` on failure.
            unsafe { CFRelease(block_buf.cast()) };
            check_status("CMBlockBufferReplaceDataBytes", copy_status)?;
        }

        let sample_sizes = [len];
        let mut sample_buf: CMSampleBufferRef = ptr::null_mut();
        // SAFETY: `block_buf` and `format_desc` are valid; `sample_buf` retains them.
        let sample_status = unsafe {
            let s = CMSampleBufferCreateReady(
                ptr::null(),
                block_buf,
                format_desc.as_ptr(),
                1,
                0,
                ptr::null(),
                1,
                sample_sizes.as_ptr(),
                &mut sample_buf,
            );
            CFRelease(block_buf.cast());
            s
        };
        check_status("CMSampleBufferCreateReady", sample_status)?;

        {
            let mut guard = self
                .slot
                .last_frame
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard = Ok(None);
        }

        let mut info_flags: u32 = 0;
        // SAFETY: `session` and `sample_buf` are valid; we wait for synchronous completion
        // before returning so the decoded `CvPixelBuffer` is immediately available.
        let decode_status = unsafe {
            let s = VTDecompressionSessionDecodeFrame(
                session.as_ptr(),
                sample_buf,
                0,
                ptr::null_mut(),
                &mut info_flags,
            );
            let wait_s = if s == 0 {
                VTDecompressionSessionWaitForAsynchronousFrames(session.as_ptr())
            } else {
                0
            };
            CFRelease(sample_buf.cast());
            if s != 0 { s } else { wait_s }
        };
        check_status("VTDecompressionSessionDecodeFrame", decode_status)?;

        let mut guard = self
            .slot
            .last_frame
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *guard, Ok(None)) {
            Ok(frame) => Ok(frame),
            Err(cb_status) => {
                check_status("VTDecompressionOutputCallback", cb_status)?;
                Ok(None)
            }
        }
    }
}

impl Default for VtH264Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for VtH264Decoder {
    fn drop(&mut self) {
        self.destroy_session();
    }
}

/// Real VideoToolbox H.265/HEVC hardware decoder producing Metal-compatible
/// NV12 (`420v`) zero-copy `CvPixelBuffer` frames.
pub struct VtHevcDecoder {
    vps: Vec<u8>,
    sps: Vec<u8>,
    pps: Vec<u8>,
    format_desc: Option<NonNull<c_void>>,
    session: Option<NonNull<c_void>>,
    slot: Box<CallbackSlot>,
}

// SAFETY: Exclusively owned and driven by a single decode worker thread (`&mut self`).
unsafe impl Send for VtHevcDecoder {}

impl VtHevcDecoder {
    pub fn new() -> Self {
        Self {
            vps: Vec::new(),
            sps: Vec::new(),
            pps: Vec::new(),
            format_desc: None,
            session: None,
            slot: Box::new(CallbackSlot {
                last_frame: Mutex::new(Ok(None)),
            }),
        }
    }

    pub fn reset(&mut self) {
        self.destroy_session();
        self.vps.clear();
        self.sps.clear();
        self.pps.clear();
    }

    fn destroy_session(&mut self) {
        if let Some(session) = self.session.take() {
            // SAFETY: Valid owned `VTDecompressionSessionRef`; invalidate before release.
            unsafe {
                VTDecompressionSessionInvalidate(session.as_ptr());
                CFRelease(session.as_ptr().cast());
            }
        }
        if let Some(fmt) = self.format_desc.take() {
            // SAFETY: Valid owned `CMVideoFormatDescriptionRef`.
            unsafe { CFRelease(fmt.as_ptr().cast()) };
        }
    }

    fn ensure_session(&mut self, vps: &[u8], sps: &[u8], pps: &[u8]) -> Result<(), PlatformError> {
        if self.session.is_some() && self.vps == vps && self.sps == sps && self.pps == pps {
            return Ok(());
        }
        self.destroy_session();

        let param_ptrs = [vps.as_ptr(), sps.as_ptr(), pps.as_ptr()];
        let param_sizes = [vps.len(), sps.len(), pps.len()];
        let mut format_desc: CMVideoFormatDescriptionRef = ptr::null_mut();
        // SAFETY: Arrays have length 3 and remain valid across the call.
        let status = unsafe {
            CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                ptr::null(),
                3,
                param_ptrs.as_ptr(),
                param_sizes.as_ptr(),
                4,
                ptr::null(),
                &mut format_desc,
            )
        };
        check_status(
            "CMVideoFormatDescriptionCreateFromHEVCParameterSets",
            status,
        )?;
        let format_desc = NonNull::new(format_desc)
            .ok_or_else(|| PlatformError::Native("null HEVC CMVideoFormatDescription".into()))?;

        // SAFETY: Configure Metal-compatible IOSurface-backed NV12 (`420v`) destination attributes.
        let attrs = unsafe {
            let dict = CFDictionaryCreateMutable(
                ptr::null(),
                3,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            let fmt_val = K_CV_PIXEL_FORMAT_420_BIPLANAR_VIDEO_RANGE as i32;
            let fmt_num = CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                (&fmt_val as *const i32).cast(),
            );
            let io_props = CFDictionaryCreateMutable(
                ptr::null(),
                0,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            CFDictionarySetValue(dict, kCVPixelBufferPixelFormatTypeKey, fmt_num);
            CFDictionarySetValue(dict, kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue);
            CFDictionarySetValue(dict, kCVPixelBufferIOSurfacePropertiesKey, io_props.cast());
            CFRelease(fmt_num);
            CFRelease(io_props.cast());
            dict
        };

        let callback_record = VTDecompressionOutputCallbackRecord {
            callback: vt_decode_callback,
            refcon: (self.slot.as_mut() as *mut CallbackSlot).cast(),
        };
        let mut session: VTDecompressionSessionRef = ptr::null_mut();
        // SAFETY: `format_desc`, `attrs`, and `callback_record` are valid for the call.
        let create_status = unsafe {
            let s = VTDecompressionSessionCreate(
                ptr::null(),
                format_desc.as_ptr(),
                ptr::null(),
                attrs.cast(),
                &callback_record,
                &mut session,
            );
            CFRelease(attrs.cast());
            s
        };
        if create_status != 0 {
            // SAFETY: Release `format_desc` on session creation failure.
            unsafe { CFRelease(format_desc.as_ptr().cast()) };
            return check_status("VTDecompressionSessionCreate(HEVC)", create_status);
        }
        let session = NonNull::new(session)
            .ok_or_else(|| PlatformError::Native("null HEVC VTDecompressionSession".into()))?;
        // SAFETY: Hint low-latency real-time HEVC decoding.
        unsafe {
            let _ = VTSessionSetProperty(
                session.as_ptr().cast(),
                kVTDecompressionPropertyKey_RealTime,
                kCFBooleanTrue,
            );
        }

        self.vps = vps.to_vec();
        self.sps = sps.to_vec();
        self.pps = pps.to_vec();
        self.format_desc = Some(format_desc);
        self.session = Some(session);
        Ok(())
    }

    /// Decodes one Annex-B HEVC access unit synchronously into a zero-copy `CvPixelBuffer`.
    pub fn decode_annex_b(
        &mut self,
        annex_b: &[u8],
    ) -> Result<Option<CvPixelBuffer>, PlatformError> {
        let parsed = parse_hevc_annex_b(annex_b);
        if let (Some(vps), Some(sps), Some(pps)) = (parsed.vps, parsed.sps, parsed.pps) {
            self.ensure_session(vps, sps, pps)?;
        }
        if parsed.hvcc_payload.is_empty() {
            return Ok(None);
        }
        let (Some(session), Some(format_desc)) = (self.session, self.format_desc) else {
            return Ok(None);
        };

        let len = parsed.hvcc_payload.len();
        let mut block_buf: CMBlockBufferRef = ptr::null_mut();
        // SAFETY: Allocates an owned CoreMedia memory block of `len` bytes.
        let status = unsafe {
            CMBlockBufferCreateWithMemoryBlock(
                ptr::null(),
                ptr::null_mut(),
                len,
                ptr::null(),
                ptr::null(),
                0,
                len,
                0,
                &mut block_buf,
            )
        };
        check_status("CMBlockBufferCreateWithMemoryBlock(HEVC)", status)?;

        // SAFETY: `block_buf` has capacity `len` matching `hvcc_payload`.
        let copy_status = unsafe {
            CMBlockBufferReplaceDataBytes(parsed.hvcc_payload.as_ptr().cast(), block_buf, 0, len)
        };
        if copy_status != 0 {
            // SAFETY: Release `block_buf` on failure.
            unsafe { CFRelease(block_buf.cast()) };
            check_status("CMBlockBufferReplaceDataBytes(HEVC)", copy_status)?;
        }

        let sample_sizes = [len];
        let mut sample_buf: CMSampleBufferRef = ptr::null_mut();
        // SAFETY: `block_buf` and `format_desc` are valid; `sample_buf` retains them.
        let sample_status = unsafe {
            let s = CMSampleBufferCreateReady(
                ptr::null(),
                block_buf,
                format_desc.as_ptr(),
                1,
                0,
                ptr::null(),
                1,
                sample_sizes.as_ptr(),
                &mut sample_buf,
            );
            CFRelease(block_buf.cast());
            s
        };
        check_status("CMSampleBufferCreateReady(HEVC)", sample_status)?;

        {
            let mut guard = self
                .slot
                .last_frame
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard = Ok(None);
        }

        let mut info_flags: u32 = 0;
        // SAFETY: Synchronous decode + wait so the decoded `CvPixelBuffer` is immediately ready.
        let decode_status = unsafe {
            let s = VTDecompressionSessionDecodeFrame(
                session.as_ptr(),
                sample_buf,
                0,
                ptr::null_mut(),
                &mut info_flags,
            );
            let wait_s = if s == 0 {
                VTDecompressionSessionWaitForAsynchronousFrames(session.as_ptr())
            } else {
                0
            };
            CFRelease(sample_buf.cast());
            if s != 0 { s } else { wait_s }
        };
        check_status("VTDecompressionSessionDecodeFrame(HEVC)", decode_status)?;

        let mut guard = self
            .slot
            .last_frame
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *guard, Ok(None)) {
            Ok(frame) => Ok(frame),
            Err(cb_status) => {
                check_status("VTDecompressionOutputCallback(HEVC)", cb_status)?;
                Ok(None)
            }
        }
    }
}

impl Default for VtHevcDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for VtHevcDecoder {
    fn drop(&mut self) {
        self.destroy_session();
    }
}

/// Test-only helper creating a real IOSurface-backed NV12 `CvPixelBuffer` for
/// Metal zero-copy texture cache and shader verification.
#[cfg(test)]
pub(crate) fn create_test_nv12_pixel_buffer(
    width: usize,
    height: usize,
) -> Result<CvPixelBuffer, PlatformError> {
    create_test_nv12_pixel_buffer_luma(width, height, 235)
}

#[cfg(test)]
pub(crate) fn create_test_nv12_pixel_buffer_luma(
    width: usize,
    height: usize,
    y_luma: u8,
) -> Result<CvPixelBuffer, PlatformError> {
    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVPixelBufferCreate(
            allocator: CFAllocatorRef,
            width: usize,
            height: usize,
            pixel_format_type: u32,
            pixel_buffer_attributes: CFDictionaryRef,
            pixel_buffer_out: *mut CVPixelBufferRef,
        ) -> OSStatus;
        fn CVPixelBufferLockBaseAddress(
            pixel_buffer: CVPixelBufferRef,
            lock_flags: u64,
        ) -> OSStatus;
        fn CVPixelBufferUnlockBaseAddress(
            pixel_buffer: CVPixelBufferRef,
            unlock_flags: u64,
        ) -> OSStatus;
        fn CVPixelBufferGetBaseAddressOfPlane(
            pixel_buffer: CVPixelBufferRef,
            plane_index: usize,
        ) -> *mut u8;
        fn CVPixelBufferGetBytesPerRowOfPlane(
            pixel_buffer: CVPixelBufferRef,
            plane_index: usize,
        ) -> usize;
    }

    let mut raw: CVPixelBufferRef = ptr::null_mut();
    // SAFETY: CoreFoundation attribute dictionary is released immediately after `CVPixelBufferCreate`.
    let status = unsafe {
        let dict = CFDictionaryCreateMutable(
            ptr::null(),
            2,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        );
        let io_props = CFDictionaryCreateMutable(
            ptr::null(),
            0,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        );
        CFDictionarySetValue(dict, kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue);
        CFDictionarySetValue(dict, kCVPixelBufferIOSurfacePropertiesKey, io_props.cast());
        let s = CVPixelBufferCreate(
            ptr::null(),
            width,
            height,
            K_CV_PIXEL_FORMAT_420_BIPLANAR_VIDEO_RANGE,
            dict.cast(),
            &mut raw,
        );
        CFRelease(io_props.cast());
        CFRelease(dict.cast());
        s
    };
    check_status("CVPixelBufferCreate", status)?;
    // SAFETY: `raw` was freshly created with ownership transferred to us.
    let buf = unsafe { CvPixelBuffer::from_owned_raw(raw) }
        .ok_or_else(|| PlatformError::Native("null CVPixelBuffer".into()))?;

    // Fill Y=`y_luma` and Cb=128, Cr=128 (neutral chroma).
    // SAFETY: Locking base address before writing plane bytes and unlocking immediately after.
    unsafe {
        let lock = CVPixelBufferLockBaseAddress(buf.as_raw(), 0);
        check_status("CVPixelBufferLockBaseAddress", lock)?;
        let y_ptr = CVPixelBufferGetBaseAddressOfPlane(buf.as_raw(), 0);
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(buf.as_raw(), 0);
        for row in 0..height {
            ptr::write_bytes(y_ptr.add(row * y_stride), y_luma, width);
        }
        let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(buf.as_raw(), 1);
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(buf.as_raw(), 1);
        for row in 0..(height / 2) {
            ptr::write_bytes(uv_ptr.add(row * uv_stride), 128, width);
        }
        let _ = CVPixelBufferUnlockBaseAddress(buf.as_raw(), 0);
    }

    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_metal_compatible_iosurface_nv12_pixel_buffer() {
        let buf = create_test_nv12_pixel_buffer(128, 64).unwrap();
        assert_eq!(buf.width(), 128);
        assert_eq!(buf.height(), 64);
        assert_eq!(
            buf.pixel_format(),
            K_CV_PIXEL_FORMAT_420_BIPLANAR_VIDEO_RANGE
        );
        assert!(buf.is_planar());
        assert!(buf.has_io_surface());
    }

    #[test]
    fn vt_decoder_handles_empty_or_non_sps_frames_without_crashing() {
        let mut decoder = VtH264Decoder::new();
        assert!(decoder.decode_annex_b(&[]).unwrap().is_none());
        assert!(
            decoder
                .decode_annex_b(&[0, 0, 0, 1, 0x41, 0x9A])
                .unwrap()
                .is_none()
        );
        decoder.reset();
    }

    #[test]
    fn videotoolbox_hardware_h264_encode_decode_and_metal_layer_present_roundtrip() {
        use crate::{
            graphics::MacGraphicsPipeline, metal::MetalLayerSurface, window::MacSurfaceId,
        };
        use anyremote_client_core::platform::{
            GraphicsPipeline, PresentOutcome, PresentTarget, SurfaceRectPx, VideoDecoder,
            VideoPresenter,
        };
        use anyremote_session::media::{VideoCodec, VideoHeader, ViewMapping};
        use std::time::{Duration, Instant};

        type VTCompressionSessionRef = *mut c_void;
        const K_CM_VIDEO_CODEC_TYPE_H264: u32 = u32::from_be_bytes(*b"avc1");

        #[link(name = "CoreMedia", kind = "framework")]
        unsafe extern "C" {
            fn CMSampleBufferGetFormatDescription(
                sbuf: CMSampleBufferRef,
            ) -> CMVideoFormatDescriptionRef;
            fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                video_desc: CMVideoFormatDescriptionRef,
                parameter_set_index: usize,
                parameter_set_pointer_out: *mut *const u8,
                parameter_set_size_out: *mut usize,
                parameter_set_count_out: *mut usize,
                nal_unit_header_length_out: *mut i32,
            ) -> OSStatus;
            fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
            fn CMBlockBufferGetDataPointer(
                the_buffer: CMBlockBufferRef,
                at_offset: usize,
                length_at_offset_out: *mut usize,
                total_length_out: *mut usize,
                data_pointer_out: *mut *const u8,
            ) -> OSStatus;
        }

        #[link(name = "VideoToolbox", kind = "framework")]
        unsafe extern "C" {
            fn VTCompressionSessionCreate(
                allocator: CFAllocatorRef,
                width: i32,
                height: i32,
                codec_type: u32,
                encoder_specification: CFDictionaryRef,
                source_image_buffer_attributes: CFDictionaryRef,
                compressed_data_allocator: CFAllocatorRef,
                output_callback: unsafe extern "C" fn(
                    output_callback_refcon: *mut c_void,
                    source_frame_refcon: *mut c_void,
                    status: OSStatus,
                    info_flags: u32,
                    sample_buffer: CMSampleBufferRef,
                ),
                output_callback_refcon: *mut c_void,
                compression_session_out: *mut VTCompressionSessionRef,
            ) -> OSStatus;
            fn VTCompressionSessionEncodeFrame(
                session: VTCompressionSessionRef,
                image_buffer: CVPixelBufferRef,
                presentation_timestamp: CMTime,
                duration: CMTime,
                frame_properties: CFDictionaryRef,
                source_frame_refcon: *mut c_void,
                info_flags_out: *mut u32,
            ) -> OSStatus;
            fn VTCompressionSessionCompleteFrames(
                session: VTCompressionSessionRef,
                complete_until_pts: CMTime,
            ) -> OSStatus;
            fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);
        }

        unsafe extern "C" fn encode_cb(
            refcon: *mut c_void,
            _source_refcon: *mut c_void,
            status: OSStatus,
            _info_flags: u32,
            sample_buffer: CMSampleBufferRef,
        ) {
            if status != 0 || sample_buffer.is_null() || refcon.is_null() {
                return;
            }
            // SAFETY: `refcon` points to the stack-local `Mutex<Vec<u8>>` alive until
            // `VTCompressionSessionCompleteFrames` returns.
            let out = unsafe { &*(refcon as *const Mutex<Vec<u8>>) };
            let mut annex_b = Vec::new();
            // SAFETY: Extract SPS/PPS and AVCC NAL units from VideoToolbox's CMSampleBuffer.
            unsafe {
                let fmt = CMSampleBufferGetFormatDescription(sample_buffer);
                for idx in 0..2 {
                    let mut p: *const u8 = ptr::null();
                    let mut sz: usize = 0;
                    if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        fmt,
                        idx,
                        &mut p,
                        &mut sz,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    ) == 0
                        && !p.is_null()
                        && sz > 0
                    {
                        annex_b.extend_from_slice(&[0, 0, 0, 1]);
                        annex_b.extend_from_slice(std::slice::from_raw_parts(p, sz));
                    }
                }
                let block = CMSampleBufferGetDataBuffer(sample_buffer);
                if !block.is_null() {
                    let mut total: usize = 0;
                    let mut data_ptr: *const u8 = ptr::null();
                    if CMBlockBufferGetDataPointer(
                        block,
                        0,
                        ptr::null_mut(),
                        &mut total,
                        &mut data_ptr,
                    ) == 0
                        && !data_ptr.is_null()
                    {
                        let bytes = std::slice::from_raw_parts(data_ptr, total);
                        let mut off = 0usize;
                        while off + 4 <= bytes.len() {
                            let nal_len = u32::from_be_bytes([
                                bytes[off],
                                bytes[off + 1],
                                bytes[off + 2],
                                bytes[off + 3],
                            ]) as usize;
                            off += 4;
                            if off + nal_len <= bytes.len() {
                                annex_b.extend_from_slice(&[0, 0, 0, 1]);
                                annex_b.extend_from_slice(&bytes[off..off + nal_len]);
                                off += nal_len;
                            } else {
                                break;
                            }
                        }
                    }
                }
            }
            if !annex_b.is_empty() {
                *out.lock().unwrap() = annex_b;
            }
        }

        // 1. Hardware encode a real 128x64 NV12 frame into Annex-B H.264 IDR.
        let src_nv12 = create_test_nv12_pixel_buffer(128, 64).expect("source NV12 buffer");
        let encoded_annex_b = Mutex::new(Vec::<u8>::new());
        let mut comp_session: VTCompressionSessionRef = ptr::null_mut();
        // SAFETY: Standard VideoToolbox H.264 compression session lifecycle.
        unsafe {
            let st = VTCompressionSessionCreate(
                ptr::null(),
                128,
                64,
                K_CM_VIDEO_CODEC_TYPE_H264,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                encode_cb,
                &encoded_annex_b as *const Mutex<Vec<u8>> as *mut c_void,
                &mut comp_session,
            );
            assert_eq!(st, 0, "VTCompressionSessionCreate failed: {st}");
            let pts = CMTime {
                value: 0,
                timescale: 60,
                flags: 1,
                epoch: 0,
            };
            let dur = CMTime {
                value: 1,
                timescale: 60,
                flags: 1,
                epoch: 0,
            };
            let est = VTCompressionSessionEncodeFrame(
                comp_session,
                src_nv12.as_raw(),
                pts,
                dur,
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
            );
            assert_eq!(est, 0, "VTCompressionSessionEncodeFrame failed: {est}");
            let invalid_time = CMTime {
                value: 0,
                timescale: 0,
                flags: 0,
                epoch: 0,
            };
            let cst = VTCompressionSessionCompleteFrames(comp_session, invalid_time);
            assert_eq!(cst, 0, "VTCompressionSessionCompleteFrames failed: {cst}");
            VTCompressionSessionInvalidate(comp_session);
            CFRelease(comp_session.cast());
        }

        let bitstream = encoded_annex_b.into_inner().unwrap();
        assert!(
            !bitstream.is_empty(),
            "VideoToolbox must emit H.264 Annex-B bytes"
        );

        // 2. Decode through MacGraphicsPipeline (VtH264Decoder) -> zero-copy CvPixelBuffer.
        let pipeline = MacGraphicsPipeline;
        let ctx = pipeline.create_context().unwrap();
        let mut decoder = pipeline.create_decoder(&ctx, VideoCodec::H264).unwrap();
        let mut presenter = pipeline.create_presenter(&ctx).unwrap();

        let header = VideoHeader {
            attachment: 1,
            mapping_id: 1,
            stream_id: 1,
            generation: 1,
            sequence: 1,
            codec: VideoCodec::H264,
            frame_rate: [60, 1],
            timestamp_100ns: 0,
            capture_timestamp_100ns: 0,
            duration_100ns: 166_667,
            size: [128, 64],
            keyframe: true,
            mapping: ViewMapping::Desktop {
                display_id: 1,
                revision: 1,
                bounds: [0, 0, 128, 64],
                dpi: 192,
            },
        };
        let half_alpha = vec![192u8; 128 * 64];
        let decoded = decoder
            .decode(
                &header,
                &bitstream,
                Some(&half_alpha),
                Instant::now() + Duration::from_secs(2),
            )
            .expect("VideoToolbox H.264 decode succeeded")
            .expect("decoded MacFrame returned");
        let pb = decoded
            .pixel_buffer
            .as_ref()
            .expect("real zero-copy CvPixelBuffer attached");
        assert_eq!(pb.width(), 128);
        assert_eq!(pb.height(), 64);
        assert!(pb.has_io_surface());

        // 3. Present the decoded frame to a real CAMetalLayer with premultiplied alpha.
        let renderer = ctx.metal_renderer().expect("MetalRenderer active").clone();
        let surface_id = MacSurfaceId::new(99);
        let layer = MetalLayerSurface::new(renderer, 128, 64, false).unwrap();
        presenter.attach_metal_layer(surface_id, layer);

        let outcome = presenter
            .present_batch(
                &header,
                &decoded,
                &[PresentTarget {
                    surface: surface_id,
                    crop: SurfaceRectPx::new(0, 0, 128, 64),
                    alpha_composed: true,
                }],
            )
            .expect("MacVideoPresenter presented real VideoToolbox frame to CAMetalLayer");
        assert!(matches!(
            outcome,
            PresentOutcome::Presented { .. } | PresentOutcome::Busy { .. }
        ));
    }

    #[test]
    fn videotoolbox_h264_and_hevc_decode_p_frames_without_inline_parameter_sets_and_update_pixels()
    {
        use crate::graphics::MacGraphicsPipeline;
        use anyremote_client_core::platform::{GraphicsPipeline, VideoDecoder};
        use anyremote_session::media::{VideoCodec, VideoHeader, ViewMapping};
        use std::time::{Duration, Instant};

        type VTCompressionSessionRef = *mut c_void;
        const K_CM_VIDEO_CODEC_TYPE_H264: u32 = u32::from_be_bytes(*b"avc1");
        const K_CM_VIDEO_CODEC_TYPE_HEVC: u32 = u32::from_be_bytes(*b"hvc1");

        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            static kCFBooleanFalse: CFTypeRef;
        }

        #[link(name = "CoreVideo", kind = "framework")]
        unsafe extern "C" {
            fn CVPixelBufferLockBaseAddress(
                pixel_buffer: CVPixelBufferRef,
                lock_flags: u64,
            ) -> OSStatus;
            fn CVPixelBufferUnlockBaseAddress(
                pixel_buffer: CVPixelBufferRef,
                unlock_flags: u64,
            ) -> OSStatus;
            fn CVPixelBufferGetBaseAddressOfPlane(
                pixel_buffer: CVPixelBufferRef,
                plane_index: usize,
            ) -> *mut u8;
            fn CVPixelBufferGetBytesPerRowOfPlane(
                pixel_buffer: CVPixelBufferRef,
                plane_index: usize,
            ) -> usize;
        }

        #[link(name = "CoreMedia", kind = "framework")]
        unsafe extern "C" {
            fn CMSampleBufferGetFormatDescription(
                sbuf: CMSampleBufferRef,
            ) -> CMVideoFormatDescriptionRef;
            fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                video_desc: CMVideoFormatDescriptionRef,
                parameter_set_index: usize,
                parameter_set_pointer_out: *mut *const u8,
                parameter_set_size_out: *mut usize,
                parameter_set_count_out: *mut usize,
                nal_unit_header_length_out: *mut i32,
            ) -> OSStatus;
            fn CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                video_desc: CMVideoFormatDescriptionRef,
                parameter_set_index: usize,
                parameter_set_pointer_out: *mut *const u8,
                parameter_set_size_out: *mut usize,
                parameter_set_count_out: *mut usize,
                nal_unit_header_length_out: *mut i32,
            ) -> OSStatus;
            fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
            fn CMBlockBufferGetDataPointer(
                the_buffer: CMBlockBufferRef,
                at_offset: usize,
                length_at_offset_out: *mut usize,
                total_length_out: *mut usize,
                data_pointer_out: *mut *const u8,
            ) -> OSStatus;
        }

        #[link(name = "VideoToolbox", kind = "framework")]
        unsafe extern "C" {
            static kVTCompressionPropertyKey_RealTime: CFStringRef;
            static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;

            fn VTCompressionSessionCreate(
                allocator: CFAllocatorRef,
                width: i32,
                height: i32,
                codec_type: u32,
                encoder_specification: CFDictionaryRef,
                source_image_buffer_attributes: CFDictionaryRef,
                compressed_data_allocator: CFAllocatorRef,
                output_callback: unsafe extern "C" fn(
                    output_callback_refcon: *mut c_void,
                    source_frame_refcon: *mut c_void,
                    status: OSStatus,
                    info_flags: u32,
                    sample_buffer: CMSampleBufferRef,
                ),
                output_callback_refcon: *mut c_void,
                compression_session_out: *mut VTCompressionSessionRef,
            ) -> OSStatus;
            fn VTCompressionSessionEncodeFrame(
                session: VTCompressionSessionRef,
                image_buffer: CVPixelBufferRef,
                presentation_timestamp: CMTime,
                duration: CMTime,
                frame_properties: CFDictionaryRef,
                source_frame_refcon: *mut c_void,
                info_flags_out: *mut u32,
            ) -> OSStatus;
            fn VTCompressionSessionCompleteFrames(
                session: VTCompressionSessionRef,
                complete_until_pts: CMTime,
            ) -> OSStatus;
            fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);
        }

        struct EncState {
            codec: VideoCodec,
            frames: Mutex<Vec<Vec<u8>>>,
        }

        unsafe extern "C" fn multi_encode_cb(
            refcon: *mut c_void,
            _source_refcon: *mut c_void,
            status: OSStatus,
            _info_flags: u32,
            sample_buffer: CMSampleBufferRef,
        ) {
            if status != 0 || sample_buffer.is_null() || refcon.is_null() {
                return;
            }
            // SAFETY: `refcon` points to the stack-local `EncState` alive across encoding.
            let state = unsafe { &*(refcon as *const EncState) };
            let mut guard = state.frames.lock().unwrap();
            let is_first = guard.is_empty();
            let mut annex_b = Vec::new();
            // SAFETY: Attach VPS/SPS/PPS ONLY on the first (IDR) frame, matching Windows
            // Media Foundation which omits parameter sets on subsequent P-frames.
            unsafe {
                if is_first {
                    let fmt = CMSampleBufferGetFormatDescription(sample_buffer);
                    let param_count = match state.codec {
                        VideoCodec::H264 => 2,
                        VideoCodec::Hevc => 3,
                    };
                    for idx in 0..param_count {
                        let mut p: *const u8 = ptr::null();
                        let mut sz: usize = 0;
                        let st = match state.codec {
                            VideoCodec::H264 => CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                                fmt,
                                idx,
                                &mut p,
                                &mut sz,
                                ptr::null_mut(),
                                ptr::null_mut(),
                            ),
                            VideoCodec::Hevc => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                                fmt,
                                idx,
                                &mut p,
                                &mut sz,
                                ptr::null_mut(),
                                ptr::null_mut(),
                            ),
                        };
                        if st == 0 && !p.is_null() && sz > 0 {
                            annex_b.extend_from_slice(&[0, 0, 0, 1]);
                            annex_b.extend_from_slice(std::slice::from_raw_parts(p, sz));
                        }
                    }
                }
                let block = CMSampleBufferGetDataBuffer(sample_buffer);
                if !block.is_null() {
                    let mut total: usize = 0;
                    let mut data_ptr: *const u8 = ptr::null();
                    if CMBlockBufferGetDataPointer(
                        block,
                        0,
                        ptr::null_mut(),
                        &mut total,
                        &mut data_ptr,
                    ) == 0
                        && !data_ptr.is_null()
                    {
                        let bytes = std::slice::from_raw_parts(data_ptr, total);
                        let mut off = 0usize;
                        while off + 4 <= bytes.len() {
                            let nal_len = u32::from_be_bytes([
                                bytes[off],
                                bytes[off + 1],
                                bytes[off + 2],
                                bytes[off + 3],
                            ]) as usize;
                            off += 4;
                            if off + nal_len <= bytes.len() {
                                annex_b.extend_from_slice(&[0, 0, 0, 1]);
                                annex_b.extend_from_slice(&bytes[off..off + nal_len]);
                                off += nal_len;
                            } else {
                                break;
                            }
                        }
                    }
                }
            }
            if !annex_b.is_empty() {
                guard.push(annex_b);
            }
        }

        let read_center_luma = |pb: &CvPixelBuffer| -> u8 {
            // SAFETY: Read-only lock of plane 0 (Y) on a valid planar NV12 `CvPixelBuffer`.
            unsafe {
                assert_eq!(CVPixelBufferLockBaseAddress(pb.as_raw(), 1), 0);
                let base = CVPixelBufferGetBaseAddressOfPlane(pb.as_raw(), 0);
                let stride = CVPixelBufferGetBytesPerRowOfPlane(pb.as_raw(), 0);
                let y = *base.add((pb.height() / 2) * stride + (pb.width() / 2));
                let _ = CVPixelBufferUnlockBaseAddress(pb.as_raw(), 1);
                y
            }
        };

        let lumas = [24u8, 228u8, 28u8];
        for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            let codec_fourcc = match codec {
                VideoCodec::H264 => K_CM_VIDEO_CODEC_TYPE_H264,
                VideoCodec::Hevc => K_CM_VIDEO_CODEC_TYPE_HEVC,
            };
            let state = EncState {
                codec,
                frames: Mutex::new(Vec::new()),
            };
            let mut comp_session: VTCompressionSessionRef = ptr::null_mut();
            // SAFETY: Real VideoToolbox low-latency compression session with B-frames disabled.
            unsafe {
                let st = VTCompressionSessionCreate(
                    ptr::null(),
                    128,
                    64,
                    codec_fourcc,
                    ptr::null(),
                    ptr::null(),
                    ptr::null(),
                    multi_encode_cb,
                    &state as *const EncState as *mut c_void,
                    &mut comp_session,
                );
                assert_eq!(st, 0, "VTCompressionSessionCreate({codec:?}) failed: {st}");
                let _ = VTSessionSetProperty(
                    comp_session.cast(),
                    kVTCompressionPropertyKey_RealTime,
                    kCFBooleanTrue,
                );
                let _ = VTSessionSetProperty(
                    comp_session.cast(),
                    kVTCompressionPropertyKey_AllowFrameReordering,
                    kCFBooleanFalse,
                );
                for (idx, &y_val) in lumas.iter().enumerate() {
                    let src = create_test_nv12_pixel_buffer_luma(128, 64, y_val).unwrap();
                    let pts = CMTime {
                        value: idx as i64,
                        timescale: 60,
                        flags: 1,
                        epoch: 0,
                    };
                    let dur = CMTime {
                        value: 1,
                        timescale: 60,
                        flags: 1,
                        epoch: 0,
                    };
                    let est = VTCompressionSessionEncodeFrame(
                        comp_session,
                        src.as_raw(),
                        pts,
                        dur,
                        ptr::null(),
                        ptr::null_mut(),
                        ptr::null_mut(),
                    );
                    assert_eq!(est, 0, "encode frame {idx} ({codec:?}) failed: {est}");
                }
                let invalid_time = CMTime {
                    value: 0,
                    timescale: 0,
                    flags: 0,
                    epoch: 0,
                };
                assert_eq!(
                    VTCompressionSessionCompleteFrames(comp_session, invalid_time),
                    0
                );
                VTCompressionSessionInvalidate(comp_session);
                CFRelease(comp_session.cast());
            }

            let packets = state.frames.into_inner().unwrap();
            assert_eq!(packets.len(), 3, "expected 3 encoded frames for {codec:?}");

            // Prove P-frames carry no inline parameter sets (exact Windows MFT behavior).
            for p_pkt in &packets[1..] {
                match codec {
                    VideoCodec::H264 => {
                        let parsed = parse_h264_annex_b(p_pkt);
                        assert!(parsed.sps.is_none() && parsed.pps.is_none());
                    }
                    VideoCodec::Hevc => {
                        let parsed = parse_hevc_annex_b(p_pkt);
                        assert!(
                            parsed.vps.is_none() && parsed.sps.is_none() && parsed.pps.is_none()
                        );
                    }
                }
            }

            let pipeline = MacGraphicsPipeline;
            let ctx = pipeline.create_context().unwrap();
            let mut decoder = pipeline.create_decoder(&ctx, codec).unwrap();

            let mut decoded_lumas = Vec::new();
            for (idx, pkt) in packets.iter().enumerate() {
                let header = VideoHeader {
                    attachment: 1,
                    mapping_id: (idx + 1) as u64,
                    stream_id: 1,
                    generation: 1,
                    sequence: (idx + 1) as u64,
                    codec,
                    frame_rate: [60, 1],
                    timestamp_100ns: idx as i64 * 166_667,
                    capture_timestamp_100ns: idx as i64 * 166_667,
                    duration_100ns: 166_667,
                    size: [128, 64],
                    keyframe: idx == 0,
                    mapping: ViewMapping::Desktop {
                        display_id: 1,
                        revision: 1,
                        bounds: [0, 0, 128, 64],
                        dpi: 192,
                    },
                };
                let frame = decoder
                    .decode(&header, pkt, None, Instant::now() + Duration::from_secs(2))
                    .unwrap_or_else(|e| panic!("decode {codec:?} frame {idx} failed: {e:?}"))
                    .unwrap_or_else(|| panic!("decode {codec:?} frame {idx} returned None"));
                let pb = frame.pixel_buffer.as_ref().unwrap_or_else(|| {
                    panic!(
                        "{codec:?} frame {idx} (keyframe={}) must produce CvPixelBuffer",
                        idx == 0
                    )
                });
                decoded_lumas.push(read_center_luma(pb));
            }

            assert!(
                decoded_lumas[0] < 60,
                "{codec:?} frame 0 (IDR dark) luma={} expected < 60",
                decoded_lumas[0]
            );
            assert!(
                decoded_lumas[1] > 190,
                "{codec:?} frame 1 (P-frame bright) luma={} expected > 190 — screen must update on P-frame!",
                decoded_lumas[1]
            );
            assert!(
                decoded_lumas[2] < 60,
                "{codec:?} frame 2 (P-frame dark) luma={} expected < 60 — screen must keep updating on subsequent P-frames!",
                decoded_lumas[2]
            );
        }
    }
}
