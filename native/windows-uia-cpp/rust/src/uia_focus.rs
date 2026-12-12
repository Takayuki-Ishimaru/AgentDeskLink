use crate::{
    input_dispatch::{CursorPoint, GetCursorPos},
    native_identity::{adl_uia_focus_identity, FOCUS_CAPACITY},
    native_input_monitor::{desktop_name, input_desktop_name},
    uia_connection::disable_auto_focus,
    uia_read::{acquire, focused_element, runtime_id, Raw},
    windows_com::{CoCreateInstance, Guid},
};
use std::{
    mem, ptr,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Duration,
};

const SAMPLE_CAPACITY: usize = FOCUS_CAPACITY + 3 + 20;
const TIMEOUT: Duration = Duration::from_secs(2);

#[repr(C)]
struct GuiThreadInfo {
    size: u32,
    flags: u32,
    active: Raw,
    focused: Raw,
    capture: Raw,
    menu_owner: Raw,
    move_size: Raw,
    caret: Raw,
    caret_rect: [i32; 4],
}

#[link(name = "user32")]
extern "system" {
    fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> Raw;
    fn SetThreadDesktop(desktop: Raw) -> i32;
    fn CloseDesktop(desktop: Raw) -> i32;
    fn GetForegroundWindow() -> Raw;
    fn GetWindowThreadProcessId(window: Raw, process: *mut u32) -> u32;
    #[allow(clashing_extern_declarations)]
    fn GetGUIThreadInfo(thread: u32, info: *mut GuiThreadInfo) -> i32;
}

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(reserved: Raw, mode: u32) -> i32;
    fn CoUninitialize();
}

struct Mta;

impl Mta {
    fn initialize() -> Option<Self> {
        const MULTITHREADED: u32 = 0;
        if unsafe { CoInitializeEx(ptr::null_mut(), MULTITHREADED) } >= 0 {
            Some(Self)
        } else {
            None
        }
    }
}

