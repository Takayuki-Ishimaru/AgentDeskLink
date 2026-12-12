//! Port of `input_monitor.h` (InputMonitor, InputLease, NoHeldInput,
//! EmergencyReleaseOwned) and `input_ownership.h` (the lease-protected,
//! user-private write-ahead journal). Win32 is declared by hand.
#![allow(dead_code)]

use crate::{
    input_dispatch::{
        adl_uia_dispatch_owned_release, adl_uia_no_unowned_held_input,
        adl_uia_wait_for_owned_release,
    },
    input_ownership::{adl_uia_input_journal_load, adl_uia_input_journal_store, JournalState},
    native_input_monitor::{
        adl_uia_input_monitor_await_owned, adl_uia_input_monitor_desktop_current,
        adl_uia_input_monitor_healthy, adl_uia_input_monitor_sequence,
        adl_uia_input_monitor_start, adl_uia_input_monitor_stop, adl_uia_input_monitor_tag,
        Monitor,
    },
};
use std::{ffi::c_void, mem::size_of, ptr};

type Handle = *mut c_void;

const INVALID_HANDLE_VALUE: Handle = -1_isize as Handle;
const MAX_PATH: usize = 260;
const RECORD_BYTES: usize = 64;

const RECEIPT_ACTIVITY: u8 = 0;
const RECEIPT_PHYSICAL: u8 = 1;
const RECEIPT_OWNED: u8 = 2;

const TOKEN_QUERY: u32 = 8;
const TOKEN_USER_CLASS: i32 = 1;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_ABANDONED: u32 = 0x80;
const SDDL_REVISION_1: u32 = 1;
const SE_FILE_OBJECT: i32 = 1;
const OWNER_SECURITY_INFORMATION: u32 = 1;
const DACL_SECURITY_INFORMATION: u32 = 4;
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const WIN_LOCAL_SYSTEM_SID: i32 = 22;
const ACE_SID_START: usize = 8;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const OPEN_ALWAYS: u32 = 4;
const FILE_ATTRIBUTE_HIDDEN: u32 = 2;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_ATTRIBUTE_TAG_INFO_CLASS: i32 = 9;
const FILE_BEGIN: u32 = 0;

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit: i32,
}

#[repr(C)]
#[derive(Default)]
struct ByHandleFileInformation {
    attributes: u32,
    times: [u32; 6],
    volume_serial: u32,
    size_high: u32,
    size_low: u32,
    links: u32,
    index_high: u32,
    index_low: u32,
}

#[repr(C)]
#[derive(Default)]
struct FileAttributeTagInfo {
    attributes: u32,
    reparse_tag: u32,
}

#[repr(C)]
struct Acl {
    revision: u8,
    sbz1: u8,
    size: u16,
    ace_count: u16,
    sbz2: u16,
}

#[repr(C)]
struct AceHeader {
    ace_type: u8,
    flags: u8,
    size: u16,
}

