//! Trusted pointer and touch gestures on explicitly configured, measured surfaces.
//!
//! A gesture is a path of timed points inside one surface that a capture measured.
//! Every input event is preceded by a fresh proof that the document, viewport, surface
//! geometry and every path point are unchanged and contain no protected, interactive
//! or consequential element. Any doubt stops the path and releases whatever is held.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use adl_browser_runtime::gesture;
use adl_browser_runtime::input::{MouseStep, Point, TouchPhase, mouse_packet, touch};
use serde_json::{Value, json};
use url::Url;

use crate::drag::{CLEANUP, authorized, guard_value};
use crate::{Chromium, DriverError as Error, Result, check};

const PROBE: &str = include_str!("gesture_probe.js");
const WORLD: &str = "adl-gesture";
const LIMIT: Duration = Duration::from_secs(25);
const CLEANUP_TIME: Duration = Duration::from_millis(750);
const SLICE: Duration = Duration::from_millis(10);
const MAX_SURFACES: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GestureKind {
    Drag,
    Swipe,
}

impl GestureKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Drag => "drag",
            Self::Swipe => "swipe",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GestureSurface {
    pub id: String,
    pub selector: String,
    pub kinds: Vec<GestureKind>,
}

impl GestureSurface {
    /// The selector accepted by the in-page measurement: standard CSS, optionally `css=`-prefixed.
    pub fn css(&self) -> &str {
        self.selector.strip_prefix("css=").unwrap_or(&self.selector)
    }
}

/// A selector the gesture surface can resolve. It must be plain CSS the browser validates.
pub fn valid_gesture_selector(selector: &str) -> bool {
    let css = selector.strip_prefix("css=").unwrap_or(selector);
    // Other Playwright selector engines (`text=`, `xpath=`, `role=`, chained `>>`) are not CSS.
    let engine = css
        .split_once('=')
        .is_some_and(|(name, _)| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphabetic() || byte == b'-'));
    crate::valid_mask_selector(css)
        && !engine
        && !css.starts_with("//")
        && !css.contains(">>")
        && !css.contains('\0')
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GestureBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl GestureBox {
    fn json(self) -> Value {
        json!({"x":self.x,"y":self.y,"width":self.width,"height":self.height})
    }

    fn from_value(value: &Value) -> Option<Self> {
        let number = |key: &str| value[key].as_f64().filter(|number| number.is_finite());
        Some(Self {
            x: number("x")?,
            y: number("y")?,
            width: number("width")?,
            height: number("height")?,
        })
    }
}

/// The measured boxes of the configured surfaces in one document, as a capture saw them.
#[derive(Clone, Debug, PartialEq)]
pub struct GestureGeometry {
    document: String,
    boxes: BTreeMap<String, GestureBox>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GesturePoint {
    pub x: f64,
    pub y: f64,
    pub t_ms: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GestureViewport {
    pub width: f64,
    pub height: f64,
    pub scroll_x: f64,
    pub scroll_y: f64,
    pub device_scale_factor: f64,
}

impl GestureViewport {
    fn json(self) -> Value {
        json!({"width":self.width,"height":self.height,"scroll_x":self.scroll_x,
            "scroll_y":self.scroll_y,"device_scale_factor":self.device_scale_factor})
    }
}

pub struct GestureRun<'a> {
    pub surfaces: &'a [GestureSurface],
    pub surface_id: &'a str,
    pub kind: GestureKind,
    pub points: &'a [GesturePoint],
    /// The viewport the retained frame described.
    pub viewport: GestureViewport,
    /// The geometry epoch the retained frame carries.
    pub epoch: &'a str,
    /// The origin this session was admitted for.
    pub origin: &'a str,
    /// `allowAllOperations`: the surface may contain interactive widgets and a
    /// swipe may start on a surface that handles touch itself. Protected
    /// regions and SECRET/UNKNOWN classifications still block the gesture.
    pub all_operations: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GestureOutcome {
    pub points_executed: usize,
}

/// A refusal from the shared validation, before any browser state is touched.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GestureRefusal {
    pub code: &'static str,
    pub reason: Option<&'static str>,
}

fn static_code(code: &str) -> &'static str {
    match code {
        "E_POLICY_DENIED" => "E_POLICY_DENIED",
        "E_STALE_STATE" => "E_STALE_STATE",
        "E_UNSUPPORTED_ACTION" => "E_UNSUPPORTED_ACTION",
        "E_INVALID_ARGUMENT" => "E_INVALID_ARGUMENT",
        _ => "E_INTERNAL",
    }
}

