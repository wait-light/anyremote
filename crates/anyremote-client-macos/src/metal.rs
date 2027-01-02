//! Real macOS Metal zero-copy renderer (`MTLDevice`, `CVMetalTextureCache`,
//! BT.709 limited-range NV12 -> BGRA8Unorm shaders with optional R8 premultiplied
//! alpha compositing, and non-blocking `CAMetalLayer` swapchain presentation).

#![cfg(target_os = "macos")]

use crate::videotoolbox::CvPixelBuffer;
use anyremote_client_core::platform::{PlatformError, PresentOutcome, SurfaceRectPx};
use std::{
    ffi::{CStr, c_char, c_void},
    fmt,
    mem::transmute,
    ptr::{self, NonNull},
    time::Instant,
};

type Id = *mut c_void;
type Sel = *const c_void;
type Class = *const c_void;
type NSUInteger = usize;
type CVReturn = i32;

const MTL_PIXEL_FORMAT_R8_UNORM: NSUInteger = 10;
const MTL_PIXEL_FORMAT_RG8_UNORM: NSUInteger = 30;
const MTL_PIXEL_FORMAT_BGRA8_UNORM: NSUInteger = 80;
const MTL_PRIMITIVE_TYPE_TRIANGLE_STRIP: NSUInteger = 4;
const MTL_LOAD_ACTION_CLEAR: NSUInteger = 2;
const MTL_STORE_ACTION_STORE: NSUInteger = 1;
const MTL_TEXTURE_USAGE_SHADER_READ: NSUInteger = 1;
#[cfg(test)]
const MTL_TEXTURE_USAGE_RENDER_TARGET: NSUInteger = 4;
const MTL_STORAGE_MODE_SHARED: NSUInteger = 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct MTLClearColor {
    red: f64,
    green: f64,
    blue: f64,
    alpha: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct QuadUniforms {
    crop: [f32; 4],
    alpha_crop: [f32; 4],
    ndc: [f32; 4],
    uv_clamp: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MTLOrigin {
    x: NSUInteger,
    y: NSUInteger,
    z: NSUInteger,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MTLSize {
    width: NSUInteger,
    height: NSUInteger,
    depth: NSUInteger,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MTLRegion {
    origin: MTLOrigin,
    size: MTLSize,
}

/// BT.709 limited-range NV12 (`420v`) to BGRA8Unorm Metal Shading Language shaders:
/// - `nv12_fragment`: opaque fast path (zero alpha texture upload)
/// - `nv12_alpha_fragment`: premultiplied alpha path combining an R8 alpha plane
const NV12_BT709_MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct VertexOut {
    float4 position [[position]];
    float2 uv;
    float2 alpha_uv;
};

struct QuadUniforms {
    float4 crop;
    float4 alpha_crop;
    float4 ndc;
    float4 uv_clamp;
};

vertex VertexOut nv12_vertex(uint vid [[vertex_id]], constant QuadUniforms &u [[buffer(0)]]) {
    const float2 positions[4] = {
        float2(u.ndc.x, u.ndc.y),
        float2(u.ndc.z, u.ndc.y),
        float2(u.ndc.x, u.ndc.w),
        float2(u.ndc.z, u.ndc.w),
    };
    const float2 uvs[4] = {
        float2(u.crop.x, u.crop.w),
        float2(u.crop.z, u.crop.w),
        float2(u.crop.x, u.crop.y),
        float2(u.crop.z, u.crop.y),
    };
    const float2 alpha_uvs[4] = {
        float2(u.alpha_crop.x, u.alpha_crop.w),
        float2(u.alpha_crop.z, u.alpha_crop.w),
        float2(u.alpha_crop.x, u.alpha_crop.y),
        float2(u.alpha_crop.z, u.alpha_crop.y),
    };
    VertexOut out;
    out.position = float4(positions[vid], 0.0, 1.0);
    out.uv = uvs[vid];
    out.alpha_uv = alpha_uvs[vid];
    return out;
}

inline float3 sample_bt709_rgb(
    float2 uv,
    float4 uv_clamp,
    texture2d<float> tex_y,
    texture2d<float> tex_uv
) {
    constexpr sampler s(filter::linear, address::clamp_to_edge);
    float2 chroma_uv = clamp(uv, uv_clamp.xy, uv_clamp.zw);
    float y  = (tex_y.sample(s, uv).r - (16.0 / 255.0)) * (255.0 / 219.0);
    float2 cbcr = tex_uv.sample(s, chroma_uv).rg - float2(128.0 / 255.0);
    float cb = cbcr.x * (255.0 / 224.0);
    float cr = cbcr.y * (255.0 / 224.0);

    float r = y + 1.5748 * cr;
    float g = y - 0.187324 * cb - 0.468124 * cr;
    float b = y + 1.8556 * cb;
    return saturate(float3(r, g, b));
}

fragment float4 nv12_fragment(
    VertexOut in [[stage_in]],
    constant QuadUniforms &u [[buffer(0)]],
    texture2d<float> tex_y [[texture(0)]],
    texture2d<float> tex_uv [[texture(1)]]
) {
    return float4(sample_bt709_rgb(in.uv, u.uv_clamp, tex_y, tex_uv), 1.0);
}

fragment float4 nv12_alpha_fragment(
    VertexOut in [[stage_in]],
    constant QuadUniforms &u [[buffer(0)]],
    texture2d<float> tex_y [[texture(0)]],
    texture2d<float> tex_uv [[texture(1)]],
    texture2d<float> tex_alpha [[texture(2)]]
) {
    constexpr sampler s(filter::linear, address::clamp_to_edge);
    float3 rgb = sample_bt709_rgb(in.uv, u.uv_clamp, tex_y, tex_uv);
    float a = tex_alpha.sample(s, in.alpha_uv).r;
    return float4(rgb * a, a);
}
"#;

#[link(name = "objc", kind = "dylib")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Class;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_retain(obj: Id) -> Id;
    fn objc_release(obj: Id);
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[link(name = "Metal", kind = "framework")]
unsafe extern "C" {
    fn MTLCreateSystemDefaultDevice() -> Id;
}

#[link(name = "QuartzCore", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVMetalTextureCacheCreate(
        allocator: *const c_void,
        cache_attributes: *const c_void,
        metal_device: Id,
        texture_attributes: *const c_void,
        cache_out: *mut *mut c_void,
    ) -> CVReturn;

    fn CVMetalTextureCacheCreateTextureFromImage(
        allocator: *const c_void,
        texture_cache: *mut c_void,
        source_image: *mut c_void,
        texture_attributes: *const c_void,
        pixel_format: NSUInteger,
        width: usize,
        height: usize,
        plane_index: usize,
        texture_out: *mut *mut c_void,
    ) -> CVReturn;

    fn CVMetalTextureGetTexture(image: *mut c_void) -> Id;
    fn CVMetalTextureCacheFlush(texture_cache: *mut c_void, options: u64);
}

#[derive(Debug)]
struct MetalError(String);

impl fmt::Display for MetalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MetalError {}

fn metal_err(msg: impl Into<String>) -> PlatformError {
    PlatformError::native(MetalError(msg.into()))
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

/// Owned Objective-C object pointer managed with `objc_retain` / `objc_release`.
struct ObjcObject(NonNull<c_void>);

// SAFETY: Metal device, command queue, and compiled pipeline state objects are
// documented thread-safe by Apple's Metal API.
unsafe impl Send for ObjcObject {}
// SAFETY: Shared references only invoke thread-safe Metal object methods.
unsafe impl Sync for ObjcObject {}

impl ObjcObject {
    unsafe fn from_owned(ptr: Id) -> Option<Self> {
        NonNull::new(ptr).map(Self)
    }

    unsafe fn from_retained(ptr: Id) -> Option<Self> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: Caller guarantees `ptr` is a valid Objective-C object.
        let retained = unsafe { objc_retain(ptr) };
        NonNull::new(retained).map(Self)
    }

    fn as_ptr(&self) -> Id {
        self.0.as_ptr()
    }
}

impl Clone for ObjcObject {
    fn clone(&self) -> Self {
        // SAFETY: `self.0` is a live Objective-C object.
        unsafe { objc_retain(self.0.as_ptr()) };
        Self(self.0)
    }
}

impl Drop for ObjcObject {
    fn drop(&mut self) {
        // SAFETY: Matches our owned retain count.
        unsafe { objc_release(self.0.as_ptr()) };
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
    // SAFETY: Caller matches Objective-C method signature `id (id, SEL)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel) -> Id = transmute(objc_msgSend as *const ());
        f(obj, selector)
    }
}

unsafe fn msg_void_0(obj: Id, selector: Sel) {
    // SAFETY: Caller matches Objective-C method signature `void (id, SEL)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel) = transmute(objc_msgSend as *const ());
        f(obj, selector);
    }
}

unsafe fn msg_1_id(obj: Id, selector: Sel, arg1: Id) -> Id {
    // SAFETY: Caller matches Objective-C method signature `id (id, SEL, id)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Id) -> Id = transmute(objc_msgSend as *const ());
        f(obj, selector, arg1)
    }
}

