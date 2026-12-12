use crate::{
    uia_connection::ComRef,
    uia_read::{legacy_pattern, typed_pattern, vtable, Raw},
    windows_com::Guid,
};
use std::{ptr, slice};

type Method = unsafe extern "system" fn(Raw) -> i32;
type ReadInt = unsafe extern "system" fn(Raw, *mut i32) -> i32;
type LogicalMatch = unsafe extern "C" fn(Raw, *mut u16) -> bool;

const VALUE: (i32, Guid) = (
    10002,
    Guid::from_u128(0xa94cd8b1_0844_4cd6_9d2d_640537ab39e9),
);
const INVOKE: (i32, Guid) = (
    10000,
    Guid::from_u128(0xfb377fbe_8ea6_46d5_9c73_6499642d3059),
);
const TOGGLE: (i32, Guid) = (
    10015,
    Guid::from_u128(0x94cf8058_9b8d_4ab9_8bfd_4cd0a33c8c70),
);
const SELECT: (i32, Guid) = (
    10010,
    Guid::from_u128(0xa8efa66a_0fda_421a_9194_38021f3578ea),
);
const SCROLL: (i32, Guid) = (
    10004,
    Guid::from_u128(0x88f4d42a_e881_459d_a77c_73bbbb7e02dc),
);
const TOGGLE_INDETERMINATE: i32 = 2;
const SCROLL_NO_AMOUNT: i32 = 2;
const SCROLL_SMALL_DECREMENT: i32 = 1;
const SCROLL_SMALL_INCREMENT: i32 = 4;

#[repr(C)]
struct ValueVtable {
    unknown: [usize; 3],
    set_value: unsafe extern "system" fn(Raw, *const u16) -> i32,
    read_value: unsafe extern "system" fn(Raw, *mut *mut u16) -> i32,
    read_only: ReadInt,
}

#[repr(C)]
struct InvokeVtable {
    unknown: [usize; 3],
    invoke: Method,
}

#[repr(C)]
struct ToggleVtable {
    unknown: [usize; 3],
    toggle: Method,
    state: ReadInt,
}

#[repr(C)]
struct SelectVtable {
    unknown: [usize; 3],
    select: Method,
    add_remove: [usize; 2],
    selected: ReadInt,
}

#[repr(C)]
struct ScrollVtable {
    unknown: [usize; 3],
    scroll: unsafe extern "system" fn(Raw, i32, i32) -> i32,
}

#[link(name = "oleaut32")]
extern "system" {
    fn SysAllocStringLen(source: *const u16, units: u32) -> *mut u16;
    fn SysFreeString(value: *mut u16);
}

extern "system" {
    fn MultiByteToWideChar(
        code_page: u32,
        flags: u32,
        source: *const u8,
        bytes: i32,
        wide: *mut u16,
        capacity: i32,
    ) -> i32;
}

fn wide_value(bytes: &[u8]) -> Vec<u16> {
    const CP_UTF8: u32 = 65001;
    if bytes.is_empty() || bytes.contains(&0) {
        return Vec::new();
    }
    let Ok(length) = i32::try_from(bytes.len()) else {
        return Vec::new();
    };
    let size =
        unsafe { MultiByteToWideChar(CP_UTF8, 0, bytes.as_ptr(), length, ptr::null_mut(), 0) };
    if !(1..=4096).contains(&size) {
        return Vec::new();
    }
    let mut wide = vec![0; size as usize];
    if unsafe { MultiByteToWideChar(CP_UTF8, 0, bytes.as_ptr(), length, wide.as_mut_ptr(), size) }
        != size
    {
        return Vec::new();
    }
    wide
}

struct BString(*mut u16);
impl Drop for BString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { SysFreeString(self.0) };
        }
    }
}

