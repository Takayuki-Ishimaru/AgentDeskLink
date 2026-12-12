use crate::{
    native_identity::{adl_uia_executable_path, adl_uia_process_start},
    uia_connection::ComRef,
    uia_read::{adl_uia_compare_elements, element_from_window, Raw},
    window_monitor::windows::{adl_uia_window_monitor_start, adl_uia_window_monitor_stop},
};
use std::{
    collections::BTreeMap,
    ptr, slice,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
};

const PATH_CAPACITY: usize = 4096;
const ROOT_TOKEN_LENGTH: usize = 34;
const MAX_WATCHES: usize = 128;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_TIMEOUT: u32 = 258;

type Generation = (u64, u64);
type Flag = Arc<AtomicBool>;

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Raw;
    fn CloseHandle(handle: Raw) -> i32;
    fn WaitForSingleObject(handle: Raw, timeout_ms: u32) -> u32;
}

#[link(name = "user32")]
extern "system" {
    fn GetWindowThreadProcessId(window: Raw, pid: *mut u32) -> u32;
    fn IsWindow(window: Raw) -> i32;
    fn IsWindowVisible(window: Raw) -> i32;
    fn IsIconic(window: Raw) -> i32;
}

struct Process(Raw);

impl Process {
    fn open(pid: u32) -> Option<Self> {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
        (!handle.is_null()).then_some(handle).map(Self)
    }