unsafe fn msg_void_1_id(obj: Id, selector: Sel, arg1: Id) {
    // SAFETY: Caller matches Objective-C method signature `void (id, SEL, id)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Id) = transmute(objc_msgSend as *const ());
        f(obj, selector, arg1);
    }
}

unsafe fn msg_void_1_usize(obj: Id, selector: Sel, arg1: NSUInteger) {
    // SAFETY: Caller matches Objective-C method signature `void (id, SEL, NSUInteger)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, NSUInteger) = transmute(objc_msgSend as *const ());
        f(obj, selector, arg1);
    }
}

unsafe fn msg_void_1_bool(obj: Id, selector: Sel, arg1: bool) {
    // SAFETY: Caller matches Objective-C method signature `void (id, SEL, BOOL)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, u8) = transmute(objc_msgSend as *const ());
        f(obj, selector, u8::from(arg1));
    }
}

fn nsstring(text: &str) -> Result<ObjcObject, PlatformError> {
    let bytes = text.as_bytes();
    // SAFETY: `NSString alloc` + `initWithBytes:length:encoding:` (NSUTF8StringEncoding = 4).
    let raw = unsafe {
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
    };
    // SAFETY: `initWithBytes:...` returns an owned NSString.
    unsafe { ObjcObject::from_owned(raw) }.ok_or_else(|| metal_err("failed to allocate NSString"))
}

fn build_pipeline(
    device: &ObjcObject,
    vert_fn: &ObjcObject,
    frag_fn: &ObjcObject,
) -> Result<ObjcObject, PlatformError> {
    // SAFETY: Standard Metal pipeline descriptor creation & release.
    let desc = unsafe {
        let alloc = msg_0(cls(c"MTLRenderPipelineDescriptor") as Id, sel(c"alloc"));
        ObjcObject::from_owned(msg_0(alloc, sel(c"init")))
    }
    .ok_or_else(|| metal_err("failed to allocate MTLRenderPipelineDescriptor"))?;

    // SAFETY: Valid descriptor and shader functions.
    unsafe {
        msg_void_1_id(desc.as_ptr(), sel(c"setVertexFunction:"), vert_fn.as_ptr());
        msg_void_1_id(
            desc.as_ptr(),
            sel(c"setFragmentFunction:"),
            frag_fn.as_ptr(),
        );
        let attachments = msg_0(desc.as_ptr(), sel(c"colorAttachments"));
        let get_idx: unsafe extern "C" fn(Id, Sel, NSUInteger) -> Id =
            transmute(objc_msgSend as *const ());
        let att0 = get_idx(attachments, sel(c"objectAtIndexedSubscript:"), 0);
        msg_void_1_usize(att0, sel(c"setPixelFormat:"), MTL_PIXEL_FORMAT_BGRA8_UNORM);
    }

    let mut pipe_err: Id = ptr::null_mut();
    // SAFETY: `newRenderPipelineStateWithDescriptor:error:` returns owned pipeline state.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id =
            transmute(objc_msgSend as *const ());
        ObjcObject::from_owned(f(
            device.as_ptr(),
            sel(c"newRenderPipelineStateWithDescriptor:error:"),
            desc.as_ptr(),
            &mut pipe_err,
        ))
    }
    .ok_or_else(|| metal_err("failed to create Metal render pipeline state"))
}

/// Owned `CVMetalTextureCacheRef` shared between decoder/presenter on one Metal device.
struct MetalTextureCache(NonNull<c_void>);

// SAFETY: `CVMetalTextureCache` is documented thread-safe for creating textures.
unsafe impl Send for MetalTextureCache {}
// SAFETY: Shared references only call thread-safe `CVMetalTextureCacheCreateTextureFromImage`.
unsafe impl Sync for MetalTextureCache {}

impl Drop for MetalTextureCache {
    fn drop(&mut self) {
        // SAFETY: Matches the owned `CVMetalTextureCacheCreate` reference.
        unsafe { CFRelease(self.0.as_ptr().cast()) };
    }
}

