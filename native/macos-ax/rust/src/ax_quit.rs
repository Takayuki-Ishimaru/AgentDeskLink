use std::ffi::c_long;

const AX_ATTRIBUTE_UNSUPPORTED: i32 = -25205;
const AX_NO_VALUE: i32 = -25212;
const WINDOW_LIMIT: c_long = 32;

fn windows_are_unedited(
    count: c_long,
    mut read_edited: impl FnMut(c_long) -> Result<Option<bool>, i32>,
) -> bool {
    (0..=WINDOW_LIMIT).contains(&count)
        && (0..count).all(|index| {
            matches!(
                read_edited(index),
                Ok(Some(false)) | Err(AX_ATTRIBUTE_UNSUPPORTED | AX_NO_VALUE)
            )
        })
}

#[cfg(target_os = "macos")]
pub mod macos {
    use super::{c_long, windows_are_unedited, WINDOW_LIMIT};
    use crate::apple_ax::{adl_mac_ax_attribute_count, adl_mac_ax_copy_attributes};
    use crate::apple_ax::{
        adl_mac_ax_copy_attribute, AXUIElementCreateApplication, AXUIElementGetTypeID, CfRef,
    };
    use std::ffi::{c_char, c_uchar, c_ulong, c_void, CStr};
    use std::ptr;

