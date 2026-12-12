use crate::{
    input_ownership::InputReceipts,
    window_monitor::{windows::*, Message, Signal},
};
use std::{
    cell::Cell,
    ffi::c_void,
    mem, ptr,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, OnceLock,
    },
    thread,
    time::Duration,
};

type Handle = *mut c_void;
type HookProc = unsafe extern "system" fn(i32, usize, isize) -> isize;

const DESKTOP_READOBJECTS: u32 = 0x0001;
const DESKTOP_CREATEWINDOW: u32 = 0x0002;
const DESKTOP_HOOKCONTROL: u32 = 0x0008;
const DESKTOP_WRITEOBJECTS: u32 = 0x0080;
const BCRYPT_SYSTEM_RNG: u32 = 2;
const UOI_NAME: i32 = 2;
const WH_KEYBOARD_LL: i32 = 13;
const WH_MOUSE_LL: i32 = 14;
const LLKHF_INJECTED: u32 = 0x10;
const LLMHF_INJECTED: u32 = 1;
const OWNED: u8 = 2;

#[repr(C)]
struct MouseEvent {
    x: i32,
    y: i32,
    mouse_data: u32,
    flags: u32,
    time: u32,
    tag: usize,
}

#[repr(C)]
struct KeyboardEvent {
    key: u32,
    scan: u32,
    flags: u32,
    time: u32,
    tag: usize,
}

extern "system" {
    fn GetTickCount64() -> u64;
    fn GetModuleHandleW(name: *const u16) -> Handle;
    fn CompareStringOrdinal(
        left: *const u16,
        left_len: i32,
        right: *const u16,
        right_len: i32,
        fold_case: i32,
    ) -> i32;
    fn Sleep(milliseconds: u32);
}

#[link(name = "bcrypt")]
extern "system" {
    fn BCryptGenRandom(algorithm: Handle, bytes: *mut u8, length: u32, flags: u32) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> Handle;
    fn GetUserObjectInformationW(
        handle: Handle,
        index: i32,
        data: Handle,
        bytes: u32,
        written: *mut u32,
    ) -> i32;
    fn SetThreadDesktop(desktop: Handle) -> i32;
    fn CloseDesktop(desktop: Handle) -> i32;
    fn SetWindowsHookExW(kind: i32, proc: HookProc, module: Handle, thread: u32) -> Handle;
    fn UnhookWindowsHookEx(hook: Handle) -> i32;
    fn CallNextHookEx(hook: Handle, code: i32, wparam: usize, lparam: isize) -> isize;
    fn SetTimer(window: Handle, id: usize, milliseconds: u32, callback: Handle) -> usize;
    fn KillTimer(window: Handle, id: usize) -> i32;
}

struct Shared {
    signal: Signal,
    receipts: InputReceipts,
    desktop: OnceLock<[u16; 256]>,
    heartbeat: AtomicU64,
    tag: usize,
}

impl Shared {
    fn record_heartbeat(&self, tick: u64, desktop_matches: bool) {
        self.heartbeat
            .store(if desktop_matches { tick } else { 0 }, Ordering::SeqCst);
    }

    fn matches_desktop(&self, probe: impl FnOnce(&[u16; 256]) -> bool) -> bool {
        let matches = !self.signal.stopping() && self.desktop.get().is_some_and(probe);
        if !matches {
            self.record_heartbeat(0, false);
        }
        matches
    }

    fn refresh(&self) -> bool {
        let matches = self.matches_desktop(still_input_desktop);
        self.record_heartbeat(unsafe { GetTickCount64() }, matches);
        matches
    }

    fn healthy_at(&self, tick: u64, probe: impl FnOnce(&[u16; 256]) -> bool) -> bool {
        fresh(self.heartbeat.load(Ordering::SeqCst), tick) && self.matches_desktop(probe)
    }

    fn healthy(&self) -> bool {
        self.healthy_at(unsafe { GetTickCount64() }, still_input_desktop)
    }
}

fn fresh(heartbeat: u64, now: u64) -> bool {
    heartbeat != 0 && now.wrapping_sub(heartbeat) <= 250
}

thread_local! {
    // The hook worker owns the Arc containing this pointer until both hooks
    // have been uninstalled. No callback keeps a borrow after returning.
    static ACTIVE: Cell<*const Shared> = const { Cell::new(ptr::null()) };
}

fn record(flags: u32, injected: u32, tag: usize) {
    if let Ok(current) = ACTIVE.try_with(Cell::get) {
        if let Some(shared) = unsafe { current.as_ref() } {
            shared.receipts.record(flags, injected, tag, shared.tag);
        }
    }
}

unsafe extern "system" fn mouse(code: i32, wparam: usize, lparam: isize) -> isize {
    if code >= 0 {
        if let Some(event) = unsafe { (lparam as *const MouseEvent).as_ref() } {
            record(event.flags, LLMHF_INJECTED, event.tag);
        }
    }
    unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn keyboard(code: i32, wparam: usize, lparam: isize) -> isize {
    if code >= 0 {
        if let Some(event) = unsafe { (lparam as *const KeyboardEvent).as_ref() } {
            record(event.flags, LLKHF_INJECTED, event.tag);
        }
    }
    unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) }
}

