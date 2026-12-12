use std::collections::BTreeSet;
use std::ffi::c_char;
use std::slice;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_CANCELLED_REQUESTS: usize = 64;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Debug, PartialEq, Eq)]
#[repr(C)]
pub enum InputStatus {
    Ready = 0,
    Cancelled = 1,
    TimedOut = 2,
}

struct ActiveRequest {
    id: Box<[u8]>,
    deadline: Instant,
}

#[derive(Default)]
struct State {
    active: Option<ActiveRequest>,
    cancelled: BTreeSet<Box<[u8]>>,
    closed: bool,
}

impl State {
    fn begin(&mut self, id: &[u8], now: Instant) -> InputStatus {
        // Admission is the only delivery point for a request cancelled before it starts.
        if self.closed || self.cancelled.remove(id) {
            return InputStatus::Cancelled;
        }
        self.active = Some(ActiveRequest {
            id: id.into(),
            deadline: now + REQUEST_TIMEOUT,
        });
        InputStatus::Ready
    }

    fn cancel(&mut self, id: &[u8]) {
        if self.cancelled.contains(id) {
            return;
        }
        if self.cancelled.len() < MAX_CANCELLED_REQUESTS
            || self
                .active
                .as_ref()
                .is_some_and(|active| active.id.as_ref() == id)
        {
            self.cancelled.insert(id.into());
        } else {
            // A new ID cannot evict an earlier cancellation. Stop accepting work.
            self.closed = true;
        }
    }

    fn check(&self, now: Instant) -> InputStatus {
        if self.closed {
            return InputStatus::Cancelled;
        }
        match &self.active {
            Some(active) if self.cancelled.contains(&active.id) => InputStatus::Cancelled,
            Some(active) if now >= active.deadline => InputStatus::TimedOut,
            _ => InputStatus::Ready,
        }
    }

    fn end(&mut self) {
        if let Some(active) = self.active.take() {
            self.cancelled.remove(&active.id);
        }
    }
}

#[derive(Default)]
pub struct Cancellation(Mutex<State>);

