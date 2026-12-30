//! Real macOS Metal zero-copy renderer (`MTLDevice`, `CVMetalTextureCache`,
//! BT.709 limited-range NV12 -> BGRA8Unorm shader, and `MTLRenderPipelineState`).

#![cfg(target_os = "macos")]

use crate::videotoolbox::CvPixelBuffer;
use anyremote_client_core::platform::{PlatformError, SurfaceRectPx};
use std::{
    ffi::{CStr, c_char, c_void},
    fmt,
    mem::transmute,
    ptr::{self, NonNull},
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
const MTL_LOAD_ACTION_DONT_CARE: NSUInteger = 0;
const MTL_STORE_ACTION_STORE: NSUInteger = 1;
#[cfg(test)]
const MTL_TEXTURE_USAGE_RENDER_TARGET: NSUInteger = 4;
#[cfg(test)]
const MTL_TEXTURE_USAGE_SHADER_READ: NSUInteger = 1;
#[cfg(test)]
const MTL_STORAGE_MODE_SHARED: NSUInteger = 0;

/// BT.709 limited-range NV12 (`420v`) to BGRA8Unorm Metal Shading Language shader.
/// Accepts normalized crop `[u0, v0, u1, v1]` in vertex buffer 0.
const NV12_BT709_MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct VertexOut {
    float4 position [[position]];
    float2 uv;
};

vertex VertexOut nv12_vertex(uint vid [[vertex_id]], constant float4 &crop [[buffer(0)]]) {
    const float2 positions[4] = {
        float2(-1.0, -1.0),
        float2( 1.0, -1.0),
        float2(-1.0,  1.0),
        float2( 1.0,  1.0),
    };
    const float2 uvs[4] = {
        float2(crop.x, crop.w),
        float2(crop.z, crop.w),
        float2(crop.x, crop.y),
        float2(crop.z, crop.y),
    };
    VertexOut out;
    out.position = float4(positions[vid], 0.0, 1.0);
    out.uv = uvs[vid];
    return out;
}

fragment float4 nv12_fragment(
    VertexOut in [[stage_in]],
    texture2d<float> tex_y [[texture(0)]],
    texture2d<float> tex_uv [[texture(1)]]
) {
    constexpr sampler s(filter::linear, address::clamp_to_edge);
    float y  = (tex_y.sample(s, in.uv).r - (16.0 / 255.0)) * (255.0 / 219.0);
    float2 cbcr = tex_uv.sample(s, in.uv).rg - float2(128.0 / 255.0);
    float cb = cbcr.x * (255.0 / 224.0);
    float cr = cbcr.y * (255.0 / 224.0);

    // BT.709 YCbCr -> RGB matrix
    float r = y + 1.5748 * cr;
    float g = y - 0.187324 * cb - 0.468124 * cr;
    float b = y + 1.8556 * cb;
    return float4(saturate(float3(r, g, b)), 1.0);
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

/// Shared Metal GPU device, command queue, zero-copy `CVMetalTextureCache`, and
/// compiled BT.709 NV12 -> BGRA8Unorm render pipeline state.
#[derive(Clone)]
pub struct MetalRenderer {
    device: ObjcObject,
    queue: ObjcObject,
    pipeline: ObjcObject,
    cache: std::sync::Arc<MetalTextureCache>,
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
    /// and compiles the BT.709 NV12 -> BGRA8Unorm Metal render pipeline.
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
        let frag_name = nsstring("nv12_fragment")?;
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
        let frag_fn = unsafe {
            ObjcObject::from_owned(msg_1_id(
                library.as_ptr(),
                sel(c"newFunctionWithName:"),
                frag_name.as_ptr(),
            ))
        }
        .ok_or_else(|| metal_err("missing nv12_fragment shader function"))?;

        // Build `MTLRenderPipelineDescriptor` targeting `BGRA8Unorm`.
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
        let pipeline = unsafe {
            let f: unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id =
                transmute(objc_msgSend as *const ());
            ObjcObject::from_owned(f(
                device.as_ptr(),
                sel(c"newRenderPipelineStateWithDescriptor:error:"),
                desc.as_ptr(),
                &mut pipe_err,
            ))
        }
        .ok_or_else(|| metal_err("failed to create Metal render pipeline state"))?;

        Ok(Self {
            device,
            queue,
            pipeline,
            cache,
        })
    }

    pub fn device_ptr(&self) -> Id {
        self.device.as_ptr()
    }

    /// Zero-copy renders an IOSurface-backed NV12 `CvPixelBuffer` into a target
    /// `BGRA8Unorm` `id<MTLTexture>` using `CVMetalTextureCache` and our BT.709 shader.
    ///
    /// # Safety
    /// `target_texture` must be a valid `id<MTLTexture>` with `BGRA8Unorm` pixel format
    /// and `MTLTextureUsageRenderTarget`.
    pub unsafe fn render_nv12_to_texture(
        &self,
        pixel_buffer: &CvPixelBuffer,
        target_texture: Id,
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

        // Zero-copy bind Y (plane 0, R8Unorm) and UV (plane 1, RG8Unorm) textures.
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
                width,
                height,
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
                    width / 2,
                    height / 2,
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

        // SAFETY: Both CVMetalTextures are non-null and kept alive until command buffer finishes.
        let (mtl_y, mtl_uv) = unsafe {
            (
                CVMetalTextureGetTexture(cv_tex_y),
                CVMetalTextureGetTexture(cv_tex_uv),
            )
        };

        let crop_uv: [f32; 4] = if crop.is_empty() {
            [0.0, 0.0, 1.0, 1.0]
        } else {
            let wf = width as f32;
            let hf = height as f32;
            [
                (crop.left as f32 / wf).clamp(0.0, 1.0),
                (crop.top as f32 / hf).clamp(0.0, 1.0),
                (crop.right as f32 / wf).clamp(0.0, 1.0),
                (crop.bottom as f32 / hf).clamp(0.0, 1.0),
            ]
        };

        // SAFETY: Encode a single full-quad triangle-strip render pass into `target_texture`.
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
                msg_void_1_usize(att0, sel(c"setLoadAction:"), MTL_LOAD_ACTION_DONT_CARE);
                msg_void_1_usize(att0, sel(c"setStoreAction:"), MTL_STORE_ACTION_STORE);

                let encoder = msg_1_id(cmd_buf, sel(c"renderCommandEncoderWithDescriptor:"), pass);
                if encoder.is_null() {
                    Err(metal_err(
                        "renderCommandEncoderWithDescriptor returned null",
                    ))
                } else {
                    msg_void_1_id(
                        encoder,
                        sel(c"setRenderPipelineState:"),
                        self.pipeline.as_ptr(),
                    );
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
                        crop_uv.as_ptr().cast(),
                        std::mem::size_of::<[f32; 4]>(),
                        0,
                    );
                    let set_ftex: unsafe extern "C" fn(Id, Sel, Id, NSUInteger) =
                        transmute(objc_msgSend as *const ());
                    set_ftex(encoder, sel(c"setFragmentTexture:atIndex:"), mtl_y, 0);
                    set_ftex(encoder, sel(c"setFragmentTexture:atIndex:"), mtl_uv, 1);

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
                    msg_void_0(cmd_buf, sel(c"commit"));
                    if wait_until_completed {
                        msg_void_0(cmd_buf, sel(c"waitUntilCompleted"));
                    }
                    Ok(())
                }
            }
        };

        // SAFETY: Release CVMetalTexture wrappers after Metal command buffer submission.
        unsafe {
            CFRelease(cv_tex_y.cast());
            CFRelease(cv_tex_uv.cast());
        }
        encode_result
    }

    /// Allocates a shared offscreen `BGRA8Unorm` render-target texture (used for
    /// headless GPU tests and thumbnail capture).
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::videotoolbox::create_test_nv12_pixel_buffer;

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

    #[test]
    fn metal_zero_copy_nv12_bt709_shader_renders_accurate_bgra_pixels_on_real_gpu() {
        let renderer = MetalRenderer::new().expect("real Metal GPU device available on macOS");
        let nv12 = create_test_nv12_pixel_buffer(64, 64).expect("IOSurface NV12 buffer");
        let target = renderer
            .create_offscreen_bgra_texture(64, 64)
            .expect("offscreen BGRA target");

        // SAFETY: `target` is a valid shared BGRA8Unorm render-target MTLTexture.
        unsafe {
            renderer
                .render_nv12_to_texture(
                    &nv12,
                    target.as_ptr(),
                    SurfaceRectPx::new(0, 0, 64, 64),
                    true,
                )
                .expect("GPU render pass succeeded");
        }

        // Read back the rendered 64x64 BGRA texture to verify BT.709 white (Y=235, Cb=Cr=128) -> (255,255,255,255).
        let mut pixels = vec![0u8; 64 * 64 * 4];
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width: 64,
                height: 64,
                depth: 1,
            },
        };
        // SAFETY: `target` is a `MTLStorageModeShared` 64x64 BGRA8Unorm texture.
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
                64 * 4,
                region,
                0,
            );
        }

        // Check center pixel (32, 32): BGRA should be ~(255, 255, 255, 255).
        let idx = (32 * 64 + 32) * 4;
        let bgra = &pixels[idx..idx + 4];
        assert!(
            bgra[0] >= 253 && bgra[1] >= 253 && bgra[2] >= 253 && bgra[3] == 255,
            "expected BT.709 white BGRA ~(255,255,255,255), got {bgra:?}"
        );
    }
}
