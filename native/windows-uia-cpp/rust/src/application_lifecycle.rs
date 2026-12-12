use crate::{
    lifecycle_desktop::create_configured_application,
    native_identity::{adl_uia_executable_path, adl_uia_process_start},
    request_contract::ApplicationAction as Action,
    uia_connection::ComRef,
    uia_read::{element_from_window, legacy_pattern, read_int, read_name, vtable, IntProperty, Raw},
    window_observation,
    windows_com::Guid,
};
use std::{ffi::c_void, ptr, slice};

const MAX_TARGETS: usize = 32;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_TIMEOUT: u32 = 258;
const WAIT_FAILED: u32 = u32::MAX;
const UIA_WINDOW_CONTROL_TYPE: i32 = 50032;
const UIA_WINDOW_PATTERN: i32 = 10009;
const WINDOW_RUNNING: i32 = 0;
const WINDOW_READY: i32 = 2;
const WINDOW_NOT_RESPONDING: i32 = 4;
const MAX_TITLE_CHARS: usize = 4096;
const WINDOW_PATTERN_IID: Guid = Guid::from_u128(0x0faef453_9208_43ef_bbb2_3b485177864f);

#[repr(C)]
struct WindowPattern {
    prefix: [usize; 3],
    close: unsafe extern "system" fn(Raw) -> i32,
    before_modal: [usize; 4],
    is_modal: unsafe extern "system" fn(Raw, *mut i32) -> i32,
    before_interaction: [usize; 2],
    interaction: unsafe extern "system" fn(Raw, *mut i32) -> i32,
}

#[link(name = "kernel32")]
extern "system" {
    fn CloseHandle(handle: Raw) -> i32;
    fn WaitForSingleObject(handle: Raw, timeout_ms: u32) -> u32;
    fn GetTickCount64() -> u64;
    fn Sleep(milliseconds: u32);
}

#[link(name = "user32")]
extern "system" {
    fn WaitForInputIdle(process: Raw, milliseconds: u32) -> u32;
}

struct Handle(Raw);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

struct OwnedProcess {
    handle: Handle,
    pid: u32,
    started: u64,
}

pub struct Application {
    path: Box<[u16]>,
    process: Option<OwnedProcess>,
}

#[repr(u32)]
#[derive(Clone, Copy)]
pub enum Stage {
    InitialSample,
    Recheck,
    Automation,
}

#[repr(u32)]
#[derive(Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    CallbackFailed,
    CannotStart,
    NewIdentity,
    Identity,
    ExitedInStartup,
    Enumeration,
    MissingWindow,
    WindowIdentity,
    UnsafeWindow,
    UnsafeTitle,
    NoWindows,
    CloseFailed,
    TimedOut,
    InvalidAction,
}

#[repr(C)]
#[derive(Default)]
pub struct ResultState {
    pub(crate) running: bool,
    pub(crate) managed: bool,
    pub(crate) changed: bool,
    pub(crate) dispatched: bool,
}

type Callback = unsafe extern "C" fn(Raw, Stage, bool, *mut Raw) -> bool;

fn safe_close_title(title: &[u16]) -> bool {
    !title.iter().copied().eq("[oversize]".encode_utf16()) && !title.contains(&(b'*' as u16))
}

struct Request {
    context: Raw,
    callback: Callback,
    result: ResultState,
}

impl Request {
    fn guard(&mut self, stage: Stage) -> Result<Raw, Status> {
        let mut output = ptr::null_mut();
        if unsafe { (self.callback)(self.context, stage, self.result.dispatched, &mut output) } {
            Ok(output)
        } else {
            Err(Status::CallbackFailed)
        }
    }
}

impl Application {
    fn forget_if_exited(&mut self) -> Result<bool, Status> {
        let Some(process) = &self.process else {
            return Ok(false);
        };
        match unsafe { WaitForSingleObject(process.handle.0, 0) } {
            WAIT_OBJECT_0 => {
                self.process = None;
                Ok(false)
            }
            WAIT_TIMEOUT if self.matches_identity(process) => Ok(true),
            _ => Err(Status::Identity),
        }
    }

    fn path_matches(&self, handle: Raw) -> bool {
        let mut path = [0_u16; 4096];
        let length = unsafe { adl_uia_executable_path(handle, path.as_mut_ptr(), path.len()) };
        path[..length] == self.path[..self.path.len() - 1]
    }

    fn matches_identity(&self, process: &OwnedProcess) -> bool {
        let mut start = 0;
        (unsafe { adl_uia_process_start(process.handle.0, &mut start) })
            && process.started == start
            && self.path_matches(process.handle.0)
    }