#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PatternResult {
    Invalid,
    Filled,
    FillUnsupported,
    FillMutabilityUnknown,
    FillReadOnly,
    FillAllocation,
    FillFailed,
    FillReadbackFailed,
    Invoked,
    InvokeUnsupported,
    InvokeFailed,
    Toggled,
    ToggleUnsupported,
    ToggleStateUnknown,
    ToggleIndeterminate,
    ToggleAlreadyCorrect,
    ToggleFailed,
    ToggleReadbackUnknown,
    ToggleUnchanged,
    Selected,
    SelectUnsupported,
    SelectFailed,
    SelectReadbackFailed,
    Scrolled,
    ScrollUnsupported,
    ScrollFailed,
}

unsafe fn pattern(element: Raw, kind: &(i32, Guid)) -> Option<ComRef> {
    unsafe { legacy_pattern(element, kind.0, &kind.1) }
}

/// # Safety
/// A non-null element is a live IUIAutomationElement. The callback uses the
/// borrowed BSTR only during this synchronous call and never frees it.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_read_element_value(
    element: Raw,
    receive: LogicalMatch,
    context: Raw,
) -> bool {
    if element.is_null() {
        return false;
    }
    let Some(value) = (unsafe { typed_pattern(element, VALUE.0, &VALUE.1) }) else {
        return false;
    };
    let mut output = BString(ptr::null_mut());
    let hr = unsafe { ((*vtable::<ValueVtable>(value.0)).read_value)(value.0, &mut output.0) };
    hr >= 0 && !output.0.is_null() && unsafe { receive(context, output.0) }
}

unsafe fn fill(element: Raw, text: &[u8], verify: LogicalMatch, context: Raw) -> PatternResult {
    let Some(pattern) = (unsafe { pattern(element, &VALUE) }) else {
        return PatternResult::FillUnsupported;
    };
    let methods = unsafe { vtable::<ValueVtable>(pattern.0) };
    let mut readonly = 0;
    if unsafe { ((*methods).read_only)(pattern.0, &mut readonly) } < 0 {
        return PatternResult::FillMutabilityUnknown;
    }
    if readonly != 0 {
        return PatternResult::FillReadOnly;
    }
    let wide = wide_value(text);
    let source = if wide.is_empty() {
        &0_u16
    } else {
        wide.as_ptr()
    };
    let value = BString(unsafe { SysAllocStringLen(source, wide.len() as u32) });
    if value.0.is_null() {
        return PatternResult::FillAllocation;
    }
    let result = unsafe { ((*methods).set_value)(pattern.0, value.0) };
    drop(value);
    if result < 0 {
        return PatternResult::FillFailed;
    }
    let mut actual = BString(ptr::null_mut());
    let status = unsafe { ((*methods).read_value)(pattern.0, &mut actual.0) };
    let matches = unsafe { verify(context, actual.0) };
    if status < 0 || !matches {
        return PatternResult::FillReadbackFailed;
    }
    PatternResult::Filled
}

fn check(
    desired: bool,
    mut read: impl FnMut() -> Option<i32>,
    toggle: impl FnOnce() -> bool,
) -> PatternResult {
    let Some(state) = read() else {
        return PatternResult::ToggleStateUnknown;
    };
    let desired = i32::from(desired);
    if state == TOGGLE_INDETERMINATE {
        return PatternResult::ToggleIndeterminate;
    }
    if state == desired {
        return PatternResult::ToggleAlreadyCorrect;
    }
    if !toggle() {
        return PatternResult::ToggleFailed;
    }
    match read() {
        None => PatternResult::ToggleReadbackUnknown,
        Some(state) if state == desired => PatternResult::Toggled,
        Some(_) => PatternResult::ToggleUnchanged,
    }
}

unsafe fn toggle(element: Raw, desired: bool) -> PatternResult {
    let Some(pattern) = (unsafe { pattern(element, &TOGGLE) }) else {
        return PatternResult::ToggleUnsupported;
    };
    let methods = unsafe { vtable::<ToggleVtable>(pattern.0) };
    check(
        desired,
        || {
            let mut state = TOGGLE_INDETERMINATE;
            let result = unsafe { ((*methods).state)(pattern.0, &mut state) };
            (result >= 0).then_some(state)
        },
        || unsafe { ((*methods).toggle)(pattern.0) >= 0 },
    )
}