fn static_reason(reason: &str) -> Option<&'static str> {
    match reason {
        "gesture_disabled" => Some("gesture_disabled"),
        "gesture_surface_not_found" => Some("gesture_surface_not_found"),
        "gesture_kind_not_allowed" => Some("gesture_kind_not_allowed"),
        _ => None,
    }
}

fn policy_json(surfaces: &[GestureSurface]) -> Value {
    json!({"enabled":true,"surfaces":surfaces.iter().map(|surface| json!({
        "id":surface.id,"selector":surface.css(),
        "kinds":surface.kinds.iter().map(|kind| kind.name()).collect::<Vec<_>>()})).collect::<Vec<_>>()})
}

fn plan_json(run: &GestureRun<'_>) -> Value {
    json!({"surface_id":run.surface_id,"kind":run.kind.name(),
        "points":run.points.iter().map(|point| json!({"x":point.x,"y":point.y,"t_ms":point.t_ms})).collect::<Vec<_>>()})
}

fn reference_json(viewport: GestureViewport) -> Value {
    json!({"coordinate_space":"viewport_css_pixels","viewport":viewport.json()})
}

/// Shared validation of a gesture plan against the configured surfaces and a frame's viewport.
pub fn validate_gesture(
    surfaces: &[GestureSurface],
    surface_id: &str,
    kind: GestureKind,
    points: &[GesturePoint],
    viewport: GestureViewport,
) -> std::result::Result<(), GestureRefusal> {
    let run = GestureRun {
        surfaces,
        surface_id,
        kind,
        points,
        viewport,
        epoch: "",
        origin: "",
        all_operations: false,
    };
    let checked = gesture::validate(&plan_json(&run), &policy_json(surfaces), &reference_json(viewport));
    if checked["ok"] == true {
        return Ok(());
    }
    Err(GestureRefusal {
        code: static_code(checked["code"].as_str().unwrap_or("")),
        reason: checked["reason"].as_str().and_then(static_reason),
    })
}

/// A pointer gesture is not a click: its press and release carry no click count, so the page
/// never receives a synthesized `click` on whatever happens to be under the pointer.
fn mouse_json(step: MouseStep, point: Point) -> Option<Value> {
    let click = matches!(step, MouseStep::Press | MouseStep::Release);
    let mut packet = serde_json::to_value(mouse_packet(step, point)).ok()?;
    if click {
        packet["clickCount"] = json!(0);
    }
    Some(packet)
}

fn refusal_error(refusal: &GestureRefusal) -> Error {
    match refusal.code {
        "E_INVALID_ARGUMENT" => Error::InvalidInput,
        "E_STALE_STATE" => Error::Stale,
        "E_UNSUPPORTED_ACTION" => Error::Unsupported,
        _ => Error::Denied,
    }
}

#[derive(Default)]
pub(crate) struct Proofs {
    latest: Option<(String, GestureGeometry)>,
}

#[derive(Default)]
struct Progress {
    sent: bool,
    mouse_down: bool,
    touching: bool,
    last: Option<(f64, f64)>,
    dragging: bool,
    emulating_touch: bool,
    release_sent: bool,
    executed: usize,
}

struct Armed {
    context: i64,
    selector: String,
}

