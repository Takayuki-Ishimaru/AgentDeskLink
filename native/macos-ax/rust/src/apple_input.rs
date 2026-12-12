use std::ffi::c_void;

// Core Graphics CGEventTapLocation and CGEventField values.
const HID_EVENT_TAP: u32 = 0;
const EVENT_SOURCE_USER_DATA: u32 = 42;
const PRIVATE_SOURCE: i32 = -1;
const COMBINED_SESSION_STATE: i32 = 0;
const LEFT_MOUSE_BUTTON: u32 = 0;
const PIXEL_SCROLL_UNIT: u32 = 0;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct QuartzPoint {
    pub x: f64,
    pub y: f64,
}

type QuartzRef = *const c_void;
type OwnedQuartzRef = *mut c_void;
const SESSION_EVENT_TAP: u32 = 1;
const HEAD_INSERT_TAP: u32 = 0;
const LISTEN_ONLY_TAP: u32 = 1;
pub type TapCallback =
    unsafe extern "C" fn(OwnedQuartzRef, u32, OwnedQuartzRef, OwnedQuartzRef) -> OwnedQuartzRef;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
    fn CGWindowListCopyWindowInfo(options: u32, relative_window: u32) -> OwnedQuartzRef;
    fn CGEventSourceCreate(state: i32) -> OwnedQuartzRef;
    fn CGEventSourceSetLocalEventsSuppressionInterval(source: QuartzRef, seconds: f64);
    fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
    fn CGEventSourceKeyState(state: i32, key: u16) -> bool;
    fn CGEventCreate(source: QuartzRef) -> OwnedQuartzRef;
    fn CGEventGetLocation(event: QuartzRef) -> QuartzPoint;
    fn CGEventGetIntegerValueField(event: QuartzRef, field: u32) -> i64;
    fn CGEventCreateMouseEvent(
        source: QuartzRef,
        kind: u32,
        point: QuartzPoint,
        button: u32,
    ) -> OwnedQuartzRef;
    fn CGEventCreateKeyboardEvent(source: QuartzRef, key: u16, down: bool) -> OwnedQuartzRef;
    fn CGEventCreateScrollWheelEvent2(
        source: QuartzRef,
        unit: u32,
        count: u32,
        y: i32,
        x: i32,
        z: i32,
    ) -> OwnedQuartzRef;
    fn CGEventSetFlags(event: QuartzRef, flags: u64);
    fn CGEventKeyboardSetUnicodeString(event: QuartzRef, count: usize, text: *const u16);
    fn CGEventSetIntegerValueField(event: *const c_void, field: u32, value: i64);
    fn CGEventPost(tap: u32, event: *const c_void);
    fn CGEventTapCreate(
        location: u32,
        placement: u32,
        options: u32,
        events: u64,
        callback: TapCallback,
        context: OwnedQuartzRef,
    ) -> OwnedQuartzRef;
    fn CGEventTapEnable(tap: QuartzRef, enabled: bool);
    fn CGEventTapIsEnabled(tap: QuartzRef) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(value: QuartzRef);
    fn CFMachPortCreateRunLoopSource(
        allocator: QuartzRef,
        port: QuartzRef,
        order: isize,
    ) -> OwnedQuartzRef;
    fn CFMachPortInvalidate(port: QuartzRef);
    fn CFRunLoopGetCurrent() -> QuartzRef;
    fn CFRunLoopAddSource(run_loop: QuartzRef, source: QuartzRef, mode: QuartzRef);
    static kCFRunLoopCommonModes: QuartzRef;
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_quartz_listen_tap(
    mask: u64,
    callback: Option<TapCallback>,
    context: OwnedQuartzRef,
) -> OwnedQuartzRef {
    let Some(callback) = callback else {
        return std::ptr::null_mut();
    };
    unsafe {
        CGEventTapCreate(
            SESSION_EVENT_TAP,
            HEAD_INSERT_TAP,
            LISTEN_ONLY_TAP,
            mask,
            callback,
            context,
        )
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_quartz_attach_tap(tap: QuartzRef) -> bool {
    if tap.is_null() {
        return false;
    }
    let source = unsafe { CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0) };
    if source.is_null() {
        return false;
    }
    unsafe {
        CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopCommonModes);
        CFRelease(source);
        CGEventTapEnable(tap, true);
        CGEventTapIsEnabled(tap)
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_quartz_enable_tap(tap: QuartzRef) {
    if !tap.is_null() {
        unsafe { CGEventTapEnable(tap, true) };
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_quartz_tap_enabled(tap: QuartzRef) -> bool {
    !tap.is_null() && unsafe { CGEventTapIsEnabled(tap) }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_quartz_invalidate_tap(tap: QuartzRef) {
    if !tap.is_null() {
        unsafe { CFMachPortInvalidate(tap) };
    }
}

#[no_mangle]
pub extern "C" fn adl_mac_quartz_can_post() -> bool {
    unsafe { CGPreflightPostEventAccess() }
}

#[no_mangle]
pub extern "C" fn adl_mac_quartz_window_info(options: u32, relative_window: u32) -> OwnedQuartzRef {
    unsafe { CGWindowListCopyWindowInfo(options, relative_window) }
}

#[no_mangle]
pub extern "C" fn adl_mac_quartz_event_source() -> OwnedQuartzRef {
    let source = unsafe { CGEventSourceCreate(PRIVATE_SOURCE) };
    if !source.is_null() {
        unsafe { CGEventSourceSetLocalEventsSuppressionInterval(source, 0.0) };
    }
    source
}

#[no_mangle]
pub extern "C" fn adl_mac_quartz_button_down(button: u32) -> bool {
    unsafe { CGEventSourceButtonState(COMBINED_SESSION_STATE, button) }
}

#[no_mangle]
pub extern "C" fn adl_mac_quartz_key_down(key: u16) -> bool {
    unsafe { CGEventSourceKeyState(COMBINED_SESSION_STATE, key) }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_quartz_location(
    event: QuartzRef,
    position: *mut QuartzPoint,
) -> bool {
    if position.is_null() {
        return false;
    }
    if event.is_null() {
        let sample = unsafe { CGEventCreate(std::ptr::null()) };
        if sample.is_null() {
            return false;
        }
        unsafe {
            position.write(CGEventGetLocation(sample));
            CFRelease(sample);
        }
    } else {
        unsafe { position.write(CGEventGetLocation(event)) };
    }
    true
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_quartz_event_value(event: QuartzRef, field: u32) -> i64 {
    if event.is_null() {
        return 0;
    }
    unsafe { CGEventGetIntegerValueField(event, field) }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_quartz_mouse_event(
    source: QuartzRef,
    kind: u32,
    point: QuartzPoint,
) -> OwnedQuartzRef {
    if source.is_null() {
        return std::ptr::null_mut();
    }
    unsafe { CGEventCreateMouseEvent(source, kind, point, LEFT_MOUSE_BUTTON) }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_quartz_key_event(
    source: QuartzRef,
    key: u16,
    down: bool,
) -> OwnedQuartzRef {
    if source.is_null() {
        return std::ptr::null_mut();
    }
    unsafe { CGEventCreateKeyboardEvent(source, key, down) }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_quartz_scroll_event(
    source: QuartzRef,
    y: i32,
    x: i32,
) -> OwnedQuartzRef {
    if source.is_null() {
        return std::ptr::null_mut();
    }
    unsafe { CGEventCreateScrollWheelEvent2(source, PIXEL_SCROLL_UNIT, 2, y, x, 0) }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_quartz_event_flags(event: QuartzRef, flags: u64) {
    if !event.is_null() {
        unsafe { CGEventSetFlags(event, flags) };
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_quartz_event_unicode(
    event: QuartzRef,
    text: *const u16,
    count: usize,
) {
    if !event.is_null() && !text.is_null() {
        unsafe { CGEventKeyboardSetUnicodeString(event, count, text) };
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_post_tagged_input(event: *const c_void, tag: i64) -> bool {
    if event.is_null() || tag <= 0 {
        return false;
    }
    // The caller owns the physical input lease and has completed focus and
    // interference checks. The tag is attached before emission for the tap.
    unsafe {
        CGEventSetIntegerValueField(event, EVENT_SOURCE_USER_DATA, tag);
        CGEventPost(HID_EVENT_TAP, event);
    }
    true
}
