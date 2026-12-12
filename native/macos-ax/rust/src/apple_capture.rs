use crate::capture::adl_mac_capture_image_fits;
use crate::capture_completion::{CaptureCompletion, CapturePoll};
use block2::RcBlock;
use objc2::{
    encode::{Encoding, RefEncode},
    msg_send,
    rc::{Allocated, Retained},
    runtime::{AnyClass, AnyObject, Bool},
    sel,
};
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    sync::Arc,
};

#[link(name = "ScreenCaptureKit", kind = "framework")]
extern "C" {}

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRetain(value: *const c_void) -> *const c_void;
    fn CFRelease(value: *const c_void);
    fn CFDataGetLength(data: *const c_void) -> isize;
}

#[repr(C)]
struct CGImage {
    _opaque: [u8; 0],
}

unsafe impl RefEncode for CGImage {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGImage", &[]));
}

const PNG_FILE_TYPE: usize = 4;
const MAX_PNG_BYTES: isize = 8 * 1024 * 1024;

#[no_mangle]
pub extern "C" fn adl_mac_capture_allowed() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_capture_png(image: *const c_void) -> *mut c_void {
    let (Some(image), Some(bitmap_class), Some(dictionary_class)) = (
        unsafe { image.cast::<CGImage>().as_ref() },
        AnyClass::get(c"NSBitmapImageRep"),
        AnyClass::get(c"NSDictionary"),
    ) else {
        return ptr::null_mut();
    };
    let bitmap: Allocated<AnyObject> = unsafe { msg_send![bitmap_class, alloc] };
    let bitmap: Option<Retained<AnyObject>> = unsafe { msg_send![bitmap, initWithCGImage: image] };
    let properties: Option<Retained<AnyObject>> =
        unsafe { msg_send![dictionary_class, dictionary] };
    let (Some(bitmap), Some(properties)) = (bitmap, properties) else {
        return ptr::null_mut();
    };
    let png: Option<Retained<AnyObject>> = unsafe {
        msg_send![&*bitmap, representationUsingType: PNG_FILE_TYPE, properties: &*properties]
    };
    let Some(png) = png else {
        return ptr::null_mut();
    };
    let length = unsafe { CFDataGetLength(ptr::from_ref(&*png).cast()) };
    if !(0..=MAX_PNG_BYTES).contains(&length) {
        return ptr::null_mut();
    }
    Retained::into_raw(png).cast()
}

struct CaptureValue(NonNull<c_void>);

// The callbacks return an immutable CGImage or an immutable NSArray of
// ScreenCaptureKit window descriptions. Only their retained ownership moves
// between the callback queue and the helper's request thread.
unsafe impl Send for CaptureValue {}

impl CaptureValue {
    fn from_windows(windows: Retained<AnyObject>) -> Self {
        Self(NonNull::new(Retained::into_raw(windows).cast()).unwrap())
    }

    fn into_raw(self) -> *mut c_void {
        let value = self.0.as_ptr();
        std::mem::forget(self);
        value
    }
}

impl Drop for CaptureValue {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0.as_ptr()) };
    }
}

pub struct ScreenCaptureCompletion(Arc<CaptureCompletion<CaptureValue>>);

#[repr(C)]
pub enum CompletionStatus {
    Pending = 0,
    Ready = 1,
    Failed = 2,
}