/// Maximum distinct R8 alpha planes retained across concurrent remote windows
/// and popup surfaces sharing one `MetalRenderer`.
const MAX_CACHED_ALPHA_TEXTURES: usize = 8;

struct CachedAlphaTexture {
    tex: ObjcObject,
    width: usize,
    height: usize,
    fingerprint: u64,
}

fn hash_alpha_plane(width: usize, height: usize, alpha: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    width.hash(&mut hasher);
    height.hash(&mut hasher);
    alpha.hash(&mut hasher);
    hasher.finish()
}

/// Shared Metal GPU device, command queue, zero-copy `CVMetalTextureCache`, and
/// compiled BT.709 NV12 -> BGRA8Unorm (opaque & premultiplied alpha) pipelines.
#[derive(Clone)]
pub struct MetalRenderer {
    device: ObjcObject,
    queue: ObjcObject,
    pipeline_opaque: ObjcObject,
    pipeline_alpha: ObjcObject,
    cache: std::sync::Arc<MetalTextureCache>,
    alpha_cache: std::sync::Arc<std::sync::Mutex<Vec<CachedAlphaTexture>>>,
}

impl fmt::Debug for MetalRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MetalRenderer")
            .field("device", &self.device.as_ptr())
            .finish()
    }
}

impl MetalRenderer {
    /// Initializes the system default Metal GPU device, zero-copy texture cache,
    /// and compiles both opaque and premultiplied-alpha BT.709 NV12 render pipelines.
    pub fn new() -> Result<Self, PlatformError> {
        let _pool = AutoreleasePool::push();

        // SAFETY: `MTLCreateSystemDefaultDevice` returns an owned `id<MTLDevice>` or null.
        let device = unsafe { ObjcObject::from_owned(MTLCreateSystemDefaultDevice()) }
            .ok_or_else(|| PlatformError::Unsupported("metal_default_device"))?;

        // SAFETY: `newCommandQueue` returns an owned `id<MTLCommandQueue>`.
        let queue =
            unsafe { ObjcObject::from_owned(msg_0(device.as_ptr(), sel(c"newCommandQueue"))) }
                .ok_or_else(|| metal_err("MTLDevice newCommandQueue returned null"))?;

        let mut raw_cache: *mut c_void = ptr::null_mut();
        // SAFETY: `device` is a live `id<MTLDevice>`.
        let cache_status = unsafe {
            CVMetalTextureCacheCreate(
                ptr::null(),
                ptr::null(),
                device.as_ptr(),
                ptr::null(),
                &mut raw_cache,
            )
        };
        if cache_status != 0 {
            return Err(metal_err(format!(
                "CVMetalTextureCacheCreate failed with CVReturn {cache_status}"
            )));
        }
        let cache = std::sync::Arc::new(MetalTextureCache(
            NonNull::new(raw_cache)
                .ok_or_else(|| metal_err("CVMetalTextureCacheCreate returned null"))?,
        ));

        let source = nsstring(NV12_BT709_MSL)?;
        let mut err_obj: Id = ptr::null_mut();
        // SAFETY: `newLibraryWithSource:options:error:` returns an owned `id<MTLLibrary>`.
        let library = unsafe {
            let f: unsafe extern "C" fn(Id, Sel, Id, Id, *mut Id) -> Id =
                transmute(objc_msgSend as *const ());
            ObjcObject::from_owned(f(
                device.as_ptr(),
                sel(c"newLibraryWithSource:options:error:"),
                source.as_ptr(),
                ptr::null_mut(),
                &mut err_obj,
            ))
        }
        .ok_or_else(|| metal_err("Metal shader library compilation failed"))?;

        let vert_name = nsstring("nv12_vertex")?;
        let frag_opaque_name = nsstring("nv12_fragment")?;
        let frag_alpha_name = nsstring("nv12_alpha_fragment")?;

        // SAFETY: `newFunctionWithName:` returns owned `id<MTLFunction>` objects.
        let vert_fn = unsafe {
            ObjcObject::from_owned(msg_1_id(
                library.as_ptr(),
                sel(c"newFunctionWithName:"),
                vert_name.as_ptr(),
            ))
        }
        .ok_or_else(|| metal_err("missing nv12_vertex shader function"))?;
        // SAFETY: `newFunctionWithName:` returns an owned `id<MTLFunction>`.
        let frag_opaque_fn = unsafe {
            ObjcObject::from_owned(msg_1_id(
                library.as_ptr(),
                sel(c"newFunctionWithName:"),
                frag_opaque_name.as_ptr(),
            ))
        }
        .ok_or_else(|| metal_err("missing nv12_fragment shader function"))?;
        // SAFETY: `newFunctionWithName:` returns an owned `id<MTLFunction>`.
        let frag_alpha_fn = unsafe {
            ObjcObject::from_owned(msg_1_id(
                library.as_ptr(),
                sel(c"newFunctionWithName:"),
                frag_alpha_name.as_ptr(),
            ))
        }
        .ok_or_else(|| metal_err("missing nv12_alpha_fragment shader function"))?;

        let pipeline_opaque = build_pipeline(&device, &vert_fn, &frag_opaque_fn)?;
        let pipeline_alpha = build_pipeline(&device, &vert_fn, &frag_alpha_fn)?;

        Ok(Self {
            device,
            queue,
            pipeline_opaque,
            pipeline_alpha,
            cache,
            alpha_cache: std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(
                MAX_CACHED_ALPHA_TEXTURES,
            ))),
        })
    }

    pub fn device_ptr(&self) -> Id {
        self.device.as_ptr()
    }

    fn upload_alpha_texture(
        &self,
        width: usize,
        height: usize,
        alpha: &[u8],
    ) -> Result<ObjcObject, PlatformError> {
        let needed = width * height;
        if alpha.len() < needed {
            return Err(metal_err(format!(
                "alpha plane too small ({} < {}x{})",
                alpha.len(),
                width,
                height
            )));
        }
        let plane = &alpha[..needed];
        let fingerprint = hash_alpha_plane(width, height, plane);
        {
            let mut cache = self.alpha_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = cache.iter().position(|entry| {
                entry.width == width && entry.height == height && entry.fingerprint == fingerprint
            }) {
                // Promote hit to MRU (back) and skip MTLTexture allocation + upload.
                let last = cache.len() - 1;
                if pos != last {
                    let entry = cache.remove(pos);
                    cache.push(entry);
                }
                return Ok(cache[last].tex.clone());
            }
        }
        // SAFETY: Standard `MTLTextureDescriptor` + `newTextureWithDescriptor:` + `replaceRegion:...`.
        let tex = unsafe {
            let desc_fn: unsafe extern "C" fn(
                Id,
                Sel,
                NSUInteger,
                NSUInteger,
                NSUInteger,
                u8,
            ) -> Id = transmute(objc_msgSend as *const ());
            let desc = desc_fn(
                cls(c"MTLTextureDescriptor") as Id,
                sel(c"texture2DDescriptorWithPixelFormat:width:height:mipmapped:"),
                MTL_PIXEL_FORMAT_R8_UNORM,
                width,
                height,
                0,
            );
            msg_void_1_usize(desc, sel(c"setUsage:"), MTL_TEXTURE_USAGE_SHADER_READ);
            msg_void_1_usize(desc, sel(c"setStorageMode:"), MTL_STORAGE_MODE_SHARED);
            let tex = ObjcObject::from_owned(msg_1_id(
                self.device.as_ptr(),
                sel(c"newTextureWithDescriptor:"),
                desc,
            ))
            .ok_or_else(|| metal_err("failed to allocate R8 alpha MTLTexture"))?;

            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width,
                    height,
                    depth: 1,
                },
            };
            let replace: unsafe extern "C" fn(
                Id,
                Sel,
                MTLRegion,
                NSUInteger,
                *const c_void,
                NSUInteger,
            ) = transmute(objc_msgSend as *const ());
            replace(
                tex.as_ptr(),
                sel(c"replaceRegion:mipmapLevel:withBytes:bytesPerRow:"),
                region,
                0,
                plane.as_ptr().cast(),
                width,
            );
            tex
        };
        {
            let mut cache = self.alpha_cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache.len() >= MAX_CACHED_ALPHA_TEXTURES {
                cache.remove(0);
            }
            cache.push(CachedAlphaTexture {
                tex: tex.clone(),
                width,
                height,
                fingerprint,
            });
        }
        Ok(tex)
    }

    /// Zero-copy renders an IOSurface-backed NV12 `CvPixelBuffer` (plus optional
    /// R8 alpha plane for premultiplied transparency) into a target `BGRA8Unorm`
    /// `id<MTLTexture>`, optionally presenting `drawable` before committing.
    ///
    /// # Safety
    /// `target_texture` must be a valid `id<MTLTexture>` with `BGRA8Unorm` pixel format
    /// and `MTLTextureUsageRenderTarget`. If `drawable` is non-null it must be a valid
    /// `id<MTLDrawable>` matching `target_texture`.
    pub unsafe fn render_nv12_to_target(
        &self,
        pixel_buffer: &CvPixelBuffer,
        alpha: Option<(&[u8], Option<[u32; 2]>)>,
        target_texture: Id,
        drawable: Id,
        crop: SurfaceRectPx,
        wait_until_completed: bool,
    ) -> Result<(), PlatformError> {
        if target_texture.is_null() {
            return Err(PlatformError::SurfaceLost(
                "null Metal target texture".into(),
            ));
        }
        let _pool = AutoreleasePool::push();

        let width = pixel_buffer.width();
        let height = pixel_buffer.height();
        if width == 0 || height == 0 {
            return Err(metal_err("empty CVPixelBuffer"));
        }

        let (alpha_tex, actual_alpha_dims) = match alpha {
            Some((plane, alpha_size)) if !plane.is_empty() => {
                let (alpha_w, alpha_h) = match alpha_size {
                    Some([aw, ah]) if aw > 0 && ah > 0 => (aw as usize, ah as usize),
                    _ => (width, height),
                };
                if plane.len() >= alpha_w * alpha_h {
                    (
                        Some(self.upload_alpha_texture(alpha_w, alpha_h, plane)?),
                        (alpha_w, alpha_h),
                    )
                } else if plane.len() >= width * height {
                    (
                        Some(self.upload_alpha_texture(width, height, plane)?),
                        (width, height),
                    )
                } else {
                    return Err(metal_err(format!(
                        "alpha plane too small ({} < {}x{})",
                        plane.len(),
                        alpha_w,
                        alpha_h
                    )));
                }
            }
            _ => (None, (width, height)),
        };

        let y_w = pixel_buffer.plane_width(0).max(width);
        let y_h = pixel_buffer.plane_height(0).max(height);
        let uv_w = pixel_buffer.plane_width(1).max(y_w.div_ceil(2));
        let uv_h = pixel_buffer.plane_height(1).max(y_h.div_ceil(2));

        let mut cv_tex_y: *mut c_void = ptr::null_mut();
        let mut cv_tex_uv: *mut c_void = ptr::null_mut();
        // SAFETY: `self.cache` and `pixel_buffer` are valid; created CVMetalTextures are released below.
        let (st_y, st_uv) = unsafe {
            let sy = CVMetalTextureCacheCreateTextureFromImage(
                ptr::null(),
                self.cache.0.as_ptr(),
                pixel_buffer.as_raw(),
                ptr::null(),
                MTL_PIXEL_FORMAT_R8_UNORM,
                y_w,
                y_h,
                0,
                &mut cv_tex_y,
            );
            let suv = if sy == 0 {
                CVMetalTextureCacheCreateTextureFromImage(
                    ptr::null(),
                    self.cache.0.as_ptr(),
                    pixel_buffer.as_raw(),
                    ptr::null(),
                    MTL_PIXEL_FORMAT_RG8_UNORM,
                    uv_w,
                    uv_h,
                    1,
                    &mut cv_tex_uv,
                )
            } else {
                0
            };
            (sy, suv)
        };
        if st_y != 0 || st_uv != 0 || cv_tex_y.is_null() || cv_tex_uv.is_null() {
            // SAFETY: Release any partially created CVMetalTexture.
            unsafe {
                if !cv_tex_y.is_null() {
                    CFRelease(cv_tex_y.cast());
                }
                if !cv_tex_uv.is_null() {
                    CFRelease(cv_tex_uv.cast());
                }
            }
            return Err(metal_err(format!(
                "CVMetalTextureCacheCreateTextureFromImage failed (y={st_y}, uv={st_uv})"
            )));
        }

        // SAFETY: Both CVMetalTextures are non-null and kept alive until command buffer submission.
        let (mtl_y, mtl_uv) = unsafe {
            (
                CVMetalTextureGetTexture(cv_tex_y),
                CVMetalTextureGetTexture(cv_tex_uv),
            )
        };

        let (crop_uv, alpha_crop_uv, src_size): ([f32; 4], [f32; 4], [u32; 2]) = if crop.is_empty()
        {
            (
                [0.0, 0.0, 1.0, 1.0],
                [0.0, 0.0, 1.0, 1.0],
                [width as u32, height as u32],
            )
        } else {
            let wf = y_w as f32;
            let hf = y_h as f32;
            let awf = actual_alpha_dims.0 as f32;
            let ahf = actual_alpha_dims.1 as f32;
            (
                [
                    (crop.left as f32 / wf).clamp(0.0, 1.0),
                    (crop.top as f32 / hf).clamp(0.0, 1.0),
                    (crop.right as f32 / wf).clamp(0.0, 1.0),
                    (crop.bottom as f32 / hf).clamp(0.0, 1.0),
                ],
                [
                    (crop.left as f32 / awf).clamp(0.0, 1.0),
                    (crop.top as f32 / ahf).clamp(0.0, 1.0),
                    (crop.right as f32 / awf).clamp(0.0, 1.0),
                    (crop.bottom as f32 / ahf).clamp(0.0, 1.0),
                ],
                [
                    crop.right.saturating_sub(crop.left).max(1) as u32,
                    crop.bottom.saturating_sub(crop.top).max(1) as u32,
                ],
            )
        };

        // Preserve source aspect ratio inside `target_texture` using the exact same
        // centered `viewport::fit_rect` geometry used by pointer coordinate mapping.
        // SAFETY: Read-only `width`/`height` queries on a live `id<MTLTexture>`.
        let (target_w, target_h) = unsafe {
            let get_dim: unsafe extern "C" fn(Id, Sel) -> NSUInteger =
                transmute(objc_msgSend as *const ());
            (
                get_dim(target_texture, sel(c"width")) as u32,
                get_dim(target_texture, sel(c"height")) as u32,
            )
        };
        let ndc_rect = if target_w > 0 && target_h > 0 {
            let [ox, oy, fw, fh] =
                anyremote_client_core::viewport::fit_rect(src_size, [target_w, target_h]);
            if fw > 0 && fh > 0 {
                let tw = target_w as f32;
                let th = target_h as f32;
                [
                    -1.0 + 2.0 * (ox as f32 / tw),
                    1.0 - 2.0 * ((oy + fh) as f32 / th),
                    -1.0 + 2.0 * ((ox + fw) as f32 / tw),
                    1.0 - 2.0 * (oy as f32 / th),
                ]
            } else {
                [-1.0, -1.0, 1.0, 1.0]
            }
        } else {
            [-1.0, -1.0, 1.0, 1.0]
        };
        // Inset chroma UV sampling by half a chroma texel inside the active crop
        // so odd/padded NV12 macroblock borders never bleed color onto visible edges.
        let half_uv_x = 0.5 / uv_w.max(1) as f32;
        let half_uv_y = 0.5 / uv_h.max(1) as f32;
        let uv_clamp = [
            (crop_uv[0] + half_uv_x).min((crop_uv[0] + crop_uv[2]) * 0.5),
            (crop_uv[1] + half_uv_y).min((crop_uv[1] + crop_uv[3]) * 0.5),
            (crop_uv[2] - half_uv_x).max((crop_uv[0] + crop_uv[2]) * 0.5),
            (crop_uv[3] - half_uv_y).max((crop_uv[1] + crop_uv[3]) * 0.5),
        ];
        let quad = QuadUniforms {
            crop: crop_uv,
            alpha_crop: alpha_crop_uv,
            ndc: ndc_rect,
            uv_clamp,
        };

        // SAFETY: Encode a single centered aspect-fit quad render pass into `target_texture`.
        let encode_result: Result<(), PlatformError> = unsafe {
            let cmd_buf = msg_0(self.queue.as_ptr(), sel(c"commandBuffer"));
            if cmd_buf.is_null() {
                Err(metal_err("MTLCommandQueue commandBuffer returned null"))
            } else {
                let pass = msg_0(
                    cls(c"MTLRenderPassDescriptor") as Id,
                    sel(c"renderPassDescriptor"),
                );
                let attachments = msg_0(pass, sel(c"colorAttachments"));
                let get_idx: unsafe extern "C" fn(Id, Sel, NSUInteger) -> Id =
                    transmute(objc_msgSend as *const ());
                let att0 = get_idx(attachments, sel(c"objectAtIndexedSubscript:"), 0);
                msg_void_1_id(att0, sel(c"setTexture:"), target_texture);
                msg_void_1_usize(att0, sel(c"setLoadAction:"), MTL_LOAD_ACTION_CLEAR);
                msg_void_1_usize(att0, sel(c"setStoreAction:"), MTL_STORE_ACTION_STORE);
                let set_clear: unsafe extern "C" fn(Id, Sel, MTLClearColor) =
                    transmute(objc_msgSend as *const ());
                set_clear(
                    att0,
                    sel(c"setClearColor:"),
                    MTLClearColor {
                        red: 0.0,
                        green: 0.0,
                        blue: 0.0,
                        alpha: if alpha_tex.is_some() { 0.0 } else { 1.0 },
                    },
                );

                let encoder = msg_1_id(cmd_buf, sel(c"renderCommandEncoderWithDescriptor:"), pass);
                if encoder.is_null() {
                    Err(metal_err(
                        "renderCommandEncoderWithDescriptor returned null",
                    ))
                } else {
                    let pipe = if alpha_tex.is_some() {
                        self.pipeline_alpha.as_ptr()
                    } else {
                        self.pipeline_opaque.as_ptr()
                    };
                    msg_void_1_id(encoder, sel(c"setRenderPipelineState:"), pipe);
                    let set_vbytes: unsafe extern "C" fn(
                        Id,
                        Sel,
                        *const c_void,
                        NSUInteger,
                        NSUInteger,
                    ) = transmute(objc_msgSend as *const ());
                    set_vbytes(
                        encoder,
                        sel(c"setVertexBytes:length:atIndex:"),
                        (&quad as *const QuadUniforms).cast(),
                        std::mem::size_of::<QuadUniforms>(),
                        0,
                    );
                    set_vbytes(
                        encoder,
                        sel(c"setFragmentBytes:length:atIndex:"),
                        (&quad as *const QuadUniforms).cast(),
                        std::mem::size_of::<QuadUniforms>(),
                        0,
                    );
                    let set_ftex: unsafe extern "C" fn(Id, Sel, Id, NSUInteger) =
                        transmute(objc_msgSend as *const ());
                    set_ftex(encoder, sel(c"setFragmentTexture:atIndex:"), mtl_y, 0);
                    set_ftex(encoder, sel(c"setFragmentTexture:atIndex:"), mtl_uv, 1);
                    if let Some(ref atex) = alpha_tex {
                        set_ftex(
                            encoder,
                            sel(c"setFragmentTexture:atIndex:"),
                            atex.as_ptr(),
                            2,
                        );
                    }

                    let draw: unsafe extern "C" fn(Id, Sel, NSUInteger, NSUInteger, NSUInteger) =
                        transmute(objc_msgSend as *const ());
                    draw(
                        encoder,
                        sel(c"drawPrimitives:vertexStart:vertexCount:"),
                        MTL_PRIMITIVE_TYPE_TRIANGLE_STRIP,
                        0,
                        4,
                    );
                    msg_void_0(encoder, sel(c"endEncoding"));
                    if !drawable.is_null() {
                        msg_void_1_id(cmd_buf, sel(c"presentDrawable:"), drawable);
                    }
                    msg_void_0(cmd_buf, sel(c"commit"));
                    if wait_until_completed {
                        msg_void_0(cmd_buf, sel(c"waitUntilCompleted"));
                    }
                    Ok(())
                }
            }
        };

        // SAFETY: Release CVMetalTexture wrappers after Metal command buffer submission
        // and flush expired cache wrappers so IOSurfaces recycle promptly.
        unsafe {
            CFRelease(cv_tex_y.cast());
            CFRelease(cv_tex_uv.cast());
            CVMetalTextureCacheFlush(self.cache.0.as_ptr(), 0);
        }
        encode_result
    }

    /// Convenience wrapper rendering to a standalone `MTLTexture` (no drawable).
    ///
    /// # Safety
    /// Same safety requirements as [`Self::render_nv12_to_target`].
    pub unsafe fn render_nv12_to_texture(
        &self,
        pixel_buffer: &CvPixelBuffer,
        alpha: Option<&[u8]>,
        target_texture: Id,
        crop: SurfaceRectPx,
        wait_until_completed: bool,
    ) -> Result<(), PlatformError> {
        // SAFETY: Forwarded to `render_nv12_to_target` with null drawable.
        unsafe {
            self.render_nv12_to_target(
                pixel_buffer,
                alpha.map(|plane| (plane, None)),
                target_texture,
                ptr::null_mut(),
                crop,
                wait_until_completed,
            )
        }
    }

    #[cfg(test)]
    fn create_offscreen_bgra_texture(
        &self,
        width: usize,
        height: usize,
    ) -> Result<ObjcObject, PlatformError> {
        let _pool = AutoreleasePool::push();
        // SAFETY: Standard `MTLTextureDescriptor` + `newTextureWithDescriptor:`.
        unsafe {
            let desc_fn: unsafe extern "C" fn(
                Id,
                Sel,
                NSUInteger,
                NSUInteger,
                NSUInteger,
                u8,
            ) -> Id = transmute(objc_msgSend as *const ());
            let desc = desc_fn(
                cls(c"MTLTextureDescriptor") as Id,
                sel(c"texture2DDescriptorWithPixelFormat:width:height:mipmapped:"),
                MTL_PIXEL_FORMAT_BGRA8_UNORM,
                width,
                height,
                0,
            );
            msg_void_1_usize(
                desc,
                sel(c"setUsage:"),
                MTL_TEXTURE_USAGE_RENDER_TARGET | MTL_TEXTURE_USAGE_SHADER_READ,
            );
            msg_void_1_usize(desc, sel(c"setStorageMode:"), MTL_STORAGE_MODE_SHARED);
            ObjcObject::from_owned(msg_1_id(
                self.device.as_ptr(),
                sel(c"newTextureWithDescriptor:"),
                desc,
            ))
            .ok_or_else(|| metal_err("newTextureWithDescriptor returned null"))
        }
    }
}

