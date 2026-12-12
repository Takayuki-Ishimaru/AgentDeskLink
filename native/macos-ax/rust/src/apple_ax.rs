use std::ffi::{c_float, c_long, c_uchar, c_ulong, c_void};

pub(crate) type CfRef = *const c_void;
type ObserverCallback = unsafe extern "C" fn(CfRef, CfRef, CfRef, *mut c_void);
const ILLEGAL_ARGUMENT: i32 = -25201;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXObserverCreate(pid: i32, callback: ObserverCallback, observer: *mut CfRef) -> i32;
    fn AXObserverGetRunLoopSource(observer: CfRef) -> CfRef;
    fn AXObserverAddNotification(
        observer: CfRef,
        element: CfRef,
        notification: CfRef,
        context: *mut c_void,
    ) -> i32;
    fn AXObserverRemoveNotification(observer: CfRef, element: CfRef, notification: CfRef) -> i32;
    pub(crate) fn AXUIElementCreateApplication(pid: i32) -> CfRef;
    pub(crate) fn AXUIElementGetTypeID() -> c_ulong;
    fn AXUIElementCopyAttributeValue(element: CfRef, key: CfRef, value: *mut CfRef) -> i32;
    fn AXUIElementGetAttributeValueCount(element: CfRef, key: CfRef, count: *mut c_long) -> i32;
    fn AXUIElementCopyAttributeValues(
        element: CfRef,
        key: CfRef,
        index: c_long,
        maximum: c_long,
        values: *mut CfRef,
    ) -> i32;
    fn AXUIElementGetPid(element: CfRef, pid: *mut i32) -> i32;
    fn AXUIElementIsAttributeSettable(element: CfRef, key: CfRef, settable: *mut c_uchar) -> i32;
    fn AXUIElementSetAttributeValue(element: CfRef, key: CfRef, value: CfRef) -> i32;
    fn AXUIElementPerformAction(element: CfRef, action: CfRef) -> i32;
    fn AXUIElementSetMessagingTimeout(element: CfRef, timeout: c_float) -> i32;
    fn AXUIElementCopyElementAtPosition(
        element: CfRef,
        x: c_float,
        y: c_float,
        value: *mut CfRef,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(value: CfRef);
    fn CFRunLoopGetMain() -> CfRef;
    fn CFRunLoopAddSource(run_loop: CfRef, source: CfRef, mode: CfRef);
    fn CFRunLoopRemoveSource(run_loop: CfRef, source: CfRef, mode: CfRef);
    static kCFRunLoopDefaultMode: CfRef;
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_ax_observer_new(
    pid: i32,
    callback: Option<ObserverCallback>,
) -> *mut c_void {
    let Some(callback) = callback else {
        return std::ptr::null_mut();
    };
    let mut observer: CfRef = std::ptr::null();
    let status = unsafe { AXObserverCreate(pid, callback, &mut observer) };
    if observer.is_null() {
        return std::ptr::null_mut();
    }
    if status != 0 {
        unsafe { CFRelease(observer) };
        return std::ptr::null_mut();
    }
    let source = unsafe { AXObserverGetRunLoopSource(observer) };
    if source.is_null() {
        unsafe { CFRelease(observer) };
        return std::ptr::null_mut();
    }
    unsafe { CFRunLoopAddSource(CFRunLoopGetMain(), source, kCFRunLoopDefaultMode) };
    observer.cast_mut()
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_ax_observer_detach(observer: CfRef) {
    if !observer.is_null() {
        let source = unsafe { AXObserverGetRunLoopSource(observer) };
        if !source.is_null() {
            unsafe { CFRunLoopRemoveSource(CFRunLoopGetMain(), source, kCFRunLoopDefaultMode) };
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_ax_observer_add(
    observer: CfRef,
    element: CfRef,
    notification: CfRef,
    context: *mut c_void,
) -> bool {
    if observer.is_null() || element.is_null() || notification.is_null() {
        return false;
    }
    unsafe { AXObserverAddNotification(observer, element, notification, context) == 0 }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_ax_observer_remove(
    observer: CfRef,
    element: CfRef,
    notification: CfRef,
) {
    if !observer.is_null() && !element.is_null() && !notification.is_null() {
        unsafe { AXObserverRemoveNotification(observer, element, notification) };
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_ax_copy_attribute(
    element: CfRef,
    key: CfRef,
    value: *mut CfRef,
) -> i32 {
    if element.is_null() || key.is_null() || value.is_null() {
        return ILLEGAL_ARGUMENT;
    }
    unsafe { AXUIElementCopyAttributeValue(element, key, value) }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_ax_attribute_count(
    element: CfRef,
    key: CfRef,
    count: *mut c_long,
) -> i32 {
    if element.is_null() || key.is_null() || count.is_null() {
        return ILLEGAL_ARGUMENT;
    }
    unsafe { AXUIElementGetAttributeValueCount(element, key, count) }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_ax_copy_attributes(
    element: CfRef,
    key: CfRef,
    index: c_long,
    maximum: c_long,
    values: *mut CfRef,
) -> i32 {
    if element.is_null() || key.is_null() || values.is_null() {
        return ILLEGAL_ARGUMENT;
    }
    unsafe { AXUIElementCopyAttributeValues(element, key, index, maximum, values) }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_ax_get_pid(element: CfRef, pid: *mut i32) -> i32 {
    if element.is_null() || pid.is_null() {
        return ILLEGAL_ARGUMENT;
    }
    unsafe { AXUIElementGetPid(element, pid) }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_ax_is_settable(
    element: CfRef,
    key: CfRef,
    result: *mut bool,
) -> i32 {
    if element.is_null() || key.is_null() || result.is_null() {
        return ILLEGAL_ARGUMENT;
    }
    let mut value = 0;
    let status = unsafe { AXUIElementIsAttributeSettable(element, key, &mut value) };
    if status == 0 {
        unsafe { result.write(value != 0) };
    }
    status
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_ax_set_attribute(element: CfRef, key: CfRef, value: CfRef) -> i32 {
    if element.is_null() || key.is_null() || value.is_null() {
        return ILLEGAL_ARGUMENT;
    }
    unsafe { AXUIElementSetAttributeValue(element, key, value) }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_ax_perform_action(element: CfRef, action: CfRef) -> i32 {
    if element.is_null() || action.is_null() {
        return ILLEGAL_ARGUMENT;
    }
    unsafe { AXUIElementPerformAction(element, action) }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_ax_messaging_timeout(element: CfRef, timeout: c_float) -> i32 {
    if element.is_null() {
        return ILLEGAL_ARGUMENT;
    }
    unsafe { AXUIElementSetMessagingTimeout(element, timeout) }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_ax_copy_at_position(
    element: CfRef,
    x: c_float,
    y: c_float,
    value: *mut CfRef,
) -> i32 {
    if element.is_null() || value.is_null() {
        return ILLEGAL_ARGUMENT;
    }
    unsafe { AXUIElementCopyElementAtPosition(element, x, y, value) }
}
