//! Semantic (background) broker: window discovery, element snapshots and
//! guarded semantic actions. Background paths never post input, activate
//! applications, raise windows or set human focus. Every call belongs on the
//! main thread (AppKit / Accessibility).
use super::app::{self, RunningApp};
use super::ax::{self, AxElement, Observer, Value};
use super::cf::{self, Cf, CfRef};
use super::process_start;
use super::quartz::{self, Tap};
use super::run;
use crate::ax_decode::{observed_subrole, AttrValue, AxStatus};
use crate::capture_broker::{CaptureOptions, WindowCaptureBroker};
use crate::failure::{fail, fail_uncertain, Failure, Outcome};
use crate::interactive_core::InteractiveConfig;
use crate::lifecycle_core::ApplicationControl;
use crate::request::{request_has_allowed_fields, ActiveRequest, InputCancellation, Request};
use crate::request_contract::RequestOp;
use crate::rules::{parse_controls, Rule};
use crate::text_format::canonical_eq;
use crate::semantic::{History, Point};
use crate::semantic_guard::{
    coherent_semantic_cursor, semantic_input_kind, semantic_input_mask, FocusRead, Probe,
    SemanticGuardState, SemanticProbe, EVENT_TAP_DISABLED_BY_TIMEOUT,
    EVENT_TAP_DISABLED_BY_USER_INPUT,
};
use crate::semantic_node::{build_node, classify_value, value_text, NodeInput};
use crate::semantic_policy::{
    authorize, check_expected_revision, parse_approval, plan_action, ActPolicy, NodeFacts, Plan,
};
use crate::util::{digest, unix_time, uptime, uuid_string, Rect};
use serde_json::{json, Map, Value as Json};
use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_TARGETS: usize = 256;
const MAX_LISTED: usize = 32;
const MAX_SESSIONS: usize = 32;
const MAX_NODES: usize = 1000;
const MAX_DEPTH: usize = 48;
const SNAPSHOT_SECONDS: u64 = 2;

pub struct BrokerConfig {
    pub app_id: String,
    pub app_path: String,
    pub controls_file: Option<String>,
    pub visual_enabled: bool,
    pub interactive_config: Option<String>,
    pub lifecycle_enabled: bool,
    pub allow_all: bool,
    pub restrict_targets: bool,
    /// `--operation-mode standard|ask` (argv only): the vocabulary tier shared
    /// with the Linux and Windows helpers. `ask` also honours the parent's
    /// one-shot `approved:true` on the consequential gate; sensitive controls
    /// stay refused in both.
    pub operation_mode: Option<String>,
    pub all_apps: bool,
}

// ---- Input monitor (listen-only tap on its own run-loop thread) ----

/// Keeps input metadata only. A separate read-only run loop keeps receiving
/// events while AX IPC blocks the broker thread. If monitoring is
/// unavailable or interrupted the comparison falls back to the strict guard.
pub struct SemanticInputMonitor {
    history: Mutex<History>,
    tap: Mutex<Option<Tap>>,
}

unsafe extern "C" fn tap_callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    context: *mut c_void,
) -> *mut c_void {
    if !context.is_null() {
        let monitor = unsafe { &*context.cast_const().cast::<SemanticInputMonitor>() };
        monitor.receive(event_type, event.cast_const());
    }
    event
}

impl SemanticInputMonitor {
    pub fn shared() -> &'static Arc<Self> {
        static SHARED: OnceLock<Arc<SemanticInputMonitor>> = OnceLock::new();
        SHARED.get_or_init(|| {
            let monitor = Arc::new(Self {
                history: Mutex::new(History::default()),
                tap: Mutex::new(None),
            });
            let worker = Arc::clone(&monitor);
            // A failed start leaves the history unhealthy: the strict guard applies.
            let _ = run::start(true, move |ready| worker.run(ready));
            monitor
        })
    }

    pub fn snapshot(&self) -> History {
        self.history.lock().unwrap().clone()
    }

    fn healthy(&self, value: bool) {
        self.history.lock().unwrap().set_healthy(value);
    }

    fn receive(&self, event_type: u32, event: CfRef) {
        if event_type == EVENT_TAP_DISABLED_BY_TIMEOUT
            || event_type == EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            self.healthy(false);
            let state = {
                let guard = self.tap.lock().unwrap();
                guard.as_ref().map(|tap| {
                    tap.enable();
                    tap.enabled()
                })
            };
            if let Some(enabled) = state {
                self.healthy(enabled);
            }
            return;
        }
        let Some(kind) = semantic_input_kind(event_type) else {
            return;
        };
        if event.is_null() {
            self.healthy(false);
            return;
        }
        let raw = quartz::event_value(event, quartz::FIELD_EVENT_SOURCE_UNIX_PROCESS_ID);
        let source = if (0..=i64::from(i32::MAX)).contains(&raw) { raw as i32 } else { -1 };
        let mut history = self.history.lock().unwrap();
        let point = if kind.pointer {
            quartz::location(Some(event)).map(|(x, y)| Point { x, y })
        } else {
            None
        };
        history.record(source, point, kind.activation, uptime());
    }

    fn run(self: &Arc<Self>, ready: &run::Startup) {
        let context = Arc::as_ptr(self).cast_mut().cast::<c_void>();
        let Some(tap) = Tap::listen(semantic_input_mask(), tap_callback, context) else {
            ready.ready();
            return;
        };
        *self.tap.lock().unwrap() = Some(tap);
        let attached = self.tap.lock().unwrap().as_ref().is_some_and(Tap::attach);
        if !attached {
            ready.ready();
            return;
        }
        let enabled = self.tap.lock().unwrap().as_ref().is_some_and(Tap::enabled);
        self.healthy(enabled);
        ready.ready();
        run::run();
        self.healthy(false);
    }
}

