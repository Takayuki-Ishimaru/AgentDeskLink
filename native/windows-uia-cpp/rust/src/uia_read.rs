use crate::{uia_connection::ComRef, windows_com::Guid};
use std::{ffi::c_void, ptr, slice};

pub(crate) type Raw = *mut c_void;
pub(crate) type Out = *mut Raw;
type Method = unsafe extern "system" fn(Raw, Out) -> i32;
type ReadInt = unsafe extern "system" fn(Raw, *mut i32) -> i32;
type ReadText = unsafe extern "system" fn(Raw, *mut *mut u16) -> i32;

const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
const E_POINTER: i32 = 0x8000_4003_u32 as i32;

#[repr(C)]
pub(crate) struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
pub(crate) struct Automation {
    pub(crate) prefix: [usize; 3],
    pub(crate) compare_elements: unsafe extern "system" fn(Raw, Raw, Raw, *mut i32) -> i32,
    pub(crate) before_element_from_window: [usize; 2],
    pub(crate) get_element_from_window: unsafe extern "system" fn(Raw, Raw, Out) -> i32,
    pub(crate) get_element_from_point: unsafe extern "system" fn(Raw, Point, Out) -> i32,
    pub(crate) get_focused_element: Method,
    pub(crate) before_raw_view_walker: [usize; 7],
    pub(crate) get_raw_view_walker: Method,
}

#[repr(C)]
pub(crate) struct Element {
    pub(crate) prefix: [usize; 4],
    pub(crate) runtime_id: Method,
    pub(crate) before_get_current_pattern_as: [usize; 9],
    pub(crate) pattern_as: unsafe extern "system" fn(Raw, i32, *const Guid, Out) -> i32,
    pub(crate) cached_pattern_as: usize,
    pub(crate) pattern: unsafe extern "system" fn(Raw, i32, Out) -> i32,
    pub(crate) before_process_id: [usize; 3],
    pub(crate) process_id: ReadInt,
    pub(crate) control_type: ReadInt,
    pub(crate) localized_control_type: usize,
    pub(crate) name: ReadText,
    pub(crate) before_focus: [usize; 2],
    pub(crate) has_keyboard_focus: ReadInt,
    pub(crate) is_keyboard_focusable: usize,
    pub(crate) enabled: ReadInt,
    pub(crate) automation_id: ReadText,
    pub(crate) before_password: [usize; 5],
    pub(crate) password: ReadInt,
    pub(crate) before_offscreen: [usize; 2],
    pub(crate) offscreen: ReadInt,
    pub(crate) before_bounds: [usize; 4],
    pub(crate) bounds: unsafe extern "system" fn(Raw, *mut [i32; 4]) -> i32,
}

#[repr(C)]
struct Unknown {
    query_interface: unsafe extern "system" fn(Raw, *const Guid, Out) -> i32,
}

#[link(name = "oleaut32")]
extern "system" {
    fn SysStringLen(value: *mut u16) -> u32;
    fn SysFreeString(value: *mut u16);
    fn SafeArrayDestroy(array: Raw) -> i32;
}

pub(crate) struct RuntimeId(pub(crate) Raw);
impl Drop for RuntimeId {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { SafeArrayDestroy(self.0) };
        }
    }
}

struct StringValue(*mut u16);
impl Drop for StringValue {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { SysFreeString(self.0) };
        }
    }
}

pub(crate) enum IntProperty {
    ProcessId = 0,
    ControlType = 1,
    Enabled = 2,
}

pub(crate) unsafe fn read_int(element: Raw, property: IntProperty) -> Option<i32> {
    let mut value = 0;
    let result = unsafe { adl_uia_read_element_integer(element, property as u8, &mut value) };
    (result >= 0).then_some(value)
}

pub(crate) unsafe fn read_name<T>(
    element: Raw,
    limit: usize,
    inspect: impl FnOnce(&[u16]) -> T,
) -> Option<T> {
    let mut name = StringValue(ptr::null_mut());
    if unsafe { ((*vtable::<Element>(element)).name)(element, &mut name.0) } < 0 {
        return None;
    }
    let title = if name.0.is_null() {
        &[]
    } else {
        let length = unsafe { SysStringLen(name.0) } as usize;
        if length > limit {
            return None;
        }
        unsafe { slice::from_raw_parts(name.0, length) }
    };
    Some(inspect(title))
}

/// The caller identifies the exact COM interface and retains it during this call.
pub(crate) unsafe fn vtable<V>(object: Raw) -> *const V {
    unsafe { *object.cast::<*const V>() }
}

pub(crate) fn acquire(call: impl FnOnce(Out) -> i32) -> Result<Option<ComRef>, i32> {
    let mut object = ComRef(ptr::null_mut());
    let result = call(&mut object.0);
    if result < 0 {
        return Err(result);
    }
    Ok((!object.0.is_null()).then_some(object))
}

pub(crate) unsafe fn raw_view_walker(automation: Raw) -> Option<ComRef> {
    acquire(|out| unsafe {
        ((*vtable::<Automation>(automation)).get_raw_view_walker)(automation, out)
    })
    .ok()
    .flatten()
}

pub(crate) unsafe fn element_from_window(automation: Raw, window: Raw) -> Option<ComRef> {
    acquire(|out| unsafe {
        ((*vtable::<Automation>(automation)).get_element_from_window)(automation, window, out)
    })
    .ok()
    .flatten()
}