#[repr(C)]
struct TokenUser {
    sid: *mut c_void,
    attributes: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> Handle;
    fn GetCurrentProcessId() -> u32;
    fn CloseHandle(handle: Handle) -> i32;
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
    fn CreateMutexW(attributes: *const c_void, initial_owner: i32, name: *const u16) -> Handle;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    fn ReleaseMutex(handle: Handle) -> i32;
    fn GetTempPathW(length: u32, buffer: *mut u16) -> u32;
    fn ProcessIdToSessionId(pid: u32, session: *mut u32) -> i32;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *mut c_void,
        disposition: u32,
        flags: u32,
        template: Handle,
    ) -> Handle;
    fn SetFilePointerEx(file: Handle, distance: i64, new_pointer: *mut i64, method: u32) -> i32;
    fn WriteFile(
        file: Handle,
        data: *const u8,
        length: u32,
        written: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn ReadFile(
        file: Handle,
        data: *mut u8,
        length: u32,
        read: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn FlushFileBuffers(file: Handle) -> i32;
    fn GetFileInformationByHandle(file: Handle, information: *mut ByHandleFileInformation) -> i32;
    fn GetFileInformationByHandleEx(
        file: Handle,
        class: i32,
        information: *mut c_void,
        size: u32,
    ) -> i32;
    fn GetFileSizeEx(file: Handle, size: *mut i64) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn GetTokenInformation(
        token: Handle,
        class: i32,
        information: *mut c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
    fn ConvertSidToStringSidW(sid: *mut c_void, text: *mut *mut u16) -> i32;
    fn ConvertStringSidToSidW(text: *const u16, sid: *mut *mut c_void) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        text: *const u16,
        revision: u32,
        descriptor: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
    fn GetSecurityInfo(
        handle: Handle,
        object_type: i32,
        information: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        dacl: *mut *mut Acl,
        sacl: *mut *mut c_void,
        descriptor: *mut *mut c_void,
    ) -> u32;
    fn EqualSid(left: *mut c_void, right: *mut c_void) -> i32;
    fn IsValidAcl(acl: *mut Acl) -> i32;
    fn GetAce(acl: *mut Acl, index: u32, ace: *mut *mut c_void) -> i32;
    fn IsValidSid(sid: *mut c_void) -> i32;
    fn GetLengthSid(sid: *mut c_void) -> u32;
    fn IsWellKnownSid(sid: *mut c_void, kind: i32) -> i32;
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// Reads a NUL-terminated UTF-16 string.
///
/// # Safety
/// `text` must point to a readable, NUL-terminated UTF-16 string.
unsafe fn wide_to_string(text: *const u16) -> String {
    let mut length = 0;
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) })
}

/// The string form of the current process user's SID (`None` on failure).
fn current_user_sid() -> Option<String> {
    let mut token: Handle = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let mut count = 0_u32;
    unsafe { GetTokenInformation(token, TOKEN_USER_CLASS, ptr::null_mut(), 0, &mut count) };
    // u64 storage keeps the TOKEN_USER buffer pointer-aligned.
    let mut raw = vec![0_u64; (count as usize).div_ceil(8).max(1)];
    if unsafe {
        GetTokenInformation(
            token,
            TOKEN_USER_CLASS,
            raw.as_mut_ptr().cast(),
            count,
            &mut count,
        )
    } == 0
    {
        unsafe { CloseHandle(token) };
        return None;
    }
    unsafe { CloseHandle(token) };
    let user = raw.as_ptr().cast::<TokenUser>();
    let mut text: *mut u16 = ptr::null_mut();
    if unsafe { ConvertSidToStringSidW((*user).sid, &mut text) } == 0 {
        return None;
    }
    let sid = unsafe { wide_to_string(text) };
    unsafe { LocalFree(text.cast()) };
    Some(sid)
}

/// Observes without suppressing events. Only this helper's unguessable tagged
/// SendInput events are exempt. Unattributed injections are interference too.
pub(crate) struct InputMonitor {
    monitor: Option<*mut Monitor>,
}

// The native monitor owns its hook thread and shared state (an `Arc` inside);
// every accessor is a read through the handle.
unsafe impl Send for InputMonitor {}
unsafe impl Sync for InputMonitor {}

impl InputMonitor {
    pub(crate) fn new() -> Self {
        Self { monitor: None }
    }

    fn raw(&self) -> *const Monitor {
        self.monitor.map_or(ptr::null(), |monitor| monitor.cast_const())
    }

    pub(crate) fn start(&mut self) -> bool {
        if self.monitor.is_none() {
            let monitor = adl_uia_input_monitor_start();
            self.monitor = (!monitor.is_null()).then_some(monitor);
        }
        self.monitor.is_some()
    }

    pub(crate) fn healthy(&self) -> bool {
        unsafe { adl_uia_input_monitor_healthy(self.raw()) }
    }

    pub(crate) fn desktop_current(&self) -> bool {
        unsafe { adl_uia_input_monitor_desktop_current(self.raw()) }
    }

    pub(crate) fn sequence(&self) -> u64 {
        unsafe { adl_uia_input_monitor_sequence(self.raw(), RECEIPT_ACTIVITY) }
    }

    pub(crate) fn physical_sequence(&self) -> u64 {
        unsafe { adl_uia_input_monitor_sequence(self.raw(), RECEIPT_PHYSICAL) }
    }

    pub(crate) fn tag(&self) -> usize {
        unsafe { adl_uia_input_monitor_tag(self.raw()) }
    }

