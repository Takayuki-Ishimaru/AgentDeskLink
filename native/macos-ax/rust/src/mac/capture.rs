//! ScreenCaptureKit source of window images and its default policy.
use super::app::{self, ns_string};
use super::cf::{Cf, CfRef};
use crate::apple_capture::{
    adl_mac_capture_allowed, adl_mac_capture_png, adl_mac_sck_begin_image,
    adl_mac_sck_begin_windows, adl_mac_sck_completion_free, adl_mac_sck_poll,
    adl_mac_sck_stream_configuration, adl_mac_sck_window_filter, CompletionStatus,
    ScreenCaptureCompletion,
};
use crate::capture_broker::{
    capture_dimensions, CaptureImage, CaptureOptions, CaptureWindow, WindowCaptureBroker,
    WindowCaptureSource,
};
use crate::failure::{fail, Outcome};
use crate::util::{uptime, Rect};
use objc2::{
    encode::{Encode, Encoding},
    msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, Bool},
};
use std::ffi::c_void;
use std::sync::Arc;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGImageGetWidth(image: CfRef) -> usize;
    fn CGImageGetHeight(image: CfRef) -> usize;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFDataGetLength(data: CfRef) -> isize;
    fn CFDataGetBytePtr(data: CfRef) -> *const u8;
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CgPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CgSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CgRect {
    origin: CgPoint,
    size: CgSize,
}

unsafe impl Encode for CgPoint {
    const ENCODING: Encoding = Encoding::Struct("CGPoint", &[Encoding::Double, Encoding::Double]);
}

unsafe impl Encode for CgSize {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[Encoding::Double, Encoding::Double]);
}

unsafe impl Encode for CgRect {
    const ENCODING: Encoding = Encoding::Struct("CGRect", &[CgPoint::ENCODING, CgSize::ENCODING]);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OsVersion {
    major: isize,
    minor: isize,
    patch: isize,
}

unsafe impl Encode for OsVersion {
    const ENCODING: Encoding = Encoding::Struct(
        "?",
        &[
            <isize as Encode>::ENCODING,
            <isize as Encode>::ENCODING,
            <isize as Encode>::ENCODING,
        ],
    );
}

/// The retained `SCWindow` carried inside a `CaptureWindow`.
struct NativeWindow(Retained<AnyObject>);

// The window description is immutable; only its retain count moves across threads.
unsafe impl Send for NativeWindow {}
unsafe impl Sync for NativeWindow {}

/// Frees a completion on every exit path (late results are discarded).
struct Completion(*mut ScreenCaptureCompletion);

impl Drop for Completion {
    fn drop(&mut self) {
        unsafe { adl_mac_sck_completion_free(self.0) };
    }
}

/// Rust owns the completion while the main thread pumps AppKit events.
fn wait_for_capture(raw: *mut ScreenCaptureCompletion) -> Outcome<*mut c_void> {
    if raw.is_null() {
        return Err(fail("E_BACKEND_UNAVAILABLE"));
    }
    let completion = Completion(raw);
    let deadline = uptime() + 1.5;
    loop {
        let mut result: *mut c_void = std::ptr::null_mut();
        match unsafe { adl_mac_sck_poll(completion.0, &mut result) } {
            CompletionStatus::Ready if !result.is_null() => return Ok(result),
            CompletionStatus::Pending => {}
            _ => return Err(fail("E_BACKEND_UNAVAILABLE")),
        }
        let remaining = (deadline - uptime()).max(0.0);
        super::run::wait(remaining.min(0.005));
        if uptime() >= deadline {
            return Err(fail("E_TIMEOUT"));
        }
    }
}

/// macOS 14.2 and later: the child-window policy must be set explicitly.
fn explicit_child_window_policy() -> bool {
    let Some(class) = AnyClass::get(c"NSProcessInfo") else {
        return false;
    };
    let info: Option<Retained<AnyObject>> = unsafe { msg_send![class, processInfo] };
    let Some(info) = info else {
        return false;
    };
    let version = OsVersion {
        major: 14,
        minor: 2,
        patch: 0,
    };
    let at_least: Bool = unsafe { msg_send![&*info, isOperatingSystemAtLeastVersion: version] };
    at_least.as_bool()
}

fn describe(native: &Retained<AnyObject>) -> Option<CaptureWindow> {
    let window: &AnyObject = native;
    let application: Option<Retained<AnyObject>> = unsafe { msg_send![window, owningApplication] };
    let application = application?;
    let pid: i32 = unsafe { msg_send![&*application, processID] };
    let started = super::process_start(pid)?;
    let bundle: Option<Retained<AnyObject>> = unsafe { msg_send![&*application, bundleIdentifier] };
    let title: Option<Retained<AnyObject>> = unsafe { msg_send![window, title] };
    let window_id: u32 = unsafe { msg_send![window, windowID] };
    let frame: CgRect = unsafe { msg_send![window, frame] };
    let on_screen: Bool = unsafe { msg_send![window, isOnScreen] };
    let layer: isize = unsafe { msg_send![window, windowLayer] };
    Some(CaptureWindow {
        window_id,
        pid,
        started,
        bundle_id: bundle.as_deref().and_then(ns_string).unwrap_or_default(),
        title: title.as_deref().and_then(ns_string).unwrap_or_default(),
        frame: Rect::new(frame.origin.x, frame.origin.y, frame.size.width, frame.size.height),
        on_screen: on_screen.as_bool(),
        layer: layer as i64,
        native: Some(Arc::new(NativeWindow(native.clone()))),
    })
}

/// A retained `CGImage`.
pub struct MacImage(Cf);

impl CaptureImage for MacImage {
    fn width(&self) -> i64 {
        unsafe { CGImageGetWidth(self.0.as_ptr()) as i64 }
    }

