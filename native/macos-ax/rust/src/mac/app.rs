//! `NSWorkspace` / `NSRunningApplication` / `NSURL` / `NSBundle` access.
//! These calls belong on the main thread.
use crate::apple_workspace::{
    adl_mac_appkit_frontmost_application, adl_mac_appkit_running_application,
    adl_mac_appkit_running_applications, adl_mac_appkit_terminate,
};
use crate::failure::{fail, Outcome};
use objc2::{
    msg_send,
    rc::{Allocated, Retained},
    runtime::{AnyClass, AnyObject},
};
use std::ffi::{c_char, CStr};

fn retained(raw: *mut std::ffi::c_void) -> Option<Retained<AnyObject>> {
    unsafe { Retained::from_raw(raw.cast::<AnyObject>()) }
}

/// UTF-8 contents of an `NSString`.
pub fn ns_string(object: &AnyObject) -> Option<String> {
    let raw: *const c_char = unsafe { msg_send![object, UTF8String] };
    if raw.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(raw) }.to_string_lossy().into_owned())
}

pub fn new_ns_string(text: &str) -> Option<Retained<AnyObject>> {
    let class = AnyClass::get(c"NSString")?;
    let bytes: *const u8 = text.as_ptr();
    let allocated: Allocated<AnyObject> = unsafe { msg_send![class, alloc] };
    // NSUTF8StringEncoding == 4
    unsafe { msg_send![allocated, initWithBytes: bytes, length: text.len(), encoding: 4_usize] }
}

/// A file URL for `path`.
pub fn file_url(path: &str) -> Option<Retained<AnyObject>> {
    let class = AnyClass::get(c"NSURL")?;
    let text = new_ns_string(path)?;
    unsafe { msg_send![class, fileURLWithPath: &*text] }
}

fn path_of(url: &AnyObject) -> Option<String> {
    let path: Option<Retained<AnyObject>> = unsafe { msg_send![url, path] };
    ns_string(path.as_deref()?)
}

fn resolved(url: &AnyObject) -> Option<Retained<AnyObject>> {
    unsafe { msg_send![url, URLByResolvingSymlinksInPath] }
}

/// `URL(fileURLWithPath:).resolvingSymlinksInPath().path`
pub fn resolve_path(path: &str) -> Option<String> {
    let url = file_url(path)?;
    let target = resolved(&url)?;
    path_of(&target)
}

/// `NSRunningApplication`.
#[derive(Clone)]
pub struct RunningApp(Retained<AnyObject>);

impl RunningApp {
    /// Retain a borrowed `NSRunningApplication` pointer.
    ///
    /// # Safety
    /// `pointer` must be null or a live Objective-C object.
    pub unsafe fn from_borrowed(pointer: *const std::ffi::c_void) -> Option<Self> {
        unsafe { Retained::retain(pointer.cast::<AnyObject>().cast_mut()) }.map(Self)
    }

    pub fn raw(&self) -> *const AnyObject {
        &*self.0
    }

    pub fn pid(&self) -> i32 {
        unsafe { msg_send![&*self.0, processIdentifier] }
    }

    pub fn is_terminated(&self) -> bool {
        let value: objc2::runtime::Bool = unsafe { msg_send![&*self.0, isTerminated] };
        value.as_bool()
    }

    pub fn bundle_identifier(&self) -> Option<String> {
        let value: Option<Retained<AnyObject>> = unsafe { msg_send![&*self.0, bundleIdentifier] };
        ns_string(value.as_deref()?)
    }

    /// `executableURL?.resolvingSymlinksInPath().path`
    pub fn executable_path(&self) -> Option<String> {
        let url: Option<Retained<AnyObject>> = unsafe { msg_send![&*self.0, executableURL] };
        let target = resolved(url.as_deref()?)?;
        path_of(&target)
    }

    pub fn has_executable_url(&self) -> bool {
        let url: Option<Retained<AnyObject>> = unsafe { msg_send![&*self.0, executableURL] };
        url.is_some()
    }

    /// `activationPolicy == .regular`
    pub fn is_regular(&self) -> bool {
        let policy: isize = unsafe { msg_send![&*self.0, activationPolicy] };
        policy == 0
    }

    pub fn terminate(&self) -> bool {
        unsafe { adl_mac_appkit_terminate(self.raw().cast()) }
    }
}

pub fn running_applications() -> Outcome<Vec<RunningApp>> {
    let array = retained(adl_mac_appkit_running_applications())
        .ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
    let count: usize = unsafe { msg_send![&*array, count] };
    let mut result = Vec::with_capacity(count);
    for index in 0..count {
        let item: Option<Retained<AnyObject>> =
            unsafe { msg_send![&*array, objectAtIndex: index] };
        result.push(RunningApp(item.ok_or(fail("E_BACKEND_UNAVAILABLE"))?));
    }
    Ok(result)
}

pub fn frontmost_application() -> Option<RunningApp> {
    retained(adl_mac_appkit_frontmost_application()).map(RunningApp)
}

pub fn application(pid: i32) -> Option<RunningApp> {
    retained(adl_mac_appkit_running_application(pid)).map(RunningApp)
}

/// `Bundle(url:)` identifier and resolved executable path for a bundle directory.
pub fn bundle_identity(bundle_path: &str) -> Option<(String, String)> {
    let class = AnyClass::get(c"NSBundle")?;
    let url = file_url(bundle_path)?;
    let bundle: Option<Retained<AnyObject>> = unsafe { msg_send![class, bundleWithURL: &*url] };
    let bundle = bundle?;
    let identifier: Option<Retained<AnyObject>> = unsafe { msg_send![&*bundle, bundleIdentifier] };
    let executable: Option<Retained<AnyObject>> = unsafe { msg_send![&*bundle, executableURL] };
    let target = resolved(executable.as_deref()?)?;
    Some((ns_string(identifier.as_deref()?)?, path_of(&target)?))
}