// ---- Targets, sessions, nodes ----

struct WindowTarget {
    id: String,
    app: RunningApp,
    root: AxElement,
    started: String,
    executable_path: Option<String>,
    retired: Cell<bool>,
    last_bounds: Cell<Option<Rect>>,
}

struct Node {
    element: AxElement,
    id: String,
    identifier: String,
    raw_role: String,
    subrole: String,
    name: String,
    sensitive: bool,
    enabled: bool,
    public: Map<String, Json>,
}

struct Session {
    target: Rc<WindowTarget>,
    revision: i64,
    fingerprint: String,
    nodes: Vec<Node>,
    poisoned: bool,
}

/// Destroyed-notification elements, queued by the AX observer callback (which
/// runs on the main run loop) and applied to the targets on the next use.
#[derive(Default)]
struct DestroyedSink(Mutex<Vec<AxElement>>);

unsafe extern "C" fn destroyed_callback(
    _observer: CfRef,
    element: CfRef,
    notification: CfRef,
    context: *mut c_void,
) {
    if element.is_null() || notification.is_null() || context.is_null() {
        return;
    }
    if cf::string_value(notification).as_deref() != Some(ax::UI_ELEMENT_DESTROYED) {
        return;
    }
    let sink = unsafe { &*context.cast_const().cast::<DestroyedSink>() };
    if let Some(element) = unsafe { Cf::retain(element) } {
        sink.0.lock().unwrap().push(element);
    }
}