    const AX_SUCCESS: i32 = 0;
    const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const CF_NUMBER_FLOAT64_TYPE: c_long = 6;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(value: CfRef);
        fn CFGetTypeID(value: CfRef) -> c_ulong;
        fn CFArrayGetTypeID() -> c_ulong;
        fn CFArrayGetCount(array: CfRef) -> c_long;
        fn CFArrayGetValueAtIndex(array: CfRef, index: c_long) -> CfRef;
        fn CFBooleanGetTypeID() -> c_ulong;
        fn CFBooleanGetValue(value: CfRef) -> c_uchar;
        fn CFNumberGetTypeID() -> c_ulong;
        fn CFNumberGetValue(value: CfRef, number_type: c_long, storage: *mut c_void) -> c_uchar;
        #[cfg(test)]
        fn CFRetain(value: CfRef) -> CfRef;
        #[cfg(test)]
        fn CFNumberCreate(allocator: CfRef, number_type: c_long, storage: *const c_void) -> CfRef;
        #[cfg(test)]
        static kCFBooleanFalse: CfRef;
        #[cfg(test)]
        static kCFBooleanTrue: CfRef;
        fn CFStringCreateWithCString(allocator: CfRef, text: *const c_char, encoding: u32)
            -> CfRef;
    }

    // Wrap only retained Create/Copy results. Array entries remain borrowed.
    struct OwnedCf(CfRef);

    impl OwnedCf {
        fn new(value: CfRef) -> Option<Self> {
            if value.is_null() {
                return None;
            }
            Some(Self(value))
        }

        fn string(text: &CStr) -> Option<Self> {
            Self::new(unsafe {
                CFStringCreateWithCString(ptr::null(), text.as_ptr(), CF_STRING_ENCODING_UTF8)
            })
        }
    }

    impl Drop for OwnedCf {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0) };
        }
    }

    fn copy_attribute(element: CfRef, attribute: &OwnedCf) -> Result<OwnedCf, i32> {
        let mut value = ptr::null();
        let status = unsafe { adl_mac_ax_copy_attribute(element, attribute.0, &mut value) };
        let value = OwnedCf::new(value);
        if status == AX_SUCCESS {
            value.ok_or(status)
        } else {
            Err(status)
        }
    }

    fn number_bool(value: &OwnedCf) -> Option<bool> {
        let type_id = unsafe { CFGetTypeID(value.0) };
        if type_id == unsafe { CFBooleanGetTypeID() } {
            return Some(unsafe { CFBooleanGetValue(value.0) } != 0);
        }
        if type_id != unsafe { CFNumberGetTypeID() } {
            return None;
        }
        // An NSNumber's boolValue treats both signed zeros as false and every
        // nonzero value as true. Losing precision cannot turn a CFNumber into zero.
        let mut number = 0.0_f64;
        let converted = unsafe {
            CFNumberGetValue(
                value.0,
                CF_NUMBER_FLOAT64_TYPE,
                ptr::from_mut(&mut number).cast(),
            )
        };
        (converted != 0).then_some(number != 0.0)
    }

    #[repr(C)]
    pub enum WindowListStatus {
        Ready = 0,
        Missing = 1,
        Limit = 2,
    }

    #[no_mangle]
    pub unsafe extern "C" fn adl_mac_ax_copy_windows(
        pid: i32,
        value: *mut CfRef,
    ) -> WindowListStatus {
        if pid <= 0 || value.is_null() {
            return WindowListStatus::Missing;
        }
        let (Some(application), Some(key)) = (
            OwnedCf::new(unsafe { AXUIElementCreateApplication(pid) }),
            OwnedCf::string(c"AXWindows"),
        ) else {
            return WindowListStatus::Missing;
        };
        let mut count = 0;
        if unsafe { adl_mac_ax_attribute_count(application.0, key.0, &mut count) } != AX_SUCCESS {
            return WindowListStatus::Missing;
        }
        if !(0..=WINDOW_LIMIT).contains(&count) {
            return WindowListStatus::Limit;
        }
        if count == 0 {
            unsafe { value.write(ptr::null()) };
            return WindowListStatus::Ready;
        }
        let mut windows = ptr::null();
        let status =
            unsafe { adl_mac_ax_copy_attributes(application.0, key.0, 0, count, &mut windows) };
        let windows = OwnedCf::new(windows);
        let Some(windows) = windows.filter(|windows| {
            status == AX_SUCCESS
                && unsafe {
                    CFGetTypeID(windows.0) == CFArrayGetTypeID()
                        && CFArrayGetCount(windows.0) == count
                }
        }) else {
            return WindowListStatus::Missing;
        };
        let window_type = unsafe { AXUIElementGetTypeID() };
        for index in 0..count {
            let item = unsafe { CFArrayGetValueAtIndex(windows.0, index) };
            if item.is_null() || unsafe { CFGetTypeID(item) } != window_type {
                return WindowListStatus::Missing;
            }
        }
        unsafe { value.write(windows.0) };
        std::mem::forget(windows);
        WindowListStatus::Ready
    }

    #[no_mangle]
    pub extern "C" fn adl_mac_ax_no_edited_documents(pid: i32) -> bool {
        let Some(application) = OwnedCf::new(unsafe { AXUIElementCreateApplication(pid) }) else {
            return false;
        };
        let (Some(windows_key), Some(edited_key)) =
            (OwnedCf::string(c"AXWindows"), OwnedCf::string(c"AXEdited"))
        else {
            return false;
        };
        let Ok(windows) = copy_attribute(application.0, &windows_key) else {
            return false;
        };
        if unsafe { CFGetTypeID(windows.0) != CFArrayGetTypeID() } {
            return false;
        }
        let count = unsafe { CFArrayGetCount(windows.0) };
        windows_are_unedited(count, |index| {
            let window = unsafe { CFArrayGetValueAtIndex(windows.0, index) };
            if window.is_null() || unsafe { CFGetTypeID(window) != AXUIElementGetTypeID() } {
                return Ok(None);
            }
            copy_attribute(window, &edited_key).map(|value| number_bool(&value))
        })
    }

    #[test]
    fn edited_read_accepts_real_corefoundation_booleans_and_numeric_zero() {
        for (value, expected) in unsafe { [(kCFBooleanFalse, false), (kCFBooleanTrue, true)] } {
            let owned = OwnedCf::new(unsafe { CFRetain(value) }).unwrap();
            assert_eq!(number_bool(&owned), Some(expected));
        }
        for number in [0.0_f64, -0.0, 0.25, f64::MIN_POSITIVE, -1.0] {
            let owned = OwnedCf::new(unsafe {
                CFNumberCreate(
                    ptr::null(),
                    CF_NUMBER_FLOAT64_TYPE,
                    ptr::from_ref(&number).cast(),
                )
            })
            .unwrap();
            assert_eq!(number_bool(&owned), Some(number != 0.0));
        }
        assert_eq!(number_bool(&OwnedCf::string(c"0").unwrap()), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_false_or_explicitly_absent_edited_attributes_allow_quit() {
        for (read, allowed) in [
            (Ok(Some(false)), true),
            (Err(AX_ATTRIBUTE_UNSUPPORTED), true),
            (Err(AX_NO_VALUE), true),
            (Ok(Some(true)), false),
            (Ok(None), false),
            (Err(0), false),
            (Err(-25204), false),
        ] {
            assert_eq!(windows_are_unedited(1, |_| read), allowed, "{read:?}");
        }
    }

    #[test]
    fn bounds_window_reads_and_stops_at_the_first_unsafe_window() {
        for count in [-1, 0, WINDOW_LIMIT + 1] {
            assert_eq!(
                windows_are_unedited(count, |_| panic!("read a window")),
                count == 0
            );
        }
        let mut indexes = Vec::new();
        assert!(windows_are_unedited(WINDOW_LIMIT, |index| {
            indexes.push(index);
            Ok(Some(false))
        }));
        assert_eq!(indexes, (0..WINDOW_LIMIT).collect::<Vec<_>>());
        assert!(!windows_are_unedited(WINDOW_LIMIT, |index| match index {
            0 => Err(AX_NO_VALUE),
            1 => Ok(Some(true)),
            _ => panic!("read after an edited window"),
        }));
    }
}
