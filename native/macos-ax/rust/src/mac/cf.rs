//! Owned CoreFoundation / Objective-C references and the scalar conversions
//! the helper needs (strings, numbers, arrays, dictionaries).
use std::collections::HashMap;
use std::ffi::{c_long, c_uchar, c_ulong, c_void};
use std::ptr::{self, NonNull};
use std::sync::{Mutex, OnceLock};

pub type CfRef = *const c_void;

const UTF8: u32 = 0x0800_0100;
const NUMBER_SINT64: c_long = 4;
const NUMBER_FLOAT32: c_long = 5;
const NUMBER_FLOAT64: c_long = 6;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CfRange {
    pub location: isize,
    pub length: isize,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRetain(value: CfRef) -> CfRef;
    fn CFRelease(value: CfRef);
    fn CFEqual(a: CfRef, b: CfRef) -> c_uchar;
    fn CFGetTypeID(value: CfRef) -> c_ulong;
    fn CFStringGetTypeID() -> c_ulong;
    fn CFNumberGetTypeID() -> c_ulong;
    fn CFBooleanGetTypeID() -> c_ulong;
    fn CFArrayGetTypeID() -> c_ulong;
    fn CFDictionaryGetTypeID() -> c_ulong;
    fn CFStringCreateWithBytes(
        allocator: CfRef,
        bytes: *const u8,
        length: isize,
        encoding: u32,
        external: c_uchar,
    ) -> CfRef;
    fn CFStringGetLength(string: CfRef) -> isize;
    fn CFStringGetCharacters(string: CfRef, range: CfRange, buffer: *mut u16);
    fn CFNumberIsFloatType(number: CfRef) -> c_uchar;
    fn CFNumberGetType(number: CfRef) -> c_long;
    fn CFNumberGetValue(number: CfRef, kind: c_long, storage: *mut c_void) -> c_uchar;
    fn CFBooleanGetValue(value: CfRef) -> c_uchar;
    fn CFArrayGetCount(array: CfRef) -> c_long;
    fn CFArrayGetValueAtIndex(array: CfRef, index: c_long) -> CfRef;
    fn CFDictionaryGetValue(dictionary: CfRef, key: CfRef) -> CfRef;
    static kCFBooleanTrue: CfRef;
}

/// An owned (retained) CoreFoundation or Objective-C object.
pub struct Cf(NonNull<c_void>);

// Retain and release are atomic and the objects handed around here are only
// compared or passed back to the system. Threads never share mutable state.
unsafe impl Send for Cf {}
unsafe impl Sync for Cf {}

impl Cf {
    /// Take ownership of a +1 reference (a Create/Copy result).
    ///
    /// # Safety
    /// `value` must be null or an owned CoreFoundation / Objective-C reference.
    pub unsafe fn from_owned(value: CfRef) -> Option<Self> {
        NonNull::new(value.cast_mut()).map(Self)
    }

    /// Retain a borrowed reference.
    ///
    /// # Safety
    /// `value` must be null or a live CoreFoundation / Objective-C reference.
    pub unsafe fn retain(value: CfRef) -> Option<Self> {
        if value.is_null() {
            return None;
        }
        unsafe { Self::from_owned(CFRetain(value)) }
    }

    pub fn as_ptr(&self) -> CfRef {
        self.0.as_ptr()
    }

    pub fn type_id(&self) -> usize {
        unsafe { CFGetTypeID(self.as_ptr()) as usize }
    }

    pub fn string(text: &str) -> Option<Self> {
        unsafe {
            Self::from_owned(CFStringCreateWithBytes(
                ptr::null(),
                text.as_ptr(),
                text.len() as isize,
                UTF8,
                0,
            ))
        }
    }

    pub fn true_value() -> Self {
        // A constant singleton; retaining keeps the ownership rules uniform.
        unsafe { Self::retain(kCFBooleanTrue).expect("kCFBooleanTrue") }
    }
}

impl Clone for Cf {
    fn clone(&self) -> Self {
        unsafe { Self::retain(self.as_ptr()).expect("retained reference") }
    }
}

