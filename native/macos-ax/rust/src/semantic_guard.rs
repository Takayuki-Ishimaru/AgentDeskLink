//! Focus / pointer guard for semantic (background) operations. Input metadata
//! only: never key codes, characters, flags or field values. An external event
//! explains only its own kind of change; it is never permission for the
//! automated application to acquire foreground/focus or post input.
use crate::semantic::{
    Change, Checkpoint, History, Point, FOCUS_DENIED, FOCUS_KNOWN, FOCUS_TRANSIENT,
};

// CGEventType raw values.
pub const EVENT_LEFT_MOUSE_DOWN: u32 = 1;
pub const EVENT_LEFT_MOUSE_UP: u32 = 2;
pub const EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
pub const EVENT_RIGHT_MOUSE_UP: u32 = 4;
pub const EVENT_MOUSE_MOVED: u32 = 5;
pub const EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
pub const EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
pub const EVENT_KEY_DOWN: u32 = 10;
pub const EVENT_KEY_UP: u32 = 11;
pub const EVENT_FLAGS_CHANGED: u32 = 12;
pub const EVENT_SCROLL_WHEEL: u32 = 22;
pub const EVENT_OTHER_MOUSE_DOWN: u32 = 25;
pub const EVENT_OTHER_MOUSE_UP: u32 = 26;
pub const EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;
pub const EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
pub const EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;
pub const EVENT_NULL: u32 = 0;

pub const SEMANTIC_INPUT_TYPES: [u32; 9] = [
    EVENT_MOUSE_MOVED,
    EVENT_LEFT_MOUSE_DRAGGED,
    EVENT_RIGHT_MOUSE_DRAGGED,
    EVENT_OTHER_MOUSE_DRAGGED,
    EVENT_LEFT_MOUSE_DOWN,
    EVENT_RIGHT_MOUSE_DOWN,
    EVENT_OTHER_MOUSE_DOWN,
    EVENT_KEY_DOWN,
    EVENT_FLAGS_CHANGED,
];

/// The `CGEventMask` of the listen-only semantic tap.
pub fn semantic_input_mask() -> u64 {
    SEMANTIC_INPUT_TYPES
        .iter()
        .fold(0_u64, |mask, kind| mask | (1_u64 << kind))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputKind {
    pub pointer: bool,
    pub activation: bool,
}

pub fn semantic_input_kind(event_type: u32) -> Option<InputKind> {
    let (pointer, activation) = match event_type {
        EVENT_MOUSE_MOVED
        | EVENT_LEFT_MOUSE_DRAGGED
        | EVENT_RIGHT_MOUSE_DRAGGED
        | EVENT_OTHER_MOUSE_DRAGGED => (true, false),
        EVENT_LEFT_MOUSE_DOWN | EVENT_RIGHT_MOUSE_DOWN | EVENT_OTHER_MOUSE_DOWN => (true, true),
        EVENT_KEY_DOWN | EVENT_FLAGS_CHANGED => (false, true),
        _ => return None,
    };
    Some(InputKind {
        pointer,
        activation,
    })
}

/// AX failure remains explicit. A transient foreign-application read during
/// an observed user activation is different from an empty/unsupported focus value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusRead {
    Known,
    Transient,
    Denied,
}

impl FocusRead {
    fn raw(self) -> u32 {
        match self {
            Self::Known => FOCUS_KNOWN,
            Self::Transient => FOCUS_TRANSIENT,
            Self::Denied => FOCUS_DENIED,
        }
    }
}

pub fn consuming_pointer(checkpoint: Checkpoint, sequence: u64) -> Checkpoint {
    Checkpoint {
        sequence: checkpoint.sequence.max(sequence),
        ..checkpoint
    }
}

pub struct Transition {
    pub before_pid: i32,
    pub after_pid: i32,
    pub target: i32,
    pub own: i32,
    pub before_focus: FocusRead,
    pub after_focus: FocusRead,
    pub focus_equal: bool,
    pub before_point: Point,
    pub after_point: Point,
    pub now: f64,
}

