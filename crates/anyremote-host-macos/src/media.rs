//! Real macOS low-latency VideoToolbox H.264 / HEVC hardware encoder implementing
//! `anyremote-host-core::HostMediaPipeline` with zero-B-frame real-time encoding,
//! `ScreenCaptureKit` zero-copy IOSurface capture, and `StaticRefinement` pacing.

use crate::observer::MacDesktopObserver;
use anyremote_host_core::{
    CaptureTargetDescriptor, DesktopObserver, EncodedFramePacket, HostError, HostMediaPipeline,
    StaticRefinement,
};
use anyremote_session::{
    Geometry,
    media::{SurfaceMapping, VideoCodec, VideoHeader, ViewMapping},
};
use bytes::Bytes;
use std::time::Instant;

#[cfg(target_os = "macos")]
mod vt_encoder {
    use super::*;
    use std::{
        ffi::c_void,
        ptr::{self, NonNull},
        sync::Mutex,
    };

    type OSStatus = i32;
    type CFTypeRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFMutableDictionaryRef = *mut c_void;
    type CVPixelBufferRef = *mut c_void;
    type CMVideoFormatDescriptionRef = *mut c_void;
    type CMBlockBufferRef = *mut c_void;
    type CMSampleBufferRef = *mut c_void;
    type VTCompressionSessionRef = *mut c_void;

    const K_CM_VIDEO_CODEC_TYPE_H264: u32 = u32::from_be_bytes(*b"avc1");
    const K_CM_VIDEO_CODEC_TYPE_HEVC: u32 = u32::from_be_bytes(*b"hvc1");
    const K_CV_PIXEL_FORMAT_BGRA: u32 = u32::from_be_bytes(*b"BGRA");
    // kCGImageAlphaPremultipliedFirst (2) | kCGBitmapByteOrder32Little (8192) => BGRA8888
    const K_CG_BITMAP_INFO_BGRA: u32 = 2 | 8192;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CMTime {
        value: i64,
        timescale: i32,
        flags: u32,
        epoch: i64,
    }