    fn launch(&mut self, request: &mut Request) -> Result<(), Status> {
        let created = unsafe { create_configured_application(self.path.as_ptr()) }
            .ok_or(Status::CannotStart)?;
        request.result.dispatched = true;
        drop(Handle(created.thread));
        let mut process = OwnedProcess {
            handle: Handle(created.process),
            pid: created.process_id,
            started: 0,
        };
        let started =
            unsafe { adl_uia_process_start(process.handle.0, &mut process.started) };
        // Preserve ownership and its original discovery identity even when
        // post-dispatch verification or the human focus guard fails.
        self.process = Some(process);
        if !started || !self.path_matches(created.process) {
            return Err(Status::NewIdentity);
        }
        let deadline = unsafe { GetTickCount64() }.saturating_add(1500);
        loop {
            request.guard(Stage::Recheck)?;
            let idle = unsafe { WaitForInputIdle(created.process, 25) };
            if idle == WAIT_OBJECT_0 || idle == WAIT_FAILED || unsafe { GetTickCount64() } >= deadline {
                break;
            }
        }
        if !self.forget_if_exited()? {
            return Err(Status::ExitedInStartup);
        }
        request.result.running = true;
        request.result.managed = true;
        request.result.changed = true;
        Ok(())
    }

    fn close_windows(&self, automation: Raw, pid: u32) -> Result<Vec<ComRef>, Status> {
        let mut handles = [ptr::null_mut(); MAX_TARGETS + 1];
        let (enumerated, count) =
            unsafe { window_observation::enumerate(self.path.as_ptr(), false, pid, &mut handles) };
        if !enumerated || count > MAX_TARGETS {
            return Err(Status::Enumeration);
        }
        let mut windows = Vec::with_capacity(count);
        for handle in &handles[..count] {
            let root = unsafe { element_from_window(automation, *handle) }
                .ok_or(Status::MissingWindow)?;
            let kind = unsafe { read_int(root.0, IntProperty::ControlType) }
                .ok_or(Status::WindowIdentity)?;
            let owner = unsafe { read_int(root.0, IntProperty::ProcessId) }
                .ok_or(Status::WindowIdentity)?;
            if owner as u32 != pid {
                return Err(Status::WindowIdentity);
            }
            // Auxiliary panes in the same process are never selected by title.
            if kind != UIA_WINDOW_CONTROL_TYPE {
                continue;
            }
            let window = unsafe { legacy_pattern(root.0, UIA_WINDOW_PATTERN, &WINDOW_PATTERN_IID) }
                .ok_or(Status::UnsafeWindow)?;
            let driver = unsafe { &*vtable::<WindowPattern>(window.0) };
            let mut modal = 1;
            let mut interaction = WINDOW_NOT_RESPONDING;
            if !matches!(unsafe { read_int(root.0, IntProperty::Enabled) }, Some(value) if value != 0)
                || unsafe { (driver.is_modal)(window.0, &mut modal) } < 0
                || modal != 0
                || unsafe { (driver.interaction)(window.0, &mut interaction) } < 0
                || !matches!(interaction, WINDOW_RUNNING | WINDOW_READY)
            {
                return Err(Status::UnsafeWindow);
            }
            if !unsafe { read_name(root.0, MAX_TITLE_CHARS, safe_close_title) }.unwrap_or(false) {
                return Err(Status::UnsafeTitle);
            }
            windows.push(window);
        }
        if windows.is_empty() {
            return Err(Status::NoWindows);
        }
        Ok(windows)
    }

    fn quit(&mut self, request: &mut Request) -> Result<(), Status> {
        let automation = request.guard(Stage::Automation)?;
        if automation.is_null() {
            return Err(Status::CallbackFailed);
        }
        let process = self.process.as_ref().ok_or(Status::Identity)?;
        let windows = self.close_windows(automation, process.pid)?;
        for window in &windows {
            request.guard(Stage::Recheck)?;
            if !self.forget_if_exited()? {
                break;
            }
            request.result.dispatched = true;
            if unsafe { ((*vtable::<WindowPattern>(window.0)).close)(window.0) } < 0 {
                return Err(Status::CloseFailed);
            }
        }
        if let Some(process) = &self.process {
            let deadline = unsafe { GetTickCount64() }.saturating_add(2000);
            loop {
                request.guard(Stage::Recheck)?;
                let waited = unsafe { WaitForSingleObject(process.handle.0, 10) };
                if waited == WAIT_OBJECT_0 {
                    self.process = None;
                    break;
                }
                if waited != WAIT_TIMEOUT || unsafe { GetTickCount64() } >= deadline {
                    return Err(Status::TimedOut);
                }
            }
        }
        request.result.running = false;
        request.result.managed = false;
        request.result.changed = true;
        Ok(())
    }