/// The next checkpoint, or `None` when the change is not explained.
pub fn semantic_transition(
    history: &History,
    checkpoint: Checkpoint,
    change: &Transition,
) -> Option<Checkpoint> {
    let change = Change {
        before_pid: change.before_pid,
        after_pid: change.after_pid,
        target: change.target,
        own: change.own,
        before_focus: change.before_focus.raw(),
        after_focus: change.after_focus.raw(),
        focus_equal: change.focus_equal,
        before_point: change.before_point,
        after_point: change.after_point,
        now: change.now,
    };
    let mut next = checkpoint;
    history.accept(&change, &mut next).then_some(next)
}

pub fn permits_semantic_change(
    history: &History,
    checkpoint: Checkpoint,
    change: &Transition,
) -> bool {
    semantic_transition(history, checkpoint, change).is_some()
}

/// Avoid pairing a cursor position sampled before an input event with history
/// sampled after it. Re-sample reads only; never repeat the AX mutation.
pub fn coherent_semantic_cursor(
    mut history: impl FnMut() -> History,
    mut point: impl FnMut() -> Option<Point>,
) -> Option<(Point, History)> {
    for _ in 0..4 {
        let before = history().checkpoint(0.0);
        let current = point()?;
        let snapshot = history();
        let after = snapshot.checkpoint(0.0);
        if before.sequence == after.sequence
            && before.epoch == after.epoch
            && before.healthy == after.healthy
        {
            return Some((current, snapshot));
        }
    }
    None
}

/// Focused application state read on the main thread. `E` is the platform's
/// element reference; identity is `PartialEq`.
#[derive(Clone, Debug)]
pub struct Probe<E> {
    pub pid: i32,
    pub focused_app: Option<E>,
    pub focused_window: Option<E>,
    pub focused: Option<E>,
    pub point: Point,
}

impl<E: PartialEq> Probe<E> {
    pub fn matches(&self, other: &Self) -> bool {
        self.pid == other.pid
            && self.point == other.point
            && self.focused_app == other.focused_app
            && self.focused_window == other.focused_window
            && self.focused == other.focused
    }
}

#[derive(Clone, Debug)]
pub struct SemanticProbe<E> {
    pub state: Probe<E>,
    pub focus_read: FocusRead,
}

pub struct SemanticGuardState<E> {
    anchor: SemanticProbe<E>,
    checkpoint: Checkpoint,
    target: i32,
    own: i32,
}

impl<E: PartialEq> SemanticGuardState<E> {
    pub fn new(anchor: SemanticProbe<E>, checkpoint: Checkpoint, target: i32, own: i32) -> Self {
        Self {
            anchor,
            checkpoint,
            target,
            own,
        }
    }

    pub fn anchor(&self) -> &SemanticProbe<E> {
        &self.anchor
    }