pub(crate) fn desktop_name(handle: Handle) -> Option<[u16; 256]> {
    let mut name = [0; 256];
    let mut written = 0;
    if handle.is_null()
        || unsafe {
            GetUserObjectInformationW(
                handle,
                UOI_NAME,
                name.as_mut_ptr().cast(),
                512,
                &mut written,
            )
        } == 0
        || written > 512
        || name[0] == 0
        || !name.contains(&0)
    {
        return None;
    }
    Some(name)
}

pub(crate) fn input_desktop_name() -> Option<[u16; 256]> {
    let current = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    let name = desktop_name(current);
    if !current.is_null() {
        unsafe { CloseDesktop(current) };
    }
    name
}

fn still_input_desktop(expected: &[u16; 256]) -> bool {
    const CSTR_EQUAL: i32 = 2;
    input_desktop_name().is_some_and(|name| unsafe {
        CompareStringOrdinal(expected.as_ptr(), -1, name.as_ptr(), -1, 1) == CSTR_EQUAL
    })
}

struct Hooks {
    mouse: Handle,
    keyboard: Handle,
    timer: usize,
}

impl Drop for Hooks {
    fn drop(&mut self) {
        if self.timer != 0 {
            unsafe { KillTimer(ptr::null_mut(), self.timer) };
        }
        for hook in [self.mouse, self.keyboard] {
            if !hook.is_null() {
                unsafe { UnhookWindowsHookEx(hook) };
            }
        }
        ACTIVE.with(|active| active.set(ptr::null()));
    }
}

fn run(shared: Arc<Shared>, ready: mpsc::SyncSender<bool>) -> usize {
    let access =
        DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | DESKTOP_CREATEWINDOW | DESKTOP_HOOKCONTROL;
    let desktop = unsafe { OpenInputDesktop(0, 0, access) };
    if let Some(name) = desktop_name(desktop) {
        if unsafe { SetThreadDesktop(desktop) } != 0 && shared.desktop.set(name).is_ok() {
            pump(&shared, ready);
        }
    }
    // CloseDesktop cannot close a desktop still used by a thread. Return
    // the owned handle to the owner, which closes it after joining us.
    desktop as usize
}

fn pump(shared: &Shared, ready: mpsc::SyncSender<bool>) {
    let mut msg: Message = unsafe { mem::zeroed() };
    unsafe { PeekMessageW(&mut msg, ptr::null_mut(), WM_USER, WM_USER, PM_NOREMOVE) };
    if !shared.signal.publish_queue(unsafe { GetCurrentThreadId() }) {
        return;
    }
    ACTIVE.with(|active| active.set(shared));
    let module = unsafe { GetModuleHandleW(ptr::null()) };
    let hooks = Hooks {
        mouse: unsafe { SetWindowsHookExW(WH_MOUSE_LL, mouse, module, 0) },
        keyboard: unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, keyboard, module, 0) },
        timer: unsafe { SetTimer(ptr::null_mut(), 0, 25, ptr::null_mut()) },
    };
    let installed = !hooks.mouse.is_null() && !hooks.keyboard.is_null() && hooks.timer != 0;
    if installed && shared.refresh() {
        if ready.send(true).is_ok() {
            while !shared.signal.stopping()
                && unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0
            {
                shared.refresh();
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    } else {
        let _ = ready.send(false);
    }
    shared.record_heartbeat(0, false);
    drop(hooks);
    shared.signal.retire();
}

pub struct Monitor {
    shared: Arc<Shared>,
    thread: thread::JoinHandle<usize>,
}

impl Monitor {
    fn stop(self) {
        self.shared.signal.stop(|thread| unsafe {
            PostThreadMessageW(thread.get(), WM_QUIT, 0, 0);
        });
        if let Ok(desktop) = self.thread.join() {
            if desktop != 0 {
                unsafe { CloseDesktop(desktop as Handle) };
            }
        }
    }
}

#[no_mangle]
pub extern "C" fn adl_uia_input_monitor_start() -> *mut Monitor {
    // The RDP pipeline preserves only a 32-bit injected ExtraInfo. This
    // nonzero process tag never exempts unflagged hardware activity.
    let mut tag = 0_u32;
    if unsafe {
        BCryptGenRandom(
            ptr::null_mut(),
            ptr::addr_of_mut!(tag).cast(),
            4,
            BCRYPT_SYSTEM_RNG,
        )
    } < 0
        || tag == 0
    {
        return ptr::null_mut();
    }
    let shared = Arc::new(Shared {
        signal: Signal::default(),
        receipts: InputReceipts::default(),
        desktop: OnceLock::new(),
        heartbeat: AtomicU64::new(0),
        tag: tag as usize,
    });
    let worker = Arc::clone(&shared);
    let (ready, confirmed) = mpsc::sync_channel(1);
    let Ok(thread) = thread::Builder::new()
        .name("adl-uia-input".to_owned())
        .spawn(move || run(worker, ready))
    else {
        return ptr::null_mut();
    };
    let monitor = Monitor { shared, thread };
    if matches!(confirmed.recv_timeout(Duration::from_secs(2)), Ok(true))
        && monitor.shared.healthy()
    {
        Box::into_raw(Box::new(monitor))
    } else {
        monitor.stop();
        ptr::null_mut()
    }
}

/// # Safety
/// Non-null handles come from start and are consumed once, with no concurrent readers.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_input_monitor_stop(monitor: *mut Monitor) {
    if !monitor.is_null() {
        unsafe { Box::from_raw(monitor) }.stop();
    }
}