#[no_mangle]
pub extern "C" fn adl_mac_sck_begin_windows() -> *mut ScreenCaptureCompletion {
    let Some(class) = AnyClass::get(c"SCShareableContent") else {
        return ptr::null_mut();
    };
    let completion = Arc::new(CaptureCompletion::new());
    let pending = Arc::clone(&completion);
    let callback = RcBlock::new(move |content: *const AnyObject, error: *const AnyObject| {
        let windows = if error.is_null() {
            unsafe { content.as_ref() }.and_then(|content| {
                let windows: Option<Retained<AnyObject>> = unsafe { msg_send![content, windows] };
                windows.map(CaptureValue::from_windows)
            })
        } else {
            None
        };
        pending.complete(windows);
    });
    unsafe {
        let () = msg_send![
            class,
            getShareableContentExcludingDesktopWindows: Bool::YES,
            onScreenWindowsOnly: Bool::NO,
            completionHandler: &*callback
        ];
    }
    Box::into_raw(Box::new(ScreenCaptureCompletion(completion)))
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_sck_begin_image(
    filter: *const c_void,
    configuration: *const c_void,
) -> *mut ScreenCaptureCompletion {
    let (Some(filter), Some(configuration), Some(class)) = (
        unsafe { filter.cast::<AnyObject>().as_ref() },
        unsafe { configuration.cast::<AnyObject>().as_ref() },
        AnyClass::get(c"SCScreenshotManager"),
    ) else {
        return ptr::null_mut();
    };
    let completion = Arc::new(CaptureCompletion::new());
    let pending = Arc::clone(&completion);
    let callback = RcBlock::new(move |image: *const CGImage, error: *const AnyObject| {
        let image = if !image.is_null() && error.is_null() {
            NonNull::new(unsafe { CFRetain(image.cast()) }.cast_mut()).map(CaptureValue)
        } else {
            None
        };
        pending.complete(image);
    });
    unsafe {
        let () = msg_send![
            class,
            captureImageWithFilter: filter,
            configuration: configuration,
            completionHandler: &*callback
        ];
    }
    Box::into_raw(Box::new(ScreenCaptureCompletion(completion)))
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_sck_poll(
    completion: *const ScreenCaptureCompletion,
    value: *mut *mut c_void,
) -> CompletionStatus {
    let Some(completion) = (unsafe { completion.as_ref() }) else {
        return CompletionStatus::Failed;
    };
    if value.is_null() {
        return CompletionStatus::Failed;
    }
    match completion.0.poll() {
        CapturePoll::Waiting => CompletionStatus::Pending,
        CapturePoll::Failed => CompletionStatus::Failed,
        CapturePoll::Value(result) => {
            unsafe { value.write(result.into_raw()) };
            CompletionStatus::Ready
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_sck_completion_free(completion: *mut ScreenCaptureCompletion) {
    if !completion.is_null() {
        let completion = unsafe { Box::from_raw(completion) };
        completion.0.close();
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_sck_window_filter(window: *const c_void) -> *mut c_void {
    let (Some(window), Some(class)) = (
        unsafe { window.cast::<AnyObject>().as_ref() },
        AnyClass::get(c"SCContentFilter"),
    ) else {
        return ptr::null_mut();
    };
    let filter: Allocated<AnyObject> = unsafe { msg_send![class, alloc] };
    let filter: Option<Retained<AnyObject>> =
        unsafe { msg_send![filter, initWithDesktopIndependentWindow: window] };
    filter.map_or(ptr::null_mut(), |filter| Retained::into_raw(filter).cast())
}

fn stream_configuration(
    width: i64,
    height: i64,
    explicit_child_window_policy: bool,
) -> Option<Retained<AnyObject>> {
    if !adl_mac_capture_image_fits(width, height) {
        return None;
    }
    let class = AnyClass::get(c"SCStreamConfiguration")?;
    let configuration: Option<Retained<AnyObject>> = unsafe { msg_send![class, new] };
    let configuration = configuration?;
    unsafe {
        let () = msg_send![&*configuration, setWidth: width as usize];
        let () = msg_send![&*configuration, setHeight: height as usize];
        let () = msg_send![&*configuration, setShowsCursor: Bool::NO];
        let () = msg_send![&*configuration, setIgnoreShadowsSingleWindow: Bool::YES];
        let () = msg_send![&*configuration, setShouldBeOpaque: Bool::YES];
        let () = msg_send![&*configuration, setScalesToFit: Bool::YES];
        let () = msg_send![&*configuration, setCapturesAudio: Bool::NO];
        if explicit_child_window_policy {
            let supported: Bool =
                msg_send![&*configuration, respondsToSelector: sel!(setIncludeChildWindows:)];
            if !supported.as_bool() {
                return None;
            }
            let () = msg_send![&*configuration, setIncludeChildWindows: Bool::NO];
        }
    }
    Some(configuration)
}

#[no_mangle]
pub extern "C" fn adl_mac_sck_stream_configuration(
    width: i64,
    height: i64,
    explicit_child_window_policy: bool,
) -> *mut c_void {
    stream_configuration(width, height, explicit_child_window_policy)
        .map_or(ptr::null_mut(), |configuration| {
            Retained::into_raw(configuration).cast()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_capture_uses_bounded_opaque_window_output_without_audio_or_cursor() {
        assert!(stream_configuration(4096, 4096, false).is_none());
        let configuration = stream_configuration(320, 240, false).unwrap();
        let (width, height, cursor, shadows, opaque, scaled, audio): (
            usize,
            usize,
            Bool,
            Bool,
            Bool,
            Bool,
            Bool,
        ) = unsafe {
            (
                msg_send![&*configuration, width],
                msg_send![&*configuration, height],
                msg_send![&*configuration, showsCursor],
                msg_send![&*configuration, ignoreShadowsSingleWindow],
                msg_send![&*configuration, shouldBeOpaque],
                msg_send![&*configuration, scalesToFit],
                msg_send![&*configuration, capturesAudio],
            )
        };
        assert_eq!((width, height), (320, 240));
        assert!(shadows.as_bool() && opaque.as_bool() && scaled.as_bool());
        assert!(!cursor.as_bool() && !audio.as_bool());
    }
}