    pub fn accept(&mut self, after: SemanticProbe<E>, history: &History, now: f64) -> bool {
        let before = &self.anchor;
        let focus_equal = before.state.focused_app == after.state.focused_app
            && before.state.focused_window == after.state.focused_window
            && before.state.focused == after.state.focused;
        let Some(next) = semantic_transition(
            history,
            self.checkpoint,
            &Transition {
                before_pid: before.state.pid,
                after_pid: after.state.pid,
                target: self.target,
                own: self.own,
                before_focus: before.focus_read,
                after_focus: after.focus_read,
                focus_equal,
                before_point: before.state.point,
                after_point: after.state.point,
                now,
            },
        ) else {
            return false;
        };
        self.checkpoint = next;
        self.anchor = after;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(x: f64, y: f64) -> Point {
        Point { x, y }
    }

    fn history(healthy: bool) -> History {
        let mut value = History::default();
        value.set_healthy(healthy);
        value
    }

    #[allow(clippy::too_many_arguments)]
    fn permits(
        h: &History,
        c: Checkpoint,
        point: Point,
        before_pid: i32,
        after_pid: i32,
        before_focus: FocusRead,
        after_focus: FocusRead,
        focus_equal: bool,
        now: f64,
    ) -> bool {
        permits_semantic_change(
            h,
            c,
            &Transition {
                before_pid,
                after_pid,
                target: 20,
                own: 30,
                before_focus,
                after_focus,
                focus_equal,
                before_point: Point::default(),
                after_point: point,
                now,
            },
        )
    }

    // The common case of the Swift `permits` helper.
    fn ok(h: &History, c: Checkpoint) -> bool {
        permits(h, c, pt(4.0, 0.0), 10, 10, FocusRead::Known, FocusRead::Known, true, 10.02)
    }

    fn ok_at(h: &History, c: Checkpoint, point: Point, now: f64) -> bool {
        permits(h, c, point, 10, 10, FocusRead::Known, FocusRead::Known, true, now)
    }

    fn still(h: &History, c: Checkpoint) -> bool {
        ok_at(h, c, Point::default(), 10.02)
    }

    fn still_to(h: &History, c: Checkpoint, after_pid: i32) -> bool {
        permits(h, c, Point::default(), 10, after_pid, FocusRead::Known, FocusRead::Known, true, 10.02)
    }

    fn still_unfocused(h: &History, c: Checkpoint) -> bool {
        permits(h, c, Point::default(), 10, 10, FocusRead::Known, FocusRead::Known, false, 10.02)
    }

    // tests/main.swift: "semantic: event classification shares the actual
    // listen-only tap mask and excludes unrelated events"
    #[test]
    fn event_classification_shares_the_listen_only_tap_mask_and_excludes_unrelated_events() {
        let mut unique = SEMANTIC_INPUT_TYPES.to_vec();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 9);
        for kind in SEMANTIC_INPUT_TYPES {
            assert!(semantic_input_kind(kind).is_some());
            assert_ne!(semantic_input_mask() & (1 << kind), 0);
        }
        for kind in [
            EVENT_SCROLL_WHEEL,
            EVENT_LEFT_MOUSE_UP,
            EVENT_KEY_UP,
            EVENT_TAP_DISABLED_BY_TIMEOUT,
            EVENT_NULL,
        ] {
            assert!(semantic_input_kind(kind).is_none());
        }
        assert_eq!(
            semantic_input_kind(EVENT_MOUSE_MOVED),
            Some(InputKind { pointer: true, activation: false })
        );
        assert_eq!(
            semantic_input_kind(EVENT_LEFT_MOUSE_DOWN),
            Some(InputKind { pointer: true, activation: true })
        );
        assert_eq!(
            semantic_input_kind(EVENT_KEY_DOWN),
            Some(InputKind { pointer: false, activation: true })
        );
    }

    // "semantic: stable observations retain strict fallback when monitor unavailable"
    #[test]
    fn stable_observations_retain_strict_fallback_when_monitor_unavailable() {
        let h = history(false);
        let c = h.checkpoint(10.0);
        assert!(ok_at(&h, c, Point::default(), 10.02));
        assert!(!ok(&h, c));
        assert!(!still_to(&h, c, 40));
        assert!(!still_unfocused(&h, c));
    }

    // "semantic: matching fresh external pointer movement is accepted, without an AX replay"
    #[test]
    fn matching_fresh_external_pointer_movement_is_accepted_without_an_ax_replay() {
        let mut h = history(true);
        let c = h.checkpoint(10.0);
        h.record(0, Some(pt(4.0, 0.0)), false, 10.01);
        assert!(ok(&h, c));
        assert!(!ok_at(&h, c, pt(40.0, 0.0), 10.02));
    }

    // "semantic: stale prior future and negative-source pointer evidence cannot excuse a warp"
    #[test]
    fn stale_prior_future_and_negative_source_pointer_evidence_cannot_excuse_a_warp() {
        for mode in 0..4 {
            let mut h = history(true);
            if mode == 1 {
                h.record(0, Some(pt(4.0, 0.0)), false, 9.99);
            }
            let c = h.checkpoint(10.0);
            if mode != 1 {
                let source = if mode == 3 { -1 } else { 0 };
                let time = match mode {
                    0 => 10.001,
                    2 => 11.0,
                    _ => 10.01,
                };
                h.record(source, Some(pt(4.0, 0.0)), false, time);
            }
            let now = if mode == 0 { 15.10 } else { 10.02 };
            assert!(!ok_at(&h, c, pt(4.0, 0.0), now), "mode {mode}");
        }
    }

