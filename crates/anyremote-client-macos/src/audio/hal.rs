//! CoreAudio HAL device enumeration, explicit input device binding, and
//! default-device / route-change property listeners (e.g. AirPods A2DP <-> HFP
//! and USB/Bluetooth headphone hotplug).

#![cfg(target_os = "macos")]

use anyremote_client_core::platform::AudioDeviceInfo;
use std::{
    ffi::{CStr, CString, c_char, c_void},
    mem::{offset_of, size_of},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

type OSStatus = i32;
type AudioObjectID = u32;
type CFStringRef = *const c_void;
type CFAllocatorRef = *const c_void;
type AudioQueueRef = *mut c_void;

const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
const K_AUDIO_OBJECT_UNKNOWN: AudioObjectID = 0;

pub(super) const K_AUDIO_HARDWARE_PROPERTY_DEVICES: u32 = u32::from_be_bytes(*b"dev#");
pub(super) const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_INPUT_DEVICE: u32 = u32::from_be_bytes(*b"dIn ");
pub(super) const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE: u32 =
    u32::from_be_bytes(*b"dOut");
const K_AUDIO_DEVICE_PROPERTY_STREAM_CONFIGURATION: u32 = u32::from_be_bytes(*b"slay");
const K_AUDIO_DEVICE_PROPERTY_DEVICE_UID: u32 = u32::from_be_bytes(*b"uid ");
const K_AUDIO_OBJECT_PROPERTY_NAME: u32 = u32::from_be_bytes(*b"lnam");
const K_AUDIO_QUEUE_PROPERTY_CURRENT_DEVICE: u32 = u32::from_be_bytes(*b"aqcd");

const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
const K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT: u32 = u32::from_be_bytes(*b"inpt");
const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioObjectPropertyAddress {
    m_selector: u32,
    m_scope: u32,
    m_element: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioBuffer {
    m_number_channels: u32,
    m_data_byte_size: u32,
    m_data: *mut c_void,
}

#[repr(C)]
struct AudioBufferListHeader {
    m_number_buffers: u32,
    m_buffers: [AudioBuffer; 1],
}

type AudioObjectPropertyListenerProc = unsafe extern "C" fn(
    in_object_id: AudioObjectID,
    in_number_addresses: u32,
    in_addresses: *const AudioObjectPropertyAddress,
    in_client_data: *mut c_void,
) -> OSStatus;

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const c_void,
        out_data_size: *mut u32,
    ) -> OSStatus;

    fn AudioObjectGetPropertyData(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const c_void,
        io_data_size: *mut u32,
        out_data: *mut c_void,
    ) -> OSStatus;

    fn AudioObjectAddPropertyListener(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_listener: AudioObjectPropertyListenerProc,
        in_client_data: *mut c_void,
    ) -> OSStatus;

    fn AudioObjectRemovePropertyListener(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_listener: AudioObjectPropertyListenerProc,
        in_client_data: *mut c_void,
    ) -> OSStatus;
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioQueueSetProperty(
        in_aq: AudioQueueRef,
        in_id: u32,
        in_data: *const c_void,
        in_data_size: u32,
    ) -> OSStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFStringGetLength(the_string: CFStringRef) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(
        the_string: CFStringRef,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
    fn CFStringCreateWithCString(
        alloc: CFAllocatorRef,
        c_str: *const c_char,
        encoding: u32,
    ) -> CFStringRef;
}

unsafe fn cfstring_to_rust_and_release(cf: CFStringRef) -> Option<String> {
    if cf.is_null() {
        return None;
    }
    // SAFETY: `cf` is an owned `CFStringRef` returned by CoreAudio; we release it before returning.
    unsafe {
        let len = CFStringGetLength(cf);
        let max_size = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8) + 1;
        let out = if max_size > 0 {
            let mut buf = vec![0u8; max_size as usize];
            let ok = CFStringGetCString(
                cf,
                buf.as_mut_ptr().cast(),
                max_size,
                K_CF_STRING_ENCODING_UTF8,
            );
            if ok != 0 {
                CStr::from_ptr(buf.as_ptr().cast())
                    .to_str()
                    .ok()
                    .map(str::to_owned)
            } else {
                None
            }
        } else {
            None
        };
        CFRelease(cf);
        out
    }
}