impl Drop for Mta {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FocusSample {
    pub(crate) foreground: u64,
    pub(crate) input_sequence: u64,
    pub(crate) cursor_x: i32,
    pub(crate) cursor_y: i32,
    pub(crate) length: usize,
    pub(crate) identity: [u8; SAMPLE_CAPACITY],
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusStatus {
    Ok,
    WindowUnavailable,
    CursorUnavailable,
    ElementUnavailable,
    IdentityUnavailable,
    NativeFocusUnavailable,
    HumanDesktopChanged,
    HumanNativeUnavailable,
    HumanElementUnavailable,
    HumanIdentityUnavailable,
    HumanProbeUnavailable,
    TimedOut,
}

fn cursor() -> Option<CursorPoint> {
    let mut point = CursorPoint { x: 0, y: 0 };
    (unsafe { GetCursorPos(&mut point) } != 0).then_some(point)
}

fn native_focus(window: Raw) -> Option<Raw> {
    let thread = unsafe { GetWindowThreadProcessId(window, ptr::null_mut()) };
    let mut info: GuiThreadInfo = unsafe { mem::zeroed() };
    info.size = mem::size_of::<GuiThreadInfo>() as u32;
    if thread == 0 || unsafe { GetGUIThreadInfo(thread, &mut info) } == 0 {
        return None;
    }
    Some(info.focused)
}

fn focus_identity(automation: Raw, human: bool) -> Result<FocusSample, FocusStatus> {
    let (element_error, identity_error) = if human {
        (
            FocusStatus::HumanElementUnavailable,
            FocusStatus::HumanIdentityUnavailable,
        )
    } else {
        (
            FocusStatus::ElementUnavailable,
            FocusStatus::IdentityUnavailable,
        )
    };
    let element = unsafe { focused_element(automation) }.ok_or(element_error)?;
    let runtime = unsafe { runtime_id(element.0) }.map_err(|_| identity_error)?;
    let mut sample: FocusSample = unsafe { mem::zeroed() };
    sample.length =
        unsafe { adl_uia_focus_identity(runtime.0, sample.identity.as_mut_ptr(), FOCUS_CAPACITY) };
    if sample.length == 0 {
        return Err(identity_error);
    }
    Ok(sample)
}

impl FocusSample {
    fn finish(
        mut self,
        foreground: Raw,
        pointer: CursorPoint,
        focus: Raw,
        sequence: u64,
        human: bool,
    ) -> Self {
        use std::io::Write;
        let suffix = &mut self.identity[self.length..];
        let mut writer = std::io::Cursor::new(suffix);
        if human {
            write!(writer, "|g:{}", focus as usize).expect("bounded focus suffix");
        } else {
            write!(writer, "|g:0x{:x}", focus as usize).expect("bounded focus suffix");
        }
        self.length += writer.position() as usize;
        self.foreground = foreground as usize as u64;
        self.cursor_x = pointer.x;
        self.cursor_y = pointer.y;
        self.input_sequence = sequence;
        self
    }
}

type Sequence = unsafe extern "C" fn(Raw) -> u64;

/// # Safety
/// The caller borrows the automation client on the current COM apartment. The
/// sequence callback remains valid for this synchronous sample.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_sample_current_focus(
    automation: Raw,
    sequence: Sequence,
    context: Raw,
    output: &mut FocusSample,
) -> FocusStatus {
    if automation.is_null() {
        return FocusStatus::ElementUnavailable;
    }
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.is_null() {
        return FocusStatus::WindowUnavailable;
    }
    let Some(pointer) = cursor() else {
        return FocusStatus::CursorUnavailable;
    };
    // Read physical input at the same point as the original host: after the
    // foreground and pointer, and before a potentially slow provider call.
    let count = unsafe { sequence(context) };
    let sample = match focus_identity(automation, false) {
        Ok(sample) => sample,
        Err(error) => return error,
    };
    let Some(focus) = native_focus(foreground) else {
        return FocusStatus::NativeFocusUnavailable;
    };
    *output = sample.finish(foreground, pointer, focus, count, false);
    FocusStatus::Ok
}

fn human_sample(automation: Raw, desktop: &[u16; 256]) -> Result<FocusSample, FocusStatus> {
    let Some(current) = input_desktop_name() else {
        return Err(FocusStatus::HumanDesktopChanged);
    };
    let name = |name: &[u16; 256]| {
        name.iter()
            .position(|&unit| unit == 0)
            .unwrap_or(name.len())
    };
    if current[..name(&current)] != desktop[..name(desktop)] {
        return Err(FocusStatus::HumanDesktopChanged);
    }
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.is_null() {
        return Err(FocusStatus::HumanNativeUnavailable);
    }
    let focus = native_focus(foreground).ok_or(FocusStatus::HumanNativeUnavailable)?;
    let pointer = cursor().ok_or(FocusStatus::HumanNativeUnavailable)?;
    let sample = focus_identity(automation, true)?;
    if unsafe { GetForegroundWindow() } != foreground {
        return Err(FocusStatus::HumanIdentityUnavailable);
    }
    Ok(sample.finish(foreground, pointer, focus, 0, true))
}

#[derive(Default)]
struct State {
    stop: bool,
    ready: Option<bool>,
    closed: bool,
    requested: usize,
    finished: usize,
    result: Option<Result<FocusSample, FocusStatus>>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn start_ready(&self, healthy: bool) {
        let mut state = self.state.lock().unwrap();
        state.ready = Some(healthy);
        self.changed.notify_all();
    }

    fn work(&self, read: impl Fn() -> Result<FocusSample, FocusStatus>) {
        loop {
            let ticket = {
                let state = self.state.lock().unwrap();
                let state = self
                    .changed
                    .wait_while(state, |s| !s.stop && s.requested == s.finished)
                    .unwrap();
                if state.stop {
                    return;
                }
                state.requested
            };
            let result = read();
            let mut state = self.state.lock().unwrap();
            state.result = Some(result);
            state.finished = ticket;
            self.changed.notify_all();
        }
    }