#[no_mangle]
pub extern "C" fn adl_mac_cancellation_new() -> *mut Cancellation {
    Box::into_raw(Box::new(Cancellation::default()))
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_cancellation_free(state: *mut Cancellation) {
    // Swift owns the handle and releases it once both users have dropped it.
    drop(unsafe { Box::from_raw(state) });
}

unsafe fn request_id<'a>(id: *const c_char, length: usize) -> &'a [u8] {
    if length == 0 {
        &[]
    } else {
        // Swift keeps these bytes alive through the call. Callers copy before returning.
        unsafe { slice::from_raw_parts(id.cast(), length) }
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_cancellation_begin(
    state: *const Cancellation,
    id: *const c_char,
    length: usize,
) -> InputStatus {
    let mut state = unsafe { &*state }.0.lock().unwrap();
    state.begin(unsafe { request_id(id, length) }, Instant::now())
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_cancellation_cancel(
    state: *const Cancellation,
    id: *const c_char,
    length: usize,
) {
    unsafe { &*state }
        .0
        .lock()
        .unwrap()
        .cancel(unsafe { request_id(id, length) });
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_cancellation_check(state: *const Cancellation) -> InputStatus {
    unsafe { &*state }.0.lock().unwrap().check(Instant::now())
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_cancellation_end(state: *const Cancellation) {
    unsafe { &*state }.0.lock().unwrap().end();
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_cancellation_close(state: *const Cancellation) {
    unsafe { &*state }.0.lock().unwrap().closed = true;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn pre_cancel_is_consumed_by_delivery_and_end_clears_only_the_active_id() {
        let mut state = State::default();
        let now = Instant::now();
        state.cancel(b"delivered");
        state.cancel(b"still queued");
        assert_eq!(state.begin(b"delivered", now), InputStatus::Cancelled);
        assert_eq!(state.begin(b"running", now), InputStatus::Ready);
        assert_eq!(state.check(now), InputStatus::Ready);
        state.cancel(b"running");
        assert_eq!(state.check(now), InputStatus::Cancelled);
        state.end();
        assert_eq!(state.begin(b"still queued", now), InputStatus::Cancelled);
        assert_eq!(state.begin(b"running", now), InputStatus::Ready);
    }

    #[test]
    fn repeatedly_delivered_pre_cancels_do_not_fill_pending_history() {
        let mut state = State::default();
        let now = Instant::now();
        for index in 0..128 {
            let id = format!("r_{index}");
            state.cancel(id.as_bytes());
            assert_eq!(state.begin(id.as_bytes(), now), InputStatus::Cancelled);
            // A rejected begin has no paired end call in the Swift broker.
            assert_eq!(state.check(now), InputStatus::Ready);
        }
        assert_eq!(state.begin(b"r_future", now), InputStatus::Ready);
    }

    #[test]
    fn timeout_applies_at_the_deadline_and_loses_to_cancellation() {
        let mut state = State::default();
        let now = Instant::now();
        let deadline = now + Duration::from_secs(6);
        assert_eq!(state.check(deadline), InputStatus::Ready);
        assert_eq!(state.begin(b"request", now), InputStatus::Ready);
        assert_eq!(
            state.check(deadline - Duration::from_millis(1)),
            InputStatus::Ready
        );
        assert_eq!(state.check(deadline), InputStatus::TimedOut);
        state.cancel(b"request");
        assert_eq!(state.check(deadline), InputStatus::Cancelled);
        state.end();
        assert_eq!(state.check(deadline), InputStatus::Ready);
    }

    #[test]
    fn full_history_accepts_duplicates_and_active_id_but_extra_queued_ids_close() {
        let mut state = State::default();
        let now = Instant::now();
        assert_eq!(state.begin(b"running", now), InputStatus::Ready);
        for index in 0..64 {
            state.cancel(&[index]);
        }
        state.cancel(&[0]);
        assert_eq!(state.check(now), InputStatus::Ready);
        state.cancel(b"running");
        assert_eq!(state.check(now), InputStatus::Cancelled);
        state.end();
        assert_eq!(state.begin(b"running", now), InputStatus::Ready);
        state.cancel(b"extra");
        assert_eq!(state.check(now), InputStatus::Cancelled);
        state.end();
        assert_eq!(state.begin(b"running", now), InputStatus::Cancelled);
    }

    #[test]
    fn reader_cancellation_and_eof_cross_ffi_without_truncation() {
        let state = adl_mac_cancellation_new();
        let running = b"request\0suffix";
        let prefix = b"request";
        let gate = Barrier::new(2);
        let (start, after_prefix, after_cancel, after_end) = std::thread::scope(|scope| {
            let state = unsafe { &*state };
            let start = unsafe {
                adl_mac_cancellation_begin(state, running.as_ptr().cast(), running.len())
            };
            scope.spawn(|| unsafe {
                adl_mac_cancellation_cancel(state, prefix.as_ptr().cast(), prefix.len());
                gate.wait();
                gate.wait();
                adl_mac_cancellation_cancel(state, running.as_ptr().cast(), running.len());
                gate.wait();
                gate.wait();
                adl_mac_cancellation_close(state);
            });
            gate.wait();
            let after_prefix = unsafe { adl_mac_cancellation_check(state) };
            gate.wait();
            gate.wait();
            let after_cancel = unsafe { adl_mac_cancellation_check(state) };
            unsafe { adl_mac_cancellation_end(state) };
            let after_end = unsafe { adl_mac_cancellation_check(state) };
            gate.wait();
            (start, after_prefix, after_cancel, after_end)
        });
        assert_eq!(start, InputStatus::Ready);
        assert_eq!(after_prefix, InputStatus::Ready);
        assert_eq!(after_cancel, InputStatus::Cancelled);
        assert_eq!(after_end, InputStatus::Ready);
        unsafe {
            assert_eq!(adl_mac_cancellation_check(state), InputStatus::Cancelled);
            assert_eq!(
                adl_mac_cancellation_begin(state, running.as_ptr().cast(), running.len()),
                InputStatus::Cancelled
            );
            adl_mac_cancellation_free(state);
        }
    }
}