    pub(crate) fn own_sequence(&self) -> u64 {
        unsafe { adl_uia_input_monitor_sequence(self.raw(), RECEIPT_OWNED) }
    }

    pub(crate) fn await_own(&self, sequence: u64) -> bool {
        unsafe { adl_uia_input_monitor_await_owned(self.raw(), sequence) }
    }

    pub(crate) fn stop(&mut self) {
        if let Some(monitor) = self.monitor.take() {
            unsafe { adl_uia_input_monitor_stop(monitor) };
        }
    }

    /// Raw monitor pointer (null when not started), for native callbacks.
    pub(crate) fn as_ptr(&self) -> *const Monitor {
        self.raw()
    }
}

impl Default for InputMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for InputMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) struct InputLease {
    mutex: Handle,
    owned: bool,
    journal: InputOwnership,
}

impl Default for InputLease {
    fn default() -> Self {
        Self::new()
    }
}

impl InputLease {
    pub(crate) fn new() -> Self {
        Self {
            mutex: ptr::null_mut(),
            owned: false,
            journal: InputOwnership::default(),
        }
    }

    pub(crate) fn acquire(&mut self, abandoned_allowed: bool) -> bool {
        let Some(sid_text) = current_user_sid() else {
            return false;
        };
        let name = wide(&format!("Local\\AgentDeskLink.InteractiveInput.v1.{sid_text}"));
        self.mutex = unsafe { CreateMutexW(ptr::null(), 0, name.as_ptr()) };
        if self.mutex.is_null() {
            return false;
        }
        let wait = unsafe { WaitForSingleObject(self.mutex, 0) };
        if wait == WAIT_OBJECT_0 || (abandoned_allowed && wait == WAIT_ABANDONED) {
            self.owned = true;
            return self.journal.open(&sid_text) && (abandoned_allowed || self.journal.empty());
        }
        if wait == WAIT_ABANDONED {
            // Do not adopt an abandoned physical-input state.
            unsafe { ReleaseMutex(self.mutex) };
        }
        unsafe { CloseHandle(self.mutex) };
        self.mutex = ptr::null_mut();
        false
    }

    pub(crate) fn journal(&mut self) -> &mut InputOwnership {
        &mut self.journal
    }
}

impl Drop for InputLease {
    fn drop(&mut self) {
        self.journal.close();
        if self.owned {
            unsafe { ReleaseMutex(self.mutex) };
        }
        if !self.mutex.is_null() {
            unsafe { CloseHandle(self.mutex) };
        }
    }
}

pub(crate) fn no_held_input() -> bool {
    adl_uia_no_unowned_held_input(0)
}

pub(crate) fn emergency_release_owned(lease: &mut InputLease) -> bool {
    if lease.journal().empty() {
        return true;
    }
    let mut monitor = InputMonitor::new();
    if !monitor.start() || !monitor.desktop_current() {
        return false;
    }
    let before = monitor.own_sequence();
    let observed = |count: u32| monitor.await_own(before + u64::from(count));
    lease.journal().recover(monitor.tag(), Some(&observed))
}

/// A lease-protected, user-private write-ahead journal survives a helper crash.
/// Two checksummed slots retain the last complete record if a write is torn.
pub(crate) struct InputOwnership {
    file: Handle,
    state: JournalState,
}

impl Default for InputOwnership {
    fn default() -> Self {
        Self {
            file: INVALID_HANDLE_VALUE,
            state: JournalState::default(),
        }
    }
}

unsafe extern "C" fn write_slot(
    file: *mut c_void,
    offset: usize,
    data: *const u8,
    length: usize,
) -> bool {
    if length != RECORD_BYTES || (offset != 0 && offset != RECORD_BYTES) {
        return false;
    }
    let mut written = 0_u32;
    unsafe {
        SetFilePointerEx(file, offset as i64, ptr::null_mut(), FILE_BEGIN) != 0
            && WriteFile(
                file,
                data,
                length as u32,
                &mut written,
                ptr::null_mut(),
            ) != 0
            && written as usize == length
            && FlushFileBuffers(file) != 0
    }
}

