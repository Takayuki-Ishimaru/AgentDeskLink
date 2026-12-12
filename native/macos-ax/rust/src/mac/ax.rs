//! Safe wrappers for the Accessibility API. Every call belongs on the main
//! thread. Names are fixed attribute / action / notification strings.
use super::cf::{self, name, Cf, CfRange, CfRef};
use crate::apple_ax::{
    adl_mac_ax_attribute_count, adl_mac_ax_copy_at_position, adl_mac_ax_copy_attribute,
    adl_mac_ax_copy_attributes, adl_mac_ax_get_pid, adl_mac_ax_is_settable,
    adl_mac_ax_messaging_timeout, adl_mac_ax_observer_add, adl_mac_ax_observer_detach,
    adl_mac_ax_observer_new, adl_mac_ax_observer_remove, adl_mac_ax_perform_action,
    adl_mac_ax_set_attribute, AXUIElementCreateApplication, AXUIElementGetTypeID,
};
use crate::ax_decode::{bounded_string, decode_attribute, AttrValue, AxStatus, Num};
use crate::ax_quit::macos::{adl_mac_ax_copy_windows, adl_mac_ax_no_edited_documents, WindowListStatus};
use crate::failure::{fail, Outcome};
use std::ffi::{c_long, c_uchar, c_ulong, c_void};
use std::ptr;

pub type AxElement = Cf;
pub type Value = AttrValue<AxElement>;

// Attribute, action and notification names (AXAttributeConstants.h).
pub const ROLE: &str = "AXRole";
pub const SUBROLE: &str = "AXSubrole";
pub const IDENTIFIER: &str = "AXIdentifier";
pub const TITLE: &str = "AXTitle";
pub const DESCRIPTION: &str = "AXDescription";
pub const VALUE: &str = "AXValue";
pub const ENABLED: &str = "AXEnabled";
pub const SELECTED: &str = "AXSelected";
pub const MINIMIZED: &str = "AXMinimized";
pub const POSITION: &str = "AXPosition";
pub const SIZE: &str = "AXSize";
pub const CHILDREN: &str = "AXChildren";
pub const PARENT: &str = "AXParent";
pub const FOCUSED_UI_ELEMENT: &str = "AXFocusedUIElement";
pub const FOCUSED_WINDOW: &str = "AXFocusedWindow";
pub const SELECTED_TEXT_RANGE: &str = "AXSelectedTextRange";
pub const WINDOW_ROLE: &str = "AXWindow";
pub const BUTTON_ROLE: &str = "AXButton";
pub const GROUP_ROLE: &str = "AXGroup";
pub const STATIC_TEXT_ROLE: &str = "AXStaticText";
pub const TEXT_FIELD_ROLE: &str = "AXTextField";
pub const TEXT_AREA_ROLE: &str = "AXTextArea";
pub const SECURE_TEXT_FIELD_SUBROLE: &str = "AXSecureTextField";
pub const PRESS_ACTION: &str = "AXPress";
pub const INCREMENT_ACTION: &str = "AXIncrement";
pub const DECREMENT_ACTION: &str = "AXDecrement";
pub const UI_ELEMENT_DESTROYED: &str = "AXUIElementDestroyed";

const VALUE_CG_POINT: u32 = 1;
const VALUE_CG_SIZE: u32 = 2;
const VALUE_CF_RANGE: u32 = 4;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> c_uchar;
    fn AXUIElementCreateSystemWide() -> CfRef;
    fn AXUIElementCopyActionNames(element: CfRef, names: *mut CfRef) -> i32;
    fn AXValueGetTypeID() -> c_ulong;
    fn AXValueGetType(value: CfRef) -> u32;
    fn AXValueGetValue(value: CfRef, kind: u32, out: *mut c_void) -> c_uchar;
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawSize {
    width: f64,
    height: f64,
}

pub fn is_process_trusted() -> bool {
    unsafe { AXIsProcessTrusted() != 0 }
}

pub fn system_wide() -> AxElement {
    unsafe { Cf::from_owned(AXUIElementCreateSystemWide()).expect("system-wide element") }
}

pub fn application(pid: i32) -> AxElement {
    unsafe { Cf::from_owned(AXUIElementCreateApplication(pid)).expect("application element") }
}

