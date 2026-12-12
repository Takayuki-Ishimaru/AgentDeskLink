//! Opt-in window images (`--visual-enabled`) and the physical-input hook.
//!
//! Window pixels are an explicit, separate opt-in. Never map an AXWindow to a
//! CGWindowID by title or geometry: a capture target is the exact
//! (window id, pid, process start) identity reported by the window source.
use crate::capture::{
    adl_mac_capture_dimensions, adl_mac_capture_generation, adl_mac_capture_observe,
    adl_mac_capture_projection, CaptureGeneration, CaptureStatus,
};
use crate::failure::{fail, Outcome};
use crate::request::Request;
use crate::request_contract::RequestOp;
use crate::util::{digest, unix_time, uuid_string, Rect};
use serde_json::{json, Value};
use std::any::Any;
use std::collections::HashSet;
use std::sync::Arc;

/// Opaque platform handle of a window (an `SCWindow` on macOS).
pub type NativeHandle = Arc<dyn Any + Send + Sync>;

#[derive(Clone)]
pub struct CaptureWindow {
    pub window_id: u32,
    pub pid: i32,
    pub started: String,
    pub bundle_id: String,
    pub title: String,
    pub frame: Rect,
    pub on_screen: bool,
    pub layer: i64,
    pub native: Option<NativeHandle>,
}

impl CaptureWindow {
    pub fn identity(&self) -> String {
        format!("{}:{}:{}", self.window_id, self.pid, self.started)
    }

    /// Geometry epoch: 64 lowercase hex bytes over identity, frame and visibility.
    pub fn epoch(&self) -> String {
        digest(&json!({
            "identity": self.identity(),
            "x": self.frame.min_x(),
            "y": self.frame.min_y(),
            "width": self.frame.width,
            "height": self.frame.height,
            "on_screen": self.on_screen,
        }))
    }
}

/// A captured image: dimensions plus a lazily produced, size-bounded PNG.
pub trait CaptureImage {
    fn width(&self) -> i64;
    fn height(&self) -> i64;
    fn png(&self) -> Option<Vec<u8>>;
}

pub trait WindowCaptureSource {
    fn windows(&mut self) -> Outcome<Vec<CaptureWindow>>;
    fn image(&mut self, window: &CaptureWindow) -> Outcome<Box<dyn CaptureImage>>;
}