    fn sample(&self, output: &mut FocusSample) -> FocusStatus {
        let mut state = self.state.lock().unwrap();
        if state.ready != Some(true) {
            return FocusStatus::HumanProbeUnavailable;
        }
        let Some(ticket) = state.requested.checked_add(1) else {
            return FocusStatus::TimedOut;
        };
        state.requested = ticket;
        self.changed.notify_all();
        let (state, _) = self
            .changed
            .wait_timeout_while(state, TIMEOUT, |s| !s.stop && s.finished < ticket)
            .unwrap();
        if state.stop || state.finished < ticket {
            return FocusStatus::TimedOut;
        }
        match state.result {
            Some(Ok(sample)) => {
                *output = sample;
                FocusStatus::Ok
            }
            Some(Err(error)) => error,
            None => FocusStatus::HumanProbeUnavailable,
        }
    }
}

fn run(shared: Arc<Shared>, clsid: Guid, iid: Guid) -> usize {
    const ACCESS: u32 = 0x0001 | 0x0002 | 0x0080;
    const INPROC_SERVER: u32 = 1;
    let desktop = unsafe { OpenInputDesktop(0, 0, ACCESS) };
    if let Some(name) = desktop_name(desktop) {
        if unsafe { SetThreadDesktop(desktop) } != 0 {
            if let Some(_mta) = Mta::initialize() {
                let client = acquire(|out| unsafe {
                    CoCreateInstance(&clsid, ptr::null_mut(), INPROC_SERVER, &iid, out)
                })
                .ok()
                .flatten();
                if let Some(client) = client {
                    if unsafe { disable_auto_focus(client.0) } {
                        shared.start_ready(true);
                        shared.work(|| human_sample(client.0, &name));
                        return desktop as usize;
                    }
                }
            }
        }
    }
    shared.start_ready(false);
    desktop as usize
}

pub struct HumanFocus {
    shared: Arc<Shared>,
}

impl HumanFocus {
    fn spawn(work: impl FnOnce(Arc<Shared>) -> usize + Send + 'static) -> Option<Self> {
        let shared = Arc::new(Shared::default());
        let supervisor = Arc::clone(&shared);
        // A caller never owns a join on a thread that may be in COM. The
        // supervisor owns that join for the entire worker lifetime, including
        // when startup times out or the helper drops an active probe.
        thread::Builder::new()
            .name("adl-uia-focus-cleanup".to_owned())
            .spawn(move || {
                let worker_shared = Arc::clone(&supervisor);
                let worker = thread::Builder::new()
                    .name("adl-uia-human-focus".to_owned())
                    .spawn(move || work(worker_shared));
                if let Ok(worker) = worker {
                    if let Ok(desktop) = worker.join() {
                        // COM has been released and the attached thread has
                        // exited, so the worker's desktop can now close.
                        if desktop != 0 {
                            unsafe { CloseDesktop(desktop as Raw) };
                        }
                    }
                }
                let mut state = supervisor.state.lock().unwrap();
                state.ready.get_or_insert(false);
                state.closed = true;
                supervisor.changed.notify_all();
            })
            .ok()?;
        Some(Self { shared })
    }

    fn wait_ready(&self, timeout: Duration) -> bool {
        let state = self.shared.state.lock().unwrap();
        let (state, _) = self
            .shared
            .changed
            .wait_timeout_while(state, timeout, |s| s.ready.is_none())
            .unwrap();
        state.ready == Some(true) && !state.stop && !state.closed
    }

    fn interrupt(&self) {
        let mut state = self.shared.state.lock().unwrap();
        state.stop = true;
        self.shared.changed.notify_all();
    }

    fn stop(self, grace: Duration) {
        self.interrupt();
        let state = self.shared.state.lock().unwrap();
        drop(
            self.shared
                .changed
                .wait_timeout_while(state, grace, |s| !s.closed)
                .unwrap(),
        );
    }
}

/// # Safety
/// Both GUIDs name the installed SDK CUIAutomation8 / IUIAutomation2 and are
/// copied before this call returns. Only the worker owns its COM references.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_human_focus_start(clsid: &Guid, iid: &Guid) -> *mut HumanFocus {
    let (class, interface) = (*clsid, *iid);
    let Some(monitor) = HumanFocus::spawn(move |shared| run(shared, class, interface)) else {
        return ptr::null_mut();
    };
    if monitor.wait_ready(TIMEOUT) {
        Box::into_raw(Box::new(monitor))
    } else {
        monitor.interrupt();
        ptr::null_mut()
    }
}

/// # Safety
/// Non-null handles belong to the started worker and may not be freed concurrently.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_human_focus_sample(
    monitor: *const HumanFocus,
    output: &mut FocusSample,
) -> FocusStatus {
    unsafe { monitor.as_ref() }.map_or(FocusStatus::HumanProbeUnavailable, |m| {
        m.shared.sample(output)
    })
}