/// Convert any CoreFoundation value into the platform-independent form.
pub fn value_of(value: &Cf) -> Value {
    let raw = value.as_ptr();
    if cf::is_string(raw) {
        return cf::string_value(raw).map_or(Value::Other, Value::Text);
    }
    if let Some(number) = cf::number_value(raw) {
        return Value::Number(number);
    }
    if value.type_id() == unsafe { AXUIElementGetTypeID() } as usize {
        return Value::Element(value.clone());
    }
    if value.type_id() == unsafe { AXValueGetTypeID() } as usize {
        match unsafe { AXValueGetType(raw) } {
            VALUE_CG_POINT => {
                let mut point = RawPoint::default();
                if unsafe { AXValueGetValue(raw, VALUE_CG_POINT, ptr::from_mut(&mut point).cast()) } != 0 {
                    return Value::Point { x: point.x, y: point.y };
                }
            }
            VALUE_CG_SIZE => {
                let mut size = RawSize::default();
                if unsafe { AXValueGetValue(raw, VALUE_CG_SIZE, ptr::from_mut(&mut size).cast()) } != 0 {
                    return Value::Size { width: size.width, height: size.height };
                }
            }
            VALUE_CF_RANGE => {
                let mut range = CfRange { location: 0, length: 0 };
                if unsafe { AXValueGetValue(raw, VALUE_CF_RANGE, ptr::from_mut(&mut range).cast()) } != 0 {
                    return Value::Range {
                        location: range.location as i64,
                        length: range.length as i64,
                    };
                }
            }
            _ => {}
        }
    }
    Value::Other
}

/// `AXUIElementCopyAttributeValue`: the raw status and, when produced, the value.
pub fn copy_attribute(element: &AxElement, key: &str) -> (AxStatus, Option<Value>) {
    let mut output: CfRef = ptr::null();
    let status = unsafe { adl_mac_ax_copy_attribute(element.as_ptr(), name(key), &mut output) };
    let value = unsafe { Cf::from_owned(output) }.map(|owned| value_of(&owned));
    (AxStatus::from_raw(status), value)
}

/// The copy of an attribute without conversion, for callers that retain it.
pub fn copy_attribute_raw(element: &AxElement, key: &str) -> (AxStatus, Option<Cf>) {
    let mut output: CfRef = ptr::null();
    let status = unsafe { adl_mac_ax_copy_attribute(element.as_ptr(), name(key), &mut output) };
    (AxStatus::from_raw(status), unsafe { Cf::from_owned(output) })
}

pub fn attribute_count(element: &AxElement, key: &str) -> (AxStatus, i64) {
    let mut count: c_long = 0;
    let status = unsafe { adl_mac_ax_attribute_count(element.as_ptr(), name(key), &mut count) };
    (AxStatus::from_raw(status), count as i64)
}

/// `AXUIElementCopyAttributeValues`. `None` for the array when it holds anything
/// other than AX elements.
pub fn copy_attributes(
    element: &AxElement,
    key: &str,
    index: i64,
    maximum: i64,
) -> (AxStatus, Option<Vec<AxElement>>) {
    let mut output: CfRef = ptr::null();
    let status = unsafe {
        adl_mac_ax_copy_attributes(
            element.as_ptr(),
            name(key),
            index as c_long,
            maximum as c_long,
            &mut output,
        )
    };
    let Some(array) = (unsafe { Cf::from_owned(output) }) else {
        return (AxStatus::from_raw(status), None);
    };
    (AxStatus::from_raw(status), elements_of(&array))
}

/// Every entry of a CFArray as an AX element, or `None` when any entry is not.
pub fn elements_of(array: &Cf) -> Option<Vec<AxElement>> {
    if !cf::is_array(array.as_ptr()) {
        return None;
    }
    let element_type = unsafe { AXUIElementGetTypeID() } as usize;
    let mut items = Vec::new();
    for index in 0..cf::array_len(array.as_ptr()) {
        let item = cf::array_item(array.as_ptr(), index);
        let owned = unsafe { Cf::retain(item) }?;
        if owned.type_id() != element_type {
            return None;
        }
        items.push(owned);
    }
    Some(items)
}

pub fn pid_of(element: &AxElement) -> (AxStatus, i32) {
    let mut pid = 0_i32;
    let status = unsafe { adl_mac_ax_get_pid(element.as_ptr(), &mut pid) };
    (AxStatus::from_raw(status), pid)
}

pub fn is_settable(element: &AxElement, key: &str) -> (AxStatus, bool) {
    let mut settable = false;
    let status = unsafe { adl_mac_ax_is_settable(element.as_ptr(), name(key), &mut settable) };
    (AxStatus::from_raw(status), settable)
}

pub fn set_attribute(element: &AxElement, key: &str, value: &Cf) -> AxStatus {
    AxStatus::from_raw(unsafe {
        adl_mac_ax_set_attribute(element.as_ptr(), name(key), value.as_ptr())
    })
}

pub fn set_string(element: &AxElement, key: &str, value: &str) -> AxStatus {
    match Cf::string(value) {
        Some(text) => set_attribute(element, key, &text),
        None => AxStatus::IllegalArgument,
    }
}

pub fn set_true(element: &AxElement, key: &str) -> AxStatus {
    set_attribute(element, key, &Cf::true_value())
}

pub fn perform_action(element: &AxElement, action: &str) -> AxStatus {
    AxStatus::from_raw(unsafe { adl_mac_ax_perform_action(element.as_ptr(), name(action)) })
}

