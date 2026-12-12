//! Exact-window capture frames and their PNG encoding. No desktop, monitor or
//! PrintWindow fallback exists: a frame is one Windows Graphics Capture frame
//! of exactly the requested window.

use crate::{
    capture::{
        wgc::{adl_uia_read_window_pixels, CaptureMetadata, CaptureStatus},
        wic::{adl_uia_encode_bgra_png, EncodeStatus, WicFormats},
        CaptureRect,
    },
    protocol::Status,
    windows_com::Guid,
};
use std::ffi::c_void;

// Values of the Windows SDK 10.0.26100 wincodec.h. CLSID_WICImagingFactory
// is the SDK's alias of CLSID_WICImagingFactory2 for Windows 8 and later.
const CLSID_WIC_IMAGING_FACTORY: Guid = Guid::from_u128(0x317d06e8_5f24_433d_bdf7_79ce68d8abc2);
const IID_WIC_IMAGING_FACTORY: Guid = Guid::from_u128(0xec5ec8a9_c395_4314_9c77_54d7a935ff70);
const GUID_CONTAINER_FORMAT_PNG: Guid = Guid::from_u128(0x1b7cfaf4_713f_473c_bbcd_6137425faeaf);
const GUID_WIC_PIXEL_FORMAT_32BPP_BGRA: Guid =
    Guid::from_u128(0x6fddc324_4e03_4bfe_b185_3d77768dc90f);

/// One exact-window WGC frame. `bounds` is left, top, right, bottom in
/// desktop coordinates (the origin may be negative).
#[derive(Clone, Debug, Default)]
pub(crate) struct WindowPixels {
    pub(crate) bounds: [i32; 4],
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bgra: Vec<u8>,
    pub(crate) captured_at: String,
}

fn unavailable() -> Status {
    Status::fail(
        "E_BACKEND_UNAVAILABLE",
        "exact-window graphics capture is unavailable",
    )
}

fn rect(bounds: [i32; 4]) -> CaptureRect {
    CaptureRect {
        left: bounds[0],
        top: bounds[1],
        right: bounds[2],
        bottom: bounds[3],
    }
}

/// Grows `buffer` to exactly `length` bytes, or returns null when the
/// allocation is refused. Never unwinds across the FFI boundary.
unsafe extern "C" fn reserve_bytes(context: *mut c_void, length: usize) -> *mut u8 {
    let buffer = unsafe { &mut *context.cast::<Vec<u8>>() };
    buffer.clear();
    if buffer.try_reserve_exact(length).is_err() {
        return std::ptr::null_mut();
    }
    buffer.resize(length, 0);
    buffer.as_mut_ptr()
}

/// # Safety
/// `hwnd` is a window handle (it need not still exist). `live` is called with
/// `generation` during this synchronous call and must be safe to call from it.
pub(crate) unsafe fn read_window_pixels(
    hwnd: *mut c_void,
    live: unsafe extern "C" fn(*const c_void) -> bool,
    generation: *const c_void,
    out: &mut WindowPixels,
) -> Status {
    *out = WindowPixels::default();
    let mut frame = CaptureMetadata {
        bounds: CaptureRect::default(),
        width: 0,
        height: 0,
        time: [0; 24],
    };
    let status = unsafe {
        adl_uia_read_window_pixels(
            hwnd,
            live,
            generation,
            reserve_bytes,
            (&mut out.bgra as *mut Vec<u8>).cast(),
            &mut frame,
        )
    };
    if status != CaptureStatus::Ok {
        *out = WindowPixels::default();
    }
    match status {
        CaptureStatus::Ok => {
            out.captured_at = String::from_utf8_lossy(&frame.time).into_owned();
            out.bounds = [
                frame.bounds.left,
                frame.bounds.top,
                frame.bounds.right,
                frame.bounds.bottom,
            ];
            out.width = frame.width;
            out.height = frame.height;
            Status::ok()
        }
        CaptureStatus::Backend => unavailable(),
        CaptureStatus::NotLive => Status::fail("E_TARGET_NOT_FOUND", "capture target is not live"),
        CaptureStatus::Unsupported => Status::fail(
            "E_UNSUPPORTED_ACTION",
            "Windows Graphics Capture is unsupported",
        ),
        CaptureStatus::BoundsLimit => Status::fail(
            "E_RESOURCE_LIMIT",
            "capture target exceeds bounded source dimensions",
        ),
        CaptureStatus::GeometryMismatch => Status::fail(
            "E_STALE_STATE",
            "window and capture geometry do not agree",
        ),
        CaptureStatus::Closed => Status::fail("E_TARGET_NOT_FOUND", "capture target closed"),
        CaptureStatus::FrameTimeout => Status::fail(
            "E_TIMEOUT",
            "window produced no capture frame before deadline",
        ),
        CaptureStatus::Resized => Status::fail(
            "E_STALE_STATE",
            "window resized while a frame was captured",
        ),
        CaptureStatus::ReadbackTimeout => {
            Status::fail("E_TIMEOUT", "capture GPU readback exceeded deadline")
        }
        CaptureStatus::MovedOrClosed => {
            Status::fail("E_STALE_STATE", "window moved or closed during capture")
        }
        CaptureStatus::Denied => {
            Status::fail("E_POLICY_DENIED", "Windows denied exact-window capture")
        }
    }
}

/// Masks the frame in place and encodes it as a base64 PNG. The caller's COM
/// apartment must already be initialized.
pub(crate) fn encode_window_pixels(
    pixels: &mut WindowPixels,
    masks: &[[i32; 4]],
    base64: &mut String,
) -> Status {
    base64.clear();
    let rectangles: Vec<CaptureRect> = masks.iter().copied().map(rect).collect();
    let formats = WicFormats {
        factory_class: &CLSID_WIC_IMAGING_FACTORY,
        factory_interface: &IID_WIC_IMAGING_FACTORY,
        png_container: &GUID_CONTAINER_FORMAT_PNG,
        bgra_pixels: &GUID_WIC_PIXEL_FORMAT_32BPP_BGRA,
    };
    let mut output: Vec<u8> = Vec::new();
    let result = unsafe {
        adl_uia_encode_bgra_png(
            pixels.bgra.as_mut_ptr(),
            pixels.bgra.len(),
            pixels.width,
            pixels.height,
            rect(pixels.bounds),
            rectangles.as_ptr(),
            rectangles.len(),
            &formats,
            reserve_bytes,
            (&mut output as *mut Vec<u8>).cast(),
        )
    };
    match result {
        EncodeStatus::Ok => match String::from_utf8(output) {
            Ok(text) => {
                *base64 = text;
                Status::ok()
            }
            Err(_) => unavailable(),
        },
        EncodeStatus::Buffer => {
            Status::fail("E_RESOURCE_LIMIT", "invalid bounded capture buffer")
        }
        EncodeStatus::Mask => {
            Status::fail("E_RESOURCE_LIMIT", "invalid capture mask geometry")
        }
        EncodeStatus::PngSize => Status::fail(
            "E_RESOURCE_LIMIT",
            "encoded capture exceeds PNG byte limit",
        ),
        EncodeStatus::Backend => unavailable(),
    }
}