/// One physical-input session. Implemented by the platform coordinator.
pub trait InteractiveSession: Any {
    fn poisoned(&self) -> bool;
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

/// Explicit foreground physical input, never used by `background_semantic`.
pub trait InteractiveInput {
    fn available(&self) -> bool;
    fn backends(&self) -> Vec<&'static str>;
    fn open(&self, window: &CaptureWindow) -> Outcome<Box<dyn InteractiveSession>>;
    fn captured(
        &self,
        session: &mut dyn InteractiveSession,
        window: &CaptureWindow,
        width: i64,
        height: i64,
    ) -> Outcome<String>;
    fn gesture(
        &self,
        session: &mut dyn InteractiveSession,
        request: &Request,
        revision: i64,
    ) -> Outcome<Value>;
    fn prepare(&self, session: &mut dyn InteractiveSession, request: &Request) -> Outcome<Value>;
    fn commit(&self, session: &mut dyn InteractiveSession, request: &Request) -> Outcome<Value>;
    fn close(&self, session: &mut dyn InteractiveSession) -> Outcome<()>;
}

pub struct CaptureOptions {
    pub enabled: bool,
    pub allow_all: bool,
    pub restrict_targets: bool,
    pub all_apps: bool,
}

/// Bounded pixel size of a window at `scale` (aspect ratio preserved).
pub fn capture_dimensions(frame: &Rect, scale: f64) -> Outcome<(i64, i64)> {
    let size = adl_mac_capture_dimensions(frame.x, frame.y, frame.width, frame.height, scale);
    match size.status {
        CaptureStatus::InvalidTarget => Err(fail("E_TARGET_NOT_FOUND")),
        CaptureStatus::Ok => Ok((i64::from(size.width), i64::from(size.height))),
        CaptureStatus::Limit => Err(fail("E_RESOURCE_LIMIT")),
    }
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let value = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        text.push(BASE64[(value >> 18) as usize & 63] as char);
        text.push(BASE64[(value >> 12) as usize & 63] as char);
        text.push(if chunk.len() > 1 {
            BASE64[(value >> 6) as usize & 63] as char
        } else {
            '='
        });
        text.push(if chunk.len() > 2 {
            BASE64[value as usize & 63] as char
        } else {
            '='
        });
    }
    text
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` for a Unix time (UTC, fractional seconds).
pub fn iso8601_millis(unix_seconds: f64) -> String {
    let total_millis = (unix_seconds * 1000.0).floor() as i64;
    let days = total_millis.div_euclid(86_400_000);
    let millis_of_day = total_millis.rem_euclid(86_400_000);
    // Civil-from-days (proleptic Gregorian), Howard Hinnant's algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        millis_of_day / 3_600_000,
        millis_of_day / 60_000 % 60,
        millis_of_day / 1000 % 60,
        millis_of_day % 1000
    )
}

struct CaptureTarget {
    id: String,
    identity: String,
    window: CaptureWindow,
    retired: bool,
}

struct CaptureSession {
    target_id: String,
    generation: CaptureGeneration,
    interactive: Option<Box<dyn InteractiveSession>>,
}

impl CaptureSession {
    fn revision(&self) -> i64 {
        self.generation.revision
    }

    fn observe(&mut self, epoch: &str) -> Outcome<()> {
        let accepted = unsafe {
            adl_mac_capture_observe(&mut self.generation, epoch.as_ptr().cast(), epoch.len())
        };
        if accepted {
            Ok(())
        } else {
            Err(fail("E_INTERNAL"))
        }
    }
}

const MAX_TARGETS: usize = 256;
const MAX_SESSIONS: usize = 32;
const MAX_LISTED: usize = 32;

pub struct WindowCaptureBroker {
    pub input: Option<Box<dyn InteractiveInput>>,
    enabled: bool,
    allow_all: bool,
    restrict_targets: bool,
    all_apps: bool,
    app_id: String,
    #[allow(dead_code)]
    app_path: String,
    source: Box<dyn WindowCaptureSource>,
    permission: Box<dyn Fn() -> bool>,
    approve: Box<dyn Fn(&CaptureWindow) -> bool>,
    screens: Box<dyn Fn() -> Vec<(u32, Rect)>>,
    targets: Vec<CaptureTarget>,
    sessions: Vec<(String, CaptureSession)>,
}

impl WindowCaptureBroker {
    #[allow(clippy::type_complexity)]
    pub fn new(
        app_id: &str,
        app_path: &str,
        options: CaptureOptions,
        source: Box<dyn WindowCaptureSource>,
        permission: Box<dyn Fn() -> bool>,
        approve: Box<dyn Fn(&CaptureWindow) -> bool>,
        screens: Box<dyn Fn() -> Vec<(u32, Rect)>>,
    ) -> Self {
        Self {
            input: None,
            enabled: options.enabled,
            allow_all: options.allow_all,
            restrict_targets: options.restrict_targets,
            all_apps: options.all_apps,
            app_id: app_id.to_owned(),
            app_path: app_path.to_owned(),
            source,
            permission,
            approve,
            screens,
            targets: Vec::new(),
            sessions: Vec::new(),
        }
    }

    /// Any application window, not only the configured one.
    fn wide(&self) -> bool {
        self.all_apps || (self.allow_all && !self.restrict_targets)
    }

    pub fn available(&self) -> bool {
        self.enabled && (self.permission)()
    }

    pub fn input_available(&self) -> bool {
        self.input.as_ref().is_some_and(|input| input.available())
    }

    pub fn input_backends(&self) -> Vec<&'static str> {
        self.input.as_ref().map_or_else(Vec::new, |input| input.backends())
    }

    pub fn check_permission(&self) -> Outcome<()> {
        if !self.enabled {
            return Err(fail("E_POLICY_DENIED"));
        }
        if !(self.permission)() {
            return Err(fail("E_BACKEND_UNAVAILABLE"));
        }
        Ok(())
    }

    pub fn owns(&self, target_id: &str) -> bool {
        self.targets.iter().any(|target| target.id == target_id)
    }

    fn permitted_windows(&mut self) -> Outcome<Vec<CaptureWindow>> {
        self.check_permission()?;
        let wide = self.wide();
        let windows = self.source.windows()?;
        Ok(windows
            .into_iter()
            .filter(|window| {
                (wide || window.bundle_id == self.app_id)
                    && window.layer == 0
                    && (self.approve)(window)
            })
            .collect())
    }

    fn retire_unlisted(&mut self, windows: &[CaptureWindow]) {
        let identities: HashSet<String> = windows.iter().map(CaptureWindow::identity).collect();
        for target in &mut self.targets {
            if !identities.contains(&target.identity) {
                target.retired = true;
            }
        }
    }

    pub fn discover(&mut self) -> Outcome<Vec<Value>> {
        // Disabled/unpermitted visual capture never invokes SCShareableContent
        // or an OS permission request.
        if !self.available() {
            return Ok(Vec::new());
        }
        let permitted = self.permitted_windows()?;
        if !self.wide() && permitted.len() > MAX_LISTED {
            return Err(fail("E_RESOURCE_LIMIT"));
        }
        let windows: Vec<CaptureWindow> = permitted.into_iter().take(MAX_LISTED).collect();
        self.retire_unlisted(&windows);
        let retained: HashSet<&str> = self
            .sessions
            .iter()
            .map(|(_, session)| session.target_id.as_str())
            .collect();
        self.targets
            .retain(|target| !target.retired || retained.contains(target.id.as_str()));
        let mut found = Vec::new();
        for window in windows {
            capture_dimensions(&window.frame, 1.0)?;
            let existing = self
                .targets
                .iter()
                .position(|target| !target.retired && target.identity == window.identity());
            if let Some(index) = existing {
                self.targets[index].window = window;
                found.push(index);
            } else {
                if self.targets.len() >= MAX_TARGETS {
                    return Err(fail("E_RESOURCE_LIMIT"));
                }
                self.targets.push(CaptureTarget {
                    id: format!("t_{}", uuid_string()),
                    identity: window.identity(),
                    window,
                    retired: false,
                });
                found.push(self.targets.len() - 1);
            }
        }
        Ok(found.into_iter().map(|index| self.metadata(&self.targets[index])).collect())
    }

    fn metadata(&self, target: &CaptureTarget) -> Value {
        let frame = target.window.frame;
        let display_ids: Vec<String> = (self.screens)()
            .into_iter()
            .filter(|(_, rect)| frame.intersects(rect))
            .map(|(id, _)| format!("display_{id}"))
            .collect();
        // No AX attributes are associated with this target. The parent applies
        // configured static pixel masks.
        json!({
            "target_id": target.id,
            "application_id": self.app_id,
            "capture_only": true,
            "label": "Window image",
            "interactive_input": self.input_available(),
            "gesture_backends": self.input_backends(),
            "window": {
                "bounds": {
                    "x": frame.min_x(),
                    "y": frame.min_y(),
                    "width": frame.width,
                    "height": frame.height,
                    "coordinate_space": "desktop_points_top_left",
                },
                "display_ids": display_ids,
                "minimized": !target.window.on_screen,
            },
        })
    }

    fn validate(&mut self, target_id: &str) -> Outcome<CaptureWindow> {
        self.check_permission()?;
        let Some(index) = self.targets.iter().position(|target| target.id == target_id) else {
            return Err(fail("E_TARGET_NOT_FOUND"));
        };
        if self.targets[index].retired {
            return Err(fail("E_TARGET_NOT_FOUND"));
        }
        let windows = self.permitted_windows()?;
        self.retire_unlisted(&windows);
        let identity = self.targets[index].identity.clone();
        let current = if self.targets[index].retired {
            None
        } else {
            windows.into_iter().find(|window| window.identity() == identity)
        };
        let Some(current) = current else {
            self.targets[index].retired = true;
            return Err(fail("E_TARGET_NOT_FOUND"));
        };
        capture_dimensions(&current.frame, 1.0)?;
        if !current.on_screen {
            return Err(fail("E_UNSUPPORTED_ACTION"));
        }
        self.targets[index].window = current.clone();
        Ok(current)
    }

    fn session_index(&self, request: &Request, target_id: &str) -> Outcome<usize> {
        request
            .get("session_id")
            .and_then(Value::as_str)
            .and_then(|sid| {
                self.sessions
                    .iter()
                    .position(|(id, session)| id == sid && session.target_id == target_id)
            })
            .ok_or(fail("E_TARGET_NOT_FOUND"))
    }

    pub fn request(&mut self, op: RequestOp, request: &Request, target_id: &str) -> Outcome<Value> {
        if !self.owns(target_id) {
            return Err(fail("E_TARGET_NOT_FOUND"));
        }
        if op == RequestOp::Open {
            let interactive = match request.get("mode").and_then(Value::as_str) {
                Some("background_semantic") => false,
                Some("interactive_desktop") => true,
                _ => return Err(fail("E_INTERFERENCE_RISK")),
            };
            let window = self.validate(target_id)?;
            if self.sessions.len() >= MAX_SESSIONS {
                return Err(fail("E_RESOURCE_LIMIT"));
            }
            let mut session = CaptureSession {
                target_id: target_id.to_owned(),
                generation: adl_mac_capture_generation(),
                interactive: None,
            };
            if interactive {
                let Some(input) = &self.input else {
                    return Err(fail("E_INTERFERENCE_RISK"));
                };
                session.interactive = Some(input.open(&window)?);
            }
            let id = format!("s_{}", uuid_string());
            self.sessions.push((id.clone(), session));
            return Ok(json!({ "session_id": id }));
        }
        let index = self.session_index(request, target_id)?;
        // Close remains available after permission revocation or target destruction.
        if op == RequestOp::Close {
            let session = &mut self.sessions[index].1;
            if let Some(interactive) = session.interactive.as_mut() {
                if let Some(input) = &self.input {
                    input.close(&mut **interactive)?;
                }
            }
            self.sessions.remove(index);
            return Ok(json!({ "closed": true }));
        }
        if self.sessions[index]
            .1
            .interactive
            .as_ref()
            .is_some_and(|interactive| interactive.poisoned())
        {
            return Err(fail("E_TARGET_NOT_FOUND"));
        }
        let window = self.validate(target_id)?;
        if op == RequestOp::Snapshot {
            let epoch = window.epoch();
            let session = &mut self.sessions[index].1;
            session.observe(&epoch)?;
            return Ok(json!({
                "revision": session.revision(),
                "elements": [],
                "truncated": false,
                "surface_epoch": epoch,
            }));
        }
        if matches!(
            op,
            RequestOp::Gesture | RequestOp::PrepareInput | RequestOp::CommitInput
        ) {
            let session = &mut self.sessions[index].1;
            let revision = session.revision();
            let (Some(interactive), Some(input)) = (session.interactive.as_mut(), &self.input)
            else {
                return Err(fail("E_INTERFERENCE_RISK"));
            };
            let interactive = &mut **interactive;
            return match op {
                RequestOp::Gesture => input.gesture(interactive, request, revision),
                RequestOp::PrepareInput => input.prepare(interactive, request),
                _ => input.commit(interactive, request),
            };
        }
        if op != RequestOp::Capture {
            return Err(fail("E_UNSUPPORTED_ACTION"));
        }
        let epoch = window.epoch();
        if epoch.is_empty() {
            return Err(fail("E_INTERNAL"));
        }
        let image = self.source.image(&window)?;
        let projection = adl_mac_capture_projection(
            window.frame.min_x(),
            window.frame.min_y(),
            window.frame.width,
            window.frame.height,
            image.width(),
            image.height(),
        );
        match projection.status {
            CaptureStatus::InvalidTarget => return Err(fail("E_TARGET_NOT_FOUND")),
            CaptureStatus::Ok => {}
            CaptureStatus::Limit => return Err(fail("E_RESOURCE_LIMIT")),
        }
        let captured_at = iso8601_millis(unix_time());
        if self.validate(target_id)?.epoch() != epoch {
            return Err(fail("E_STALE_STATE"));
        }
        let png = image.png().ok_or(fail("E_RESOURCE_LIMIT"))?;
        // Validate again after encoding. Never publish pixels after permission
        // revocation or target loss.
        if self.validate(target_id)?.epoch() != epoch {
            return Err(fail("E_STALE_STATE"));
        }
        let mut result = json!({
            "png_base64": base64_encode(&png),
            "captured_at": captured_at,
            "coordinate_space": "window_pixels",
            "viewport": {
                "width": image.width(),
                "height": image.height(),
                "scroll_x": 0,
                "scroll_y": 0,
                "device_scale_factor": projection.device_scale_factor,
            },
            "source_to_desktop": {
                "origin_x": projection.origin_x,
                "origin_y": projection.origin_y,
                "scale_x": projection.scale_x,
                "scale_y": projection.scale_y,
                "coordinate_space": "desktop_points_top_left",
            },
            "surface_epoch": epoch,
            "redacted": false,
        });
        let session = &mut self.sessions[index].1;
        if let (Some(interactive), Some(input)) = (session.interactive.as_mut(), &self.input) {
            let token =
                input.captured(&mut **interactive, &window, image.width(), image.height())?;
            result["input_token"] = Value::String(token);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    fn window(id: u32) -> CaptureWindow {
        window_with(id, "100:1", Rect::new(-30.0, 12.0, 8.0, 4.0), true, "test.fixture", 0)
    }

    fn window_with(
        id: u32,
        started: &str,
        frame: Rect,
        on_screen: bool,
        bundle_id: &str,
        layer: i64,
    ) -> CaptureWindow {
        CaptureWindow {
            window_id: id,
            pid: 123,
            started: started.into(),
            bundle_id: bundle_id.into(),
            title: "Same title".into(),
            frame,
            on_screen,
            layer,
            native: None,
        }
    }

    struct FakeImage {
        width: i64,
        height: i64,
        noisy: bool,
    }

    impl CaptureImage for FakeImage {
        fn width(&self) -> i64 {
            self.width
        }
        fn height(&self) -> i64 {
            self.height
        }
        fn png(&self) -> Option<Vec<u8>> {
            // An incompressible image exceeds the PNG byte budget.
            (!self.noisy).then(|| b"\x89PNG\r\n\x1a\nfake".to_vec())
        }
    }

    struct State {
        items: RefCell<Vec<CaptureWindow>>,
        calls: Cell<usize>,
        images: Cell<usize>,
        after_image: RefCell<Option<Box<dyn Fn()>>>,
        image_width: Cell<i64>,
        image_height: Cell<i64>,
        noisy: Cell<bool>,
        captured_id: Cell<Option<u32>>,
    }

    struct FakeSource(Rc<State>);

    impl WindowCaptureSource for FakeSource {
        fn windows(&mut self) -> Outcome<Vec<CaptureWindow>> {
            self.0.calls.set(self.0.calls.get() + 1);
            Ok(self.0.items.borrow().clone())
        }
        fn image(&mut self, window: &CaptureWindow) -> Outcome<Box<dyn CaptureImage>> {
            self.0.images.set(self.0.images.get() + 1);
            self.0.captured_id.set(Some(window.window_id));
            if let Some(hook) = self.0.after_image.borrow().as_ref() {
                hook();
            }
            Ok(Box::new(FakeImage {
                width: self.0.image_width.get(),
                height: self.0.image_height.get(),
                noisy: self.0.noisy.get(),
            }))
        }
    }

    fn state() -> Rc<State> {
        Rc::new(State {
            items: RefCell::new(vec![window(11)]),
            calls: Cell::new(0),
            images: Cell::new(0),
            after_image: RefCell::new(None),
            image_width: Cell::new(4),
            image_height: Cell::new(2),
            noisy: Cell::new(false),
            captured_id: Cell::new(None),
        })
    }

    fn options(enabled: bool) -> CaptureOptions {
        CaptureOptions {
            enabled,
            allow_all: false,
            restrict_targets: false,
            all_apps: false,
        }
    }

    fn broker_with(
        state: &Rc<State>,
        enabled: bool,
        permission: impl Fn() -> bool + 'static,
        approved: impl Fn(&CaptureWindow) -> bool + 'static,
    ) -> WindowCaptureBroker {
        WindowCaptureBroker::new(
            "test.fixture",
            "/fixture",
            options(enabled),
            Box::new(FakeSource(Rc::clone(state))),
            Box::new(permission),
            Box::new(approved),
            Box::new(Vec::new),
        )
    }

    fn broker(state: &Rc<State>) -> WindowCaptureBroker {
        broker_with(state, true, || true, |_| true)
    }

    fn open_mode() -> Request {
        let mut request = Request::new();
        request.insert("mode".into(), json!("background_semantic"));
        request
    }

    fn opened(broker: &mut WindowCaptureBroker, index: usize) -> (String, String) {
        let targets = broker.discover().unwrap();
        let id = targets[index]["target_id"].as_str().unwrap().to_owned();
        let result = broker.request(RequestOp::Open, &open_mode(), &id).unwrap();
        (id, result["session_id"].as_str().unwrap().to_owned())
    }

    fn request(sid: &str) -> Request {
        let mut request = Request::new();
        request.insert("session_id".into(), json!(sid));
        request
    }

    fn code<T>(result: Outcome<T>) -> &'static str {
        match result {
            Ok(_) => "OK",
            Err(failure) => failure.code,
        }
    }

    // tests/capture/main.swift: "disabled capture neither probes permission nor enumerates pixels"
    #[test]
    fn disabled_capture_neither_probes_permission_nor_enumerates_pixels() {
        let source = state();
        let probes = Rc::new(Cell::new(0));
        let counter = Rc::clone(&probes);
        let mut capture = broker_with(
            &source,
            false,
            move || {
                counter.set(counter.get() + 1);
                true
            },
            |_| true,
        );
        assert!(capture.discover().unwrap().is_empty());
        assert!(!capture.available());
        assert_eq!((probes.get(), source.calls.get(), source.images.get()), (0, 0, 0));
        assert_eq!(code(capture.check_permission()), "E_POLICY_DENIED");
    }

    // "denied existing permission never invokes source or OS permission request"
    #[test]
    fn denied_existing_permission_never_invokes_source_or_os_permission_request() {
        let source = state();
        let mut capture = broker_with(&source, true, || false, |_| true);
        assert!(capture.discover().unwrap().is_empty());
        assert!(!capture.available());
        assert_eq!(source.calls.get(), 0);
        assert_eq!(code(capture.check_permission()), "E_BACKEND_UNAVAILABLE");
    }

    // "dimension bounds preserve aspect ratio and negative desktop origins"
    #[test]
    fn dimension_bounds_preserve_aspect_ratio_and_negative_desktop_origins() {
        let full = capture_dimensions(&Rect::new(-40.0, -20.0, 800.0, 400.0), 2.0).unwrap();
        assert_eq!(full, (1600, 800));
        let large = capture_dimensions(&Rect::new(0.0, 0.0, 10_000.0, 10_000.0), 2.0).unwrap();
        assert_eq!(large, (2048, 2048));
        let wide = capture_dimensions(&Rect::new(0.0, 0.0, 50_000.0, 1.0), 1.0).unwrap();
        assert_eq!(wide, (4096, 1));
        for frame in [
            Rect::new(0.0, 0.0, 0.0, 3.0),
            Rect::new(f64::INFINITY, 0.0, 3.0, 3.0),
        ] {
            assert_eq!(code(capture_dimensions(&frame, 1.0)), "E_TARGET_NOT_FOUND");
        }
        assert_eq!(
            code(capture_dimensions(&Rect::new(0.0, 0.0, 3.0, 3.0), 0.0)),
            "E_TARGET_NOT_FOUND"
        );
    }

    // "same title and geometry remain distinct exact-window capture targets"
    #[test]
    fn same_title_and_geometry_remain_distinct_exact_window_capture_targets() {
        let source = state();
        *source.items.borrow_mut() = vec![window(11), window(12)];
        let mut capture = broker(&source);
        let targets = capture.discover().unwrap();
        assert_eq!(targets.len(), 2);
        assert_ne!(targets[0]["target_id"], targets[1]["target_id"]);
        assert!(targets.iter().all(|target| target["capture_only"] == json!(true)));
        let (id, sid) = opened(&mut capture, 1);
        capture.request(RequestOp::Capture, &request(&sid), &id).unwrap();
        assert_eq!(source.captured_id.get(), Some(12));
    }

    // "capture snapshots contain no inferred AX semantics and have stable geometry epoch"
    #[test]
    fn capture_snapshots_contain_no_inferred_ax_semantics_and_have_stable_geometry_epoch() {
        let source = state();
        let mut capture = broker(&source);
        let (id, sid) = opened(&mut capture, 0);
        let (_, sibling) = opened(&mut capture, 0);
        let snapshot = |capture: &mut WindowCaptureBroker, sid: &str| {
            capture.request(RequestOp::Snapshot, &request(sid), &id).unwrap()
        };
        let first = snapshot(&mut capture, &sid);
        let second = snapshot(&mut capture, &sid);
        assert_eq!(first["elements"], json!([]));
        assert_eq!(first["truncated"], json!(false));
        assert_eq!((first["revision"].as_i64(), second["revision"].as_i64()), (Some(1), Some(1)));
        assert_eq!(first["surface_epoch"], second["surface_epoch"]);
        assert_eq!(first["surface_epoch"].as_str().unwrap().len(), 64);
        *source.items.borrow_mut() = vec![window_with(
            11,
            "100:1",
            Rect::new(-29.0, 12.0, 8.0, 4.0),
            true,
            "test.fixture",
            0,
        )];
        let moved = snapshot(&mut capture, &sid);
        assert_eq!(moved["revision"].as_i64(), Some(2));
        assert_ne!(moved["surface_epoch"], first["surface_epoch"]);
        let captured = capture.request(RequestOp::Capture, &request(&sid), &id).unwrap();
        assert_eq!(captured["surface_epoch"], moved["surface_epoch"]);
        let other = snapshot(&mut capture, &sibling);
        assert_eq!(other["revision"].as_i64(), Some(1));
        assert_eq!(other["surface_epoch"], moved["surface_epoch"]);
        *source.items.borrow_mut() = vec![window(11)];
        let restored = snapshot(&mut capture, &sid);
        assert_eq!(restored["revision"].as_i64(), Some(3));
        assert_eq!(restored["surface_epoch"], first["surface_epoch"]);
    }

    #[test]
    fn base64_matches_the_standard_alphabet_with_padding() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"M"), "TQ==");
        assert_eq!(base64_encode(b"Ma"), "TWE=");
        assert_eq!(base64_encode(b"Man"), "TWFu");
        assert_eq!(base64_encode(&[0xfb, 0xff, 0xfe]), "+//+");
    }

    #[test]
    fn iso8601_uses_utc_with_fractional_seconds() {
        assert_eq!(iso8601_millis(0.0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso8601_millis(951_782_400.25), "2000-02-29T00:00:00.250Z");
        assert_eq!(iso8601_millis(1_700_000_000.987), "2023-11-14T22:13:20.987Z");
        assert_eq!(iso8601_millis(-1.0), "1969-12-31T23:59:59.000Z");
    }

    // "PNG transport has exact dimensions, timestamp and per-axis desktop transform"
    // (the NSBitmapImageRep decode runs in mac/capture.rs on a real Mac)
    #[test]
    fn png_transport_has_exact_dimensions_timestamp_and_per_axis_desktop_transform() {
        let source = state();
        let mut capture = broker(&source);
        let (id, sid) = opened(&mut capture, 0);
        source.image_height.set(1);
        let result = capture.request(RequestOp::Capture, &request(&sid), &id).unwrap();
        assert_eq!(
            result["png_base64"].as_str().unwrap(),
            base64_encode(b"\x89PNG\r\n\x1a\nfake")
        );
        let viewport = &result["viewport"];
        let transform = &result["source_to_desktop"];
        assert_eq!(result["coordinate_space"], json!("window_pixels"));
        assert_eq!(result["redacted"], json!(false));
        assert_eq!(viewport["width"].as_i64(), Some(4));
        assert_eq!(viewport["height"].as_i64(), Some(1));
        assert_eq!(viewport["device_scale_factor"].as_f64(), Some(0.5));
        assert_eq!(transform["origin_x"].as_f64(), Some(-30.0));
        assert_eq!(transform["origin_y"].as_f64(), Some(12.0));
        assert_eq!(transform["scale_x"].as_f64(), Some(2.0));
        assert_eq!(transform["scale_y"].as_f64(), Some(4.0));
        assert_eq!(transform["coordinate_space"], json!("desktop_points_top_left"));
        let stamp = result["captured_at"].as_str().unwrap().as_bytes();
        assert_eq!(stamp.len(), 24);
        assert!(stamp[10] == b'T' && stamp[19] == b'.' && stamp[23] == b'Z');
        assert!(stamp.iter().enumerate().all(|(index, byte)| {
            matches!(index, 4 | 7 | 10 | 13 | 16 | 19 | 23) || byte.is_ascii_digit()
        }));
    }

    // "closed or replaced exact window cannot reconnect even with same title geometry and PID"
    #[test]
    fn closed_or_replaced_exact_window_cannot_reconnect_even_with_same_title_geometry_and_pid() {
        let source = state();
        let mut capture = broker(&source);
        let (id, sid) = opened(&mut capture, 0);
        *source.items.borrow_mut() = vec![window(12)];
        assert_eq!(
            code(capture.request(RequestOp::Capture, &request(&sid), &id)),
            "E_TARGET_NOT_FOUND"
        );
        *source.items.borrow_mut() = vec![window(11)];
        assert_eq!(
            code(capture.request(RequestOp::Snapshot, &request(&sid), &id)),
            "E_TARGET_NOT_FOUND"
        );
        let replacement = capture.discover().unwrap();
        assert_ne!(replacement[0]["target_id"].as_str(), Some(id.as_str()));
        let closed = capture.request(RequestOp::Close, &request(&sid), &id).unwrap();
        assert_eq!(closed["closed"], json!(true));
    }

    // "PID reuse or execution identity mismatch retires target"
    #[test]
    fn pid_reuse_or_execution_identity_mismatch_retires_target() {
        let source = state();
        let mut capture = broker(&source);
        let (id, sid) = opened(&mut capture, 0);
        *source.items.borrow_mut() = vec![window_with(
            11,
            "200:2",
            Rect::new(-30.0, 12.0, 8.0, 4.0),
            true,
            "test.fixture",
            0,
        )];
        assert_eq!(
            code(capture.request(RequestOp::Capture, &request(&sid), &id)),
            "E_TARGET_NOT_FOUND"
        );
        let denied_source = state();
        let mut denied = broker_with(&denied_source, true, || true, |_| false);
        assert!(denied.discover().unwrap().is_empty());
    }

    // "foreign apps and non-window layers never enter capture discovery"
    #[test]
    fn foreign_apps_and_non_window_layers_never_enter_capture_discovery() {
        let source = state();
        *source.items.borrow_mut() = vec![
            window_with(11, "100:1", Rect::new(-30.0, 12.0, 8.0, 4.0), true, "other.app", 0),
            window_with(12, "100:1", Rect::new(-30.0, 12.0, 8.0, 4.0), true, "test.fixture", 2),
        ];
        assert!(broker(&source).discover().unwrap().is_empty());
    }

    // "permission loss after pixels are captured suppresses output and still allows close"
    #[test]
    fn permission_loss_after_pixels_are_captured_suppresses_output_and_still_allows_close() {
        let source = state();
        let permission = Rc::new(Cell::new(true));
        let flag = Rc::clone(&permission);
        let mut capture = broker_with(&source, true, move || flag.get(), |_| true);
        let (id, sid) = opened(&mut capture, 0);
        let revoke = Rc::clone(&permission);
        *source.after_image.borrow_mut() = Some(Box::new(move || revoke.set(false)));
        assert_eq!(
            code(capture.request(RequestOp::Capture, &request(&sid), &id)),
            "E_BACKEND_UNAVAILABLE"
        );
        let closed = capture.request(RequestOp::Close, &request(&sid), &id).unwrap();
        assert_eq!(closed["closed"], json!(true));
    }

    // "geometry change or window loss during capture suppresses stale pixels"
    #[test]
    fn geometry_change_or_window_loss_during_capture_suppresses_stale_pixels() {
        for loss in [false, true] {
            let source = state();
            let mut capture = broker(&source);
            let (id, sid) = opened(&mut capture, 0);
            let handle = Rc::clone(&source);
            *source.after_image.borrow_mut() = Some(Box::new(move || {
                *handle.items.borrow_mut() = if loss {
                    Vec::new()
                } else {
                    vec![window_with(
                        11,
                        "100:1",
                        Rect::new(20.0, 20.0, 8.0, 4.0),
                        true,
                        "test.fixture",
                        0,
                    )]
                };
            }));
            let expected = if loss { "E_TARGET_NOT_FOUND" } else { "E_STALE_STATE" };
            assert_eq!(
                code(capture.request(RequestOp::Capture, &request(&sid), &id)),
                expected
            );
        }
    }

    // "minimized or offscreen windows and physical input operations are rejected"
    #[test]
    fn minimized_or_offscreen_windows_and_physical_input_operations_are_rejected() {
        let source = state();
        let mut capture = broker(&source);
        let (id, sid) = opened(&mut capture, 0);
        *source.items.borrow_mut() = vec![window_with(
            11,
            "100:1",
            Rect::new(-30.0, 12.0, 8.0, 4.0),
            false,
            "test.fixture",
            0,
        )];
        assert_eq!(
            code(capture.request(RequestOp::Capture, &request(&sid), &id)),
            "E_UNSUPPORTED_ACTION"
        );
        *source.items.borrow_mut() = vec![window(11)];
        assert_eq!(
            code(capture.request(RequestOp::Act, &request(&sid), &id)),
            "E_UNSUPPORTED_ACTION"
        );
        let mut strict = Request::new();
        strict.insert("mode".into(), json!("strict_isolated"));
        assert_eq!(code(capture.request(RequestOp::Open, &strict, &id)), "E_INTERFERENCE_RISK");
    }

    // "session must belong to the exact capture target"
    #[test]
    fn session_must_belong_to_the_exact_capture_target() {
        let source = state();
        *source.items.borrow_mut() = vec![window(11), window(12)];
        let mut capture = broker(&source);
        let (first, sid) = opened(&mut capture, 0);
        let targets = capture.discover().unwrap();
        let other = targets
            .iter()
            .map(|target| target["target_id"].as_str().unwrap().to_owned())
            .find(|id| *id != first)
            .unwrap();
        assert_eq!(
            code(capture.request(RequestOp::Capture, &request(&sid), &other)),
            "E_TARGET_NOT_FOUND"
        );
        assert_eq!(
            code(capture.request(RequestOp::Capture, &Request::new(), &first)),
            "E_TARGET_NOT_FOUND"
        );
    }

    // "oversized provider image is rejected before PNG encoding"
    #[test]
    fn oversized_provider_image_is_rejected_before_png_encoding() {
        let source = state();
        let mut capture = broker(&source);
        let (id, sid) = opened(&mut capture, 0);
        source.image_width.set(4097);
        source.image_height.set(1);
        assert_eq!(
            code(capture.request(RequestOp::Capture, &request(&sid), &id)),
            "E_RESOURCE_LIMIT"
        );
    }

    // "oversized pixel count and incompressible PNG byte budget are both rejected"
    #[test]
    fn oversized_pixel_count_and_incompressible_png_byte_budget_are_both_rejected() {
        for noisy in [false, true] {
            let source = state();
            let mut capture = broker(&source);
            let (id, sid) = opened(&mut capture, 0);
            source.image_width.set(if noisy { 2048 } else { 3000 });
            source.image_height.set(if noisy { 2048 } else { 2000 });
            source.noisy.set(noisy);
            assert_eq!(
                code(capture.request(RequestOp::Capture, &request(&sid), &id)),
                "E_RESOURCE_LIMIT"
            );
        }
    }

    // "trusted broad capture permits multiple apps and still rejects non-window layers"
    #[test]
    fn trusted_broad_capture_permits_multiple_apps_and_still_rejects_non_window_layers() {
        let source = state();
        let frame = Rect::new(-30.0, 12.0, 8.0, 4.0);
        *source.items.borrow_mut() = vec![
            window_with(11, "100:1", frame, true, "one.app", 0),
            window_with(12, "100:1", frame, true, "two.app", 0),
            window_with(13, "100:1", frame, true, "two.app", 1),
        ];
        let make = |app: &str, allow_all: bool| {
            WindowCaptureBroker::new(
                app,
                "/fixture",
                CaptureOptions {
                    enabled: true,
                    allow_all,
                    restrict_targets: false,
                    all_apps: false,
                },
                Box::new(FakeSource(Rc::clone(&source))),
                Box::new(|| true),
                Box::new(|_| true),
                Box::new(Vec::new),
            )
        };
        assert_eq!(make("one.app", false).discover().unwrap().len(), 1);
        let targets = make("*", true).discover().unwrap();
        assert_eq!(targets.len(), 2);
        let ids: HashSet<&str> = targets.iter().map(|t| t["target_id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), 2);
    }

    // "broad operations can retain the configured capture app boundary"
    #[test]
    fn broad_operations_can_retain_the_configured_capture_app_boundary() {
        let source = state();
        let frame = Rect::new(-30.0, 12.0, 8.0, 4.0);
        *source.items.borrow_mut() = vec![
            window_with(11, "100:1", frame, true, "one.app", 0),
            window_with(12, "100:1", frame, true, "two.app", 0),
        ];
        let mut capture = WindowCaptureBroker::new(
            "one.app",
            "/fixture",
            CaptureOptions {
                enabled: true,
                allow_all: true,
                restrict_targets: true,
                all_apps: false,
            },
            Box::new(FakeSource(Rc::clone(&source))),
            Box::new(|| true),
            Box::new(|_| true),
            Box::new(Vec::new),
        );
        assert_eq!(capture.discover().unwrap().len(), 1);
    }

    #[test]
    fn display_ids_come_from_intersecting_screens() {
        let source = state();
        let mut capture = WindowCaptureBroker::new(
            "test.fixture",
            "/fixture",
            options(true),
            Box::new(FakeSource(Rc::clone(&source))),
            Box::new(|| true),
            Box::new(|_| true),
            Box::new(|| {
                vec![
                    (1, Rect::new(0.0, 0.0, 100.0, 100.0)),
                    (2, Rect::new(-100.0, 0.0, 100.0, 100.0)),
                    (3, Rect::new(500.0, 0.0, 100.0, 100.0)),
                ]
            }),
        );
        let targets = capture.discover().unwrap();
        assert_eq!(targets[0]["window"]["display_ids"], json!(["display_2"]));
        assert_eq!(targets[0]["interactive_input"], json!(false));
        assert_eq!(targets[0]["gesture_backends"], json!([]));
        assert_eq!(targets[0]["window"]["minimized"], json!(false));
    }

    #[test]
    fn input_operations_without_an_interactive_session_are_interference_risks() {
        let source = state();
        let mut capture = broker(&source);
        let (id, sid) = opened(&mut capture, 0);
        for op in [RequestOp::Gesture, RequestOp::PrepareInput, RequestOp::CommitInput] {
            assert_eq!(
                code(capture.request(op, &request(&sid), &id)),
                "E_INTERFERENCE_RISK"
            );
        }
        let mut interactive = Request::new();
        interactive.insert("mode".into(), json!("interactive_desktop"));
        assert_eq!(
            code(capture.request(RequestOp::Open, &interactive, &id)),
            "E_INTERFERENCE_RISK"
        );
        assert_eq!(
            code(capture.request(RequestOp::Snapshot, &request("s_missing"), &id)),
            "E_TARGET_NOT_FOUND"
        );
    }
}