    // "semantic: target and helper input never explain cursor or activation changes"
    #[test]
    fn target_and_helper_input_never_explain_cursor_or_activation_changes() {
        for source in [20, 30] {
            let mut h = history(true);
            let c = h.checkpoint(10.0);
            h.record(source, Some(pt(4.0, 0.0)), true, 10.01);
            assert!(!ok(&h, c));
            assert!(!still_to(&h, c, 40));
        }
    }

    // "semantic: pointer input cannot authorize an unrelated focus or application change"
    #[test]
    fn pointer_input_cannot_authorize_an_unrelated_focus_or_application_change() {
        let mut h = history(true);
        let c = h.checkpoint(10.0);
        h.record(0, Some(pt(4.0, 0.0)), false, 10.01);
        assert!(!permits(&h, c, pt(4.0, 0.0), 10, 40, FocusRead::Known, FocusRead::Known, true, 10.02));
        assert!(!permits(&h, c, pt(4.0, 0.0), 10, 10, FocusRead::Known, FocusRead::Known, false, 10.02));
    }

    // "semantic: external activation permits switching outside the target,
    // independent of pointer proof"
    #[test]
    fn external_activation_permits_switching_outside_the_target() {
        let mut h = history(true);
        let c = h.checkpoint(10.0);
        h.record(0, None, true, 10.01);
        assert!(still_to(&h, c, 40));
        assert!(still_unfocused(&h, c));
        assert!(!permits(&h, c, pt(4.0, 0.0), 10, 40, FocusRead::Known, FocusRead::Known, true, 10.02));
    }

    // "semantic: target focus theft is rejected even while a user is switching and moving"
    #[test]
    fn target_focus_theft_is_rejected_even_while_a_user_is_switching_and_moving() {
        let mut h = history(true);
        let c = h.checkpoint(10.0);
        h.record(0, Some(pt(4.0, 0.0)), true, 10.01);
        assert!(!permits(&h, c, pt(4.0, 0.0), 10, 20, FocusRead::Known, FocusRead::Known, true, 10.02));
        assert!(!permits(&h, c, pt(4.0, 0.0), 20, 20, FocusRead::Known, FocusRead::Known, false, 10.02));
        assert!(permits(&h, c, pt(4.0, 0.0), 20, 40, FocusRead::Known, FocusRead::Known, true, 10.02));
    }

    // "semantic: transient foreign AX reads require activation, permission errors remain fatal"
    #[test]
    fn transient_foreign_ax_reads_require_activation_and_permission_errors_remain_fatal() {
        let mut h = history(true);
        let c = h.checkpoint(10.0);
        let at = |before: FocusRead, after: FocusRead, before_pid: i32, after_pid: i32, h: &History| {
            permits(h, c, Point::default(), before_pid, after_pid, before, after, true, 10.02)
        };
        assert!(!at(FocusRead::Known, FocusRead::Transient, 10, 10, &h));
        h.record(0, None, true, 10.01);
        assert!(at(FocusRead::Known, FocusRead::Transient, 10, 10, &h));
        assert!(!at(FocusRead::Denied, FocusRead::Known, 10, 10, &h));
        assert!(!at(FocusRead::Known, FocusRead::Denied, 10, 10, &h));
        assert!(!at(FocusRead::Known, FocusRead::Transient, 20, 20, &h));
    }

    // "semantic: loss or restart of input monitoring invalidates evidence for the active operation"
    #[test]
    fn loss_or_restart_of_input_monitoring_invalidates_evidence_for_the_active_operation() {
        let mut h = history(true);
        let c = h.checkpoint(10.0);
        h.record(0, Some(pt(4.0, 0.0)), true, 10.01);
        h.set_healthy(false);
        assert!(!ok(&h, c));
        h.set_healthy(true);
        h.record(0, Some(pt(4.0, 0.0)), true, 10.015);
        assert!(!ok(&h, c));
        assert!(!still_to(&h, c, 40));
        assert!(still(&h, c));
    }