impl PartialEq for Cf {
    fn eq(&self, other: &Self) -> bool {
        unsafe { CFEqual(self.as_ptr(), other.as_ptr()) != 0 }
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        unsafe { CFRelease(self.as_ptr()) };
    }
}

impl std::fmt::Debug for Cf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Cf({:p})", self.as_ptr())
    }
}

/// A process-lifetime CFString for a fixed attribute, action or key name.
pub fn name(text: &str) -> CfRef {
    static CACHE: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    let mut cache = CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap();
    if let Some(value) = cache.get(text) {
        return *value as CfRef;
    }
    let created = Cf::string(text).expect("CFString");
    let raw = created.as_ptr();
    // Names live for the whole process.
    std::mem::forget(created);
    cache.insert(text.to_owned(), raw as usize);
    raw
}

pub fn is_string(value: CfRef) -> bool {
    !value.is_null() && unsafe { CFGetTypeID(value) == CFStringGetTypeID() }
}

pub fn is_number(value: CfRef) -> bool {
    !value.is_null() && unsafe { CFGetTypeID(value) == CFNumberGetTypeID() }
}

pub fn is_boolean(value: CfRef) -> bool {
    !value.is_null() && unsafe { CFGetTypeID(value) == CFBooleanGetTypeID() }
}

pub fn is_array(value: CfRef) -> bool {
    !value.is_null() && unsafe { CFGetTypeID(value) == CFArrayGetTypeID() }
}

pub fn is_dictionary(value: CfRef) -> bool {
    !value.is_null() && unsafe { CFGetTypeID(value) == CFDictionaryGetTypeID() }
}

/// Contents of a CFString; unpaired surrogates become U+FFFD like Swift's `String(nsString)`.
pub fn string_value(value: CfRef) -> Option<String> {
    if !is_string(value) {
        return None;
    }
    let length = unsafe { CFStringGetLength(value) };
    if length <= 0 {
        return Some(String::new());
    }
    let mut units = vec![0_u16; length as usize];
    unsafe {
        CFStringGetCharacters(
            value,
            CfRange {
                location: 0,
                length,
            },
            units.as_mut_ptr(),
        );
    }
    Some(String::from_utf16_lossy(&units))
}

/// `CFBoolean` or `CFNumber` as the matching number kind.
pub fn number_value(value: CfRef) -> Option<crate::ax_decode::Num> {
    use crate::ax_decode::Num;
    if is_boolean(value) {
        return Some(Num::Bool(unsafe { CFBooleanGetValue(value) } != 0));
    }
    if !is_number(value) {
        return None;
    }
    if unsafe { CFNumberIsFloatType(value) } != 0 {
        // kCFNumberFloat32Type (5) and kCFNumberFloatType (12) print with %0.7g.
        if matches!(unsafe { CFNumberGetType(value) }, 5 | 12) {
            let mut number = 0.0_f32;
            let ok = unsafe { CFNumberGetValue(value, NUMBER_FLOAT32, ptr::from_mut(&mut number).cast()) };
            return (ok != 0).then_some(Num::Float32(number));
        }
        let mut number = 0.0_f64;
        let ok = unsafe { CFNumberGetValue(value, NUMBER_FLOAT64, ptr::from_mut(&mut number).cast()) };
        return (ok != 0).then_some(Num::Float(number));
    }
    let mut number = 0_i64;
    let ok = unsafe { CFNumberGetValue(value, NUMBER_SINT64, ptr::from_mut(&mut number).cast()) };
    (ok != 0).then_some(Num::Int(number))
}

pub fn array_len(array: CfRef) -> usize {
    if !is_array(array) {
        return 0;
    }
    unsafe { CFArrayGetCount(array) }.max(0) as usize
}

/// A borrowed array entry. Valid while `array` is alive.
pub fn array_item(array: CfRef, index: usize) -> CfRef {
    unsafe { CFArrayGetValueAtIndex(array, index as c_long) }
}

/// A borrowed dictionary value. Valid while `dictionary` is alive.
pub fn dictionary_item(dictionary: CfRef, key: CfRef) -> CfRef {
    if !is_dictionary(dictionary) || key.is_null() {
        return ptr::null();
    }
    unsafe { CFDictionaryGetValue(dictionary, key) }
}