    fn height(&self) -> i64 {
        unsafe { CGImageGetHeight(self.0.as_ptr()) as i64 }
    }

    fn png(&self) -> Option<Vec<u8>> {
        let data = unsafe { Cf::from_owned(adl_mac_capture_png(self.0.as_ptr()).cast_const()) }?;
        let length = unsafe { CFDataGetLength(data.as_ptr()) };
        let bytes = unsafe { CFDataGetBytePtr(data.as_ptr()) };
        if length < 0 || bytes.is_null() {
            return None;
        }
        Some(unsafe { std::slice::from_raw_parts(bytes, length as usize) }.to_vec())
    }
}

pub struct ScreenCaptureSource;

impl WindowCaptureSource for ScreenCaptureSource {
    fn windows(&mut self) -> Outcome<Vec<CaptureWindow>> {
        let raw = wait_for_capture(adl_mac_sck_begin_windows())?;
        let content = unsafe { Retained::from_raw(raw.cast::<AnyObject>()) }
            .ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
        let count: usize = unsafe { msg_send![&*content, count] };
        let mut windows = Vec::new();
        for index in 0..count {
            let item: Option<Retained<AnyObject>> =
                unsafe { msg_send![&*content, objectAtIndex: index] };
            // A non-window element means the whole result is unusable.
            let item = item.ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
            windows.extend(describe(&item));
        }
        Ok(windows)
    }