/// # Safety
/// Consume each non-null started worker exactly once on its owning host thread.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_human_focus_stop(monitor: *mut HumanFocus) {
    if !monitor.is_null() {
        unsafe { Box::from_raw(monitor) }.stop(TIMEOUT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_gui_abi_and_both_private_fingerprint_shapes_are_stable() {
        assert_eq!(
            mem::size_of::<GuiThreadInfo>(),
            if cfg!(target_pointer_width = "64") {
                72
            } else {
                48
            }
        );
        let mut sample: FocusSample = unsafe { mem::zeroed() };
        sample.identity[..2].copy_from_slice(b"r:");
        sample.length = 2;
        for (human, expected) in [(true, &b"r:|g:31"[..]), (false, &b"r:|g:0x1f"[..])] {
            let sample = sample.finish(7 as Raw, CursorPoint { x: -3, y: 8 }, 31 as Raw, 23, human);
            assert_eq!(&sample.identity[..sample.length], expected);
            assert_eq!(
                (
                    sample.foreground,
                    sample.cursor_x,
                    sample.cursor_y,
                    sample.input_sequence
                ),
                (7, -3, 8, 23)
            );
        }
    }

    #[test]
    fn worker_publishes_each_requested_result_and_does_not_keep_sampling_after_stop() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let shared = Shared::default();
        let mut output: FocusSample = unsafe { mem::zeroed() };
        assert_eq!(
            shared.sample(&mut output),
            FocusStatus::HumanProbeUnavailable
        );
        shared.start_ready(true);
        let calls = AtomicUsize::new(0);
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                shared.work(|| {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Err(FocusStatus::HumanDesktopChanged);
                    }
                    let mut sample: FocusSample = unsafe { mem::zeroed() };
                    sample.foreground = 42;
                    Ok(sample)
                })
            });
            let first = shared.sample(&mut output);
            let second = shared.sample(&mut output);
            {
                let mut state = shared.state.lock().unwrap();
                state.stop = true;
                shared.changed.notify_all();
            }
            worker.join().unwrap();
            assert_eq!(first, FocusStatus::HumanDesktopChanged);
            assert_eq!(second, FocusStatus::Ok);
            assert_eq!(output.foreground, 42);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        });
    }

    #[test]
    fn startup_timeout_signals_stop_without_waiting_for_a_blocked_provider() {
        use std::sync::mpsc;
        let (entered, entered_rx) = mpsc::sync_channel(1);
        let (release, release_rx) = mpsc::sync_channel(1);
        let monitor = HumanFocus::spawn(move |shared| {
            entered.send(()).unwrap();
            release_rx.recv().unwrap();
            shared.start_ready(true);
            shared.work(|| panic!("cancelled startup unexpectedly sampled"));
            0
        })
        .unwrap();
        entered_rx.recv_timeout(TIMEOUT).unwrap();
        assert!(!monitor.wait_ready(Duration::from_millis(20)));
        let observer = Arc::clone(&monitor.shared);
        monitor.interrupt();
        drop(monitor);
        assert!(!observer.state.lock().unwrap().closed);
        release.send(()).unwrap();
        let state = observer.state.lock().unwrap();
        let (state, _) = observer
            .changed
            .wait_timeout_while(state, TIMEOUT, |s| !s.closed)
            .unwrap();
        assert!(state.closed);
    }

    #[test]
    fn stop_is_bounded_while_the_supervisor_keeps_ownership_of_an_active_sample() {
        use std::sync::mpsc;
        let (entered, entered_rx) = mpsc::sync_channel(1);
        let (release, release_rx) = mpsc::sync_channel(1);
        let (stopped, stopped_rx) = mpsc::sync_channel(1);
        let monitor = HumanFocus::spawn(move |shared| {
            shared.start_ready(true);
            shared.work(|| {
                entered.send(()).unwrap();
                release_rx.recv().unwrap();
                Err(FocusStatus::HumanElementUnavailable)
            });
            0
        })
        .unwrap();
        assert!(monitor.wait_ready(TIMEOUT));
        let observer = Arc::clone(&monitor.shared);
        {
            let mut state = observer.state.lock().unwrap();
            state.requested = 1;
            observer.changed.notify_all();
        }
        entered_rx.recv_timeout(TIMEOUT).unwrap();
        let closing = thread::spawn(move || {
            monitor.stop(Duration::from_millis(20));
            stopped.send(()).unwrap();
        });
        let stopped_while_blocked = stopped_rx.recv_timeout(TIMEOUT).is_ok();
        let closed_while_blocked = observer.state.lock().unwrap().closed;
        release.send(()).unwrap();
        closing.join().unwrap();
        assert!(stopped_while_blocked);
        assert!(!closed_while_blocked);
        let state = observer.state.lock().unwrap();
        let (state, _) = observer
            .changed
            .wait_timeout_while(state, TIMEOUT, |s| !s.closed)
            .unwrap();
        assert!(state.closed);
    }
}