    // "semantic: rounding tolerance is bounded and keyboard activity cannot explain cursor movement"
    #[test]
    fn rounding_tolerance_is_bounded_and_keyboard_activity_cannot_explain_cursor_movement() {
        let mut h = history(true);
        let c = h.checkpoint(10.0);
        h.record(0, Some(pt(4.0, 0.0)), false, 10.01);
        assert!(ok_at(&h, c, pt(4.5, 0.5), 10.02));
        assert!(!ok_at(&h, c, pt(4.51, 0.0), 10.02));
        let mut keyboard = history(true);
        let key_checkpoint = keyboard.checkpoint(10.0);
        keyboard.record(0, None, true, 10.01);
        assert!(!ok(&keyboard, key_checkpoint));
    }

    // "semantic: bounded event retention evicts old proof and retains the newest event"
    #[test]
    fn bounded_event_retention_evicts_old_proof_and_retains_the_newest_event() {
        let mut h = history(true);
        let c = h.checkpoint(10.0);
        h.record(0, Some(pt(4.0, 0.0)), true, 10.01);
        for _ in 0..512 {
            h.record(0, None, false, 10.01);
        }
        assert!(!ok(&h, c));
        assert!(!still_to(&h, c, 40));
        h.record(0, Some(pt(4.0, 0.0)), true, 10.015);
        assert!(ok(&h, c));
        assert!(still_to(&h, c, 40));
    }

    // "semantic: accepted pointer position stays valid when the user pauses, proof cannot be reused"
    #[test]
    fn accepted_pointer_position_stays_valid_when_the_user_pauses_and_proof_cannot_be_reused() {
        let mut h = history(true);
        let c = h.checkpoint(10.0);
        h.record(0, Some(pt(4.0, 0.0)), false, 10.01);
        let evidence = h
            .pointer_evidence(pt(4.0, 0.0), c, 20, 30, 10.02)
            .expect("fresh external pointer evidence");
        let consumed = consuming_pointer(c, evidence);
        assert!(!ok(&h, consumed));
        // The main-thread guard advances its anchor to the accepted point, so no
        // proof is needed while the observed cursor remains there.
        assert!(permits_semantic_change(
            &h,
            consumed,
            &Transition {
                before_pid: 10,
                after_pid: 10,
                target: 20,
                own: 30,
                before_focus: FocusRead::Known,
                after_focus: FocusRead::Known,
                focus_equal: true,
                before_point: pt(4.0, 0.0),
                after_point: pt(4.0, 0.0),
                now: 10.2,
            }
        ));
        h.record(0, Some(pt(8.0, 0.0)), false, 10.21);
        assert!(h
            .pointer_evidence(pt(8.0, 0.0), consumed, 20, 30, 10.22)
            .is_some());
    }

    fn observation(pid: i32, x: f64, focus: FocusRead) -> SemanticProbe<u32> {
        SemanticProbe {
            state: Probe {
                pid,
                focused_app: Some(pid as u32),
                focused_window: None,
                focused: None,
                point: pt(x, 0.0),
            },
            focus_read: focus,
        }
    }

    // "semantic: production state machine follows continuous input and pauses for 1000 virtual samples"
    #[test]
    fn production_state_machine_follows_continuous_input_and_pauses_for_1000_virtual_samples() {
        let mut h = history(true);
        let mut state =
            SemanticGuardState::new(observation(10, 0.0, FocusRead::Known), h.checkpoint(10.0), 20, 30);
        let mut x = 0.0;
        for i in 1..=1000 {
            let time = 10.0 + f64::from(i) * 0.01;
            if i % 10 < 7 {
                x += 1.0;
                h.record(0, Some(pt(x, 0.0)), false, time - 0.001);
            }
            assert!(state.accept(observation(10, x, FocusRead::Known), &h, time), "sample {i}");
        }
        assert!(!state.accept(observation(10, x - 1.0, FocusRead::Known), &h, 20.001));
    }

