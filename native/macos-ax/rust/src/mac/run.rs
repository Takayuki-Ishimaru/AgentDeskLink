//! Run-loop access: pumping while waiting, observer threads and the stdio driver.
use super::cf::Cf;
use crate::apple_run_loop::{
    adl_mac_run_loop_current, adl_mac_run_loop_ready, adl_mac_run_loop_run,
    adl_mac_run_loop_schedule_stop, adl_mac_run_loop_start, adl_mac_run_loop_wait,
    adl_mac_run_stdio, LoopStartup,
};
use std::ffi::c_void;
use std::sync::Mutex;

/// Pump the current run loop for at most `seconds` (AppKit callbacks run).
pub fn wait(seconds: f64) {
    adl_mac_run_loop_wait(seconds);
}

/// Run the current run loop until it is stopped.
pub fn run() {
    adl_mac_run_loop_run();
}

/// A retained `CFRunLoop`.
pub struct RunLoop(Cf);

impl RunLoop {
    pub fn current() -> Option<Self> {
        unsafe { Cf::from_owned(adl_mac_run_loop_current().cast_const()) }.map(Self)
    }

    /// Ask the loop to stop from any thread.
    pub fn schedule_stop(&self) {
        unsafe { adl_mac_run_loop_schedule_stop(self.0.as_ptr()) };
    }
}

/// Startup handshake of an observer thread.
pub struct Startup(*const LoopStartup);

impl Startup {
    /// Unblock `start`. Call exactly once, also on every failure path.
    pub fn ready(&self) {
        unsafe { adl_mac_run_loop_ready(self.0) };
    }
}

type Work = Mutex<Option<Box<dyn FnOnce(&Startup) + Send>>>;

unsafe extern "C" fn run_work(context: *mut c_void, startup: *const LoopStartup) {
    let work = unsafe { &*context.cast::<Work>() };
    let job = work.lock().unwrap().take();
    if let Some(job) = job {
        job(&Startup(startup));
    }
}

unsafe extern "C" fn release_work(context: *mut c_void) {
    drop(unsafe { Box::from_raw(context.cast::<Work>()) });
}

/// Start a named observer thread and wait (bounded) until it calls `ready`.
pub fn start(semantic: bool, job: impl FnOnce(&Startup) + Send + 'static) -> bool {
    let work: Box<Work> = Box::new(Mutex::new(Some(Box::new(job))));
    let context = Box::into_raw(work).cast::<c_void>();
    // Ownership of the context passes to the worker, which releases it.
    unsafe { adl_mac_run_loop_start(context, Some(run_work), Some(release_work), semantic) }
}

type Dispatch<'a> = dyn FnMut(&[u8], bool) + 'a;

unsafe extern "C" fn dispatch_frame(context: *mut c_void, bytes: *const u8, count: usize, too_long: bool) {
    let dispatch = unsafe { &mut *context.cast::<&mut Dispatch<'_>>() };
    let frame = if bytes.is_null() || count == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(bytes, count) }
    };
    dispatch(frame, too_long);
}

unsafe extern "C" fn filter_frame(bytes: *const u8, count: usize) -> bool {
    let frame = if bytes.is_null() || count == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(bytes, count) }
    };
    FILTER.get().is_some_and(|filter| filter(frame))
}

unsafe extern "C" fn reader_closed() {
    if let Some(close) = CLOSE.get() {
        close();
    }
}

static FILTER: std::sync::OnceLock<fn(&[u8]) -> bool> = std::sync::OnceLock::new();
static CLOSE: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Run the stdio driver on the main thread until every admitted frame drains.
/// `dispatch` runs on the calling (main) thread; `filter` (cancel messages) and
/// `close` run on the reader thread. Returns false when the driver failed.
pub fn run_stdio(dispatch: &mut Dispatch<'_>, filter: fn(&[u8]) -> bool, close: fn()) -> bool {
    let _ = FILTER.set(filter);
    let _ = CLOSE.set(close);
    let mut dispatch = dispatch;
    let context = std::ptr::from_mut(&mut dispatch).cast::<c_void>();
    unsafe {
        adl_mac_run_stdio(
            context,
            Some(dispatch_frame),
            Some(filter_frame),
            Some(reader_closed),
        )
    }
}