pub fn set_messaging_timeout(element: &AxElement, seconds: f32) -> AxStatus {
    AxStatus::from_raw(unsafe { adl_mac_ax_messaging_timeout(element.as_ptr(), seconds) })
}

/// The advertised action names, when readable.
pub fn action_names(element: &AxElement) -> Option<Vec<String>> {
    let mut output: CfRef = ptr::null();
    if unsafe { AXUIElementCopyActionNames(element.as_ptr(), &mut output) } != 0 {
        return None;
    }
    let array = unsafe { Cf::from_owned(output) }?;
    if !cf::is_array(array.as_ptr()) {
        return None;
    }
    (0..cf::array_len(array.as_ptr()))
        .map(|index| cf::string_value(cf::array_item(array.as_ptr(), index)))
        .collect()
}

pub fn copy_at_position(element: &AxElement, x: f32, y: f32) -> (AxStatus, Option<AxElement>) {
    let mut output: CfRef = ptr::null();
    let status = unsafe { adl_mac_ax_copy_at_position(element.as_ptr(), x, y, &mut output) };
    (AxStatus::from_raw(status), unsafe { Cf::from_owned(output) })
}

/// Windows of an application. An error means missing or over the limit.
pub fn windows(pid: i32) -> Outcome<Vec<AxElement>> {
    let mut output: CfRef = ptr::null();
    match unsafe { adl_mac_ax_copy_windows(pid, &mut output) } {
        WindowListStatus::Limit => return Err(fail("E_RESOURCE_LIMIT")),
        WindowListStatus::Missing => return Err(fail("E_TARGET_NOT_FOUND")),
        WindowListStatus::Ready => {}
    }
    let Some(array) = (unsafe { Cf::from_owned(output) }) else {
        return Ok(Vec::new());
    };
    elements_of(&array).ok_or(fail("E_TARGET_NOT_FOUND"))
}

pub fn no_edited_documents(pid: i32) -> bool {
    adl_mac_ax_no_edited_documents(pid)
}

// ---- Checked readers (the helper's `checked`, `stringValue`, ...) ----

/// A required or optional attribute decoded under the status rules.
pub fn checked(element: &AxElement, key: &str, optional: bool) -> Outcome<Option<Value>> {
    let (status, value) = copy_attribute(element, key);
    decode_attribute(status, value, optional)
}

pub fn string_value(element: &AxElement, key: &str, cap: usize, optional: bool) -> Outcome<String> {
    bounded_string(checked(element, key, optional)?.as_ref(), cap)
}

pub fn numeric_value(element: &AxElement, key: &str, optional: bool) -> Outcome<Option<Num>> {
    match checked(element, key, optional)? {
        None => Ok(None),
        Some(Value::Number(number)) => Ok(Some(number)),
        Some(_) => Err(fail("E_TARGET_NOT_FOUND")),
    }
}

/// An element-valued attribute, `None` when the value is another kind.
pub fn element_of(value: Option<Value>) -> Option<AxElement> {
    value.and_then(Value::into_element)
}

/// Position and size of an element as a rectangle (x, y, width, height).
pub fn bounds(element: &AxElement) -> Outcome<(f64, f64, f64, f64)> {
    let position = copy_attribute(element, POSITION).1;
    let size = copy_attribute(element, SIZE).1;
    let (Some(Value::Point { x, y }), Some(Value::Size { width, height })) = (position, size) else {
        return Err(fail("E_TARGET_NOT_FOUND"));
    };
    if !(x.is_finite() && y.is_finite() && width.is_finite() && height.is_finite())
        || width < 0.0
        || height < 0.0
    {
        return Err(fail("E_TARGET_NOT_FOUND"));
    }
    Ok((x, y, width, height))
}

// ---- Observers ----

pub type ObserverCallback = unsafe extern "C" fn(CfRef, CfRef, CfRef, *mut c_void);

/// An `AXObserver` whose source is attached to the main run loop.
pub struct Observer(Cf);

impl Observer {
    pub fn new(pid: i32, callback: ObserverCallback) -> Option<Self> {
        let raw = unsafe { adl_mac_ax_observer_new(pid, Some(callback)) };
        unsafe { Cf::from_owned(raw.cast_const()) }.map(Self)
    }

    pub fn detach(&self) {
        unsafe { adl_mac_ax_observer_detach(self.0.as_ptr()) };
    }

    pub fn observe(&self, element: &AxElement, notification: &str, context: *mut c_void) -> bool {
        unsafe {
            adl_mac_ax_observer_add(self.0.as_ptr(), element.as_ptr(), name(notification), context)
        }
    }

    pub fn remove(&self, element: &AxElement, notification: &str) {
        unsafe {
            adl_mac_ax_observer_remove(self.0.as_ptr(), element.as_ptr(), name(notification));
        }
    }
}