    fn running(&self) -> bool {
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_TIMEOUT }
    }

    fn start(&self) -> Option<u64> {
        let mut started = 0;
        unsafe { adl_uia_process_start(self.0, &mut started) }.then_some(started)
    }

    fn read_path(&self, output: &mut [u16; PATH_CAPACITY]) -> usize {
        unsafe { adl_uia_executable_path(self.0, output.as_mut_ptr(), output.len()) }
    }

    fn matches(&self, start: u64, expected: &[u16]) -> bool {
        if self.start() != Some(start) || expected.is_empty() {
            return false;
        }
        let mut path = [0; PATH_CAPACITY];
        let length = self.read_path(&mut path);
        path[..length] == *expected
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

#[derive(Default)]
struct Watches(Mutex<BTreeMap<usize, Vec<Weak<AtomicBool>>>>);

impl Watches {
    fn watch(&self, window: usize) -> Option<Flag> {
        let mut watched = self.0.lock().expect("window watches poisoned");
        watched.retain(|_, flags| {
            flags.retain(|flag| flag.strong_count() != 0);
            !flags.is_empty()
        });
        if watched.len() >= MAX_WATCHES {
            return None;
        }
        let flag = Arc::new(AtomicBool::new(false));
        watched.entry(window).or_default().push(Arc::downgrade(&flag));
        Some(flag)
    }

    fn retire(&self, window: usize) {
        let mut watched = self.0.lock().expect("window watches poisoned");
        if let Some(flags) = watched.remove(&window) {
            for flag in flags.into_iter().filter_map(|flag| flag.upgrade()) {
                flag.store(true, Ordering::SeqCst);
            }
        }
    }
}

unsafe extern "C" fn destroyed(context: Raw, window: usize) {
    unsafe { &*context.cast::<Watches>() }.retire(window);
}

struct RetainedWindow {
    pid: u32,
    process: Process,
    executable: Arc<[u16]>,
    root: ComRef,
    token: [u8; ROOT_TOKEN_LENGTH],
    retired: Flag,
}

pub struct RetainedRegistry {
    monitor: Raw,
    watches: Arc<Watches>,
    configured_executable: Box<[u16]>,
    windows: BTreeMap<Generation, RetainedWindow>,
}

impl Drop for RetainedRegistry {
    fn drop(&mut self) {
        // The Windows event thread may still hold the borrowed Watches pointer.
        unsafe { adl_uia_window_monitor_stop(self.monitor) };
        for window in self.windows.values() {
            window.retired.store(true, Ordering::SeqCst);
        }
    }
}

pub struct BoundWindow {
    window: u64,
    start: u64,
    pid: u32,
    root: ComRef,
    process: Process,
    executable: Arc<[u16]>,
    token: [u8; ROOT_TOKEN_LENGTH],
    retired: Flag,
}

#[repr(C)]
pub struct RetainedObservation {
    pub(crate) start: u64,
    pub(crate) root: Raw,
    pub(crate) token: [u8; ROOT_TOKEN_LENGTH],
}

#[repr(u32)]
pub enum BindingStatus {
    Ok,
    CandidateClosed,
    CannotOpenIdentity,
    UnverifiedCandidate,
    RootUnavailable,
    WatchLimit,
    TokenUnavailable,
    NotInRegistry,
    SelectedRootChanged,
    SelectedWindowGone,
    SelectedProcessChanged,
    SelectedAutomationChanged,
    CannotOpenProcess,
    ProcessGenerationChanged,
    DestroyedBeforeBind,
    InvalidSession,
    Retired,
    ProcessExited,
    ProcessIdentityChanged,
    WindowIdentityChanged,
    HiddenOrMinimized,
    AutomationChanged,
}

type MakeToken = unsafe extern "C" fn(Raw, *mut u8, usize) -> bool;

fn same_root(automation: Raw, window: Raw, root: &ComRef) -> bool {
    let Some(current) = (unsafe { element_from_window(automation, window) }) else {
        return false;
    };
    let mut equal = 0;
    (unsafe { adl_uia_compare_elements(automation, root.0, current.0, &mut equal) }) >= 0 && equal != 0
}

fn window_pid(window: Raw) -> Option<u32> {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    (unsafe { IsWindow(window) } != 0 && pid != 0).then_some(pid)
}

impl RetainedRegistry {
    fn refresh(
        &mut self,
        automation: Raw,
        window: Raw,
        broad: bool,
        make_token: MakeToken,
        context: Raw,
    ) -> Result<RetainedObservation, BindingStatus> {
        let pid = window_pid(window).ok_or(BindingStatus::CandidateClosed)?;
        let process = Process::open(pid).ok_or(BindingStatus::CannotOpenIdentity)?;
        let mut path = [0; PATH_CAPACITY];
        let size = process.read_path(&mut path);
        let start = process.start().ok_or(BindingStatus::UnverifiedCandidate)?;
        if size == 0 || (!broad && path[..size] != *self.configured_executable) {
            return Err(BindingStatus::UnverifiedCandidate);
        }
        let key = (window as usize as u64, start);
        if let Some(previous) = self.windows.get(&key) {
            if !previous.retired.load(Ordering::SeqCst)
                && previous.executable.as_ref() == &path[..size]
                && same_root(automation, window, &previous.root)
            {
                return Ok(previous.observe(start));
            }
            previous.retired.store(true, Ordering::SeqCst);
            self.windows.remove(&key);
        }
        let root = unsafe { element_from_window(automation, window) }
            .ok_or(BindingStatus::RootUnavailable)?;
        let retired = self
            .watches
            .watch(window as usize)
            .ok_or(BindingStatus::WatchLimit)?;
        let mut token = [0; ROOT_TOKEN_LENGTH];
        if !unsafe { make_token(context, token.as_mut_ptr(), token.len()) } {
            return Err(BindingStatus::TokenUnavailable);
        }
        let entry = RetainedWindow {
            pid,
            process,
            executable: Arc::from(&path[..size]),
            root,
            token,
            retired,
        };
        let output = entry.observe(start);
        self.windows.insert(key, entry);
        Ok(output)
    }

    fn prune(&mut self, live: &[Raw]) {
        self.windows.retain(|&(window, _), candidate| {
            let handle = window as usize as Raw;
            let live = live.contains(&handle) && window_pid(handle) == Some(candidate.pid);
            if !live {
                candidate.retired.store(true, Ordering::SeqCst);
            }
            live
        });
    }

    fn bind(
        &self,
        automation: Raw,
        window: u64,
        start: u64,
        token: &[u8],
    ) -> Result<BoundWindow, BindingStatus> {
        let wanted = self.windows.get(&(window, start)).ok_or(BindingStatus::NotInRegistry)?;
        if token != wanted.token || wanted.retired.load(Ordering::SeqCst) {
            return Err(BindingStatus::SelectedRootChanged);
        }
        let handle = window as usize as Raw;
        if unsafe { IsWindow(handle) } == 0 || !wanted.process.running() {
            return Err(BindingStatus::SelectedWindowGone);
        }
        if !wanted.process.matches(start, &wanted.executable) {
            return Err(BindingStatus::SelectedProcessChanged);
        }
        if !same_root(automation, handle, &wanted.root) {
            return Err(BindingStatus::SelectedAutomationChanged);
        }
        let process = Process::open(wanted.pid).ok_or(BindingStatus::CannotOpenProcess)?;
        if !process.matches(start, &wanted.executable) {
            return Err(BindingStatus::ProcessGenerationChanged);
        }
        if wanted.retired.load(Ordering::SeqCst) {
            return Err(BindingStatus::DestroyedBeforeBind);
        }
        let root = unsafe { wanted.root.retain() };
        Ok(BoundWindow {
            window,
            start,
            pid: wanted.pid,
            root,
            process,
            executable: Arc::clone(&wanted.executable),
            token: wanted.token,
            retired: Arc::clone(&wanted.retired),
        })
    }
}

impl RetainedWindow {
    fn observe(&self, start: u64) -> RetainedObservation {
        RetainedObservation {
            start,
            root: self.root.0,
            token: self.token,
        }
    }
}

impl BoundWindow {
    fn generation_live(&self, token: &[u8]) -> bool {
        token == self.token && !self.retired.load(Ordering::SeqCst)
    }

    fn revalidate(&self, automation: Raw, window: u64, start: u64, token: &[u8]) -> BindingStatus {
        if !self.generation_live(token) {
            return BindingStatus::Retired;
        }
        if !self.process.running() {
            return BindingStatus::ProcessExited;
        }
        if self.start != start || !self.process.matches(start, &self.executable) {
            return BindingStatus::ProcessIdentityChanged;
        }
        let handle = window as usize as Raw;
        if self.window != window || window_pid(handle) != Some(self.pid) {
            return BindingStatus::WindowIdentityChanged;
        }
        if unsafe { IsWindowVisible(handle) } == 0 || unsafe { IsIconic(handle) } != 0 {
            return BindingStatus::HiddenOrMinimized;
        }
        if !same_root(automation, handle, &self.root) {
            return BindingStatus::AutomationChanged;
        }
        BindingStatus::Ok
    }
}

/// On success the caller owns the registry on its UIA apartment. Its event
/// callback borrows only the synchronized watch map until registry destruction.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_retained_create(
    path: *const u16,
    length: usize,
) -> *mut RetainedRegistry {
    if path.is_null() || !(1..PATH_CAPACITY).contains(&length) {
        return ptr::null_mut();
    }
    let path = unsafe { slice::from_raw_parts(path, length) };
    let watches = Arc::<Watches>::default();
    let context = Arc::as_ptr(&watches).cast_mut().cast();
    let monitor = unsafe { adl_uia_window_monitor_start(destroyed, context) };
    if monitor.is_null() {
        return ptr::null_mut();
    }
    Box::into_raw(Box::new(RetainedRegistry {
        monitor,
        watches,
        configured_executable: path.into(),
        windows: BTreeMap::new(),
    }))
}

