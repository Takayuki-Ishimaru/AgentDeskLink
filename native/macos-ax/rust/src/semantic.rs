use std::collections::VecDeque;

const HISTORY_LIMIT: usize = 512;
const POINTER_WINDOW: f64 = 5.0;
const ACTIVATION_WINDOW: f64 = 0.25;
const POINT_TOLERANCE: f64 = 0.5;
pub const FOCUS_KNOWN: u32 = 0;
pub const FOCUS_TRANSIENT: u32 = 1;
pub const FOCUS_DENIED: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Checkpoint {
    pub sequence: u64,
    pub epoch: u64,
    pub time: f64,
    pub healthy: bool,
}

#[repr(C)]
pub struct Change {
    pub before_pid: i32,
    pub after_pid: i32,
    pub target: i32,
    pub own: i32,
    pub before_focus: u32,
    pub after_focus: u32,
    pub focus_equal: bool,
    pub before_point: Point,
    pub after_point: Point,
    pub now: f64,
}

#[derive(Clone, Copy)]
struct Event {
    sequence: u64,
    time: f64,
    source: i32,
    point: Option<Point>,
    activation: bool,
}

impl Event {
    fn is_external(self, target: i32, own: i32) -> bool {
        self.source >= 0 && self.source != target && self.source != own
    }
}

/// One immutable snapshot while shared with the main-thread probe. The Swift
/// monitor owns the lock and takes a copy before mutating a shared history.
#[derive(Clone, Default)]
pub struct History {
    sequence: u64,
    epoch: u64,
    healthy: bool,
    events: VecDeque<Event>,
}

impl History {
    pub fn set_healthy(&mut self, healthy: bool) {
        if healthy != self.healthy {
            self.epoch = self.epoch.wrapping_add(1);
        }
        self.healthy = healthy;
        if !healthy {
            self.events.clear();
        }
    }

    pub fn record(&mut self, source: i32, point: Option<Point>, activation: bool, time: f64) {
        self.sequence = self.sequence.wrapping_add(1);
        if self.events.len() == HISTORY_LIMIT {
            self.events.pop_front();
        }
        self.events.push_back(Event {
            sequence: self.sequence,
            time,
            source,
            point,
            activation,
        });
    }

    pub fn checkpoint(&self, time: f64) -> Checkpoint {
        Checkpoint {
            sequence: self.sequence,
            epoch: self.epoch,
            time,
            healthy: self.healthy,
        }
    }

    fn continuous(&self, checkpoint: Checkpoint) -> bool {
        self.healthy && checkpoint.healthy && self.epoch == checkpoint.epoch
    }

    pub fn pointer_evidence(
        &self,
        point: Point,
        checkpoint: Checkpoint,
        target: i32,
        own: i32,
        now: f64,
    ) -> Option<u64> {
        if !self.continuous(checkpoint) {
            return None;
        }
        // Filter by the checkpoint before choosing the newest point. Source,
        // freshness and coordinate checks apply to that event alone, so an
        // older matching human event cannot excuse a newer automated warp.
        let event = self
            .events
            .iter()
            .filter(|event| {
                event.sequence > checkpoint.sequence
                    && event.time >= checkpoint.time
                    && event.time <= now
                    && event.point.is_some()
            })
            .max_by_key(|event| event.sequence)?;
        let observed = event.point?;
        (now - event.time <= POINTER_WINDOW
            && event.is_external(target, own)
            && (observed.x - point.x).abs() <= POINT_TOLERANCE
            && (observed.y - point.y).abs() <= POINT_TOLERANCE)
            .then_some(event.sequence)
    }

    fn explains_activation(&self, checkpoint: Checkpoint, target: i32, own: i32, now: f64) -> bool {
        self.continuous(checkpoint)
            && self.events.iter().any(|event| {
                event.activation
                    && event.time >= checkpoint.time - ACTIVATION_WINDOW
                    && event.time <= now
                    && now - event.time <= ACTIVATION_WINDOW
                    && event.is_external(target, own)
            })
    }

    pub fn accept(&self, change: &Change, checkpoint: &mut Checkpoint) -> bool {
        if !matches!(change.before_focus, FOCUS_KNOWN | FOCUS_TRANSIENT)
            || !matches!(change.after_focus, FOCUS_KNOWN | FOCUS_TRANSIENT)
            || (change.before_pid != change.target && change.after_pid == change.target)
        {
            return false;
        }
        let focus_changed = change.before_pid != change.after_pid
            || change.before_focus != FOCUS_KNOWN
            || change.after_focus != FOCUS_KNOWN
            || !change.focus_equal;
        if focus_changed
            && (change.after_pid == change.target
                || !self.explains_activation(*checkpoint, change.target, change.own, change.now))
        {
            return false;
        }
        if change.before_point != change.after_point {
            let Some(sequence) = self.pointer_evidence(
                change.after_point,
                *checkpoint,
                change.target,
                change.own,
                change.now,
            ) else {
                return false;
            };
            checkpoint.sequence = sequence;
        }
        true
    }
}

#[no_mangle]
pub extern "C" fn adl_mac_semantic_history_new() -> *mut History {
    Box::into_raw(Box::default())
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_semantic_history_clone(history: *const History) -> *mut History {
    // The host keeps the original snapshot live for this synchronous call.
    match unsafe { history.as_ref() } {
        Some(history) => Box::into_raw(Box::new(history.clone())),
        None => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_semantic_history_free(history: *mut History) {
    if !history.is_null() {
        // Each Swift storage owner releases its opaque handle exactly once.
        drop(unsafe { Box::from_raw(history) });
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_semantic_history_set_healthy(
    history: *mut History,
    healthy: bool,
) {
    // Swift gives mutable calls exclusive access to their own snapshot.
    if let Some(history) = unsafe { history.as_mut() } {
        history.set_healthy(healthy);
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_semantic_history_record(
    history: *mut History,
    source: i32,
    has_point: bool,
    point: Point,
    activation: bool,
    time: f64,
) {
    if let Some(history) = unsafe { history.as_mut() } {
        history.record(source, has_point.then_some(point), activation, time);
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_semantic_history_checkpoint(
    history: *const History,
    time: f64,
) -> Checkpoint {
    unsafe { history.as_ref() }
        .map(|history| history.checkpoint(time))
        .unwrap_or_default()
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_semantic_pointer_evidence(
    history: *const History,
    point: Point,
    checkpoint: Checkpoint,
    target: i32,
    own: i32,
    now: f64,
) -> u64 {
    unsafe { history.as_ref() }
        .and_then(|history| history.pointer_evidence(point, checkpoint, target, own, now))
        // A matched sequence is strictly larger than the checkpoint sequence.
        .unwrap_or(0)
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_semantic_accept(
    history: *const History,
    change: *const Change,
    checkpoint: *mut Checkpoint,
) -> bool {
    // These borrows refer to the live snapshot and separate Swift stack values.
    match unsafe { (history.as_ref(), change.as_ref(), checkpoint.as_mut()) } {
        (Some(history), Some(change), Some(checkpoint)) => history.accept(change, checkpoint),
        _ => false,
    }
}

#[cfg(test)]
#[path = "semantic_tests.rs"]
mod tests;