fn device_input_channel_count(device_id: AudioObjectID) -> u32 {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_DEVICE_PROPERTY_STREAM_CONFIGURATION,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut size: u32 = 0;
    // SAFETY: Read-only CoreAudio HAL property size query.
    let status =
        unsafe { AudioObjectGetPropertyDataSize(device_id, &addr, 0, ptr::null(), &mut size) };
    if status != 0 || (size as usize) < offset_of!(AudioBufferListHeader, m_buffers) {
        return 0;
    }
    let word_count = (size as usize).div_ceil(size_of::<u64>());
    let mut storage = vec![0u64; word_count];
    let mut io_size = size;
    // SAFETY: `storage` is 8-byte aligned and at least `size` bytes long.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            &addr,
            0,
            ptr::null(),
            &mut io_size,
            storage.as_mut_ptr().cast(),
        )
    };
    if status != 0 || (io_size as usize) < offset_of!(AudioBufferListHeader, m_buffers) {
        return 0;
    }
    // SAFETY: CoreAudio wrote a valid `AudioBufferList` into `storage`.
    unsafe {
        let base = storage.as_ptr().cast::<u8>();
        let num_buffers = *(base.cast::<u32>()) as usize;
        let buffers_offset = offset_of!(AudioBufferListHeader, m_buffers);
        let max_buffers =
            (io_size as usize).saturating_sub(buffers_offset) / size_of::<AudioBuffer>();
        let count = num_buffers.min(max_buffers);
        let buffers_ptr = base.add(buffers_offset).cast::<AudioBuffer>();
        let mut channels = 0u32;
        for i in 0..count {
            channels = channels.saturating_add((*buffers_ptr.add(i)).m_number_channels);
        }
        channels
    }
}

fn device_cfstring_property(device_id: AudioObjectID, selector: u32) -> Option<String> {
    let addr = AudioObjectPropertyAddress {
        m_selector: selector,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut cf: CFStringRef = ptr::null();
    let mut size = size_of::<CFStringRef>() as u32;
    // SAFETY: CoreAudio writes a retained `CFStringRef` into `cf`.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            (&mut cf as *mut CFStringRef).cast(),
        )
    };
    if status != 0 || cf.is_null() {
        return None;
    }
    // SAFETY: `cf` is owned by us per CoreAudio GetPropertyData ownership rules.
    unsafe { cfstring_to_rust_and_release(cf) }
}

fn default_input_device_id() -> AudioObjectID {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_HARDWARE_PROPERTY_DEFAULT_INPUT_DEVICE,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut id: AudioObjectID = K_AUDIO_OBJECT_UNKNOWN;
    let mut size = size_of::<AudioObjectID>() as u32;
    // SAFETY: Read-only CoreAudio HAL query on `kAudioObjectSystemObject`.
    let status = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            ptr::null(),
            &mut size,
            (&mut id as *mut AudioObjectID).cast(),
        )
    };
    if status == 0 {
        id
    } else {
        K_AUDIO_OBJECT_UNKNOWN
    }
}

/// Enumerates real macOS CoreAudio audio input devices (microphones), marking
/// the system default input device and sorting it first.
pub(super) fn enumerate_input_devices() -> Vec<AudioDeviceInfo> {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_HARDWARE_PROPERTY_DEVICES,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut size: u32 = 0;
    // SAFETY: Read-only CoreAudio HAL device list size query.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            ptr::null(),
            &mut size,
        )
    };
    if status != 0 || size == 0 {
        return Vec::new();
    }
    let count = (size as usize) / size_of::<AudioObjectID>();
    let mut ids = vec![0u32; count];
    let mut io_size = (count * size_of::<AudioObjectID>()) as u32;
    // SAFETY: `ids` has capacity for `count` `AudioObjectID`s.
    let status = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            ptr::null(),
            &mut io_size,
            ids.as_mut_ptr().cast(),
        )
    };
    if status != 0 {
        return Vec::new();
    }
    ids.truncate((io_size as usize) / size_of::<AudioObjectID>());

    let default_id = default_input_device_id();
    let mut devices = Vec::new();
    for dev_id in ids {
        if device_input_channel_count(dev_id) == 0 {
            continue;
        }
        let Some(uid) = device_cfstring_property(dev_id, K_AUDIO_DEVICE_PROPERTY_DEVICE_UID)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let name = device_cfstring_property(dev_id, K_AUDIO_OBJECT_PROPERTY_NAME)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| uid.clone());
        devices.push(AudioDeviceInfo {
            id: uid,
            name,
            is_default: dev_id == default_id && default_id != K_AUDIO_OBJECT_UNKNOWN,
        });
    }
    devices.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.name.cmp(&b.name))
    });
    devices
}

