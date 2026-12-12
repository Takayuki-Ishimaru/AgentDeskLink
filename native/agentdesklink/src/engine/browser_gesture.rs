//! `adl_gesture` for isolated browser sessions.
//!
//! A gesture is a timed path inside a surface that the target's configuration names, on the
//! latest captured frame of a session whose revision has not moved. The driver proves the
//! document, viewport, surface geometry and every path point before each input event; this
//! layer decides who may ask: the target must opt in, the frame must be recent and current,
//! and the session must not have changed since the capture.

use super::{
    Backend, DENIED, Engine, Failure, INVALID, Permit, STALE, Session,
    TARGET, ToolReply, UNSUPPORTED, capture::MAX_CAPTURE_REPLIES, capture::visual_failure, content,
    decode, non_null_optional,
};
use crate::{audit::Event as AuditEvent, visual_store::VisualMetadata};
use adl_chromium_driver::{
    DriverError, GestureKind, GesturePoint, GestureRefusal, GestureRun, GestureSurface,
    GestureViewport, validate_gesture,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

/// The browser keeps a frame usable for gestures for 30 seconds (the desktop uses 5).
pub(super) const FRAME_MAX_AGE: Duration = Duration::from_secs(30);
const EXECUTED: &str = "input_sequence_completed";

const GESTURE_DISABLED: Failure = Failure(
    "E_POLICY_DENIED",
    "gesture_disabled: Gestures are not enabled for this target. Set browserTargets[].gestures.enabled with visual capture on the same target; the operation mode must not be read_only.",
);
const SURFACE_NOT_FOUND: Failure = Failure(
    "E_POLICY_DENIED",
    "gesture_surface_not_found: No gesture surface with this surface_id is configured for this target. List the permitted surface ids and their gesture kinds in the gesture_surfaces field of the target entry from adl_targets, then retry with one of them.",
);
const KIND_NOT_ALLOWED: Failure = Failure(
    "E_POLICY_DENIED",
    "gesture_kind_not_allowed: This gesture kind is not allowed on the named surface. Check gesture_surfaces in the target entry from adl_targets for the kinds each surface id supports, and use a supported kind.",
);
const CAPTURE_REQUIRED: Failure = Failure(
    "E_PRIVACY_BLOCKED",
    "Gestures need visual capture on the same target.",
);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    session_id: String,
    frame_id: String,
    expected_revision: u64,
    surface_id: String,
    kind: Kind,
    #[serde(default, deserialize_with = "non_null_optional")]
    swipe_backend: Option<SwipeBackend>,
    points: Vec<Point>,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Drag,
    Swipe,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum SwipeBackend {
    Scroll,
    Touch,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Point {
    x: f64,
    y: f64,
    t_ms: u32,
}

#[derive(Serialize)]
struct Executed {
    released_input: bool,
    kind: &'static str,
    points_executed: usize,
    verified: &'static str,
    input_backend: &'static str,
}

impl Request {
    fn valid(&self) -> bool {
        (1..=100).contains(&self.frame_id.len())
            && (1..=100).contains(&self.surface_id.len())
            && (1..=super::MAX_SAFE_REVISION).contains(&self.expected_revision)
            && (2..=64).contains(&self.points.len())
            && self.points[0].t_ms == 0
            && self.points.iter().all(|point| {
                point.t_ms <= 5000
                    && point.x.is_finite()
                    && point.y.is_finite()
                    && (0.0..=4096.0).contains(&point.x)
                    && (0.0..=4096.0).contains(&point.y)
            })
            && self.points.windows(2).all(|pair| pair[0].t_ms < pair[1].t_ms)
    }
}

pub(super) fn tool_schema() -> Value {
    let string = || json!({"type":"string"});
    json!({"name":"adl_gesture",
        "description":"Moves through a configured browser surface of the latest captured frame with trusted pointer or touch input and returns a fresh PNG and the release receipt. It never clicks.",
        "inputSchema":{"type":"object","additionalProperties":false,
            "required":["session_id","frame_id","expected_revision","surface_id","kind","points"],
            "properties":{"session_id":string(),"frame_id":string(),
                "expected_revision":{"type":"integer","minimum":1,"maximum":super::MAX_SAFE_REVISION},
                "surface_id":string(),"kind":{"enum":["drag","swipe"]},"swipe_backend":{"enum":["scroll","touch"]},
                "points":{"type":"array","minItems":2,"maxItems":64,"items":{"type":"object",
                    "additionalProperties":false,"required":["x","y","t_ms"],"properties":{
                        "x":{"type":"number","minimum":0,"maximum":4096},"y":{"type":"number","minimum":0,"maximum":4096},
                        "t_ms":{"type":"integer","minimum":0,"maximum":5000}}}}}},
        "annotations":{"readOnlyHint":false}})
}

pub(super) fn surface_rows(surfaces: &[GestureSurface]) -> Value {
    json!(surfaces
        .iter()
        .map(|surface| json!({"id":surface.id,
            "kinds":surface.kinds.iter().map(|kind| kind.name()).collect::<Vec<_>>()}))
        .collect::<Vec<_>>())
}

fn refusal(refusal: GestureRefusal) -> Failure {
    match (refusal.code, refusal.reason) {
        (_, Some("gesture_surface_not_found")) => SURFACE_NOT_FOUND,
        (_, Some("gesture_kind_not_allowed")) => KIND_NOT_ALLOWED,
        (_, Some("gesture_disabled")) => GESTURE_DISABLED,
        ("E_INVALID_ARGUMENT", _) => INVALID,
        ("E_STALE_STATE", _) => STALE,
        ("E_UNSUPPORTED_ACTION", _) => UNSUPPORTED,
        _ => DENIED,
    }
}

impl Engine {
    pub(super) fn has_browser_gestures(&self) -> bool {
        self.targets.values().any(|target| target.gestures.is_some())
    }

    /// Takes the call when its session is a browser session; desktop sessions stay with the physical-input path.
    pub(super) fn browser_gesture_tool(
        &self,
        args: &Value,
        cancelled: &AtomicBool,
    ) -> Option<ToolReply> {
        let id = args.get("session_id")?.as_str()?;
        let reference = self.session(id).ok()?;
        let mut session = self.lock(&reference, cancelled).ok()?;
        if !matches!(session.backend, Backend::Browser { .. }) {
            return None;
        }
        Some(
            self.browser_gesture(args.clone(), id, &mut session, cancelled)
                .unwrap_or_else(|error| content(Err(error)).into()),
        )
    }

    fn browser_gesture(
        &self,
        args: Value,
        id: &str,
        session: &mut Session,
        cancelled: &AtomicBool,
    ) -> Result<ToolReply, Failure> {
        self.check(cancelled)?;
        let request: Request = decode(args)?;
        if request.session_id != id || !request.valid() {
            return Err(INVALID);
        }
        let budget = Permit::reserve(&self.visual_outputs, MAX_CAPTURE_REPLIES)?;
        let target = self.targets.get(&session.target).ok_or(TARGET)?;
        if target.visual_masks.is_none() {
            return Err(CAPTURE_REQUIRED);
        }
        let surfaces = target.gestures.as_deref().ok_or(GESTURE_DISABLED)?;
        if !self.config.javascript
            || self.config.browser_launch_mode != adl_chromium_driver::BrowserLaunchMode::Headless
            || request.swipe_backend == Some(SwipeBackend::Scroll)
            || (request.kind == Kind::Drag && request.swipe_backend.is_some())
        {
            return Err(UNSUPPORTED);
        }
        // A frame is a claim about one revision of one session; anything older, foreign or aged out is refused.
        let frame = self
            .visuals
            .input_reference(id, &request.frame_id, FRAME_MAX_AGE)
            .map_err(visual_failure)?;
        self.current_frame(session, &frame, request.expected_revision)?;
        let epoch = frame.surface_epoch.clone().ok_or(STALE)?;
        let kind = match request.kind {
            Kind::Drag => GestureKind::Drag,
            Kind::Swipe => GestureKind::Swipe,
        };
        let points: Vec<GesturePoint> = request
            .points
            .iter()
            .map(|point| GesturePoint {
                x: point.x,
                y: point.y,
                t_ms: f64::from(point.t_ms),
            })
            .collect();
        let viewport = GestureViewport {
            width: f64::from(frame.viewport.width),
            height: f64::from(frame.viewport.height),
            scroll_x: frame.viewport.scroll_x,
            scroll_y: frame.viewport.scroll_y,
            device_scale_factor: frame.viewport.device_scale_factor,
        };
        validate_gesture(surfaces, &request.surface_id, kind, &points, viewport)
            .map_err(refusal)?;
        let expires = session.lease.deadline().ok_or(TARGET)?;
        self.check(cancelled)?;
        // A slow capture or a long wait must not let an aged frame drive input.
        self.visuals
            .assert_retained(id, &request.frame_id, Some(FRAME_MAX_AGE))
            .map_err(visual_failure)?;
        self.audit_event(AuditEvent::ActionStarted {
            session_id: id,
            action: "gesture",
        })?;
        let Backend::Browser { driver, origin } = &mut session.backend else {
            return Err(UNSUPPORTED);
        };
        let guard = || {
            self.check(cancelled).is_ok()
                && Instant::now() < expires
                && self
                    .visuals
                    .assert_retained(id, &request.frame_id, Some(FRAME_MAX_AGE))
                    .is_ok()
        };
        let run = GestureRun {
            surfaces,
            surface_id: &request.surface_id,
            kind,
            points: &points,
            viewport,
            epoch: &epoch,
            origin,
            all_operations: self.config.all_operations,
        };
        let result = driver.gesture_with_guard(&run, cancelled, &guard);
        match result {
            Ok(outcome) => {
                let executed = Executed {
                    released_input: true,
                    kind: kind.name(),
                    points_executed: outcome.points_executed,
                    verified: EXECUTED,
                    input_backend: match kind {
                        GestureKind::Drag => "mouse_drag",
                        GestureKind::Swipe => "touch_swipe",
                    },
                };
                let reply =
                    self.capture_input_result(id, session, ("gesture", executed), budget, cancelled)?;
                self.audit_event(AuditEvent::ActionCompleted {
                    session_id: id,
                    action: "gesture",
                })
                .map_err(|_| super::AUDIT_COMPLETION_UNCERTAIN)?;
                Ok(reply)
            }
            Err(error) => {
                if error == DriverError::InteractionInterrupted {
                    // Input went out, so every coordinate retained from before it describes a page that has changed.
                    self.visuals.drop_session(id);
                }
                Err(self
                    .finish_browser_interaction::<()>(id, session, Err(error), cancelled)
                    .err()
                    .unwrap_or(super::INTERNAL))
            }
        }
    }

    /// The frame must be the one the caller named at the revision the session still has.
    fn current_frame(
        &self,
        session: &Session,
        frame: &VisualMetadata,
        expected_revision: u64,
    ) -> Result<(), Failure> {
        if frame.revision != expected_revision
            || session.revision != frame.revision
            || session.target != frame.target_id
        {
            return Err(STALE);
        }
        Ok(())
    }
}