impl Chromium {
    /// Measure every configured surface now. A missing, ambiguous or unmeasurable surface is simply absent.
    pub fn measure_gesture_surfaces(
        &mut self,
        surfaces: &[GestureSurface],
        cancel: &AtomicBool,
    ) -> Result<GestureGeometry> {
        let until = Instant::now() + crate::OPERATION;
        check(until, cancel)?;
        if surfaces.len() > MAX_SURFACES {
            return Err(Error::Denied);
        }
        let document = self.gesture_document(until, cancel)?;
        let mut boxes = BTreeMap::new();
        if self.active.as_ref().is_none_or(|active| !active.javascript) {
            return Ok(GestureGeometry { document, boxes });
        }
        let context = self.gesture_world(until, cancel)?;
        for surface in surfaces {
            check(until, cancel)?;
            let selector = serde_json::to_string(surface.css()).map_err(|_| Error::InvalidInput)?;
            let measured = self.gesture_eval(
                context,
                &format!("adlGesture.measure({selector})"),
                until,
                cancel,
            );
            let measured = match measured {
                Ok(measured) => measured,
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(Error::Timeout) => return Err(Error::Timeout),
                Err(_) => continue,
            };
            if let Some(found) = GestureBox::from_value(&measured["box"])
                && measured["count"] == 1
            {
                boxes.insert(surface.id.clone(), found);
            }
        }
        if self.gesture_document(until, cancel)? != document {
            return Err(Error::Stale);
        }
        Ok(GestureGeometry { document, boxes })
    }

    /// Retain the geometry a capture observed under an epoch. Only the latest capture can ever be used.
    pub fn retain_gesture_geometry(&mut self, epoch: String, geometry: GestureGeometry) {
        self.gestures.latest = Some((epoch, geometry));
    }

    pub fn forget_gesture_geometry(&mut self) {
        self.gestures.latest = None;
    }

    /// Run one verified gesture. Errors after input began leave the page quiescent: a pressed
    /// button or touch is released first, and `InteractionInterrupted` says input was sent.
    pub fn gesture_with_guard(
        &mut self,
        run: &GestureRun<'_>,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<GestureOutcome> {
        let until = Instant::now() + LIMIT;
        check(until, cancel)?;
        validate_gesture(run.surfaces, run.surface_id, run.kind, run.points, run.viewport)
            .map_err(|refusal| refusal_error(&refusal))?;
        if !self.active.as_ref().is_some_and(|active| active.javascript) {
            return Err(Error::Unsupported);
        }
        let surface = run
            .surfaces
            .iter()
            .find(|surface| surface.id == run.surface_id)
            .ok_or(Error::Denied)?;
        let proof = match &self.gestures.latest {
            Some((epoch, geometry)) if epoch == run.epoch => geometry.clone(),
            _ => return Err(Error::Stale),
        };
        let captured = proof.boxes.get(&surface.id).copied();
        let mut progress = Progress::default();
        let armed = self.arm_gesture(surface, run, &proof.document, until, cancel);
        let action = match &armed {
            Ok(armed) => self.gesture_path(
                armed, run, &proof.document, captured, until, cancel, can_apply, &mut progress,
            ),
            Err(error) => Err(*error),
        };
        let cleanup = self.finish_gesture(&progress);
        if cleanup.is_err() || (progress.release_sent && action.is_err()) {
            self.close();
            return Err(Error::InteractionUncertain);
        }
        if progress.sent {
            self.semantic_refs.clear();
            self.pending_form = None;
            self.gestures.latest = None;
            if action.is_err() {
                return Err(Error::InteractionInterrupted);
            }
        }
        action.map(|()| GestureOutcome {
            points_executed: progress.executed,
        })
    }