    fn image(&mut self, window: &CaptureWindow) -> Outcome<Box<dyn CaptureImage>> {
        let native = window
            .native
            .as_ref()
            .and_then(|handle| handle.as_ref().downcast_ref::<NativeWindow>())
            .ok_or(fail("E_TARGET_NOT_FOUND"))?;
        let raw_filter = unsafe { adl_mac_sck_window_filter(Retained::as_ptr(&native.0).cast()) };
        let filter = unsafe { Retained::from_raw(raw_filter.cast::<AnyObject>()) }
            .ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
        let scale: f32 = unsafe { msg_send![&*filter, pointPixelScale] };
        let (width, height) = capture_dimensions(&window.frame, f64::from(scale))?;
        // macOS 14 defaults exclude child windows. Explicitly preserve this on newer systems.
        let raw_config =
            adl_mac_sck_stream_configuration(width, height, explicit_child_window_policy());
        let config = unsafe { Retained::from_raw(raw_config.cast::<AnyObject>()) }
            .ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
        let raw = wait_for_capture(unsafe {
            adl_mac_sck_begin_image(
                Retained::as_ptr(&filter).cast(),
                Retained::as_ptr(&config).cast(),
            )
        })?;
        let image = unsafe { Cf::from_owned(raw.cast_const()) }.ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
        Ok(Box::new(MacImage(image)))
    }
}

/// The capture broker with the production source, permission and approval policy.
pub fn new_capture_broker(app_id: &str, app_path: &str, options: CaptureOptions) -> WindowCaptureBroker {
    let wide = options.all_apps || (options.allow_all && !options.restrict_targets);
    let configured_id = app_id.to_owned();
    let configured_path = app_path.to_owned();
    let approve = move |window: &CaptureWindow| {
        let Some(running) = app::application(window.pid) else {
            return false;
        };
        if running.is_terminated() {
            return false;
        }
        let permitted = if wide {
            running.is_regular()
                && running.bundle_identifier().as_deref() == Some(window.bundle_id.as_str())
        } else {
            running.bundle_identifier().as_deref() == Some(configured_id.as_str())
                && window.bundle_id == configured_id
                && running.executable_path().as_deref() == Some(configured_path.as_str())
        };
        permitted && super::process_start(window.pid).as_deref() == Some(window.started.as_str())
    };
    WindowCaptureBroker::new(
        app_id,
        app_path,
        options,
        Box::new(ScreenCaptureSource),
        Box::new(|| adl_mac_capture_allowed()),
        Box::new(approve),
        Box::new(super::quartz::displays),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::c_uchar;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGColorSpaceCreateDeviceRGB() -> CfRef;
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: CfRef,
            bitmap_info: u32,
        ) -> CfRef;
        fn CGBitmapContextGetData(context: CfRef) -> *mut c_uchar;
        fn CGBitmapContextCreateImage(context: CfRef) -> CfRef;
    }

    /// A real CGImage, optionally filled with incompressible noise.
    fn image(width: usize, height: usize, noisy: bool) -> MacImage {
        const PREMULTIPLIED_LAST: u32 = 1;
        unsafe {
            let space = Cf::from_owned(CGColorSpaceCreateDeviceRGB()).unwrap();
            let context = Cf::from_owned(CGBitmapContextCreate(
                std::ptr::null_mut(),
                width,
                height,
                8,
                width * 4,
                space.as_ptr(),
                PREMULTIPLIED_LAST,
            ))
            .unwrap();
            let pixels = std::slice::from_raw_parts_mut(
                CGBitmapContextGetData(context.as_ptr()),
                width * height * 4,
            );
            let mut random: u32 = 47;
            for pixel in pixels.chunks_mut(4) {
                if noisy {
                    for channel in &mut pixel[..3] {
                        random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        *channel = (random >> 24) as u8;
                    }
                } else {
                    pixel[..3].copy_from_slice(&[51, 153, 230]);
                }
                pixel[3] = 255;
            }
            MacImage(Cf::from_owned(CGBitmapContextCreateImage(context.as_ptr())).unwrap())
        }
    }

    // tests/capture/main.swift: "PNG transport has exact dimensions ..." (real encoder half)
    #[test]
    #[ignore = "needs a real Mac: encodes a real CGImage through NSBitmapImageRep"]
    fn real_cgimage_encodes_to_a_png_with_the_exact_dimensions() {
        let png = image(4, 1, false).png().expect("png");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        // IHDR width/height are big-endian at bytes 16..24.
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 4);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 1);
        assert!(png.len() <= 8 * 1024 * 1024);
    }

    // "oversized pixel count and incompressible PNG byte budget are both rejected" (real encoder half)
    #[test]
    #[ignore = "needs a real Mac: encodes a 2048x2048 noisy CGImage through NSBitmapImageRep"]
    fn incompressible_image_exceeds_the_png_byte_budget() {
        assert!(image(2048, 2048, true).png().is_none());
    }
}