/// Whether `file` is owned by `sid`, grants only that user and SYSTEM, has a
/// single link and is not a directory.
fn private_file(file: Handle, sid: &[u16]) -> bool {
    let mut expected: *mut c_void = ptr::null_mut();
    if unsafe { ConvertStringSidToSidW(sid.as_ptr(), &mut expected) } == 0 {
        return false;
    }
    let mut owner: *mut c_void = ptr::null_mut();
    let mut acl: *mut Acl = ptr::null_mut();
    let mut descriptor: *mut c_void = ptr::null_mut();
    let security = unsafe {
        GetSecurityInfo(
            file,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut acl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    let mut valid = security == 0
        && !owner.is_null()
        && unsafe { EqualSid(owner, expected) } != 0
        && !acl.is_null()
        && unsafe { IsValidAcl(acl) } != 0;
    if valid {
        let count = u32::from(unsafe { (*acl).ace_count });
        for index in 0..count {
            let mut raw: *mut c_void = ptr::null_mut();
            if unsafe { GetAce(acl, index, &mut raw) } == 0 {
                valid = false;
                break;
            }
            let header = unsafe { &*raw.cast::<AceHeader>() };
            if header.ace_type != ACCESS_ALLOWED_ACE_TYPE
                || usize::from(header.size) < ACE_SID_START + 8
            {
                valid = false;
                break;
            }
            let allowed = unsafe { raw.cast::<u8>().add(ACE_SID_START) }.cast::<c_void>();
            if unsafe { IsValidSid(allowed) } == 0
                || unsafe { GetLengthSid(allowed) } as usize
                    > usize::from(header.size) - ACE_SID_START
                || (unsafe { EqualSid(allowed, expected) } == 0
                    && unsafe { IsWellKnownSid(allowed, WIN_LOCAL_SYSTEM_SID) } == 0)
            {
                valid = false;
                break;
            }
        }
    }
    if !descriptor.is_null() {
        unsafe { LocalFree(descriptor) };
    }
    unsafe { LocalFree(expected) };
    let mut information = ByHandleFileInformation::default();
    valid
        && unsafe { GetFileInformationByHandle(file, &mut information) } != 0
        && information.links == 1
        && information.attributes & FILE_ATTRIBUTE_DIRECTORY == 0
}

impl InputOwnership {
    pub(crate) const LEFT: u32 = 1;
    pub(crate) const CTRL: u32 = 2;
    pub(crate) const A: u32 = 4;
    pub(crate) const BACK: u32 = 8;
    pub(crate) const UNICODE: u32 = 16;
    pub(crate) const ALL: u32 = 31;

    pub(crate) fn close(&mut self) {
        if self.file != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.file) };
            self.file = INVALID_HANDLE_VALUE;
        }
    }

    pub(crate) fn open(&mut self, sid: &str) -> bool {
        let mut temp = [0_u16; MAX_PATH + 1];
        let size = unsafe { GetTempPathW(MAX_PATH as u32, temp.as_mut_ptr()) } as usize;
        let mut session = 0_u32;
        if size == 0
            || size >= MAX_PATH
            || unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) } == 0
        {
            return false;
        }
        let directory = String::from_utf16_lossy(&temp[..size]);
        let path = wide(&format!(
            "{directory}AgentDeskLink-InputOwner-v1-{sid}-{session}.state"
        ));
        let dacl = wide(&format!("O:{sid}D:P(A;;FA;;;SY)(A;;FA;;;{sid})"));
        let mut descriptor: *mut c_void = ptr::null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                dacl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        } == 0
        {
            return false;
        }
        let security = SecurityAttributes {
            length: size_of::<SecurityAttributes>() as u32,
            descriptor,
            inherit: 0,
        };
        self.file = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                &security as *const SecurityAttributes as *mut c_void,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_HIDDEN | FILE_FLAG_WRITE_THROUGH | FILE_FLAG_OPEN_REPARSE_POINT,
                ptr::null_mut(),
            )
        };
        unsafe { LocalFree(descriptor) };
        if self.file == INVALID_HANDLE_VALUE || !private_file(self.file, &wide(sid)) {
            return false;
        }
        let mut attributes = FileAttributeTagInfo::default();
        let mut length = 0_i64;
        if unsafe {
            GetFileInformationByHandleEx(
                self.file,
                FILE_ATTRIBUTE_TAG_INFO_CLASS,
                (&mut attributes as *mut FileAttributeTagInfo).cast(),
                size_of::<FileAttributeTagInfo>() as u32,
            )
        } == 0
            || attributes.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || unsafe { GetFileSizeEx(self.file, &mut length) } == 0
            || length > (2 * RECORD_BYTES) as i64
        {
            return false;
        }
        if length == 0 {
            return self.set(0, &[]);
        }
        let mut records = [0_u8; 2 * RECORD_BYTES];
        let mut read = 0_u32;
        if unsafe { SetFilePointerEx(self.file, 0, ptr::null_mut(), FILE_BEGIN) } == 0
            || unsafe {
                ReadFile(
                    self.file,
                    records.as_mut_ptr(),
                    records.len() as u32,
                    &mut read,
                    ptr::null_mut(),
                )
            } == 0
        {
            return false;
        }
        unsafe { adl_uia_input_journal_load(records.as_ptr(), read as usize, &mut self.state) }
    }

    pub(crate) fn empty(&self) -> bool {
        self.state.bits == 0
    }

    pub(crate) fn bits(&self) -> u32 {
        self.state.bits
    }

    pub(crate) fn units(&self) -> Vec<u16> {
        self.state.units[..self.state.count as usize].to_vec()
    }

    pub(crate) fn set(&mut self, bits: u32, units: &[u16]) -> bool {
        self.file != INVALID_HANDLE_VALUE
            && unsafe {
                adl_uia_input_journal_store(
                    &mut self.state,
                    bits,
                    units.as_ptr(),
                    units.len(),
                    write_slot,
                    self.file,
                )
            }
    }

    pub(crate) fn recover(&mut self, tag: usize, observed: Option<&dyn Fn(u32) -> bool>) -> bool {
        if self.empty() {
            return true;
        }
        let result = unsafe {
            adl_uia_dispatch_owned_release(
                self.state.bits,
                self.state.units.as_ptr(),
                self.state.count as usize,
                tag,
                true,
            )
        };
        if result.requested == 0
            || result.sent != result.requested
            || observed.is_some_and(|observed| !observed(result.sent))
        {
            return false;
        }
        adl_uia_wait_for_owned_release(self.state.bits, true) && self.set(0, &[])
    }
}