    fn run(&mut self, action: Action, request: &mut Request) -> Result<(), Status> {
        if action == Action::Invalid {
            return Err(Status::InvalidAction);
        }
        let running = self.forget_if_exited()?;
        request.result.running = running;
        request.result.managed = running;
        match (action, running) {
            (Action::Status, _) | (Action::Launch, true) | (Action::Quit, false) => return Ok(()),
            _ => {}
        }
        request.guard(Stage::InitialSample)?;
        match action {
            Action::Launch => self.launch(request)?,
            Action::Quit => self.quit(request)?,
            Action::Status => return Ok(()),
            Action::Invalid => return Err(Status::InvalidAction),
        }
        let settled = unsafe { GetTickCount64() }.saturating_add(100);
        loop {
            request.guard(Stage::Recheck)?;
            unsafe { Sleep(10) };
            if unsafe { GetTickCount64() } >= settled {
                return Ok(());
            }
        }
    }
}

/// The caller supplies a trusted canonical NUL-terminated app path.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_application_create(path: *const u16, length: usize) -> *mut Application {
    if path.is_null() || !(2..=4096).contains(&length) {
        return ptr::null_mut();
    }
    let path = unsafe { slice::from_raw_parts(path, length) };
    if path.last().copied() != Some(0) || path[..length - 1].contains(&0) {
        return ptr::null_mut();
    }
    Box::into_raw(Box::new(Application {
        path: path.into(),
        process: None,
    }))
}

/// Drops retained query handles. It deliberately does not terminate the app.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_application_destroy(app: *mut Application) {
    if !app.is_null() {
        drop(unsafe { Box::from_raw(app) });
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_uia_application_pid(app: &Application) -> u32 {
    app.process.as_ref().map_or(0, |process| {
        if unsafe { WaitForSingleObject(process.handle.0, 0) } == WAIT_TIMEOUT {
            process.pid
        } else {
            0
        }
    })
}

/// Lifecycle requests and callbacks are synchronous on the caller's UIA thread.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_application_run(
    app: &mut Application,
    action: u8,
    context: *mut c_void,
    callback: Callback,
    output: &mut ResultState,
) -> Status {
    let action = match action {
        1 => Action::Status,
        2 => Action::Launch,
        3 => Action::Quit,
        _ => Action::Invalid,
    };
    let mut request = Request {
        context,
        callback,
        result: ResultState::default(),
    };
    let status = app.run(action, &mut request).err().unwrap_or(Status::Ok);
    *output = request.result;
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    fn missing_executable() -> Application {
        Application {
            path: "?:\\missing-adl-uia-native-test.exe\0"
                .encode_utf16()
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            process: None,
        }
    }

    struct Visits {
        count: usize,
        allow: bool,
    }

    unsafe extern "C" fn guard(context: Raw, stage: Stage, dispatched: bool, _: *mut Raw) -> bool {
        let visits = unsafe { &mut *context.cast::<Visits>() };
        if !matches!(stage, Stage::InitialSample) || dispatched {
            return false;
        }
        visits.count += 1;
        visits.allow
    }

    fn run(action: Action, visits: &mut Visits) -> (Status, ResultState) {
        let mut result = ResultState::default();
        let status = unsafe {
            adl_uia_application_run(
                &mut missing_executable(),
                action as u8,
                (visits as *mut Visits).cast(),
                guard,
                &mut result,
            )
        };
        (status, result)
    }

    #[test]
    fn lifecycle_inactive_status_and_quit_are_read_only_noops() {
        let mut visits = Visits {
            count: 0,
            allow: false,
        };
        for action in [Action::Status, Action::Quit] {
            let (status, result) = run(action, &mut visits);
            assert_eq!(status, Status::Ok);
            assert!(!result.running && !result.managed && !result.changed && !result.dispatched);
        }
        assert_eq!(visits.count, 0);
    }

    #[test]
    fn lifecycle_launch_stops_before_dispatch_on_guard_or_create_error() {
        let mut visits = Visits {
            count: 0,
            allow: false,
        };
        let (status, result) = run(Action::Launch, &mut visits);
        assert_eq!(status, Status::CallbackFailed);
        assert!(!result.dispatched);
        assert_eq!(visits.count, 1);

        visits.allow = true;
        let (status, result) = run(Action::Launch, &mut visits);
        assert_eq!(status, Status::CannotStart);
        assert!(!result.dispatched);
        assert_eq!(visits.count, 2);
    }

    #[test]
    fn lifecycle_native_abi_matches_automation_interfaces() {
        let pointer = size_of::<Raw>();
        assert_eq!(size_of::<WindowPattern>(), 12 * pointer);
        assert_eq!(size_of::<ResultState>(), 4);
    }

    #[test]
    fn lifecycle_preserves_the_modified_title_and_unavailable_label_guards() {
        for title in ["Editor *", "*編集中", "[oversize]"] {
            assert!(!safe_close_title(&title.encode_utf16().collect::<Vec<_>>()));
        }
        for title in ["", "Editor", "Page [oversize]"] {
            assert!(safe_close_title(&title.encode_utf16().collect::<Vec<_>>()));
        }
    }
}