/// Consumes the one owned registry on the UIA apartment. Null is a no-op.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_retained_destroy(registry: *mut RetainedRegistry) {
    if !registry.is_null() {
        drop(unsafe { Box::from_raw(registry) });
    }
}

/// Windows and automation are borrowed on the UIA apartment. The observed root
/// is borrowed from the registry until its next mutation.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_retained_refresh(
    registry: &mut RetainedRegistry,
    automation: Raw,
    window: Raw,
    broad: bool,
    make_token: MakeToken,
    context: Raw,
    observation: &mut RetainedObservation,
) -> BindingStatus {
    unsafe { *observation = std::mem::zeroed() };
    match registry.refresh(automation, window, broad, make_token, context) {
        Ok(output) => {
            *observation = output;
            BindingStatus::Ok
        }
        Err(status) => status,
    }
}

/// The live windows are borrowed for this call. Empty means retire every entry.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_retained_prune(
    registry: &mut RetainedRegistry,
    live: *const Raw,
    count: usize,
) {
    let windows = if count == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(live, count) }
    };
    registry.prune(windows);
}

unsafe fn token_bytes<'a>(token: *const u8, length: usize) -> &'a [u8] {
    if token.is_null() || length != ROOT_TOKEN_LENGTH {
        &[]
    } else {
        unsafe { slice::from_raw_parts(token, length) }
    }
}