fn array_of(element: &AxElement, key: &str, cap: i64) -> Outcome<Vec<AxElement>> {
    let (status, count) = ax::attribute_count(element, key);
    if status != AxStatus::Success {
        return Err(fail("E_TARGET_NOT_FOUND"));
    }
    if !(0..=cap).contains(&count) {
        return Err(fail("E_RESOURCE_LIMIT"));
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    match ax::copy_attributes(element, key, 0, count) {
        (AxStatus::Success, Some(values)) if values.len() as i64 == count => Ok(values),
        _ => Err(fail("E_TARGET_NOT_FOUND")),
    }
}

fn rect_json(rect: &Rect) -> Json {
    json!({
        "x": rect.min_x(), "y": rect.min_y(), "width": rect.width, "height": rect.height,
        "coordinate_space": "desktop_points_top_left",
    })
}

pub struct Broker {
    app_id: String,
    app_path: String,
    rules: HashMap<String, Rule>,
    allow_all: bool,
    restrict_targets: bool,
    all_apps: bool,
    operation_mode: Option<String>,
    targets: Vec<Rc<WindowTarget>>,
    sessions: HashMap<String, Session>,
    observers: HashMap<i32, (String, Observer)>,
    sink: Arc<DestroyedSink>,
    capture: WindowCaptureBroker,
    lifecycle: Box<dyn ApplicationControl>,
}

impl Broker {
    pub fn new(config: BrokerConfig) -> Outcome<Self> {
        let resolved =
            app::resolve_path(&config.app_path).unwrap_or_else(|| config.app_path.clone());
        let mut capture = super::capture::new_capture_broker(
            &config.app_id,
            &resolved,
            CaptureOptions {
                enabled: config.visual_enabled,
                allow_all: config.allow_all,
                restrict_targets: config.restrict_targets,
                all_apps: config.all_apps,
            },
        );
        let lifecycle =
            super::lifecycle::new_control(&config.app_id, &resolved, config.lifecycle_enabled);
        if !config.app_path.starts_with('/') || config.app_id.is_empty() || config.app_id.len() > 128 {
            return Err(fail("E_INVALID_ARGUMENT"));
        }
        let mut rules = HashMap::new();
        if let Some(controls) = &config.controls_file {
            if !controls.starts_with('/') {
                return Err(fail("E_INVALID_ARGUMENT"));
            }
            // An unreadable file fails the same way as an invalid one: setup is unavailable.
            let data = std::fs::read(controls).map_err(|_| fail("E_INVALID_ARGUMENT"))?;
            rules = parse_controls(&data)?;
        }
        if let Some(interactive) = InteractiveConfig::parse(config.interactive_config.as_deref())? {
            if !config.visual_enabled {
                return Err(fail("E_POLICY_DENIED"));
            }
            capture.input = Some(Box::new(super::input::InteractiveCoordinator::new(
                interactive,
                rules.clone(),
                config.allow_all,
            )));
        }
        let system = ax::system_wide();
        if !ax::is_process_trusted() || ax::set_messaging_timeout(&system, 0.25) != AxStatus::Success {
            return Err(fail("E_BACKEND_UNAVAILABLE"));
        }
        Ok(Self {
            app_id: config.app_id,
            app_path: resolved,
            rules,
            allow_all: config.allow_all,
            restrict_targets: config.restrict_targets,
            all_apps: config.all_apps,
            operation_mode: config.operation_mode,
            targets: Vec::new(),
            sessions: HashMap::new(),
            observers: HashMap::new(),
            sink: Arc::new(DestroyedSink::default()),
            capture,
            lifecycle,
        })
    }

    fn tier(&self) -> bool {
        self.operation_mode.is_some()
    }

    fn ask(&self) -> bool {
        self.operation_mode.as_deref() == Some("ask")
    }

    fn wide(&self) -> bool {
        self.all_apps || self.allow_all
    }

    fn approved(&self, app: &RunningApp) -> bool {
        if app.is_terminated() {
            return false;
        }
        let allowed = if self.all_apps || (self.allow_all && !self.restrict_targets) {
            app.is_regular() && app.has_executable_url()
        } else {
            app.bundle_identifier().as_deref() == Some(self.app_id.as_str())
                && app.executable_path().as_deref() == Some(self.app_path.as_str())
        };
        allowed && process_start(app.pid()).is_some()
    }

    fn drain(&self) {
        let destroyed: Vec<AxElement> = std::mem::take(&mut *self.sink.0.lock().unwrap());
        for element in &destroyed {
            for target in &self.targets {
                if target.root == *element {
                    target.retired.set(true);
                }
            }
        }
    }

    fn watch(&mut self, target: &Rc<WindowTarget>) -> Outcome<()> {
        let pid = target.app.pid();
        let stale = self
            .observers
            .get(&pid)
            .is_some_and(|(start, _)| *start != target.started);
        if stale {
            if let Some((_, observer)) = self.observers.remove(&pid) {
                observer.detach();
            }
            for old in &self.targets {
                if old.app.pid() == pid && old.started != target.started {
                    old.retired.set(true);
                }
            }
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = self.observers.entry(pid) {
            let observer =
                Observer::new(pid, destroyed_callback).ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
            slot.insert((target.started.clone(), observer));
        }
        let context = Arc::as_ptr(&self.sink).cast_mut().cast::<c_void>();
        let observing = self
            .observers
            .get(&pid)
            .is_some_and(|(_, observer)| observer.observe(&target.root, ax::UI_ELEMENT_DESTROYED, context));
        if observing {
            Ok(())
        } else {
            Err(fail("E_BACKEND_UNAVAILABLE"))
        }
    }

    fn prune(&mut self) {
        self.drain();
        for target in &self.targets {
            let gone = target.app.is_terminated()
                || process_start(target.app.pid()).as_deref() != Some(target.started.as_str());
            if gone {
                target.retired.set(true);
            }
        }
        let retained: Vec<Rc<WindowTarget>> =
            self.sessions.values().map(|session| Rc::clone(&session.target)).collect();
        let kept = |target: &Rc<WindowTarget>| retained.iter().any(|held| Rc::ptr_eq(held, target));
        for target in &self.targets {
            if target.retired.get() && !kept(target) {
                if let Some((_, observer)) = self.observers.get(&target.app.pid()) {
                    observer.remove(&target.root, ax::UI_ELEMENT_DESTROYED);
                }
            }
        }
        self.targets.retain(|target| !(target.retired.get() && !kept(target)));
        let live: Vec<i32> = self
            .targets
            .iter()
            .filter(|target| !target.retired.get())
            .map(|target| target.app.pid())
            .collect();
        let dead: Vec<i32> = self
            .observers
            .iter()
            .filter(|(pid, (start, _))| {
                process_start(**pid).as_deref() != Some(start.as_str()) || !live.contains(pid)
            })
            .map(|(pid, _)| *pid)
            .collect();
        for pid in dead {
            if let Some((_, observer)) = self.observers.remove(&pid) {
                observer.detach();
            }
        }
    }

    fn discover_window(
        &mut self,
        app: &RunningApp,
        root: AxElement,
        found: &mut Vec<Rc<WindowTarget>>,
    ) -> Outcome<()> {
        let pid = app.pid();
        if ax::string_value(&root, ax::ROLE, 100, false)? != ax::WINDOW_ROLE {
            return Err(fail("E_TARGET_NOT_FOUND"));
        }
        let started = process_start(pid);
        let existing = self.targets.iter().find(|target| {
            !target.retired.get()
                && target.app.pid() == pid
                && Some(target.started.as_str()) == started.as_deref()
                && target.root == root
        });
        if let Some(old) = existing {
            found.push(Rc::clone(old));
            return Ok(());
        }
        let Some(date) = started.filter(|_| self.targets.len() < MAX_TARGETS) else {
            return Err(fail("E_RESOURCE_LIMIT"));
        };
        let target = Rc::new(WindowTarget {
            id: format!("t_{}", uuid_string()),
            app: app.clone(),
            executable_path: app.executable_path(),
            root,
            started: date,
            retired: Cell::new(false),
            last_bounds: Cell::new(None),
        });
        self.watch(&target)?;
        self.targets.push(Rc::clone(&target));
        found.push(target);
        Ok(())
    }

    fn discover(&mut self) -> Outcome<Vec<Json>> {
        self.prune();
        let wide = self.wide();
        let candidates: Vec<RunningApp> = app::running_applications()?
            .into_iter()
            .filter(|candidate| self.approved(candidate))
            .collect();
        if !(wide || candidates.len() <= MAX_LISTED) {
            return Err(fail("E_RESOURCE_LIMIT"));
        }
        let mut found: Vec<Rc<WindowTarget>> = Vec::new();
        for candidate in candidates.iter().take(MAX_LISTED) {
            let roots = match ax::windows(candidate.pid()) {
                Ok(roots) => roots,
                Err(error) => {
                    if wide {
                        continue;
                    }
                    return Err(error);
                }
            };
            for root in roots {
                if wide && found.len() >= MAX_LISTED {
                    break;
                }
                if let Err(error) = self.discover_window(candidate, root, &mut found) {
                    if !wide {
                        return Err(error);
                    }
                }
            }
        }
        if found.len() > MAX_LISTED {
            return Err(fail("E_RESOURCE_LIMIT"));
        }
        for target in &self.targets {
            if !found.iter().any(|item| Rc::ptr_eq(item, target)) {
                target.retired.set(true);
            }
        }
        self.prune();
        let mut result = Vec::new();
        for target in &found {
            match self.metadata(target) {
                Ok(value) => result.push(value),
                Err(error) => {
                    if !wide {
                        return Err(error);
                    }
                    target.retired.set(true);
                }
            }
        }
        Ok(result)
    }

    fn validate(&self, target: &WindowTarget) -> Outcome<()> {
        self.drain();
        let pid = target.app.pid();
        let current = app::application(pid);
        let valid = !target.retired.get()
            && self.approved(&target.app)
            && process_start(pid).as_deref() == Some(target.started.as_str())
            && current.as_ref().is_some_and(|current| {
                self.approved(current)
                    && current.executable_path() == target.executable_path
                    && process_start(current.pid()).as_deref() == Some(target.started.as_str())
            });
        if !valid {
            target.retired.set(true);
            return Err(fail("E_TARGET_NOT_FOUND"));
        }
        let roots = ax::windows(pid)?;
        if !roots.contains(&target.root) {
            target.retired.set(true);
            return Err(fail("E_TARGET_NOT_FOUND"));
        }
        Ok(())
    }

    fn window_bounds(root: &AxElement) -> Outcome<Rect> {
        let (x, y, width, height) = ax::bounds(root)?;
        Ok(Rect::new(x, y, width, height))
    }

    fn metadata(&self, target: &WindowTarget) -> Outcome<Json> {
        let minimized = ax::numeric_value(&target.root, ax::MINIMIZED, true)?.is_some_and(|n| n.as_bool());
        let rect = match Self::window_bounds(&target.root) {
            Ok(rect) => {
                target.last_bounds.set(Some(rect));
                rect
            }
            Err(error) => match (minimized, target.last_bounds.get()) {
                (true, Some(cached)) => cached,
                _ => return Err(error),
            },
        };
        let ids: Vec<String> = quartz::displays()
            .into_iter()
            .filter(|(_, screen)| rect.intersects(screen))
            .map(|(id, _)| format!("display_{id}"))
            .collect();
        let label = redact_label(&ax::string_value(&target.root, ax::TITLE, 4096, true)?);
        Ok(json!({
            "target_id": target.id,
            "application_id": self.app_id,
            "label": label,
            "window": {
                "bounds": rect_json(&rect),
                "display_ids": ids,
                "minimized": minimized,
            },
        }))
    }

    fn snapshot(&mut self, sid: &str) -> Outcome<Json> {
        let (target, prior) = {
            let session = self.sessions.get(sid).ok_or(fail("E_TARGET_NOT_FOUND"))?;
            if session.poisoned {
                return Err(fail("E_TARGET_NOT_FOUND"));
            }
            let prior: Vec<(AxElement, String)> = session
                .nodes
                .iter()
                .map(|node| (node.element.clone(), node.id.clone()))
                .collect();
            (Rc::clone(&session.target), prior)
        };
        self.validate(&target)?;
        if ax::numeric_value(&target.root, ax::MINIMIZED, false)?.map(|n| n.as_bool()) != Some(false) {
            return Err(fail("E_UNSUPPORTED_ACTION"));
        }
        let pid = target.app.pid();
        let mut queue: Vec<(AxElement, usize)> = vec![(target.root.clone(), 0)];
        let mut index = 0;
        let mut nodes: Vec<Node> = Vec::new();
        let mut private: Vec<Json> = Vec::new();
        let mut truncated = false;
        let deadline = Instant::now() + Duration::from_secs(SNAPSHOT_SECONDS);
        while index < queue.len() {
            if Instant::now() > deadline || nodes.len() >= MAX_NODES {
                truncated = true;
                break;
            }
            let (element, depth) = queue[index].clone();
            index += 1;
            let (status, owner) = ax::pid_of(&element);
            if status != AxStatus::Success || owner != pid {
                return Err(fail("E_TARGET_NOT_FOUND"));
            }
            let raw = ax::string_value(&element, ax::ROLE, 100, false)?;
            if raw.is_empty() {
                return Err(fail("E_TARGET_NOT_FOUND"));
            }
            let (sub_status, sub_value) = ax::copy_attribute(&element, ax::SUBROLE);
            let (subrole, subrole_known) = observed_subrole(sub_status, sub_value, &raw)?;
            let identifier = ax::string_value(&element, ax::IDENTIFIER, 512, true)?;
            let title = ax::string_value(&element, ax::TITLE, 4096, true)?;
            let name = if title.is_empty() {
                ax::string_value(&element, ax::DESCRIPTION, 4096, true)?
            } else {
                title
            };
            let value = classify_value(ax::checked(&element, ax::VALUE, true)?)?;
            let text = value_text(value.as_ref())?;
            let native_enabled = ax::numeric_value(&element, ax::ENABLED, true)?.is_some_and(|n| n.as_bool());
            let selected = ax::numeric_value(&element, ax::SELECTED, true)?.map(|n| n.as_bool());
            let id = prior
                .iter()
                .find(|(known, _)| *known == element)
                .map_or_else(|| format!("e_{}", uuid_string()), |(_, id)| id.clone());
            let built = build_node(&NodeInput {
                id: &id,
                raw_role: &raw,
                subrole: &subrole,
                subrole_known,
                identifier: &identifier,
                name: &name,
                value: value.as_ref(),
                value_text: &text,
                native_enabled,
                selected,
            })?;
            // AppKit recreates anonymous disabled layout chrome. It cannot authorize an action.
            // Still traverse its children and count the raw tree toward all limits.
            if !built.inert {
                private.push(built.private);
                nodes.push(Node {
                    element: element.clone(),
                    id,
                    identifier,
                    raw_role: raw,
                    subrole,
                    name: built.name,
                    sensitive: built.sensitive,
                    enabled: built.enabled,
                    public: built.public,
                });
            }
            let (children_status, count) = ax::attribute_count(&element, ax::CHILDREN);
            if matches!(children_status, AxStatus::AttributeUnsupported | AxStatus::NoValue) {
                continue;
            }
            if children_status != AxStatus::Success || count < 0 {
                return Err(fail("E_TARGET_NOT_FOUND"));
            }
            if count == 0 {
                continue;
            }
            if depth >= MAX_DEPTH || queue.len() as i64 + count > MAX_NODES as i64 {
                truncated = true;
                continue;
            }
            for child in array_of(&element, ax::CHILDREN, MAX_NODES as i64)? {
                queue.push((child, depth + 1));
            }
        }
        let fingerprint = digest(&json!({
            "nodes": private,
            "geometry": self.metadata(&target)?,
            "truncated": truncated,
        }));
        let session = self.sessions.get_mut(sid).ok_or(fail("E_TARGET_NOT_FOUND"))?;
        if fingerprint != session.fingerprint {
            session.revision += 1;
            session.fingerprint = fingerprint;
        }
        let elements: Vec<Json> = nodes.iter().map(|node| Json::Object(node.public.clone())).collect();
        session.nodes = nodes;
        Ok(json!({"revision": session.revision, "elements": elements, "truncated": truncated}))
    }

    /// Foreground state for the lifecycle focus guard.
    fn probe(&self) -> Outcome<Probe<AxElement>> {
        let focus_lost = || fail("E_FOCUS_CHANGED");
        let front = app::frontmost_application().ok_or_else(focus_lost)?;
        let (x, y) = quartz::location(None).ok_or_else(focus_lost)?;
        let focused_app = ax::application(front.pid());
        let focus_value = ax::checked(&focused_app, ax::FOCUSED_UI_ELEMENT, true)?;
        let window_value = ax::checked(&focused_app, ax::FOCUSED_WINDOW, true)?;
        let (has_focus, has_window) = (focus_value.is_some(), window_value.is_some());
        let focused = ax::element_of(focus_value);
        let window = ax::element_of(window_value);
        if (has_focus && focused.is_none()) || (has_window && window.is_none()) {
            return Err(focus_lost());
        }
        // A focused application may explicitly report AXNoValue. Retain that exact
        // absence and compare it after dispatch. Transport/permission failures
        // above remain fatal.
        for item in std::iter::once(&focused_app).chain(focused.iter()).chain(window.iter()) {
            let (status, pid) = ax::pid_of(item);
            if status != AxStatus::Success || pid != front.pid() {
                return Err(focus_lost());
            }
        }
        if app::frontmost_application().map(|now| now.pid()) != Some(front.pid()) {
            return Err(focus_lost());
        }
        Ok(Probe {
            pid: front.pid(),
            focused_app: Some(focused_app),
            focused_window: window,
            focused,
            point: Point { x, y },
        })
    }

    fn semantic_probe(
        &self,
        monitor: &SemanticInputMonitor,
    ) -> Outcome<(SemanticProbe<AxElement>, History)> {
        let focus_lost = || fail("E_FOCUS_CHANGED");
        let front = app::frontmost_application().ok_or_else(focus_lost)?;
        let application = ax::application(front.pid());
        ax::set_messaging_timeout(&application, 0.05);
        let (focus_code, focused) = ax::copy_attribute(&application, ax::FOCUSED_UI_ELEMENT);
        let (window_code, window) = ax::copy_attribute(&application, ax::FOCUSED_WINDOW);
        let codes = [focus_code, window_code];
        let known = codes.iter().all(|code| {
            matches!(code, AxStatus::Success | AxStatus::NoValue | AxStatus::AttributeUnsupported)
        });
        let transient = codes.iter().all(|code| {
            matches!(
                code,
                AxStatus::Success
                    | AxStatus::NoValue
                    | AxStatus::AttributeUnsupported
                    | AxStatus::CannotComplete
                    | AxStatus::Failure
                    | AxStatus::InvalidUIElement
            )
        });
        let element_of = |value: &Option<Value>| match value {
            Some(AttrValue::Element(element)) => Some(element.clone()),
            _ => None,
        };
        let focus = element_of(&focused);
        let root = element_of(&window);
        let mut read = if known {
            FocusRead::Known
        } else if transient {
            FocusRead::Transient
        } else {
            FocusRead::Denied
        };
        if (focused.is_some() && focus.is_none())
            || (window.is_some() && root.is_none())
            || (focus_code == AxStatus::Success && focus.is_none())
            || (window_code == AxStatus::Success && root.is_none())
        {
            read = FocusRead::Denied;
        }
        for element in std::iter::once(&application).chain(focus.iter()).chain(root.iter()) {
            let (status, pid) = ax::pid_of(element);
            if status == AxStatus::Success {
                if pid != front.pid() {
                    read = FocusRead::Denied;
                }
            } else if read != FocusRead::Denied
                && matches!(status, AxStatus::CannotComplete | AxStatus::Failure | AxStatus::InvalidUIElement)
            {
                read = FocusRead::Transient;
            } else {
                read = FocusRead::Denied;
            }
        }
        // An activation raced these foreign-app reads. Do not attach stale AX
        // identities to the newly foreground application, or invent an empty one.
        let cursor = coherent_semantic_cursor(
            || monitor.snapshot(),
            || quartz::location(None).map(|(x, y)| Point { x, y }),
        );
        let (Some((point, history)), Some(current)) = (cursor, app::frontmost_application()) else {
            return Err(focus_lost());
        };
        if read != FocusRead::Denied && current.pid() != front.pid() {
            read = FocusRead::Transient;
        }
        let known_read = read == FocusRead::Known;
        let state = Probe {
            pid: current.pid(),
            focused_app: known_read.then(|| application.clone()),
            focused_window: if known_read { root } else { None },
            focused: if known_read { focus } else { None },
            point,
        };
        Ok((SemanticProbe { state, focus_read: read }, history))
    }

    fn press(element: &AxElement, action: &str) -> Outcome<()> {
        let supported = ax::action_names(element).is_some_and(|names| names.iter().any(|name| name == action));
        if !supported {
            return Err(fail("E_UNSUPPORTED_ACTION"));
        }
        if ax::perform_action(element, action) != AxStatus::Success {
            return Err(fail_uncertain("E_PARTIAL_EXECUTION", true));
        }
        Ok(())
    }

    /// The dispatch itself. `dispatched` is set before the first side effect.
    fn perform(
        &self,
        target: &WindowTarget,
        node: &Node,
        action: &str,
        request: &Request,
        dispatched: &mut bool,
    ) -> Outcome<()> {
        let element = &node.element;
        self.validate(target)?;
        // Retained references must still belong to this exact root immediately before dispatch.
        let mut parent = element.clone();
        let mut reached = false;
        for _ in 0..49 {
            if parent == target.root {
                reached = true;
                break;
            }
            let value = ax::checked(&parent, ax::PARENT, false)?;
            parent = ax::element_of(value).ok_or(fail("E_STALE_STATE"))?;
        }
        if !(reached
            && ax::string_value(element, ax::IDENTIFIER, 512, false)? == node.identifier
            && ax::string_value(element, ax::ROLE, 100, false)? == node.raw_role
            && ax::string_value(element, ax::SUBROLE, 100, true)? == node.subrole
            && ax::numeric_value(element, ax::ENABLED, false)?.is_some_and(|n| n.as_bool()))
        {
            return Err(fail("E_STALE_STATE"));
        }
        match plan_action(action, &node.raw_role, request)? {
            Plan::Fill(value) => {
                let (status, settable) = ax::is_settable(element, ax::VALUE);
                if !(status.is_success() && settable) {
                    return Err(fail("E_UNSUPPORTED_ACTION"));
                }
                *dispatched = true;
                let written = ax::set_string(element, ax::VALUE, &value) == AxStatus::Success;
                if !written || !canonical_eq(&ax::string_value(element, ax::VALUE, 4096, false)?, &value) {
                    return Err(fail_uncertain("E_PARTIAL_EXECUTION", true));
                }
            }
            Plan::Click => {
                *dispatched = true;
                Self::press(element, ax::PRESS_ACTION)?;
            }
            Plan::Check(wanted) => {
                let old = ax::numeric_value(element, ax::VALUE, false)?
                    .filter(|number| [0, 1].contains(&number.as_i64()))
                    .ok_or(fail("E_UNSUPPORTED_ACTION"))?;
                if old.as_bool() != wanted {
                    *dispatched = true;
                    Self::press(element, ax::PRESS_ACTION)?;
                }
                let now = ax::numeric_value(element, ax::VALUE, false)?.map(|n| n.as_bool());
                if now != Some(wanted) {
                    return Err(fail_uncertain("E_PARTIAL_EXECUTION", *dispatched));
                }
            }
            Plan::Select => {
                let (status, settable) = ax::is_settable(element, ax::SELECTED);
                if !(status.is_success() && settable) {
                    return Err(fail("E_UNSUPPORTED_ACTION"));
                }
                *dispatched = true;
                let written = ax::set_true(element, ax::SELECTED) == AxStatus::Success;
                if !written
                    || ax::numeric_value(element, ax::SELECTED, false)?.map(|n| n.as_bool()) != Some(true)
                {
                    return Err(fail_uncertain("E_PARTIAL_EXECUTION", true));
                }
            }
            Plan::Scroll { up } => {
                *dispatched = true;
                Self::press(element, if up { ax::DECREMENT_ACTION } else { ax::INCREMENT_ACTION })?;
            }
        }
        Ok(())
    }

    fn act(&mut self, sid: &str, request: &Request) -> Outcome<Json> {
        let fresh = self.snapshot(sid)?;
        let (target, revision) = {
            let session = self.sessions.get(sid).ok_or(fail("E_TARGET_NOT_FOUND"))?;
            (Rc::clone(&session.target), session.revision)
        };
        check_expected_revision(request, revision)?;
        if fresh["truncated"] != Json::Bool(false) {
            return Err(fail("E_RESOURCE_LIMIT"));
        }
        let (Some(element_id), Some(action)) = (
            request.get("element_id").and_then(Json::as_str),
            request.get("action").and_then(Json::as_str),
        ) else {
            return Err(fail("E_TARGET_NOT_FOUND"));
        };
        // The node record is copied so that the session can be poisoned later.
        let (node, same_identity) = {
            let session = self.sessions.get(sid).ok_or(fail("E_TARGET_NOT_FOUND"))?;
            let Some(found) = session.nodes.iter().find(|node| node.id == element_id) else {
                return Err(fail("E_TARGET_NOT_FOUND"));
            };
            let same = session
                .nodes
                .iter()
                .filter(|node| node.identifier == found.identifier && node.raw_role == found.raw_role)
                .count();
            (
                Node {
                    element: found.element.clone(),
                    id: found.id.clone(),
                    identifier: found.identifier.clone(),
                    raw_role: found.raw_role.clone(),
                    subrole: found.subrole.clone(),
                    name: found.name.clone(),
                    sensitive: found.sensitive,
                    enabled: found.enabled,
                    public: Map::new(),
                },
                same,
            )
        };
        let approved = parse_approval(request, self.ask())?;
        authorize(
            &ActPolicy {
                allow_all: self.allow_all,
                tier: self.tier(),
                ask: self.ask(),
                rules: &self.rules,
            },
            &NodeFacts {
                identifier: &node.identifier,
                raw_role: &node.raw_role,
                subrole: &node.subrole,
                name: &node.name,
                sensitive: node.sensitive,
                enabled: node.enabled,
            },
            action,
            approved,
            same_identity,
        )?;
        if ax::numeric_value(&target.root, ax::MINIMIZED, false)?.map(|n| n.as_bool()) != Some(false) {
            return Err(fail("E_UNSUPPORTED_ACTION"));
        }
        let monitor = SemanticInputMonitor::shared();
        let started = uptime();
        let checkpoint = monitor.snapshot().checkpoint(started);
        let (before, before_history) = self.semantic_probe(monitor)?;
        let mut safety = SemanticGuardState::new(
            before.clone(),
            checkpoint,
            target.app.pid(),
            std::process::id() as i32,
        );
        if !safety.accept(before, &before_history, uptime()) {
            return Err(fail("E_FOCUS_CHANGED"));
        }
        let mut dispatched = false;
        let operation = self.perform(&target, &node, action, request, &mut dispatched);
        let mut settle = || -> Outcome<()> {
            // AppKit handlers may activate their app after AXPress returns. Pump
            // notifications and compare throughout a bounded settling interval,
            // without replaying the action.
            let settled = unix_time() + if dispatched { 0.10 } else { 0.0 };
            loop {
                if dispatched {
                    run::wait(0.01);
                }
                let (after, history) = self.semantic_probe(monitor)?;
                if !safety.accept(after, &history, uptime()) {
                    return Err(fail("E_FOCUS_CHANGED"));
                }
                if unix_time() >= settled {
                    return Ok(());
                }
            }
        };
        if settle().is_err() {
            if let Some(session) = self.sessions.get_mut(sid) {
                session.poisoned = true;
            }
            return Err(fail_uncertain("E_FOCUS_CHANGED", dispatched));
        }
        if let Err(error) = operation {
            if dispatched {
                if let Some(session) = self.sessions.get_mut(sid) {
                    session.poisoned = true;
                }
            }
            return Err(Failure {
                code: error.code,
                uncertain: dispatched || error.uncertain,
            });
        }
        let revision = self.sessions.get(sid).map_or(revision, |session| session.revision);
        Ok(json!({"applied": true, "revision": revision}))
    }

    pub fn request(&mut self, request: &Request, op: RequestOp) -> Outcome<Json> {
        if op == RequestOp::Invalid
            || op == RequestOp::CancelInput
            || !request_has_allowed_fields(request, op)
        {
            return Err(fail("E_INVALID_ARGUMENT"));
        }
        self.drain();
        if op == RequestOp::Application {
            let (Some(action), Some(id)) = (
                request.get("action").and_then(Json::as_str),
                request.get("request_id").and_then(Json::as_str),
            ) else {
                return Err(fail("E_INVALID_ARGUMENT"));
            };
            let _active = ActiveRequest::begin(InputCancellation::shared(), id)?;
            if action == "status" {
                return self.lifecycle.request(action, &mut || Ok(()));
            }
            let before = self.probe()?;
            let this: &Broker = self;
            return this.lifecycle.request(action, &mut || {
                if before.matches(&this.probe()?) {
                    Ok(())
                } else {
                    Err(fail("E_FOCUS_CHANGED"))
                }
            });
        }
        if op == RequestOp::Discover {
            let semantic = self.discover()?;
            let visual = self.capture.discover()?;
            let wide = self.wide();
            if !(wide || semantic.len() + visual.len() <= MAX_LISTED) {
                return Err(fail("E_RESOURCE_LIMIT"));
            }
            let combined: Vec<Json> = if wide {
                let mut mixed = Vec::new();
                let (mut first, mut second) = (semantic.into_iter(), visual.into_iter());
                loop {
                    let (a, b) = (first.next(), second.next());
                    if a.is_none() && b.is_none() {
                        break;
                    }
                    mixed.extend(a);
                    mixed.extend(b);
                }
                mixed
            } else {
                semantic.into_iter().chain(visual).collect()
            };
            let targets: Vec<Json> = combined.into_iter().take(MAX_LISTED).collect();
            return Ok(json!({
                "protocol_version": 2,
                "targets": targets,
                "mutations_enabled": self.allow_all || !self.rules.is_empty() || self.tier(),
                "focus_control": "probe_guarded_semantic",
                "visual_capture": self.capture.available(),
                "interactive_input": self.capture.input_available(),
                "gesture_backends": self.capture.input_backends(),
            }));
        }
        if let Some(target_id) = request.get("target_id").and_then(Json::as_str) {
            if self.capture.owns(target_id) {
                return self.capture.request(op, request, target_id);
            }
        }
        if op == RequestOp::Capture {
            return Err(fail("E_UNSUPPORTED_ACTION"));
        }
        let target = request
            .get("target_id")
            .and_then(Json::as_str)
            .and_then(|id| {
                self.targets
                    .iter()
                    .find(|target| target.id == id && (!target.retired.get() || op == RequestOp::Close))
            })
            .map(Rc::clone)
            .ok_or(fail("E_TARGET_NOT_FOUND"))?;
        if op == RequestOp::Open {
            if request.get("mode").and_then(Json::as_str) != Some("background_semantic") {
                return Err(fail("E_INTERFERENCE_RISK"));
            }
            self.validate(&target)?;
            if self.sessions.len() >= MAX_SESSIONS {
                return Err(fail("E_RESOURCE_LIMIT"));
            }
            let id = format!("s_{}", uuid_string());
            self.sessions.insert(
                id.clone(),
                Session {
                    target,
                    revision: 0,
                    fingerprint: String::new(),
                    nodes: Vec::new(),
                    poisoned: false,
                },
            );
            return Ok(json!({"session_id": id}));
        }
        let sid = request
            .get("session_id")
            .and_then(Json::as_str)
            .filter(|sid| {
                self.sessions
                    .get(*sid)
                    .is_some_and(|session| Rc::ptr_eq(&session.target, &target))
            })
            .ok_or(fail("E_TARGET_NOT_FOUND"))?
            .to_owned();
        if op == RequestOp::Close {
            self.sessions.remove(&sid);
            self.prune();
            return Ok(json!({"closed": true}));
        }
        if op == RequestOp::Snapshot {
            return self.snapshot(&sid);
        }
        self.act(&sid, request)
    }
}

fn redact_label(title: &str) -> String {
    crate::labels::redact(title)
}