/// # Safety
/// A non-null handle must belong to a live monitor.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_input_monitor_healthy(monitor: *const Monitor) -> bool {
    unsafe { monitor.as_ref() }.is_some_and(|m| m.shared.healthy())
}

/// # Safety
/// A non-null handle must belong to a live monitor.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_input_monitor_desktop_current(monitor: *const Monitor) -> bool {
    unsafe { monitor.as_ref() }.is_some_and(|m| m.shared.matches_desktop(still_input_desktop))
}

/// # Safety
/// A non-null handle must belong to a live monitor.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_input_monitor_tag(monitor: *const Monitor) -> usize {
    unsafe { monitor.as_ref() }.map_or(0, |m| m.shared.tag)
}

/// # Safety
/// A non-null handle must belong to a live monitor.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_input_monitor_sequence(monitor: *const Monitor, kind: u8) -> u64 {
    unsafe { monitor.as_ref() }.map_or(0, |m| m.shared.receipts.get(kind))
}

/// # Safety
/// A non-null handle must belong to a live monitor.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_input_monitor_await_owned(
    monitor: *const Monitor,
    sequence: u64,
) -> bool {
    let Some(monitor) = (unsafe { monitor.as_ref() }) else {
        return sequence == 0;
    };
    for _ in 0..250 {
        if monitor.shared.receipts.get(OWNED) >= sequence {
            return true;
        }
        if !monitor.shared.healthy() {
            return false;
        }
        unsafe { Sleep(2) };
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_expires_after_the_exact_supported_age() {
        assert!(fresh(50, 300));
        assert!(!fresh(50, 301));
        assert!(!fresh(0, 1));
        assert!(!fresh(50, 49));
    }

    #[test]
    fn hook_records_match_the_windows_sdk_sizes() {
        assert_eq!(
            mem::size_of::<MouseEvent>(),
            if cfg!(target_pointer_width = "64") {
                32
            } else {
                24
            }
        );
        assert_eq!(
            mem::size_of::<KeyboardEvent>(),
            16 + mem::size_of::<usize>()
        );
    }

    #[test]
    fn only_hardware_and_this_process_have_their_distinct_counters() {
        let shared = Shared {
            signal: Signal::default(),
            receipts: InputReceipts::default(),
            desktop: OnceLock::new(),
            heartbeat: AtomicU64::new(0),
            tag: 41,
        };
        let mouse = MouseEvent {
            x: 0,
            y: 0,
            mouse_data: 0,
            flags: LLMHF_INJECTED,
            time: 0,
            tag: 0,
        };
        let key = KeyboardEvent {
            key: 0,
            scan: 0,
            flags: LLKHF_INJECTED,
            time: 0,
            tag: 41,
        };
        ACTIVE.with(|active| active.set(&shared));
        record(mouse.flags, LLMHF_INJECTED, mouse.tag);
        record(key.flags, LLKHF_INJECTED, key.tag);
        record(0, LLKHF_INJECTED, shared.tag);
        ACTIVE.with(|active| active.set(ptr::null()));
        assert_eq!(
            (
                shared.receipts.get(0),
                shared.receipts.get(1),
                shared.receipts.get(OWNED)
            ),
            (2, 1, 1)
        );
    }

    #[test]
    fn detected_switch_clears_fresh_heartbeat_and_requires_a_new_matching_observation() {
        let shared = Shared {
            signal: Signal::default(),
            receipts: InputReceipts::default(),
            desktop: OnceLock::new(),
            heartbeat: AtomicU64::new(0),
            tag: 41,
        };
        assert!(!shared.matches_desktop(|_| panic!("desktop not recorded")));
        let mut desktop = [0; 256];
        desktop[0] = b'D'.into();
        assert!(shared.desktop.set(desktop).is_ok());
        shared.record_heartbeat(50, true);
        assert!(shared.healthy_at(51, |recorded| *recorded == desktop));
        assert!(!shared.healthy_at(52, |_| false));
        assert_eq!(shared.heartbeat.load(Ordering::SeqCst), 0);
        assert!(!shared.healthy_at(53, |_| true));
        shared.record_heartbeat(54, true);
        assert!(shared.healthy_at(55, |_| true));
        shared.record_heartbeat(56, false);
        assert!(!shared.healthy_at(57, |_| true));
    }
}