    fn arm_gesture(
        &mut self,
        surface: &GestureSurface,
        run: &GestureRun<'_>,
        document: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<Armed> {
        let (url, _) = self.current.clone().ok_or(Error::Browser)?;
        let admitted = Url::parse(&url)
            .map(|url| url.origin().ascii_serialization())
            .is_ok_and(|origin| origin == run.origin && origin != "null");
        if !admitted {
            return Err(Error::Denied);
        }
        if self.gesture_document(until, cancel)? != document {
            return Err(Error::Stale);
        }
        let context = self.gesture_world(until, cancel)?;
        let selector = surface.css().to_owned();
        let literal = serde_json::to_string(&selector).map_err(|_| Error::InvalidInput)?;
        let armed = self.gesture_eval(context, &format!("adlGesture.arm({literal})"), until, cancel)?;
        if armed["count"] != 1 {
            return Err(Error::Denied);
        }
        Ok(Armed { context, selector })
    }

    #[allow(clippy::too_many_arguments)]
    fn gesture_path(
        &mut self,
        armed: &Armed,
        run: &GestureRun<'_>,
        document: &str,
        captured: Option<GestureBox>,
        until: Instant,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
        progress: &mut Progress,
    ) -> Result<()> {
        let first = run.points[0];
        let initial = self.gesture_probe(armed, run, document, captured, true, until, cancel)?;
        let proof = Some(initial);
        let path_start = |this: &mut Self, progress: &mut Progress| -> Result<()> {
            authorized(until, cancel, can_apply)?;
            if let Some(active) = this.active.as_mut() {
                active.block_resource_reads();
            }
            progress.sent = true;
            Ok(())
        };
        match run.kind {
            GestureKind::Drag => {
                path_start(self, progress)?;
                if let Some(active) = self.active.as_mut() {
                    active.drag.set_armed(true);
                }
                progress.dragging = true;
                self.command("Input.setInterceptDrags", json!({"enabled":true}), until, cancel)?;
                self.mouse(MouseStep::Hover, first, progress, until, cancel)?;
                self.gesture_probe(armed, run, document, proof, true, until, cancel)?;
                authorized(until, cancel, can_apply)?;
                progress.mouse_down = true;
                self.mouse(MouseStep::Press, first, progress, until, cancel)?;
            }
            GestureKind::Swipe => {
                self.command(
                    "Emulation.setTouchEmulationEnabled",
                    json!({"enabled":true,"maxTouchPoints":1}),
                    until,
                    cancel,
                )?;
                progress.emulating_touch = true;
                self.gesture_probe(armed, run, document, proof, true, until, cancel)?;
                path_start(self, progress)?;
                progress.touching = true;
                self.touch(TouchPhase::Start, Some(first), progress, until, cancel)?;
            }
        }
        progress.executed = 1;
        let started = Instant::now();
        for (index, point) in run.points.iter().enumerate().skip(1) {
            let due = started + Duration::from_micros((point.t_ms * 1000.0) as u64);
            while Instant::now() < due {
                authorized(until, cancel, can_apply)?;
                std::thread::sleep(SLICE.min(due.saturating_duration_since(Instant::now())));
            }
            authorized(until, cancel, can_apply)?;
            self.gesture_probe(armed, run, document, proof, true, until, cancel)?;
            authorized(until, cancel, can_apply)?;
            match run.kind {
                GestureKind::Drag => {
                    self.mouse(MouseStep::Drag, *point, progress, until, cancel)?;
                }
                GestureKind::Swipe => {
                    self.touch(TouchPhase::Move, Some(*point), progress, until, cancel)?;
                }
            }
            progress.executed = index + 1;
            // The last move can itself replace the surface; verify before a release can commit it.
            self.gesture_probe(armed, run, document, proof, true, until, cancel)?;
            if run.kind == GestureKind::Drag {
                self.refuse_intercepted_drag(until, cancel)?;
            }
        }
        authorized(until, cancel, can_apply)?;
        match run.kind {
            GestureKind::Drag => {
                progress.release_sent = true;
                progress.mouse_down = false;
                let last = progress.last.map(|(x, y)| GesturePoint { x, y, t_ms: 0.0 });
                self.mouse(MouseStep::Release, last.ok_or(Error::Browser)?, progress, until, cancel)?;
            }
            GestureKind::Swipe => {
                progress.release_sent = true;
                progress.touching = false;
                self.touch(TouchPhase::End, None, progress, until, cancel)?;
            }
        }
        Ok(())
    }

    fn refuse_intercepted_drag(&mut self, until: Instant, cancel: &AtomicBool) -> Result<()> {
        // A draggable source starts a native HTML5 drag. That has its own verified path;
        // a pointer gesture must never turn into one. The interception arrives as an event,
        // so a round trip first gives it the chance to be read.
        std::thread::sleep(SLICE);
        self.command("Page.getLayoutMetrics", json!({}), until, cancel)?;
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.drag.was_intercepted())
        {
            return Err(Error::Denied);
        }
        Ok(())
    }