/// These acquisitions transfer one UIA reference on success.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_get_window_element(automation: Raw, window: Raw, output: &mut Raw) -> bool {
    *output = ptr::null_mut();
    if automation.is_null() || window.is_null() {
        return false;
    }
    let Some(element) = (unsafe { element_from_window(automation, window) }) else {
        return false;
    };
    *output = element.take();
    true
}

#[no_mangle]
pub unsafe extern "C" fn adl_uia_get_point_element(
    automation: Raw,
    x: i32,
    y: i32,
    output: &mut Raw,
) -> bool {
    *output = ptr::null_mut();
    if automation.is_null() {
        return false;
    }
    let result = acquire(|out| unsafe {
        ((*vtable::<Automation>(automation)).get_element_from_point)(
            automation,
            Point { x, y },
            out,
        )
    });
    let Ok(Some(element)) = result else {
        return false;
    };
    *output = element.take();
    true
}

#[no_mangle]
pub unsafe extern "C" fn adl_uia_compare_elements(
    automation: Raw,
    first: Raw,
    second: Raw,
    same: &mut i32,
) -> i32 {
    *same = 0;
    if automation.is_null() || first.is_null() || second.is_null() {
        return E_POINTER;
    }
    unsafe {
        ((*vtable::<Automation>(automation)).compare_elements)(automation, first, second, same)
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_uia_get_raw_tree_walker(automation: Raw, output: &mut Raw) -> bool {
    *output = ptr::null_mut();
    if automation.is_null() {
        return false;
    }
    let Some(walker) = (unsafe { raw_view_walker(automation) }) else {
        return false;
    };
    *output = walker.take();
    true
}

pub(crate) unsafe fn focused_element(automation: Raw) -> Option<ComRef> {
    acquire(|out| unsafe {
        ((*vtable::<Automation>(automation)).get_focused_element)(automation, out)
    })
    .ok()
    .flatten()
}

pub(crate) unsafe fn runtime_id(element: Raw) -> Result<RuntimeId, i32> {
    let mut id = RuntimeId(ptr::null_mut());
    let hr = unsafe { ((*vtable::<Element>(element)).runtime_id)(element, &mut id.0) };
    if hr < 0 {
        return Err(hr);
    }
    Ok(id)
}

pub(crate) unsafe fn legacy_pattern(element: Raw, pattern: i32, iid: &Guid) -> Option<ComRef> {
    let unknown =
        acquire(|out| unsafe { ((*vtable::<Element>(element)).pattern)(element, pattern, out) })
            .ok()
            .flatten()?;
    acquire(|out| unsafe { ((*vtable::<Unknown>(unknown.0)).query_interface)(unknown.0, iid, out) })
        .ok()
        .flatten()
}

pub(crate) unsafe fn typed_pattern(element: Raw, pattern: i32, iid: &Guid) -> Option<ComRef> {
    acquire(|out| unsafe { ((*vtable::<Element>(element)).pattern_as)(element, pattern, iid, out) })
        .ok()
        .flatten()
}

/// # Safety
/// A non-null element and the IID belong to this synchronous UIA request.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_get_pattern(
    element: Raw,
    pattern_id: i32,
    iid: &Guid,
    output: &mut Raw,
) -> bool {
    *output = ptr::null_mut();
    if element.is_null() {
        return false;
    }
    let Some(pattern) = (unsafe { legacy_pattern(element, pattern_id, iid) }) else {
        return false;
    };
    *output = pattern.take();
    true
}

#[no_mangle]
pub unsafe extern "C" fn adl_uia_get_focused_element(automation: Raw, output: &mut Raw) -> bool {
    *output = ptr::null_mut();
    if automation.is_null() {
        return false;
    }
    let Some(element) = (unsafe { focused_element(automation) }) else {
        return false;
    };
    *output = element.take();
    true
}

/// # Safety
/// A non-null element is a borrowed IUIAutomationElement on the calling COM apartment.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_read_element_integer(
    element: Raw,
    property: u8,
    out: &mut i32,
) -> i32 {
    if element.is_null() {
        return E_POINTER;
    }
    let methods = unsafe { vtable::<Element>(element) };
    let read = unsafe {
        match property {
            0 => (*methods).process_id,
            1 => (*methods).control_type,
            2 => (*methods).enabled,
            3 => (*methods).password,
            4 => (*methods).has_keyboard_focus,
            5 => (*methods).offscreen,
            _ => return E_INVALIDARG,
        }
    };
    unsafe { read(element, out) }
}

/// # Safety
/// The borrowed element and RECT output remain valid for this synchronous call.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_read_element_bounds(element: Raw, bounds: *mut [i32; 4]) -> i32 {
    if element.is_null() || bounds.is_null() {
        return E_POINTER;
    }
    unsafe { ((*vtable::<Element>(element)).bounds)(element, bounds) }
}

type TextSink = unsafe extern "C" fn(Raw, *mut u16) -> bool;

/// # Safety
/// A non-null element is a borrowed current-apartment IUIAutomationElement.
/// The callback does not keep or free the borrowed BSTR.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_read_element_text(
    element: Raw,
    property: u8,
    sink: TextSink,
    context: Raw,
) -> bool {
    if element.is_null() {
        return false;
    }
    let methods = unsafe { vtable::<Element>(element) };
    let read = unsafe {
        match property {
            0 => (*methods).name,
            1 => (*methods).automation_id,
            _ => return false,
        }
    };
    let mut text = StringValue(ptr::null_mut());
    let hr = unsafe { read(element, &mut text.0) };
    let received = unsafe { sink(context, text.0) };
    hr >= 0 && received
}