/// On success transfers an independent process handle and COM root reference
/// to the caller as a new binding, released by adl_uia_bound_destroy.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_retained_bind(
    registry: &RetainedRegistry,
    automation: Raw,
    window: u64,
    start: u64,
    token: *const u8,
    token_length: usize,
    output: &mut *mut BoundWindow,
) -> BindingStatus {
    *output = ptr::null_mut();
    match registry.bind(automation, window, start, unsafe { token_bytes(token, token_length) }) {
        Ok(binding) => {
            *output = Box::into_raw(Box::new(binding));
            BindingStatus::Ok
        }
        Err(status) => status,
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_uia_bound_destroy(binding: *mut BoundWindow) {
    if !binding.is_null() {
        drop(unsafe { Box::from_raw(binding) });
    }
}

#[no_mangle]
pub extern "C" fn adl_uia_bound_root(binding: &BoundWindow) -> Raw {
    binding.root.0
}

#[no_mangle]
pub extern "C" fn adl_uia_bound_pid(binding: &BoundWindow) -> u32 {
    binding.pid
}

#[no_mangle]
pub unsafe extern "C" fn adl_uia_bound_generation_live(
    binding: &BoundWindow,
    token: *const u8,
    token_length: usize,
) -> bool {
    binding.generation_live(unsafe { token_bytes(token, token_length) })
}

/// Borrows the epoch marker for a synchronous capture while the caller keeps
/// the bound session alive.
#[no_mangle]
pub extern "C" fn adl_uia_bound_capture_context(binding: &BoundWindow) -> *const std::ffi::c_void {
    Arc::as_ptr(&binding.retired).cast()
}

#[no_mangle]
pub unsafe extern "C" fn adl_uia_bound_window_live(context: *const std::ffi::c_void) -> bool {
    if context.is_null() {
        return false;
    }
    !unsafe { &*context.cast::<AtomicBool>() }.load(Ordering::SeqCst)
}

#[no_mangle]
pub unsafe extern "C" fn adl_uia_bound_revalidate(
    binding: *const BoundWindow,
    automation: Raw,
    window: u64,
    start: u64,
    token: *const u8,
    token_length: usize,
) -> BindingStatus {
    let Some(binding) = (unsafe { binding.as_ref() }) else {
        return BindingStatus::InvalidSession;
    };
    binding.revalidate(automation, window, start, unsafe { token_bytes(token, token_length) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_destroy_retires_every_generation_but_not_other_windows() {
        let watches = Watches::default();
        let first = watches.watch(100).unwrap();
        let second = watches.watch(100).unwrap();
        let other = watches.watch(200).unwrap();
        watches.retire(100);
        assert!(first.load(Ordering::SeqCst) && second.load(Ordering::SeqCst));
        assert!(!other.load(Ordering::SeqCst));
        assert!(!watches.watch(100).unwrap().load(Ordering::SeqCst));
    }

    #[test]
    fn watch_limit_and_expired_generation_cleanup_are_preserved() {
        let watches = Watches::default();
        let mut live: Vec<_> = (1..=MAX_WATCHES).map(|window| watches.watch(window).unwrap()).collect();
        assert!(watches.watch(1).is_none());
        assert!(watches.watch(MAX_WATCHES + 1).is_none());
        drop(live.remove(0));
        assert!(watches.watch(MAX_WATCHES + 1).is_some());
    }
}