unsafe fn invoke(element: Raw) -> PatternResult {
    let Some(pattern) = (unsafe { pattern(element, &INVOKE) }) else {
        return PatternResult::InvokeUnsupported;
    };
    if unsafe { ((*vtable::<InvokeVtable>(pattern.0)).invoke)(pattern.0) } < 0 {
        return PatternResult::InvokeFailed;
    }
    PatternResult::Invoked
}

unsafe fn select(element: Raw) -> PatternResult {
    let Some(pattern) = (unsafe { pattern(element, &SELECT) }) else {
        return PatternResult::SelectUnsupported;
    };
    let methods = unsafe { vtable::<SelectVtable>(pattern.0) };
    if unsafe { ((*methods).select)(pattern.0) } < 0 {
        return PatternResult::SelectFailed;
    }
    let mut selected = 0;
    if unsafe { ((*methods).selected)(pattern.0, &mut selected) } < 0 || selected == 0 {
        return PatternResult::SelectReadbackFailed;
    }
    PatternResult::Selected
}

unsafe fn scroll(element: Raw, down: bool) -> PatternResult {
    let Some(pattern) = (unsafe { pattern(element, &SCROLL) }) else {
        return PatternResult::ScrollUnsupported;
    };
    let amount = if down {
        SCROLL_SMALL_INCREMENT
    } else {
        SCROLL_SMALL_DECREMENT
    };
    if unsafe { ((*vtable::<ScrollVtable>(pattern.0)).scroll)(pattern.0, SCROLL_NO_AMOUNT, amount) }
        < 0
    {
        return PatternResult::ScrollFailed;
    }
    PatternResult::Scrolled
}

/// Execute a pattern only after the caller has confirmed the live element,
/// identity, session, allowlist and safety policy on its current COM thread.
///
/// # Safety
/// A nonnull element must be a borrowed IUIAutomationElement on this COM
/// apartment. For fill, text denotes initialized UTF-8 bytes and the
/// callback may read the returned BSTR synchronously without freeing it.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_pattern_dispatch(
    element: Raw,
    operation: u8,
    option: bool,
    text: *const u8,
    length: usize,
    verify: LogicalMatch,
    context: Raw,
) -> PatternResult {
    if element.is_null() {
        return PatternResult::Invalid;
    }
    unsafe {
        match operation {
            1 if length == 0 => fill(element, &[], verify, context),
            1 if !text.is_null() && length <= isize::MAX as usize => fill(
                element,
                slice::from_raw_parts(text, length),
                verify,
                context,
            ),
            2 => invoke(element),
            3 => toggle(element, option),
            4 => select(element),
            5 => scroll(element, option),
            _ => PatternResult::Invalid,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_read_failures_and_noop_never_dispatch_toggle() {
        for (state, expected) in [
            (None, PatternResult::ToggleStateUnknown),
            (Some(1), PatternResult::ToggleAlreadyCorrect),
            (Some(2), PatternResult::ToggleIndeterminate),
        ] {
            assert_eq!(
                check(true, || state, || panic!("unexpected toggle")),
                expected
            );
        }
    }

    #[test]
    fn attempted_toggle_requires_a_matching_readback() {
        assert_eq!(
            check(true, || Some(0), || false),
            PatternResult::ToggleFailed
        );
        for (state, expected) in [
            (None, PatternResult::ToggleReadbackUnknown),
            (Some(0), PatternResult::ToggleUnchanged),
            (Some(1), PatternResult::Toggled),
        ] {
            let mut reads = [Some(0), state].into_iter();
            let mut toggles = 0;
            assert_eq!(
                check(
                    true,
                    || reads.next().unwrap(),
                    || {
                        toggles += 1;
                        true
                    }
                ),
                expected
            );
            assert_eq!(toggles, 1);
        }
    }
}