    fn mouse(
        &mut self,
        step: MouseStep,
        point: GesturePoint,
        progress: &mut Progress,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        progress.last = Some((point.x, point.y));
        let position: Point =
            serde_json::from_value(json!({"x":point.x,"y":point.y})).map_err(|_| Error::InvalidInput)?;
        let packet = mouse_json(step, position).ok_or(Error::InvalidInput)?;
        self.command("Input.dispatchMouseEvent", packet, until, cancel)?;
        Ok(())
    }

    fn touch(
        &mut self,
        phase: TouchPhase,
        point: Option<GesturePoint>,
        progress: &mut Progress,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let position = match point {
            Some(point) => {
                progress.last = Some((point.x, point.y));
                Some(
                    serde_json::from_value::<Point>(json!({"x":point.x,"y":point.y}))
                        .map_err(|_| Error::InvalidInput)?,
                )
            }
            None => None,
        };
        let packet = touch(phase, position).ok_or(Error::InvalidInput)?;
        let packet = serde_json::to_value(packet).map_err(|_| Error::InvalidInput)?;
        self.command("Input.dispatchTouchEvent", packet, until, cancel)?;
        Ok(())
    }

    /// Fresh proof that nothing the gesture relies on has changed. Returns the surface's box.
    #[allow(clippy::too_many_arguments)]
    fn gesture_probe(
        &mut self,
        armed: &Armed,
        run: &GestureRun<'_>,
        document: &str,
        previous: impl Into<Option<GestureBox>>,
        require_box: bool,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<GestureBox> {
        check(until, cancel)?;
        if self.gesture_document(until, cancel)? != document {
            return Err(Error::Stale);
        }
        let layout = self.command("Page.getLayoutMetrics", json!({}), until, cancel)?;
        let view = &layout["cssVisualViewport"];
        if view["scale"].as_f64() != Some(1.0)
            || view["offsetX"].as_f64() != Some(0.0)
            || view["offsetY"].as_f64() != Some(0.0)
        {
            return Err(Error::Stale);
        }
        let points: Vec<Value> = run.points.iter().map(|p| json!({"x":p.x,"y":p.y})).collect();
        let argument = serde_json::to_string(&json!({"selector":armed.selector,"points":points,"all_operations":run.all_operations}))
            .map_err(|_| Error::InvalidInput)?;
        let probe = self.gesture_eval(armed.context, &format!("adlGesture.probe({argument})"), until, cancel)?;
        let viewport = json!({
            "width":view["clientWidth"], "height":view["clientHeight"],
            "scroll_x":view["pageX"], "scroll_y":view["pageY"],
            "device_scale_factor":probe["dpr"],
        });
        let box_ = probe["box"].clone();
        let request = json!({
            "probe":{"ok":probe["ok"],"reason":probe["reason"],"origin":probe["origin"],
                "viewport":viewport,"box":box_,"touch_action":probe["touch_action"]},
            "origin":run.origin,
            "viewport":run.viewport.json(),
            "points":run.points.iter().map(|p| json!({"x":p.x,"y":p.y,"t_ms":p.t_ms})).collect::<Vec<_>>(),
            "kind":run.kind.name(),
            "allow_all_operations":run.all_operations,
            "require_box":require_box,
            "previous_box":previous.into().map(GestureBox::json),
        });
        let request = serde_json::from_value(request).map_err(|_| Error::InvalidInput)?;
        let checked = gesture::probe(&request);
        if checked["ok"] == true {
            return GestureBox::from_value(&checked["box"]).ok_or(Error::Stale);
        }
        Err(refusal_error(&GestureRefusal {
            code: static_code(checked["code"].as_str().unwrap_or("")),
            reason: None,
        }))
    }

    fn gesture_document(&mut self, until: Instant, cancel: &AtomicBool) -> Result<String> {
        let (url, _) = self.current.clone().ok_or(Error::Browser)?;
        self.live_dom_loader(&url, until, cancel)
    }

    fn gesture_world(&mut self, until: Instant, cancel: &AtomicBool) -> Result<i64> {
        let reply = self.command(
            "Page.createIsolatedWorld",
            json!({"frameId":self.frame,"worldName":WORLD}),
            until,
            cancel,
        )?;
        let context = reply["executionContextId"].as_i64().ok_or(Error::Stale)?;
        self.gesture_eval(context, PROBE, until, cancel)?;
        Ok(context)
    }

    fn gesture_eval(
        &mut self,
        context: i64,
        expression: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        let reply = self.command(
            "Runtime.evaluate",
            json!({"contextId":context,"expression":expression,"returnByValue":true,"silent":true}),
            until,
            cancel,
        )?;
        guard_value(reply)
    }

    fn finish_gesture(&mut self, progress: &Progress) -> Result<()> {
        let until = Instant::now() + CLEANUP_TIME;
        let intercepted = self
            .active
            .as_ref()
            .is_some_and(|active| active.drag.was_intercepted());
        if let Some(active) = self.active.as_mut() {
            active.drag.set_armed(false);
        }
        let mut steps: Vec<(&str, Value)> = Vec::new();
        if progress.mouse_down {
            if intercepted {
                steps.push((
                    "Input.dispatchDragEvent",
                    json!({"type":"dragCancel","x":0,"y":0,"modifiers":0,
                        "data":{"items":[],"dragOperationsMask":65535}}),
                ));
            } else if let Some((x, y)) = progress.last {
                let point: Point =
                    serde_json::from_value(json!({"x":x,"y":y})).map_err(|_| Error::Browser)?;
                steps.push(("Input.cancelDragging", json!({})));
                steps.push((
                    "Input.dispatchMouseEvent",
                    mouse_json(MouseStep::Release, point).ok_or(Error::Browser)?,
                ));
            }
        }
        if progress.touching {
            let packet = touch(TouchPhase::Cancel, None).ok_or(Error::Browser)?;
            steps.push((
                "Input.dispatchTouchEvent",
                serde_json::to_value(packet).map_err(|_| Error::Browser)?,
            ));
        }
        if progress.dragging {
            steps.push(("Input.setInterceptDrags", json!({"enabled":false})));
        }
        if progress.emulating_touch {
            steps.push(("Emulation.setTouchEmulationEnabled", json!({"enabled":false})));
        }
        let mut outcome = Ok(());
        for (method, params) in steps {
            if let Err(error) = self.command(method, params, until, &CLEANUP) {
                outcome = Err(error);
            }
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surfaces() -> Vec<GestureSurface> {
        vec![
            GestureSurface {
                id: "board".into(),
                selector: "css=#board".into(),
                kinds: vec![GestureKind::Drag, GestureKind::Swipe],
            },
            GestureSurface {
                id: "slider".into(),
                selector: ".slider".into(),
                kinds: vec![GestureKind::Drag],
            },
        ]
    }

    fn viewport() -> GestureViewport {
        GestureViewport {
            width: 800.0,
            height: 600.0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            device_scale_factor: 1.0,
        }
    }

    fn path(points: &[(f64, f64, f64)]) -> Vec<GesturePoint> {
        points
            .iter()
            .map(|&(x, y, t_ms)| GesturePoint { x, y, t_ms })
            .collect()
    }

    fn check(surface: &str, kind: GestureKind, points: &[(f64, f64, f64)]) -> Option<GestureRefusal> {
        validate_gesture(&surfaces(), surface, kind, &path(points), viewport()).err()
    }

    #[test]
    fn planning_accepts_a_timed_path_inside_the_viewport_and_prefers_css_selectors() {
        assert_eq!(surfaces()[0].css(), "#board");
        assert_eq!(surfaces()[1].css(), ".slider");
        assert!(check("board", GestureKind::Drag, &[(10.0, 10.0, 0.0), (60.0, 20.0, 5000.0)]).is_none());
        assert!(check("board", GestureKind::Swipe, &[(0.0, 0.0, 0.0), (799.0, 599.0, 1.0)]).is_none());
    }

    #[test]
    fn planning_refuses_unknown_surfaces_kinds_and_bad_paths_with_distinct_reasons() {
        let moved = [(10.0, 10.0, 0.0), (60.0, 20.0, 50.0)];
        let refusal = check("absent", GestureKind::Drag, &moved).unwrap();
        assert_eq!((refusal.code, refusal.reason), ("E_POLICY_DENIED", Some("gesture_surface_not_found")));
        let refusal = check("slider", GestureKind::Swipe, &moved).unwrap();
        assert_eq!((refusal.code, refusal.reason), ("E_POLICY_DENIED", Some("gesture_kind_not_allowed")));
        for points in [
            &[(10.0, 10.0, 0.0)][..],
            &[(10.0, 10.0, 0.0), (10.0, 10.0, 5.0)],
            &[(10.0, 10.0, 1.0), (60.0, 10.0, 5.0)],
            &[(10.0, 10.0, 0.0), (60.0, 10.0, 0.0)],
            &[(10.0, 10.0, 0.0), (60.0, 10.0, 5001.0)],
            &[(10.0, 10.0, 0.0), (800.0, 10.0, 5.0)],
            &[(10.0, 10.0, 0.0), (60.0, -1.0, 5.0)],
            &[(10.0, 10.0, 0.0), (f64::NAN, 10.0, 5.0)],
        ] {
            let refusal = check("board", GestureKind::Drag, points).unwrap();
            assert_eq!(refusal.code, "E_INVALID_ARGUMENT", "{points:?}");
        }
        let too_many: Vec<_> = (0..65).map(|index| (f64::from(index), 10.0, f64::from(index))).collect();
        assert_eq!(check("board", GestureKind::Drag, &too_many).unwrap().code, "E_INVALID_ARGUMENT");
        let mut empty_viewport = viewport();
        empty_viewport.width = 0.0;
        let refusal = validate_gesture(
            &surfaces(),
            "board",
            GestureKind::Drag,
            &path(&[(1.0, 1.0, 0.0), (2.0, 2.0, 1.0)]),
            empty_viewport,
        )
        .unwrap_err();
        assert_eq!(refusal.code, "E_INVALID_ARGUMENT");
    }

    #[test]
    fn only_plain_css_can_name_a_surface() {
        for selector in ["#board", "css=#board", ".a > canvas", "div[data-kind=\"x\"]", "[data-x=1]"] {
            assert!(valid_gesture_selector(selector), "{selector}");
        }
        for selector in [
            "", "text=Board", "xpath=//div", "//div", "role=button", "#a >> #b", "#a:hover", "#a\u{0}",
            "id=board",
        ] {
            assert!(!valid_gesture_selector(selector), "{selector:?}");
        }
    }

    #[test]
    fn a_gesture_press_and_release_never_carry_a_click_count() {
        let point: Point = serde_json::from_value(json!({"x":3.5,"y":4.25})).unwrap();
        for step in [MouseStep::Press, MouseStep::Release] {
            assert_eq!(mouse_json(step, point).unwrap()["clickCount"], 0);
        }
        let hover = mouse_json(MouseStep::Hover, point).unwrap();
        assert_eq!((hover["type"].as_str(), hover["buttons"].as_i64()), (Some("mouseMoved"), Some(0)));
        let drag = mouse_json(MouseStep::Drag, point).unwrap();
        assert_eq!((drag["buttons"].as_i64(), drag["x"].as_f64()), (Some(1), Some(3.5)));
    }

    #[test]
    fn geometry_is_compared_by_value_so_a_moved_surface_is_never_equal() {
        let one = GestureGeometry {
            document: "loader".into(),
            boxes: BTreeMap::from([(
                "board".into(),
                GestureBox { x: 10.0, y: 10.0, width: 400.0, height: 200.0 },
            )]),
        };
        let mut moved = one.clone();
        assert_eq!(one, moved);
        moved.boxes.get_mut("board").unwrap().x = 11.0;
        assert_ne!(one, moved);
        let mut renavigated = one.clone();
        renavigated.document = "other".into();
        assert_ne!(one, renavigated);
    }
}