    const K_CF_NUMBER_SINT32_TYPE: isize = 3;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: CFTypeRef;
        static kCFBooleanFalse: CFTypeRef;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFRelease(cf: CFTypeRef);
        fn CFNumberCreate(
            allocator: CFAllocatorRef,
            the_type: isize,
            value_ptr: *const c_void,
        ) -> CFTypeRef;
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
        static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
        static kCVImageBufferColorPrimaries_ITU_R_709_2: CFStringRef;
        static kCVImageBufferTransferFunction_ITU_R_709_2: CFStringRef;
        static kCVImageBufferYCbCrMatrix_ITU_R_709_2: CFStringRef;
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
        fn CVPixelBufferGetBaseAddress(pixel_buffer: CVPixelBufferRef) -> *mut c_void;
        fn CVPixelBufferGetBytesPerRow(pixel_buffer: CVPixelBufferRef) -> usize;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGDisplayCreateImage(display_id: u32) -> *mut c_void;
        fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
        fn CGColorSpaceRelease(space: *mut c_void);
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *mut c_void,
            bitmap_info: u32,
        ) -> *mut c_void;
        fn CGContextDrawImage(ctx: *mut c_void, rect: CGRect, image: *mut c_void);
        fn CGContextRelease(ctx: *mut c_void);
        fn CGImageRelease(image: *mut c_void);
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
        static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
        static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
        static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
        static kVTCompressionPropertyKey_ColorPrimaries: CFStringRef;
        static kVTCompressionPropertyKey_TransferFunction: CFStringRef;
        static kVTCompressionPropertyKey_YCbCrMatrix: CFStringRef;
        static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;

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

        fn VTSessionSetProperty(
            session: CFTypeRef,
            property_key: CFStringRef,
            property_value: CFTypeRef,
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

    type EncodedSample = Option<(Vec<u8>, bool)>;

    struct EncodedSlot {
        codec: VideoCodec,
        last: Mutex<Result<EncodedSample, OSStatus>>,
    }

    unsafe extern "C" fn vt_encode_callback(
        refcon: *mut c_void,
        _source_refcon: *mut c_void,
        status: OSStatus,
        _info_flags: u32,
        sample_buffer: CMSampleBufferRef,
    ) {
        if refcon.is_null() {
            return;
        }
        // SAFETY: `refcon` points to the heap-pinned `Box<EncodedSlot>` owned by `VtHardwareEncoder`.
        let slot = unsafe { &*(refcon as *const EncodedSlot) };
        let mut guard = slot.last.lock().unwrap_or_else(|e| e.into_inner());
        if status != 0 {
            *guard = Err(status);
            return;
        }
        if sample_buffer.is_null() {
            return;
        }

        let mut annex_b = Vec::new();
        let mut is_keyframe = false;
        // SAFETY: Extract H.264 SPS/PPS or HEVC VPS/SPS/PPS and convert AVCC/HVCC NAL units into Annex-B.
        unsafe {
            let fmt = CMSampleBufferGetFormatDescription(sample_buffer);
            let mut param_sets = Vec::new();
            match slot.codec {
                VideoCodec::H264 => {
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
                            param_sets.extend_from_slice(&[0, 0, 0, 1]);
                            param_sets.extend_from_slice(std::slice::from_raw_parts(p, sz));
                        }
                    }
                }
                VideoCodec::Hevc => {
                    for idx in 0..3 {
                        let mut p: *const u8 = ptr::null();
                        let mut sz: usize = 0;
                        if CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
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
                            param_sets.extend_from_slice(&[0, 0, 0, 1]);
                            param_sets.extend_from_slice(std::slice::from_raw_parts(p, sz));
                        }
                    }
                }
            }

            let block = CMSampleBufferGetDataBuffer(sample_buffer);
            if !block.is_null() {
                let mut total: usize = 0;
                let mut data_ptr: *const u8 = ptr::null();
                if CMBlockBufferGetDataPointer(block, 0, ptr::null_mut(), &mut total, &mut data_ptr)
                    == 0
                    && !data_ptr.is_null()
                {
                    let bytes = std::slice::from_raw_parts(data_ptr, total);
                    let mut off = 0usize;
                    let mut slices = Vec::new();
                    while off + 4 <= bytes.len() {
                        let nal_len = u32::from_be_bytes([
                            bytes[off],
                            bytes[off + 1],
                            bytes[off + 2],
                            bytes[off + 3],
                        ]) as usize;
                        off += 4;
                        if off + nal_len <= bytes.len() {
                            let nal = &bytes[off..off + nal_len];
                            if let Some(&first) = nal.first() {
                                match slot.codec {
                                    VideoCodec::H264 => {
                                        if (first & 0x1F) == 5 {
                                            is_keyframe = true;
                                        }
                                    }
                                    VideoCodec::Hevc => {
                                        let nal_type = (first >> 1) & 0x3F;
                                        if (16..=21).contains(&nal_type) {
                                            is_keyframe = true;
                                        }
                                    }
                                }
                            }
                            slices.extend_from_slice(&[0, 0, 0, 1]);
                            slices.extend_from_slice(nal);
                            off += nal_len;
                        } else {
                            break;
                        }
                    }
                    if is_keyframe {
                        annex_b.extend_from_slice(&param_sets);
                    }
                    annex_b.extend_from_slice(&slices);
                }
            }
        }
        if !annex_b.is_empty() {
            *guard = Ok(Some((annex_b, is_keyframe)));
        }
    }

    pub(super) struct VtHardwareEncoder {
        width: u32,
        height: u32,
        session: NonNull<c_void>,
        slot: Box<EncodedSlot>,
        frame_index: i64,
    }

    // SAFETY: Exclusively owned by a single encoding pipeline thread (`&mut self`).
    unsafe impl Send for VtHardwareEncoder {}

    impl VtHardwareEncoder {
        pub(super) fn new(width: u32, height: u32, codec: VideoCodec) -> Result<Self, HostError> {
            let mut slot = Box::new(EncodedSlot {
                codec,
                last: Mutex::new(Ok(None)),
            });
            let codec_type = match codec {
                VideoCodec::H264 => K_CM_VIDEO_CODEC_TYPE_H264,
                VideoCodec::Hevc => K_CM_VIDEO_CODEC_TYPE_HEVC,
            };
            let mut raw_session: VTCompressionSessionRef = ptr::null_mut();
            // SAFETY: `slot` is heap-pinned by `Box` and outlives `raw_session`.
            let status = unsafe {
                VTCompressionSessionCreate(
                    ptr::null(),
                    width.max(16) as i32,
                    height.max(16) as i32,
                    codec_type,
                    ptr::null(),
                    ptr::null(),
                    ptr::null(),
                    vt_encode_callback,
                    (slot.as_mut() as *mut EncodedSlot).cast(),
                    &mut raw_session,
                )
            };
            if status != 0 {
                return Err(HostError::Native(
                    format!("VTCompressionSessionCreate failed with OSStatus {status}").into(),
                ));
            }
            let session = NonNull::new(raw_session)
                .ok_or_else(|| HostError::Native("null VTCompressionSession".into()))?;

            // Configure low-latency real-time encoding without B-frame reordering,
            // generous desktop-text bitrate budget, and long GOP (60s) so static
            // UI text never suffers periodic 3-second IDR quantization shimmer.
            let pixels = u64::from(width.max(16)) * u64::from(height.max(16));
            let target_bps: i32 = match codec {
                VideoCodec::Hevc => (pixels * 6).clamp(4_000_000, 32_000_000) as i32,
                VideoCodec::H264 => (pixels * 8).clamp(6_000_000, 45_000_000) as i32,
            };
            let expected_fps: i32 = 60;
            let max_gop: i32 = 3600;
            // SAFETY: `session` is a live `VTCompressionSessionRef`; CFNumbers are released after use.
            unsafe {
                let _ = VTSessionSetProperty(
                    session.as_ptr().cast(),
                    kVTCompressionPropertyKey_RealTime,
                    kCFBooleanTrue,
                );
                let _ = VTSessionSetProperty(
                    session.as_ptr().cast(),
                    kVTCompressionPropertyKey_AllowFrameReordering,
                    kCFBooleanFalse,
                );
                let set_i32 = |key: CFStringRef, val: i32| {
                    let num = CFNumberCreate(
                        ptr::null(),
                        K_CF_NUMBER_SINT32_TYPE,
                        (&val as *const i32).cast(),
                    );
                    if !num.is_null() {
                        let _ = VTSessionSetProperty(session.as_ptr().cast(), key, num);
                        CFRelease(num);
                    }
                };
                set_i32(kVTCompressionPropertyKey_AverageBitRate, target_bps);
                set_i32(kVTCompressionPropertyKey_ExpectedFrameRate, expected_fps);
                set_i32(kVTCompressionPropertyKey_MaxKeyFrameInterval, max_gop);
                let _ = VTSessionSetProperty(
                    session.as_ptr().cast(),
                    kVTCompressionPropertyKey_ColorPrimaries,
                    kCVImageBufferColorPrimaries_ITU_R_709_2,
                );
                let _ = VTSessionSetProperty(
                    session.as_ptr().cast(),
                    kVTCompressionPropertyKey_TransferFunction,
                    kCVImageBufferTransferFunction_ITU_R_709_2,
                );
                let _ = VTSessionSetProperty(
                    session.as_ptr().cast(),
                    kVTCompressionPropertyKey_YCbCrMatrix,
                    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                );
            }

            Ok(Self {
                width,
                height,
                session,
                slot,
                frame_index: 0,
            })
        }

        /// Hardware-encodes an existing IOSurface-backed `CVPixelBuffer` (such as
        /// a `420v` NV12 buffer delivered zero-copy by `ScreenCaptureKit`) directly
        /// via VideoToolbox without any CPU copy or pixel lock.
        ///
        /// # Safety
        /// `pb` must be a valid retained `CVPixelBufferRef` for the duration of this call.
        pub(super) unsafe fn encode_pixel_buffer(
            &mut self,
            pb: CVPixelBufferRef,
            force_keyframe: bool,
        ) -> Result<Option<(Vec<u8>, bool)>, HostError> {
            {
                let mut guard = self.slot.last.lock().unwrap_or_else(|e| e.into_inner());
                *guard = Ok(None);
            }

            let pts = CMTime {
                value: self.frame_index,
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
            self.frame_index += 1;

            // SAFETY: Caller guarantees `pb` is a valid `CVPixelBufferRef`; we encode synchronously.
            let encode_status = unsafe {
                let props = if force_keyframe {
                    let d = CFDictionaryCreateMutable(
                        ptr::null(),
                        1,
                        &kCFTypeDictionaryKeyCallBacks,
                        &kCFTypeDictionaryValueCallBacks,
                    );
                    CFDictionarySetValue(d, kVTEncodeFrameOptionKey_ForceKeyFrame, kCFBooleanTrue);
                    d
                } else {
                    ptr::null_mut()
                };
                let est = VTCompressionSessionEncodeFrame(
                    self.session.as_ptr(),
                    pb,
                    pts,
                    dur,
                    props.cast(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
                if !props.is_null() {
                    CFRelease(props.cast());
                }
                let cst = if est == 0 {
                    VTCompressionSessionCompleteFrames(
                        self.session.as_ptr(),
                        CMTime {
                            value: 0,
                            timescale: 0,
                            flags: 0,
                            epoch: 0,
                        },
                    )
                } else {
                    0
                };
                if est != 0 { est } else { cst }
            };
            if encode_status != 0 {
                return Err(HostError::Native(
                    format!("VTCompressionSessionEncodeFrame failed with OSStatus {encode_status}")
                        .into(),
                ));
            }

            let mut guard = self.slot.last.lock().unwrap_or_else(|e| e.into_inner());
            match std::mem::replace(&mut *guard, Ok(None)) {
                Ok(out) => Ok(out),
                Err(st) => Err(HostError::Native(
                    format!("VTCompressionOutputCallback failed with OSStatus {st}").into(),
                )),
            }
        }

        /// Fallback display capture path when `ScreenCaptureKit` is unavailable
        /// (e.g., headless CI or before Screen Recording permission is granted).
        pub(super) fn encode_display_frame(
            &mut self,
            display_id: u32,
            force_keyframe: bool,
        ) -> Result<Option<(Vec<u8>, bool)>, HostError> {
            let mut pb: CVPixelBufferRef = ptr::null_mut();
            // SAFETY: Allocates an IOSurface-backed BGRA `CVPixelBuffer` for hardware encoding.
            let pb_status = unsafe {
                let dict = CFDictionaryCreateMutable(
                    ptr::null(),
                    1,
                    &kCFTypeDictionaryKeyCallBacks,
                    &kCFTypeDictionaryValueCallBacks,
                );
                let io = CFDictionaryCreateMutable(
                    ptr::null(),
                    0,
                    &kCFTypeDictionaryKeyCallBacks,
                    &kCFTypeDictionaryValueCallBacks,
                );
                CFDictionarySetValue(dict, kCVPixelBufferIOSurfacePropertiesKey, io.cast());
                let s = CVPixelBufferCreate(
                    ptr::null(),
                    self.width as usize,
                    self.height as usize,
                    K_CV_PIXEL_FORMAT_BGRA,
                    dict.cast(),
                    &mut pb,
                );
                CFRelease(io.cast());
                CFRelease(dict.cast());
                s
            };
            if pb_status != 0 || pb.is_null() {
                return Err(HostError::Native(
                    format!("CVPixelBufferCreate failed with OSStatus {pb_status}").into(),
                ));
            }

            // SAFETY: Lock `pb` base address, draw `CGDisplayCreateImage` if permitted, unlock.
            unsafe {
                if CVPixelBufferLockBaseAddress(pb, 0) == 0 {
                    let base = CVPixelBufferGetBaseAddress(pb);
                    let stride = CVPixelBufferGetBytesPerRow(pb);
                    if !base.is_null() && stride > 0 {
                        let captured = if display_id != 0 && CGPreflightScreenCaptureAccess() {
                            CGDisplayCreateImage(display_id)
                        } else {
                            ptr::null_mut()
                        };
                        if !captured.is_null() {
                            let cs = CGColorSpaceCreateDeviceRGB();
                            let ctx = CGBitmapContextCreate(
                                base,
                                self.width as usize,
                                self.height as usize,
                                8,
                                stride,
                                cs,
                                K_CG_BITMAP_INFO_BGRA,
                            );
                            if !ctx.is_null() {
                                CGContextDrawImage(
                                    ctx,
                                    CGRect {
                                        origin: CGPoint { x: 0.0, y: 0.0 },
                                        size: CGSize {
                                            width: f64::from(self.width),
                                            height: f64::from(self.height),
                                        },
                                    },
                                    captured,
                                );
                                CGContextRelease(ctx);
                            }
                            CGColorSpaceRelease(cs);
                            CGImageRelease(captured);
                        } else {
                            ptr::write_bytes(
                                base.cast::<u8>(),
                                0x20,
                                stride * self.height as usize,
                            );
                        }
                    }
                    let _ = CVPixelBufferUnlockBaseAddress(pb, 0);
                }
            }

            // SAFETY: `pb` is a valid retained `CVPixelBufferRef` owned by this function.
            let result = unsafe { self.encode_pixel_buffer(pb, force_keyframe) };
            // SAFETY: Release `pb` after synchronous VideoToolbox encoding finishes.
            unsafe {
                CFRelease(pb.cast());
            }
            result
        }
    }

    impl Drop for VtHardwareEncoder {
        fn drop(&mut self) {
            // SAFETY: Invalidate before releasing owned `VTCompressionSessionRef`.
            unsafe {
                VTCompressionSessionInvalidate(self.session.as_ptr());
                CFRelease(self.session.as_ptr().cast());
            }
        }
    }
}

/// Optional client-requested output pixel dimensions for a mapped macOS window
/// (e.g. when a high-DPI Windows client requests 1.5x/2.0x physical pixels for a
/// 1x logical-point macOS window so the mapped surface fills 1:1 with zero black bars).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowOutputOverride {
    pub output_size: [u32; 2],
    pub logical_size: [u32; 2],
    pub layout_revision: u64,
}

/// Real macOS [`HostMediaPipeline`] powered by `ScreenCaptureKit` zero-copy
/// IOSurface (`420v`) capture + VideoToolbox hardware H.264 / HEVC encoding and
/// `anyremote-host-core::StaticRefinement`.
#[derive(Default)]
pub struct MacHostMediaPipeline {
    target: Option<CaptureTargetDescriptor>,
    resolved_size: [u32; 2],
    resolved_bounds: [i32; 4],
    output_override: Option<WindowOutputOverride>,
    pending_force_frame: bool,
    generation: u64,
    sequence: u64,
    mapping_id: u64,
    window_alpha: Option<Bytes>,
    refinement: StaticRefinement,
    #[cfg(target_os = "macos")]
    encoder: Option<vt_encoder::VtHardwareEncoder>,
    #[cfg(target_os = "macos")]
    sck_stream: Option<crate::sck::SckCaptureStream>,
    #[cfg(target_os = "macos")]
    last_sck_frame: Option<crate::sck::RetainedPixelBuffer>,
}

/// Builds a cached 1-byte-per-pixel anti-aliased rounded-corner alpha plane
/// (`width * height` bytes) matching macOS's standard 10pt window corner radius.
/// `anyremote-session` LZ4-compresses this plane to a few hundred bytes on the wire.
fn build_rounded_corner_alpha(width: u32, height: u32, radius: f32) -> Bytes {
    let w = width as usize;
    let h = height as usize;
    let mut alpha = vec![255u8; w.saturating_mul(h)];
    let r = radius.min(width as f32 * 0.5).min(height as f32 * 0.5);
    let r_ceil = r.ceil() as usize;
    if r <= 0.5 || w == 0 || h == 0 {
        return Bytes::from(alpha);
    }

    // Only compute pixels inside the four `r_ceil x r_ceil` corner boxes.
    for cy in 0..r_ceil.min(h) {
        for cx in 0..r_ceil.min(w) {
            let dx = r - (cx as f32 + 0.5);
            let dy = r - (cy as f32 + 0.5);
            if dx <= 0.0 || dy <= 0.0 {
                continue;
            }
            let dist = (dx * dx + dy * dy).sqrt();
            let coverage = (r + 0.5 - dist).clamp(0.0, 1.0);
            let a = (coverage * 255.0).round() as u8;
            // Top-left, top-right, bottom-left, bottom-right.
            alpha[cy * w + cx] = a;
            alpha[cy * w + (w - 1 - cx)] = a;
            alpha[(h - 1 - cy) * w + cx] = a;
            alpha[(h - 1 - cy) * w + (w - 1 - cx)] = a;
        }
    }
    Bytes::from(alpha)
}

impl MacHostMediaPipeline {
    pub fn new() -> Self {
        Self::default()
    }

    pub const fn refinement(&self) -> &StaticRefinement {
        &self.refinement
    }

    /// Sets or clears a DPI-matched output pixel size override for window capture.
    pub fn set_window_output_override(&mut self, override_size: Option<WindowOutputOverride>) {
        self.output_override = override_size;
    }

    /// Encodes the next available frame, allowing callers to request either a
    /// full IDR keyframe (`force_keyframe`) or a lightweight P-frame barrier
    /// advance (`force_frame`) without triggering IDR quantization shimmer.
    pub fn encode_next_frame_with_options(
        &mut self,
        force_keyframe: bool,
        force_frame: bool,
        deadline: Instant,
    ) -> Result<Option<EncodedFramePacket>, HostError> {
        self.pending_force_frame = force_frame;
        let result = self.encode_next_frame(force_keyframe, deadline);
        self.pending_force_frame = false;
        result
    }

    /// Returns `true` when live event-driven `ScreenCaptureKit` zero-copy
    /// `CVPixelBuffer` capture is actively feeding VideoToolbox.
    pub fn is_zero_copy_sck_active(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.sck_stream.as_ref().is_some_and(|s| !s.is_stopped())
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }
}

impl HostMediaPipeline for MacHostMediaPipeline {
    type CapturedFrame = u64;

    fn configure_target(&mut self, target: &CaptureTargetDescriptor) -> Result<(), HostError> {
        let (bounds, width, height, codec) = match target {
            CaptureTargetDescriptor::Display { bounds, codec, .. } => {
                let w = ((bounds[2].saturating_sub(bounds[0]).max(16)) as u32) & !1;
                let h = ((bounds[3].saturating_sub(bounds[1]).max(16)) as u32) & !1;
                (*bounds, w.max(16), h.max(16), *codec)
            }
            CaptureTargetDescriptor::WindowFamily {
                root_window_id,
                codec,
                ..
            } => {
                let raw_bounds = MacDesktopObserver::new()
                    .snapshot_windows()
                    .ok()
                    .and_then(|wins| {
                        wins.into_iter()
                            .find(|w| w.info.window_id == *root_window_id)
                            .map(|w| w.info.geometry.window)
                    })
                    .filter(|b| b[2] > b[0] && b[3] > b[1])
                    .unwrap_or([0, 0, 1280, 720]);
                // Keep width and height even for 420v (NV12) ScreenCaptureKit + H.264/HEVC VideoToolbox.
                let logical_w =
                    (((raw_bounds[2].saturating_sub(raw_bounds[0]).max(16)) as u32) & !1).max(16);
                let logical_h =
                    (((raw_bounds[3].saturating_sub(raw_bounds[1]).max(16)) as u32) & !1).max(16);
                let (w, h) = if let Some(ov) = self.output_override {
                    (
                        ((ov.output_size[0].max(16)) & !1).max(16),
                        ((ov.output_size[1].max(16)) & !1).max(16),
                    )
                } else {
                    (logical_w, logical_h)
                };
                let aligned_bounds = [
                    raw_bounds[0],
                    raw_bounds[1],
                    raw_bounds[0] + w as i32,
                    raw_bounds[1] + h as i32,
                ];
                (aligned_bounds, w, h, *codec)
            }
        };
        #[cfg(target_os = "macos")]
        {
            self.sck_stream = None;
            self.last_sck_frame = None;
            self.encoder = Some(vt_encoder::VtHardwareEncoder::new(width, height, codec)?);
            let sck_target = match target {
                CaptureTargetDescriptor::Display { display_id, .. } => {
                    crate::sck::SckTarget::Display(*display_id as u32)
                }
                CaptureTargetDescriptor::WindowFamily { root_window_id, .. } => {
                    crate::sck::SckTarget::Window(*root_window_id as u32)
                }
            };
            self.sck_stream =
                crate::sck::SckCaptureStream::try_start(sck_target, width, height, 60);
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (width, height, codec);
        }
        self.resolved_bounds = bounds;
        self.resolved_size = [width, height];
        self.window_alpha = match target {
            CaptureTargetDescriptor::WindowFamily { .. } => {
                let scale = self
                    .output_override
                    .map(|ov| width as f32 / ov.logical_size[0].max(1) as f32)
                    .unwrap_or(1.0);
                Some(build_rounded_corner_alpha(width, height, 16.0 * scale))
            }
            CaptureTargetDescriptor::Display { .. } => None,
        };
        self.target = Some(target.clone());
        self.generation += 1;
        self.sequence = 0;
        self.refinement.cancel();
        Ok(())
    }

    fn encode_next_frame(
        &mut self,
        force_keyframe: bool,
        deadline: Instant,
    ) -> Result<Option<EncodedFramePacket>, HostError> {
        let Some(target) = self.target.clone() else {
            return Err(HostError::SourceClosed);
        };
        // Periodically check for window resize/move on `WindowFamily` targets.
        // Only tear down and reconfigure ScreenCaptureKit + VideoToolbox when
        // the window's dimensions actually changed; a pure position move only
        // updates `resolved_bounds` in place so capture never stalls or flashes black.
        if let CaptureTargetDescriptor::WindowFamily { root_window_id, .. } = &target
            && self.sequence > 0
            && self.sequence.is_multiple_of(30)
            && let Ok(wins) = MacDesktopObserver::new().snapshot_windows()
            && let Some(bounds) = wins
                .into_iter()
                .find(|w| w.info.window_id == *root_window_id)
                .map(|w| w.info.geometry.window)
            && bounds[2] > bounds[0]
            && bounds[3] > bounds[1]
        {
            let new_logical_w =
                (((bounds[2].saturating_sub(bounds[0]).max(16)) as u32) & !1).max(16);
            let new_logical_h =
                (((bounds[3].saturating_sub(bounds[1]).max(16)) as u32) & !1).max(16);
            let expected_logical = self
                .output_override
                .map(|ov| ov.logical_size)
                .unwrap_or(self.resolved_size);
            if [new_logical_w, new_logical_h] != expected_logical {
                if let Some(ov) = &mut self.output_override {
                    let sx = ov.output_size[0] as f64 / ov.logical_size[0].max(1) as f64;
                    let sy = ov.output_size[1] as f64 / ov.logical_size[1].max(1) as f64;
                    ov.logical_size = [new_logical_w, new_logical_h];
                    ov.output_size = [
                        (((new_logical_w as f64 * sx).round() as u32).max(16) & !1).max(16),
                        (((new_logical_h as f64 * sy).round() as u32).max(16) & !1).max(16),
                    ];
                }
                self.configure_target(&target)?;
            } else if [bounds[0], bounds[1]] != [self.resolved_bounds[0], self.resolved_bounds[1]] {
                self.resolved_bounds = [
                    bounds[0],
                    bounds[1],
                    bounds[0] + self.resolved_size[0] as i32,
                    bounds[1] + self.resolved_size[1] as i32,
                ];
            }
        }
        let target = self.target.as_ref().expect("target present");
        let (attachment, capture_display_id, size, mapping, codec, tier) = match target {
            CaptureTargetDescriptor::Display {
                attachment,
                display_id,
                topology_revision,
                bounds,
                dpi,
                codec,
                tier,
            } => (
                *attachment,
                *display_id as u32,
                [
                    bounds[2].saturating_sub(bounds[0]).max(16) as u32,
                    bounds[3].saturating_sub(bounds[1]).max(16) as u32,
                ],
                ViewMapping::Desktop {
                    display_id: *display_id,
                    revision: *topology_revision,
                    bounds: *bounds,
                    dpi: *dpi,
                },
                *codec,
                *tier,
            ),
            CaptureTargetDescriptor::WindowFamily {
                attachment,
                root_window_id,
                codec,
                tier,
                ..
            } => {
                let rev = self
                    .output_override
                    .map(|ov| ov.layout_revision.max(1))
                    .unwrap_or_else(|| self.generation.max(1));
                let geom = Geometry {
                    position_revision: rev,
                    layout_revision: rev,
                    input_revision: rev,
                    window: self.resolved_bounds,
                    client: self.resolved_bounds,
                    capture_origin: [self.resolved_bounds[0], self.resolved_bounds[1]],
                };
                let capture_ts = (self.sequence + 1) as i64 * 166_667;
                let mut surfaces = vec![SurfaceMapping {
                    window_id: *root_window_id,
                    geometry: geom.clone(),
                    enabled: true,
                    foreground: true,
                    capture_timestamp_100ns: capture_ts,
                }];
                // Attach any live same-PID elevated popups/menus/sheets that overlap
                // the captured root canvas so the client stays aware of the window family
                // without shrinking or distorting the anchored root sourceRect.
                if let Some(owner_pid) =
                    crate::observer::MacDesktopObserver::window_owner_pid(*root_window_id)
                {
                    let root_w_px = (self.resolved_bounds[2] - self.resolved_bounds[0]).max(1);
                    let root_h_px = (self.resolved_bounds[3] - self.resolved_bounds[1]).max(1);
                    for (popup_wid, pb) in
                        crate::observer::MacDesktopObserver::popup_windows_for_pid(
                            owner_pid,
                            *root_window_id,
                        )
                    {
                        if surfaces.len() >= 16 {
                            break;
                        }
                        let clipped = [
                            pb[0].clamp(
                                self.resolved_bounds[0],
                                self.resolved_bounds[0] + root_w_px,
                            ),
                            pb[1].clamp(
                                self.resolved_bounds[1],
                                self.resolved_bounds[1] + root_h_px,
                            ),
                            pb[2].clamp(
                                self.resolved_bounds[0],
                                self.resolved_bounds[0] + root_w_px,
                            ),
                            pb[3].clamp(
                                self.resolved_bounds[1],
                                self.resolved_bounds[1] + root_h_px,
                            ),
                        ];
                        if clipped[2] > clipped[0] && clipped[3] > clipped[1] {
                            let pgeom = Geometry {
                                position_revision: rev,
                                layout_revision: rev,
                                input_revision: rev,
                                window: clipped,
                                client: clipped,
                                capture_origin: [self.resolved_bounds[0], self.resolved_bounds[1]],
                            };
                            surfaces.push(SurfaceMapping {
                                window_id: popup_wid,
                                geometry: pgeom,
                                enabled: true,
                                foreground: true,
                                capture_timestamp_100ns: capture_ts,
                            });
                        }
                    }
                }
                (
                    *attachment,
                    0u32,
                    self.resolved_size,
                    ViewMapping::Window {
                        window_id: *root_window_id,
                        geometry: geom,
                        surfaces,
                    },
                    *codec,
                    *tier,
                )
            }
        };

        let refine_due = self.refinement.is_due(Instant::now()) && self.last_sck_frame.is_some();
        let need_idr = force_keyframe || self.sequence == 0 || refine_due;
        let need_any_frame = need_idr || self.pending_force_frame;
        #[cfg(target_os = "macos")]
        let (encoded, keyframe, capture_ts_100ns, came_from_live_sck) = {
            let Some(encoder) = self.encoder.as_mut() else {
                return Err(HostError::SourceClosed);
            };
            if let Some(sck) = self.sck_stream.as_ref().filter(|s| !s.is_stopped()) {
                let wait_until = if need_any_frame {
                    // When we already have a cached live IOSurface, do not stall 120 ms
                    // waiting on an idle desktop/window before serving a requested IDR/barrier.
                    let cap = if self.last_sck_frame.is_some() {
                        std::time::Duration::from_millis(8)
                    } else {
                        std::time::Duration::from_millis(120)
                    };
                    deadline.min(Instant::now() + cap)
                } else {
                    deadline
                };
                if let Some(pb) = sck.wait_next_frame(wait_until) {
                    let pts = pb.pts_100ns();
                    // SAFETY: `pb` is a valid retained `CVPixelBufferRef` from `SCStream`.
                    let encoded_opt =
                        unsafe { encoder.encode_pixel_buffer(pb.as_ptr(), need_idr)? };
                    // Retain the latest live IOSurface frame so future barrier/keyframe requests
                    // (e.g. when the client clicks or moves a static window) re-encode real pixels.
                    self.last_sck_frame = Some(pb);
                    let Some((bytes, kf)) = encoded_opt else {
                        return Ok(None);
                    };
                    (bytes, kf, Some(pts), true)
                } else if need_any_frame {
                    if let Some(last_pb) = self.last_sck_frame.as_ref() {
                        // SAFETY: `last_pb` is a valid retained `CVPixelBufferRef` matching the
                        // current encoder dimensions.
                        let Some((bytes, kf)) =
                            (unsafe { encoder.encode_pixel_buffer(last_pb.as_ptr(), need_idr)? })
                        else {
                            return Ok(None);
                        };
                        (bytes, kf, Some(last_pb.pts_100ns()), false)
                    } else {
                        // Desktop/window was completely static before the first SCK frame arrived.
                        let Some((bytes, kf)) =
                            encoder.encode_display_frame(capture_display_id, true)?
                        else {
                            return Ok(None);
                        };
                        (bytes, kf, None, false)
                    }
                } else {
                    return Ok(None);
                }
            } else {
                let Some((bytes, kf)) =
                    encoder.encode_display_frame(capture_display_id, need_idr)?
                else {
                    return Ok(None);
                };
                (bytes, kf, None, false)
            }
        };
        #[cfg(not(target_os = "macos"))]
        let (encoded, keyframe, capture_ts_100ns, came_from_live_sck) = {
            let _ = (capture_display_id, deadline);
            (vec![0, 0, 0, 1, 0x65], need_idr, None::<i64>, false)
        };

        self.sequence += 1;
        self.mapping_id += 1;
        let now = Instant::now();
        if refine_due {
            self.refinement
                .on_settle_completed(tier, encoded.len(), now);
        } else if came_from_live_sck {
            self.refinement.arm(tier, now);
        }

        let fallback_ts = self.sequence as i64 * 166_667;
        Ok(Some(EncodedFramePacket {
            header: VideoHeader {
                attachment,
                mapping_id: self.mapping_id,
                stream_id: attachment,
                generation: self.generation,
                sequence: self.sequence,
                codec,
                frame_rate: [60, 1],
                timestamp_100ns: fallback_ts,
                capture_timestamp_100ns: capture_ts_100ns.unwrap_or(fallback_ts),
                duration_100ns: 166_667,
                size,
                keyframe,
                mapping,
            },
            bitstream: Bytes::from(encoded),
            alpha: self.window_alpha.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyremote_host_core::{VideoTier, testing::assert_host_media_pipeline_contract};
    use anyremote_session::media::VideoFrame;

    #[test]
    fn mac_host_media_pipeline_passes_shared_conformance_contract_on_real_videotoolbox() {
        let mut pipeline = MacHostMediaPipeline::new();
        assert_host_media_pipeline_contract(&mut pipeline);
    }

    #[test]
    fn mac_host_media_pipeline_encodes_valid_hevc_vps_sps_pps_irap_on_real_videotoolbox() {
        let mut pipeline = MacHostMediaPipeline::new();
        pipeline
            .configure_target(&CaptureTargetDescriptor::Display {
                attachment: 1,
                display_id: 1,
                topology_revision: 1,
                bounds: [0, 0, 640, 360],
                dpi: 192,
                codec: VideoCodec::Hevc,
                tier: VideoTier::Active,
            })
            .expect("configure HEVC target");

        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        let pkt = pipeline
            .encode_next_frame(true, deadline)
            .expect("encode HEVC IRAP")
            .expect("HEVC packet present");
        assert_eq!(pkt.header.codec, VideoCodec::Hevc);
        assert!(pkt.header.keyframe);
        let frame = VideoFrame {
            header: pkt.header,
            h264: pkt.bitstream.to_vec(),
            alpha: pkt.alpha.map(|a| a.to_vec()),
        };
        frame
            .validate()
            .expect("HEVC IRAP frame must contain valid VPS+SPS+PPS+IRAP NAL units");
    }

    #[test]
    fn rounded_corner_alpha_mask_clips_corners_and_preserves_interior() {
        let mask = build_rounded_corner_alpha(320, 200, 10.0);
        assert_eq!(mask.len(), 320 * 200);
        assert_eq!(mask[0], 0);
        assert_eq!(mask[319], 0);
        assert_eq!(mask[199 * 320], 0);
        assert_eq!(mask[199 * 320 + 319], 0);
        assert_eq!(mask[100 * 320 + 160], 255);
    }
}