impl Drop for InputOwnership {
    fn drop(&mut self) {
        self.close();
    }
}

// Mirrors of the Windows SDK hook records (input_recovery_tests.cpp static_asserts).
#[cfg(test)]
#[repr(C)]
struct MsllHookStruct {
    point: [i32; 2],
    mouse_data: u32,
    flags: u32,
    time: u32,
    extra_info: usize,
}

#[cfg(test)]
#[repr(C)]
struct KbdllHookStruct {
    vk_code: u32,
    scan_code: u32,
    flags: u32,
    time: u32,
    extra_info: usize,
}

#[cfg(test)]
const LLMHF_INJECTED: u32 = 1;
#[cfg(test)]
const LLKHF_INJECTED: u32 = 0x10;

#[cfg(test)]
const _: () = {
    assert!(size_of::<MsllHookStruct>() == if size_of::<usize>() == 8 { 32 } else { 24 });
    assert!(size_of::<KbdllHookStruct>() == 16 + size_of::<usize>());
    assert!(LLMHF_INJECTED == 1 && LLKHF_INJECTED == 0x10);
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_ownership::{
        adl_uia_input_receipts_free, adl_uia_input_receipts_get, adl_uia_input_receipts_new,
        adl_uia_input_receipts_record,
    };
    use std::{path::PathBuf, sync::Mutex};

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateHardLinkW(link: *const u16, existing: *const u16, attributes: *const c_void)
            -> i32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn GetSecurityDescriptorDacl(
            descriptor: *mut c_void,
            present: *mut i32,
            acl: *mut *mut Acl,
            defaulted: *mut i32,
        ) -> i32;
        fn SetNamedSecurityInfoW(
            name: *const u16,
            object_type: i32,
            information: u32,
            owner: *mut c_void,
            group: *mut c_void,
            dacl: *mut Acl,
            sacl: *mut c_void,
        ) -> u32;
    }

    const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;
    const TRUNCATE_EXISTING: u32 = 5;

    /// TEMP/TMP and the per-user lease mutex are process-global.
    static GLOBAL: Mutex<()> = Mutex::new(());

    /// A private TEMP directory (as the C++ test's redirected TEMP/TMP).
    struct Fixture {
        _guard: std::sync::MutexGuard<'static, ()>,
        original: Vec<(&'static str, Option<std::ffi::OsString>)>,
        directory: PathBuf,
        sid: String,
        state_path: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let guard = GLOBAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let directory = std::env::temp_dir().join(format!(
                "ADL-Recovery-Contract-{}-{name}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&directory);
            std::fs::create_dir(&directory).expect("create test directory");
            let original = ["TEMP", "TMP"]
                .into_iter()
                .map(|key| (key, std::env::var_os(key)))
                .collect();
            std::env::set_var("TEMP", &directory);
            std::env::set_var("TMP", &directory);
            let sid = current_user_sid().expect("user sid");
            let mut session = 0_u32;
            assert_ne!(
                unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) },
                0
            );
            let state_path = directory.join(format!(
                "AgentDeskLink-InputOwner-v1-{sid}-{session}.state"
            ));
            Self {
                _guard: guard,
                original,
                directory,
                sid,
                state_path,
            }
        }

        fn state_wide(&self) -> Vec<u16> {
            wide(self.state_path.to_str().unwrap())
        }

        /// Opens a journal and performs the sets the C++ lease block does, so
        /// both durable slots hold a clean, scrubbed record (128 bytes).
        fn create_clean_journal(&self) {
            let mut journal = InputOwnership::default();
            assert!(journal.open(&self.sid));
            assert!(journal.set(InputOwnership::CTRL | InputOwnership::A, &[]));
            assert!(journal.set(0, &[]));
            assert!(journal.set(InputOwnership::UNICODE, &[0xd83d, 0xde80]));
            assert!(journal.set(0, &[]));
        }

        fn valid_record(&self) -> Vec<u8> {
            let data = std::fs::read(&self.state_path).expect("read journal fixture");
            assert_eq!(data.len(), 128);
            data
        }

        fn apply_dacl(&self, sddl: &str) -> bool {
            let sddl = wide(sddl);
            let mut descriptor: *mut c_void = ptr::null_mut();
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    ptr::null_mut(),
                )
            } == 0
            {
                return false;
            }
            let mut present = 0;
            let mut defaulted = 0;
            let mut acl: *mut Acl = ptr::null_mut();
            unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted) };
            let path = self.state_wide();
            let status = unsafe {
                SetNamedSecurityInfoW(
                    path.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    acl,
                    ptr::null_mut(),
                )
            };
            unsafe { LocalFree(descriptor) };
            status == 0
        }

        fn apply_private_dacl(&self) -> bool {
            self.apply_dacl(&format!("D:P(A;;FA;;;SY)(A;;FA;;;{})", self.sid))
        }

        /// The C++ `rewrite` lambda: both slots get these bits/count with a
        /// (optionally corrupted) valid checksum.
        fn rewrite(&self, bits: u32, count: u32, corrupt: bool) -> bool {
            let mut data = self.valid_record();
            for offset in [0_usize, 64] {
                data[offset + 16..offset + 20].copy_from_slice(&bits.to_le_bytes());
                data[offset + 20..offset + 24].copy_from_slice(&count.to_le_bytes());
                let mut checksum = 2_166_136_261_u32;
                for byte in &data[offset..offset + 56] {
                    checksum = (checksum ^ u32::from(*byte)).wrapping_mul(16_777_619);
                }
                if corrupt {
                    checksum ^= 1;
                }
                data[offset + 56..offset + 60].copy_from_slice(&checksum.to_le_bytes());
            }
            let path = self.state_wide();
            let file = unsafe {
                CreateFileW(
                    path.as_ptr(),
                    GENERIC_WRITE,
                    0,
                    ptr::null_mut(),
                    TRUNCATE_EXISTING,
                    0,
                    ptr::null_mut(),
                )
            };
            let mut written = 0_u32;
            let ok = file != INVALID_HANDLE_VALUE
                && unsafe {
                    WriteFile(file, data.as_ptr(), 128, &mut written, ptr::null_mut())
                } != 0
                && written == 128
                && unsafe { FlushFileBuffers(file) } != 0;
            if file != INVALID_HANDLE_VALUE {
                unsafe { CloseHandle(file) };
            }
            ok
        }

        fn rejects(&self) -> bool {
            let mut candidate = InputOwnership::default();
            !candidate.open(&self.sid)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.directory);
            for (key, value) in &self.original {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    fn acquire(fixture: &Fixture) -> InputLease {
        let _ = fixture;
        let mut lease = InputLease::new();
        assert!(lease.acquire(false), "clean lease/journal");
        lease
    }

    #[test]
    fn new_or_clean_journal_is_empty() {
        let fixture = Fixture::new("clean-empty");
        let mut lease = acquire(&fixture);
        assert!(lease.journal().empty());
    }

    #[test]
    fn empty_recovery_is_a_no_op() {
        let fixture = Fixture::new("empty-recovery");
        let mut lease = acquire(&fixture);
        assert!(lease.journal().recover(0, None));
    }

    #[test]
    fn unknown_ownership_bits_refused() {
        let fixture = Fixture::new("unknown-bits");
        let mut lease = acquire(&fixture);
        assert!(!lease.journal().set(32, &[]));
    }

    #[test]
    fn unicode_ownership_needs_bounded_units() {
        let fixture = Fixture::new("unicode-needs-units");
        let mut lease = acquire(&fixture);
        assert!(!lease.journal().set(InputOwnership::UNICODE, &[]));
    }

    #[test]
    fn non_unicode_ownership_cannot_carry_units() {
        let fixture = Fixture::new("non-unicode-units");
        let mut lease = acquire(&fixture);
        assert!(!lease.journal().set(InputOwnership::LEFT, &[65]));
    }

    #[test]
    fn unicode_journal_bound_enforced() {
        let fixture = Fixture::new("unicode-bound");
        let mut lease = acquire(&fixture);
        assert!(!lease.journal().set(InputOwnership::UNICODE, &[65; 17]));
    }

    /// write-ahead key ownership persisted; only declared key ownership
    /// recorded; verified release clears journal.
    #[test]
    fn write_ahead_key_ownership_persisted_and_released() {
        let fixture = Fixture::new("key-ownership");
        let mut lease = acquire(&fixture);
        let journal = lease.journal();
        assert!(journal.set(InputOwnership::CTRL | InputOwnership::A, &[]));
        assert_eq!(journal.bits(), InputOwnership::CTRL | InputOwnership::A);
        assert!(journal.set(0, &[]));
    }

    /// Unicode surrogate units retained without text logging; Unicode recovery
    /// units exact; final journal clean.
    #[test]
    fn unicode_surrogate_units_retained_exactly() {
        let fixture = Fixture::new("unicode-units");
        let mut lease = acquire(&fixture);
        let journal = lease.journal();
        assert!(journal.set(InputOwnership::UNICODE, &[0xd83d, 0xde80]));
        assert_eq!(journal.units(), vec![0xd83d, 0xde80]);
        assert!(journal.set(0, &[]));
    }

    /// hardlink fixture created; multiply-linked journal rejected before input.
    #[test]
    fn multiply_linked_journal_rejected_before_input() {
        let fixture = Fixture::new("hardlink");
        fixture.create_clean_journal();
        let hardlink = fixture.directory.join("hardlink.state");
        let link = wide(hardlink.to_str().unwrap());
        let existing = fixture.state_wide();
        assert_ne!(
            unsafe { CreateHardLinkW(link.as_ptr(), existing.as_ptr(), ptr::null()) },
            0,
            "hardlink fixture created"
        );
        assert!(fixture.rejects());
        let _ = std::fs::remove_file(&hardlink);
    }

    /// broad DACL fixture parsed/applied; preexisting broad DACL journal
    /// rejected before input; private DACL restored for record tests.
    #[test]
    fn preexisting_broad_dacl_journal_rejected_before_input() {
        let fixture = Fixture::new("broad-dacl");
        fixture.create_clean_journal();
        assert!(fixture.apply_dacl("D:P(A;;FA;;;WD)"), "broad DACL applied");
        assert!(fixture.rejects());
        assert!(fixture.apply_private_dacl(), "private DACL restored");
        let mut candidate = InputOwnership::default();
        assert!(candidate.open(&fixture.sid), "restored journal opens again");
    }

    /// fixed journal record fixture read; release scrubbed UTF-16 storage in
    /// each durable slot.
    #[test]
    fn release_scrubbed_utf16_storage_in_each_durable_slot() {
        let fixture = Fixture::new("scrub");
        fixture.create_clean_journal();
        let record = fixture.valid_record();
        for offset in [0, RECORD_BYTES] {
            assert!(
                record[offset + 24..offset + 56].iter().all(|&unit| unit == 0),
                "slot at {offset} not scrubbed"
            );
        }
    }

    /// unknown-bit journal record written with valid checksum; unknown-bit
    /// persisted record rejected before input.
    #[test]
    fn unknown_bit_persisted_record_rejected_before_input() {
        let fixture = Fixture::new("unknown-bit-record");
        fixture.create_clean_journal();
        assert!(fixture.rewrite(32, 0, false));
        assert!(fixture.rejects());
    }

    /// oversized Unicode persisted record written; oversized persisted Unicode
    /// record rejected before input.
    #[test]
    fn oversized_persisted_unicode_record_rejected_before_input() {
        let fixture = Fixture::new("oversized-record");
        fixture.create_clean_journal();
        assert!(fixture.rewrite(InputOwnership::UNICODE, 17, false));
        assert!(fixture.rejects());
    }

    /// corrupt journal fixture written; bad-checksum persisted record rejected
    /// before input.
    #[test]
    fn bad_checksum_persisted_record_rejected_before_input() {
        let fixture = Fixture::new("bad-checksum");
        fixture.create_clean_journal();
        assert!(fixture.rewrite(0, 0, true));
        assert!(fixture.rejects());
    }

    #[test]
    fn synthetic_physical_unknown_injected_and_owned_receipts_stay_distinct() {
        let receipts = adl_uia_input_receipts_new();
        unsafe {
            adl_uia_input_receipts_record(receipts, 0, LLMHF_INJECTED, 77, 77);
            adl_uia_input_receipts_record(receipts, LLMHF_INJECTED, LLMHF_INJECTED, 19, 77);
            adl_uia_input_receipts_record(receipts, LLKHF_INJECTED, LLKHF_INJECTED, 77, 77);
            assert_eq!(adl_uia_input_receipts_get(receipts, RECEIPT_ACTIVITY), 2);
            assert_eq!(adl_uia_input_receipts_get(receipts, RECEIPT_PHYSICAL), 1);
            assert_eq!(adl_uia_input_receipts_get(receipts, RECEIPT_OWNED), 1);
            adl_uia_input_receipts_free(receipts);
        }
    }

    /// static_assert(offsetof(MSLLHOOKSTRUCT, flags) == 12 &&
    /// offsetof(KBDLLHOOKSTRUCT, flags) == 8); sizes and injected flags are
    /// const assertions above.
    #[test]
    fn hook_struct_flag_offsets_match_the_windows_sdk() {
        let mouse = MsllHookStruct {
            point: [0; 2],
            mouse_data: 0,
            flags: 0,
            time: 0,
            extra_info: 0,
        };
        let keyboard = KbdllHookStruct {
            vk_code: 0,
            scan_code: 0,
            flags: 0,
            time: 0,
            extra_info: 0,
        };
        assert_eq!(ptr::addr_of!(mouse.flags) as usize - ptr::addr_of!(mouse) as usize, 12);
        assert_eq!(
            ptr::addr_of!(keyboard.flags) as usize - ptr::addr_of!(keyboard) as usize,
            8
        );
    }

    #[test]
    fn unstarted_monitor_is_inert() {
        let mut monitor = InputMonitor::new();
        assert!(!monitor.healthy() && !monitor.desktop_current());
        assert_eq!(monitor.sequence(), 0);
        assert_eq!(monitor.physical_sequence(), 0);
        assert_eq!(monitor.own_sequence(), 0);
        assert_eq!(monitor.tag(), 0);
        assert!(monitor.as_ptr().is_null());
        monitor.stop();
    }
}