/// Non-blocking `CAMetalLayer` swapchain wrapper configured for triple-buffered
/// low-latency presentation (`allowsNextDrawableTimeout = NO`) and optional
/// per-pixel transparency (`opaque = NO`).
#[derive(Clone)]
pub struct MetalLayerSurface {
    layer: ObjcObject,
    renderer: MetalRenderer,
    last_drawable_size: std::sync::Arc<std::sync::atomic::AtomicU64>,
    last_scale_bits: std::sync::Arc<std::sync::atomic::AtomicU64>,
    last_opaque: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl MetalLayerSurface {
    /// Creates a new standalone `CAMetalLayer` bound to `renderer`'s Metal device.
    pub fn new(
        renderer: MetalRenderer,
        width: u32,
        height: u32,
        opaque: bool,
    ) -> Result<Self, PlatformError> {
        let _pool = AutoreleasePool::push();
        // SAFETY: `CAMetalLayer layer` returns an autoreleased `CAMetalLayer`; we retain it.
        let layer = unsafe {
            let raw = msg_0(cls(c"CAMetalLayer") as Id, sel(c"layer"));
            ObjcObject::from_retained(raw)
        }
        .ok_or_else(|| metal_err("failed to allocate CAMetalLayer"))?;

        let surface = Self {
            layer,
            renderer,
            last_drawable_size: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_scale_bits: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_opaque: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(opaque)),
        };
        surface.configure(width, height, opaque);
        Ok(surface)
    }

