use crate::windows_com::{CoCreateInstance, Guid};
use std::{ffi::c_void, ptr};

type Interface = *mut c_void;
type HResult = i32;

#[repr(C)]
struct UnknownVtable {
    query_interface: unsafe extern "system" fn(Interface, *const Guid, *mut Interface) -> HResult,
    add_ref: unsafe extern "system" fn(Interface) -> u32,
    release: unsafe extern "system" fn(Interface) -> u32,
}

#[repr(C)]
struct AutomationVtable {
    unknown: UnknownVtable,
    // IUIAutomation's 55 methods follow the three IUnknown slots. The SDK
    // contract test checks these IUIAutomation2 offsets using its C vtable.
    automation: [usize; 55],
    get_auto_set_focus: unsafe extern "system" fn(Interface, *mut i32) -> HResult,
    put_auto_set_focus: unsafe extern "system" fn(Interface, i32) -> HResult,
}

unsafe fn unknown_vtable(interface: Interface) -> *const UnknownVtable {
    unsafe { *interface.cast::<*const UnknownVtable>() }
}

unsafe fn automation_vtable(interface: Interface) -> *const AutomationVtable {
    unsafe { *interface.cast::<*const AutomationVtable>() }
}

pub(crate) struct ComRef(pub(crate) Interface);

impl ComRef {
    pub(crate) fn take(mut self) -> Interface {
        std::mem::replace(&mut self.0, ptr::null_mut())
    }

    /// The original reference remains live on this COM apartment.
    pub(crate) unsafe fn retain(&self) -> Self {
        debug_assert!(!self.0.is_null());
        unsafe { ((*unknown_vtable(self.0)).add_ref)(self.0) };
        Self(self.0)
    }
}

impl Drop for ComRef {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { ((*unknown_vtable(self.0)).release)(self.0) };
        }
    }
}

#[repr(u32)]
#[derive(Debug, PartialEq, Eq)]
pub enum UiaInitStatus {
    Ok,
    AutomationUnavailable,
    InterfaceUnavailable,
    CannotDisableFocus,
    FocusUnverified,
}

unsafe fn verify_focus(interface: Interface) -> UiaInitStatus {
    let mut value = 1;
    let result =
        unsafe { ((*automation_vtable(interface)).get_auto_set_focus)(interface, &mut value) };
    if result >= 0 && value == 0 {
        UiaInitStatus::Ok
    } else {
        UiaInitStatus::FocusUnverified
    }
}

pub(crate) unsafe fn disable_auto_focus(interface: Interface) -> bool {
    (unsafe { ((*automation_vtable(interface)).put_auto_set_focus)(interface, 0) }) >= 0
}

unsafe fn initialize_focus(interface: Interface) -> UiaInitStatus {
    if !unsafe { disable_auto_focus(interface) } {
        return UiaInitStatus::CannotDisableFocus;
    }
    unsafe { verify_focus(interface) }
}

/// Create and verify the helper's IUIAutomation2 on its existing MTA thread.
/// An existing automation object is only reverified. A fresh object's two
/// retained references are transferred only when focus handling is disabled.
///
/// # Safety
/// GUID pointers must contain SDK GUIDs for CUIAutomation8, IUnknown and
/// IUIAutomation2. A nonnull current pointer must be a live IUIAutomation2
/// on the calling COM apartment. The two output pointers must be distinct.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_ensure_automation(
    clsid: *const Guid,
    unknown_iid: *const Guid,
    automation_iid: *const Guid,
    current: Interface,
    app_output: &mut Interface,
    automation_output: &mut Interface,
) -> UiaInitStatus {
    *app_output = ptr::null_mut();
    *automation_output = ptr::null_mut();
    if !current.is_null() {
        return unsafe { verify_focus(current) };
    }
    let mut app = ComRef(ptr::null_mut());
    const CLSCTX_INPROC_SERVER: u32 = 1;
    if unsafe {
        CoCreateInstance(
            clsid,
            ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            unknown_iid,
            &mut app.0,
        )
    } < 0
        || app.0.is_null()
    {
        return UiaInitStatus::AutomationUnavailable;
    }
    let mut automation = ComRef(ptr::null_mut());
    if unsafe {
        ((*unknown_vtable(app.0)).query_interface)(app.0, automation_iid, &mut automation.0)
    } < 0
        || automation.0.is_null()
    {
        return UiaInitStatus::InterfaceUnavailable;
    }
    let status = unsafe { initialize_focus(automation.0) };
    if status == UiaInitStatus::Ok {
        *automation_output = automation.take();
        *app_output = app.take();
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(C)]
    struct FakeAutomation {
        vtable: *const AutomationVtable,
        current: i32,
        get_result: HResult,
        put_result: HResult,
        honor_disable: bool,
        puts: usize,
    }

    unsafe extern "system" fn query(_: Interface, _: *const Guid, _: *mut Interface) -> HResult {
        -1
    }
    unsafe extern "system" fn count(_: Interface) -> u32 {
        1
    }
    unsafe extern "system" fn get(this: Interface, result: *mut i32) -> HResult {
        let fake = unsafe { &*this.cast::<FakeAutomation>() };
        unsafe { *result = fake.current };
        fake.get_result
    }
    unsafe extern "system" fn put(this: Interface, value: i32) -> HResult {
        let fake = unsafe { &mut *this.cast::<FakeAutomation>() };
        fake.puts += 1;
        if fake.honor_disable {
            fake.current = value;
        }
        fake.put_result
    }

    const TABLE: AutomationVtable = AutomationVtable {
        unknown: UnknownVtable {
            query_interface: query,
            add_ref: count,
            release: count,
        },
        automation: [0; 55],
        get_auto_set_focus: get,
        put_auto_set_focus: put,
    };

    #[test]
    fn must_disable_and_read_back_focus_before_accepting_the_provider() {
        let mut fake = FakeAutomation {
            vtable: &TABLE,
            current: 1,
            get_result: 0,
            put_result: 0,
            honor_disable: false,
            puts: 0,
        };
        let interface = (&mut fake as *mut FakeAutomation).cast();
        assert_eq!(
            unsafe { initialize_focus(interface) },
            UiaInitStatus::FocusUnverified
        );
        fake.put_result = -1;
        assert_eq!(
            unsafe { initialize_focus(interface) },
            UiaInitStatus::CannotDisableFocus
        );
        fake.put_result = 0;
        fake.honor_disable = true;
        assert_eq!(unsafe { initialize_focus(interface) }, UiaInitStatus::Ok);
        assert_eq!(fake.puts, 3);
        fake.get_result = -1;
        assert_eq!(
            unsafe { verify_focus(interface) },
            UiaInitStatus::FocusUnverified
        );
        fake.get_result = 0;
        assert_eq!(unsafe { verify_focus(interface) }, UiaInitStatus::Ok);
        assert_eq!(fake.puts, 3);
    }
}