/// Binds an `AudioQueue` to a specific CoreAudio device UID (`kAudioQueueProperty_CurrentDevice`).
pub(super) fn set_audio_queue_device(queue: AudioQueueRef, device_uid: &str) -> OSStatus {
    let Ok(cstr) = CString::new(device_uid) else {
        return -50; // paramErr
    };
    // SAFETY: Creates a temporary `CFStringRef`, passes pointer to `AudioQueueSetProperty`,
    // and releases the `CFStringRef` immediately after the synchronous call returns.
    unsafe {
        let cf = CFStringCreateWithCString(ptr::null(), cstr.as_ptr(), K_CF_STRING_ENCODING_UTF8);
        if cf.is_null() {
            return -108; // memFullErr
        }
        let status = AudioQueueSetProperty(
            queue,
            K_AUDIO_QUEUE_PROPERTY_CURRENT_DEVICE,
            (&cf as *const CFStringRef).cast(),
            size_of::<CFStringRef>() as u32,
        );
        CFRelease(cf);
        status
    }
}

struct WatcherCtx {
    changed: Arc<AtomicBool>,
    on_change: Option<Box<dyn Fn() + Send + Sync>>,
}

unsafe extern "C" fn property_listener_trampoline(
    _in_object_id: AudioObjectID,
    _in_number_addresses: u32,
    _in_addresses: *const AudioObjectPropertyAddress,
    in_client_data: *mut c_void,
) -> OSStatus {
    if in_client_data.is_null() {
        return 0;
    }
    // SAFETY: `in_client_data` is heap-pinned by `CoreAudioPropertyWatcher` and stays
    // valid until `AudioObjectRemovePropertyListener` finishes in `Drop`.
    let ctx = unsafe { &*(in_client_data as *const WatcherCtx) };
    ctx.changed.store(true, Ordering::Release);
    if let Some(cb) = &ctx.on_change {
        cb();
    }
    0
}

/// RAII CoreAudio HAL listener watching one or more global system properties
/// (e.g. default output device, default input device, device topology changes).
pub(super) struct CoreAudioPropertyWatcher {
    selectors: Vec<u32>,
    ctx: *mut WatcherCtx,
}

// SAFETY: Property listener registration/removal uses thread-safe CoreAudio HAL APIs,
// and `WatcherCtx` is accessed only via atomics / `Send + Sync` callbacks.
unsafe impl Send for CoreAudioPropertyWatcher {}

impl CoreAudioPropertyWatcher {
    pub(super) fn start(
        selectors: &[u32],
        changed: Arc<AtomicBool>,
        on_change: Option<Box<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let ctx = Box::into_raw(Box::new(WatcherCtx { changed, on_change }));
        let mut registered = Vec::with_capacity(selectors.len());
        for &selector in selectors {
            let addr = AudioObjectPropertyAddress {
                m_selector: selector,
                m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
                m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
            };
            // SAFETY: `ctx` remains pinned until unregistered in `Drop`.
            let status = unsafe {
                AudioObjectAddPropertyListener(
                    K_AUDIO_OBJECT_SYSTEM_OBJECT,
                    &addr,
                    property_listener_trampoline,
                    ctx.cast(),
                )
            };
            if status == 0 {
                registered.push(selector);
            }
        }
        Self {
            selectors: registered,
            ctx,
        }
    }
}

impl Drop for CoreAudioPropertyWatcher {
    fn drop(&mut self) {
        for &selector in &self.selectors {
            let addr = AudioObjectPropertyAddress {
                m_selector: selector,
                m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
                m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
            };
            // SAFETY: Unregisters the exact `(listener, client_data)` pair before freeing `ctx`.
            unsafe {
                let _ = AudioObjectRemovePropertyListener(
                    K_AUDIO_OBJECT_SYSTEM_OBJECT,
                    &addr,
                    property_listener_trampoline,
                    self.ctx.cast(),
                );
            }
        }
        // SAFETY: Reclaims the heap-allocated `WatcherCtx` after all listeners are removed.
        unsafe {
            drop(Box::from_raw(self.ctx));
        }
    }
}