    /// Wraps an existing `CAMetalLayer` pointer (e.g. from an AppKit `NSView`'s
    /// backing layer) and configures it for non-blocking low-latency presentation.
    ///
    /// # Safety
    /// `raw_layer` must be a valid `CAMetalLayer *`.
    pub unsafe fn from_raw_layer(
        renderer: MetalRenderer,
        raw_layer: Id,
        width: u32,
        height: u32,
        opaque: bool,
    ) -> Result<Self, PlatformError> {
        // SAFETY: Caller guarantees `raw_layer` is a valid `CAMetalLayer *`.
        let layer = unsafe { ObjcObject::from_retained(raw_layer) }
            .ok_or_else(|| PlatformError::SurfaceLost("null CAMetalLayer".into()))?;
        let surface = Self {
            layer,
            renderer,
            last_drawable_size: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_scale_bits: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            last_opaque: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(opaque)),
        };
        surface.configure(width, height, opaque);
        Ok(surface)
    }

    /// Dynamically updates `CAMetalLayer.opaque` only when transparency changes.
    pub fn set_opaque(&self, opaque: bool) {
        if self
            .last_opaque
            .swap(opaque, std::sync::atomic::Ordering::AcqRel)
            == opaque
        {
            return;
        }
        // SAFETY: `self.layer` is a live `CAMetalLayer`.
        unsafe {
            msg_void_1_bool(self.layer.as_ptr(), sel(c"setOpaque:"), opaque);
        }
    }

    fn configure(&self, width: u32, height: u32, opaque: bool) {
        // SAFETY: `self.layer` is a live `CAMetalLayer` and `self.renderer.device` is a live `MTLDevice`.
        unsafe {
            msg_void_1_id(
                self.layer.as_ptr(),
                sel(c"setDevice:"),
                self.renderer.device_ptr(),
            );
            msg_void_1_usize(
                self.layer.as_ptr(),
                sel(c"setPixelFormat:"),
                MTL_PIXEL_FORMAT_BGRA8_UNORM,
            );
            msg_void_1_bool(self.layer.as_ptr(), sel(c"setFramebufferOnly:"), true);
            msg_void_1_bool(self.layer.as_ptr(), sel(c"setOpaque:"), opaque);
            msg_void_1_usize(self.layer.as_ptr(), sel(c"setMaximumDrawableCount:"), 3);
            // Critical: never block the AppKit main thread inside `nextDrawable`.
            msg_void_1_bool(
                self.layer.as_ptr(),
                sel(c"setAllowsNextDrawableTimeout:"),
                false,
            );
        }
        self.set_drawable_size(width, height);
    }

    pub fn set_drawable_size(&self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        let packed = (u64::from(w) << 32) | u64::from(h);
        if self
            .last_drawable_size
            .swap(packed, std::sync::atomic::Ordering::AcqRel)
            == packed
        {
            return;
        }
        let size = CGSize {
            width: f64::from(w),
            height: f64::from(h),
        };
        // SAFETY: `setDrawableSize:` takes a `CGSize` by value on macOS ARM64/x86_64.
        unsafe {
            let f: unsafe extern "C" fn(Id, Sel, CGSize) = transmute(objc_msgSend as *const ());
            f(self.layer.as_ptr(), sel(c"setDrawableSize:"), size);
        }
    }

    pub fn set_contents_scale(&self, scale: f64) {
        let clamped = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let bits = clamped.to_bits();
        if self
            .last_scale_bits
            .swap(bits, std::sync::atomic::Ordering::AcqRel)
            == bits
        {
            return;
        }
        // SAFETY: `setContentsScale:` takes `CGFloat` (`f64` on 64-bit macOS).
        unsafe {
            let f: unsafe extern "C" fn(Id, Sel, f64) = transmute(objc_msgSend as *const ());
            f(self.layer.as_ptr(), sel(c"setContentsScale:"), clamped);
        }
    }

    pub fn raw_layer_ptr(&self) -> Id {
        self.layer.as_ptr()
    }

    /// Acquires the next swapchain drawable without blocking and renders `pixel_buffer`
    /// into it. Returns `PresentOutcome::Busy` if all 3 drawables are in flight.
    pub fn present_nv12(
        &self,
        pixel_buffer: &CvPixelBuffer,
        alpha: Option<&[u8]>,
        alpha_size: Option<[u32; 2]>,
        crop: SurfaceRectPx,
    ) -> Result<PresentOutcome, PlatformError> {
        let _pool = AutoreleasePool::push();
        let start = Instant::now();
        self.set_opaque(alpha.is_none_or(<[u8]>::is_empty));
        // SAFETY: `nextDrawable` is non-blocking because `allowsNextDrawableTimeout = NO`.
        let drawable = unsafe { msg_0(self.layer.as_ptr(), sel(c"nextDrawable")) };
        if drawable.is_null() {
            return Ok(PresentOutcome::Busy { will_wake: false });
        }
        // SAFETY: `drawable` is a live `id<CAMetalDrawable>`.
        let texture = unsafe { msg_0(drawable, sel(c"texture")) };
        // SAFETY: `texture` belongs to `drawable` and uses `BGRA8Unorm`.
        unsafe {
            self.renderer.render_nv12_to_target(
                pixel_buffer,
                alpha.map(|plane| (plane, alpha_size)),
                texture,
                drawable,
                crop,
                false,
            )?;
        }
        let elapsed_us = start.elapsed().as_micros();
        Ok(PresentOutcome::Presented {
            draw_us: elapsed_us,
            flip_us: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::videotoolbox::create_test_nv12_pixel_buffer;

    fn read_bgra_pixels(target: &ObjcObject, width: usize, height: usize) -> Vec<u8> {
        let mut pixels = vec![0u8; width * height * 4];
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width,
                height,
                depth: 1,
            },
        };
        // SAFETY: `target` is a `MTLStorageModeShared` BGRA8Unorm texture.
        unsafe {
            let get_bytes: unsafe extern "C" fn(
                Id,
                Sel,
                *mut c_void,
                NSUInteger,
                MTLRegion,
                NSUInteger,
            ) = transmute(objc_msgSend as *const ());
            get_bytes(
                target.as_ptr(),
                sel(c"getBytes:bytesPerRow:fromRegion:mipmapLevel:"),
                pixels.as_mut_ptr().cast(),
                width * 4,
                region,
                0,
            );
        }
        pixels
    }

    #[test]
    fn metal_zero_copy_nv12_bt709_shader_renders_opaque_and_premultiplied_alpha_on_real_gpu() {
        let renderer = MetalRenderer::new().expect("real Metal GPU device available on macOS");
        let nv12 = create_test_nv12_pixel_buffer(64, 64).expect("IOSurface NV12 buffer");
        let target = renderer
            .create_offscreen_bgra_texture(64, 64)
            .expect("offscreen BGRA target");

        // 1. Opaque path: BT.709 white (Y=235, Cb=Cr=128) -> BGRA (255, 255, 255, 255).
        // SAFETY: `target` is a valid shared BGRA8Unorm render-target MTLTexture.
        unsafe {
            renderer
                .render_nv12_to_texture(
                    &nv12,
                    None,
                    target.as_ptr(),
                    SurfaceRectPx::new(0, 0, 64, 64),
                    true,
                )
                .expect("opaque GPU render pass succeeded");
        }
        let pixels = read_bgra_pixels(&target, 64, 64);
        let idx = (32 * 64 + 32) * 4;
        let bgra = &pixels[idx..idx + 4];
        assert!(
            bgra[0] >= 253 && bgra[1] >= 253 && bgra[2] >= 253 && bgra[3] == 255,
            "expected BT.709 opaque white BGRA ~(255,255,255,255), got {bgra:?}"
        );

        // 2. Premultiplied alpha path: R8 alpha = 128 (~0.502) -> premultiplied white ~(128, 128, 128, 128).
        let half_alpha = vec![128u8; 64 * 64];
        // SAFETY: `target` is a valid shared BGRA8Unorm render-target MTLTexture.
        unsafe {
            renderer
                .render_nv12_to_texture(
                    &nv12,
                    Some(&half_alpha),
                    target.as_ptr(),
                    SurfaceRectPx::new(0, 0, 64, 64),
                    true,
                )
                .expect("alpha GPU render pass succeeded");
        }
        let alpha_pixels = read_bgra_pixels(&target, 64, 64);
        let abgra = &alpha_pixels[idx..idx + 4];
        for (ch, &val) in abgra.iter().enumerate() {
            assert!(
                (125..=131).contains(&val),
                "channel {ch} expected premultiplied ~128, got {abgra:?}"
            );
        }
    }

    #[test]
    fn cametal_layer_surface_configures_and_presents_nv12_frame_without_blocking() {
        let renderer = MetalRenderer::new().expect("real Metal GPU device");
        let layer_surface = MetalLayerSurface::new(renderer, 128, 128, false)
            .expect("CAMetalLayer allocated and configured");
        let nv12 = create_test_nv12_pixel_buffer(128, 128).expect("NV12 pixel buffer");
        let outcome = layer_surface
            .present_nv12(&nv12, None, None, SurfaceRectPx::new(0, 0, 128, 128))
            .expect("non-blocking CAMetalLayer presentation succeeded");
        assert!(matches!(
            outcome,
            PresentOutcome::Presented { .. } | PresentOutcome::Busy { .. }
        ));
    }

    #[test]
    fn metal_preserves_aspect_ratio_with_centered_letterbox_and_pillarbox_on_real_gpu() {
        let renderer = MetalRenderer::new().expect("real Metal GPU device available on macOS");
        let nv12 = create_test_nv12_pixel_buffer(64, 64).expect("64x64 white NV12 buffer");

        // 1. Pillarboxed: 64x64 source into 128x64 wide target -> image occupies x=[32..96].
        let wide = renderer
            .create_offscreen_bgra_texture(128, 64)
            .expect("128x64 target");
        // SAFETY: `wide` is a valid shared BGRA8Unorm render-target MTLTexture.
        unsafe {
            renderer
                .render_nv12_to_texture(
                    &nv12,
                    None,
                    wide.as_ptr(),
                    SurfaceRectPx::new(0, 0, 64, 64),
                    true,
                )
                .expect("pillarbox GPU render pass succeeded");
        }
        let wide_px = read_bgra_pixels(&wide, 128, 64);
        let at_wide = |x: usize, y: usize| -> &[u8] {
            let idx = (y * 128 + x) * 4;
            &wide_px[idx..idx + 4]
        };
        assert_eq!(
            at_wide(10, 32),
            &[0, 0, 0, 255],
            "left pillarbox bar must be black"
        );
        assert!(
            at_wide(64, 32)[0] >= 253 && at_wide(64, 32)[3] == 255,
            "center of pillarboxed video must be white, got {:?}",
            at_wide(64, 32)
        );
        assert_eq!(
            at_wide(118, 32),
            &[0, 0, 0, 255],
            "right pillarbox bar must be black"
        );

        // 2. Letterboxed: 64x64 source into 64x128 tall target -> image occupies y=[32..96].
        let tall = renderer
            .create_offscreen_bgra_texture(64, 128)
            .expect("64x128 target");
        // SAFETY: `tall` is a valid shared BGRA8Unorm render-target MTLTexture.
        unsafe {
            renderer
                .render_nv12_to_texture(
                    &nv12,
                    None,
                    tall.as_ptr(),
                    SurfaceRectPx::new(0, 0, 64, 64),
                    true,
                )
                .expect("letterbox GPU render pass succeeded");
        }
        let tall_px = read_bgra_pixels(&tall, 64, 128);
        let at_tall = |x: usize, y: usize| -> &[u8] {
            let idx = (y * 64 + x) * 4;
            &tall_px[idx..idx + 4]
        };
        assert_eq!(
            at_tall(32, 10),
            &[0, 0, 0, 255],
            "top letterbox bar must be black"
        );
        assert!(
            at_tall(32, 64)[0] >= 253 && at_tall(32, 64)[3] == 255,
            "center of letterboxed video must be white, got {:?}",
            at_tall(32, 64)
        );
        assert_eq!(
            at_tall(32, 118),
            &[0, 0, 0, 255],
            "bottom letterbox bar must be black"
        );
    }

    #[test]
    fn metal_renders_padded_nv12_with_smaller_visible_alpha_plane_accurately() {
        let renderer = MetalRenderer::new().expect("real Metal GPU device available on macOS");
        // Coded NV12 is padded to 80x64 (e.g. H.264/HEVC macroblock alignment),
        // while visible window size (and R8 alpha plane) is odd 63x51.
        let nv12 = create_test_nv12_pixel_buffer(80, 64).expect("80x64 padded NV12 buffer");
        let target = renderer
            .create_offscreen_bgra_texture(63, 51)
            .expect("63x51 offscreen target");
        let visible_alpha = vec![128u8; 63 * 51];
        // SAFETY: `target` is a valid shared BGRA8Unorm render-target MTLTexture.
        unsafe {
            renderer
                .render_nv12_to_target(
                    &nv12,
                    Some((&visible_alpha, Some([63, 51]))),
                    target.as_ptr(),
                    ptr::null_mut(),
                    SurfaceRectPx::new(0, 0, 63, 51),
                    true,
                )
                .expect("padded NV12 + smaller visible alpha plane must render cleanly");
        }
        let px = read_bgra_pixels(&target, 63, 51);
        let center = (25 * 63 + 31) * 4;
        for (ch, &val) in px[center..center + 4].iter().enumerate() {
            assert!(
                (125..=131).contains(&val),
                "channel {ch} expected premultiplied ~128, got {:?}",
                &px[center..center + 4]
            );
        }
    }

    #[test]
    fn alpha_texture_cache_retains_multiple_concurrent_window_planes_without_thrashing() {
        let renderer = MetalRenderer::new().expect("real Metal GPU device available on macOS");
        let alpha_a = vec![200u8; 64 * 48];
        let alpha_b = vec![128u8; 80 * 60];

        let tex_a1 = renderer.upload_alpha_texture(64, 48, &alpha_a).unwrap();
        let tex_b1 = renderer.upload_alpha_texture(80, 60, &alpha_b).unwrap();
        assert_ne!(tex_a1.as_ptr(), tex_b1.as_ptr());

        // Alternating between two concurrent windows must reuse BOTH cached MTLTextures.
        let tex_a2 = renderer.upload_alpha_texture(64, 48, &alpha_a).unwrap();
        let tex_b2 = renderer.upload_alpha_texture(80, 60, &alpha_b).unwrap();
        assert_eq!(tex_a1.as_ptr(), tex_a2.as_ptr());
        assert_eq!(tex_b1.as_ptr(), tex_b2.as_ptr());
    }
}