    // "semantic: state machine follows external activation but never allows a return to the target"
    #[test]
    fn state_machine_follows_external_activation_but_never_allows_a_return_to_the_target() {
        let mut h = history(true);
        let mut state =
            SemanticGuardState::new(observation(10, 0.0, FocusRead::Known), h.checkpoint(10.0), 20, 30);
        h.record(0, None, true, 10.01);
        assert!(state.accept(observation(40, 0.0, FocusRead::Known), &h, 10.02));
        assert!(state.accept(observation(40, 0.0, FocusRead::Known), &h, 10.4));
        h.record(0, None, true, 10.41);
        assert!(!state.accept(observation(20, 0.0, FocusRead::Known), &h, 10.42));
        assert_eq!(state.anchor().state.pid, 40);
    }

    // "semantic: older matching coordinates cannot excuse a warp after a newer pointer event"
    #[test]
    fn older_matching_coordinates_cannot_excuse_a_warp_after_a_newer_pointer_event() {
        let mut h = history(true);
        let c = h.checkpoint(10.0);
        h.record(0, Some(pt(4.0, 0.0)), false, 10.01);
        h.record(0, Some(pt(8.0, 0.0)), false, 10.015);
        assert!(!ok(&h, c));
        assert!(ok_at(&h, c, pt(8.0, 0.0), 10.02));
        h.record(20, Some(pt(4.0, 0.0)), false, 10.018);
        assert!(!ok(&h, c));
        assert!(!ok_at(&h, c, pt(8.0, 0.0), 10.02));
    }

    // "semantic: AX IPC delay does not expire valid motion before the first post-dispatch sample"
    #[test]
    fn ax_ipc_delay_does_not_expire_valid_motion_before_the_first_post_dispatch_sample() {
        let mut h = history(true);
        let c = h.checkpoint(10.0);
        h.record(0, Some(pt(4.0, 0.0)), false, 10.01);
        assert!(ok_at(&h, c, pt(4.0, 0.0), 10.2));
        assert!(ok_at(&h, c, pt(4.0, 0.0), 14.9));
        assert!(!ok_at(&h, c, pt(4.0, 0.0), 15.1));
        h.record(0, Some(pt(8.0, 0.0)), false, 10.05);
        assert!(!ok_at(&h, c, pt(4.0, 0.0), 10.2));
    }

    // "semantic: cursor/history race retries only reads and returns one coherent generation"
    #[test]
    fn cursor_history_race_retries_only_reads_and_returns_one_coherent_generation() {
        let mut h = history(true);
        let mut reads = 0;
        let mut points = 0;
        let value = coherent_semantic_cursor(
            || {
                reads += 1;
                if reads == 2 {
                    h.record(0, Some(pt(4.0, 0.0)), false, 10.01);
                }
                h.clone()
            },
            || {
                points += 1;
                Some(if points == 1 { Point::default() } else { pt(4.0, 0.0) })
            },
        );
        let (point, snapshot) = value.unwrap();
        assert_eq!((reads, points), (4, 2));
        assert_eq!(point, pt(4.0, 0.0));
        assert_eq!(snapshot.checkpoint(0.0).sequence, 1);
    }

    // "semantic: cursor read convergence is bounded and missing cursor cannot invent a safe value"
    #[test]
    fn cursor_read_convergence_is_bounded_and_missing_cursor_cannot_invent_a_safe_value() {
        let mut h = history(true);
        let mut reads = 0;
        let unstable = coherent_semantic_cursor(
            || {
                reads += 1;
                h.record(0, Some(Point::default()), false, 10.0);
                h.clone()
            },
            || Some(Point::default()),
        );
        assert!(unstable.is_none());
        assert_eq!(reads, 8);
        let stable = history(true);
        assert!(coherent_semantic_cursor(|| stable.clone(), || None).is_none());
    }
}
