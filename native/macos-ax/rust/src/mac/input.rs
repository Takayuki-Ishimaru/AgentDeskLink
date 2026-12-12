//! Explicit foreground physical input. Never used by `background_semantic`
//! sessions. Every call belongs on the main thread, except the event-tap
//! callback which only touches the monitor state.
use super::ax::{self, AxElement, Value};
use super::quartz::{self, Event, EventSource, Tap};
use super::run::{self, RunLoop, Startup};
use super::{app, process_start};
use crate::ax_decode::{bounded_string, decode_attribute, AxStatus, Num};
use crate::capture_broker::{CaptureWindow, InteractiveInput, InteractiveSession};
use crate::failure::{fail, fail_uncertain, Failure, Outcome};
use crate::interactive_core::{
    arm_native_input, gesture_points, input_number, input_read_status, input_text_state_matches,
    release_event_kind, require_input_idle, sleep, unicode_chunks, valid_input_text, wait_released,
    InputFrame, InputSurface, InteractiveConfig, MonitorCore, NativeInputLease,
};
use crate::labels::{input_role, input_unsafe};
use crate::request::{ActiveRequest, InputCancellation, Request};
use crate::rules::Rule;
use crate::text_format::{canonical_eq, nfc};
use crate::semantic_guard::{
    EVENT_FLAGS_CHANGED, EVENT_KEY_DOWN, EVENT_KEY_UP, EVENT_LEFT_MOUSE_DOWN,
    EVENT_LEFT_MOUSE_DRAGGED, EVENT_LEFT_MOUSE_UP, EVENT_MOUSE_MOVED, EVENT_OTHER_MOUSE_DOWN,
    EVENT_OTHER_MOUSE_DRAGGED, EVENT_OTHER_MOUSE_UP, EVENT_RIGHT_MOUSE_DOWN,
    EVENT_RIGHT_MOUSE_DRAGGED, EVENT_RIGHT_MOUSE_UP, EVENT_SCROLL_WHEEL,
};
use crate::util::{digest, random_tag, uptime, uuid_string, Rect};
use serde_json::{json, Map};
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

type Point = (f64, f64);

const LEFT_BUTTON: u32 = 0;

// ---- Human input monitor ----

struct TapSlot {
    tap: Option<Arc<Tap>>,
    run_loop: Option<RunLoop>,
}

struct Shared {
    core: MonitorCore,
    // Lock order: `slot` before the monitor state inside `core`.
    slot: Mutex<TapSlot>,
}

unsafe extern "C" fn tap_callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    context: *mut c_void,
) -> *mut c_void {
    if !context.is_null() {
        let shared = unsafe { &*context.cast::<Shared>() };
        if event.is_null() {
            shared
                .core
                .event(crate::interactive_core::INPUT_EVENT_TAP_DISABLED, 0);
        } else {
            let code = if event_type == EVENT_KEY_UP {
                quartz::event_value(event.cast_const(), quartz::FIELD_KEYBOARD_KEYCODE)
            } else {
                0
            };
            shared.core.event(
                release_event_kind(event_type, code),
                quartz::event_value(event.cast_const(), quartz::FIELD_EVENT_SOURCE_USER_DATA),
            );
        }
    }
    event
}

/// Observes physical events on a dedicated listen-only tap thread and
/// publishes the tap, run loop and Rust monitor state under one lock.
pub struct HumanInputMonitor {
    shared: Arc<Shared>,
}

impl HumanInputMonitor {
    pub fn new(tag: i64) -> Outcome<Self> {
        let shared = Arc::new(Shared {
            core: MonitorCore::new(tag),
            slot: Mutex::new(TapSlot {
                tap: None,
                run_loop: None,
            }),
        });
        let monitor = Self {
            shared: Arc::clone(&shared),
        };
        let worker = Arc::clone(&shared);
        let started = run::start(false, move |ready: &Startup| {
            Self::run_tap(&worker, ready);
        });
        if !started {
            monitor.stop();
            return Err(fail("E_BACKEND_UNAVAILABLE"));
        }
        if !monitor.healthy() {
            monitor.stop();
            return Err(fail("E_BACKEND_UNAVAILABLE"));
        }
        Ok(monitor)
    }

    fn run_tap(shared: &Arc<Shared>, ready: &Startup) {
        let mask = [
            EVENT_LEFT_MOUSE_DOWN,
            EVENT_LEFT_MOUSE_UP,
            EVENT_RIGHT_MOUSE_DOWN,
            EVENT_RIGHT_MOUSE_UP,
            EVENT_MOUSE_MOVED,
            EVENT_LEFT_MOUSE_DRAGGED,
            EVENT_RIGHT_MOUSE_DRAGGED,
            EVENT_OTHER_MOUSE_DOWN,
            EVENT_OTHER_MOUSE_UP,
            EVENT_OTHER_MOUSE_DRAGGED,
            EVENT_SCROLL_WHEEL,
            EVENT_KEY_DOWN,
            EVENT_KEY_UP,
            EVENT_FLAGS_CHANGED,
        ]
        .iter()
        .fold(0_u64, |mask, kind| mask | (1_u64 << kind));
        let context = Arc::as_ptr(shared).cast_mut().cast::<c_void>();
        let tap = Tap::listen(mask, tap_callback, context).map(Arc::new);
        let should_stop = {
            let mut slot = shared.slot.lock().unwrap();
            slot.tap = tap.clone();
            slot.run_loop = RunLoop::current();
            shared.core.publish(tap.is_some())
        };
        let Some(tap) = tap else {
            ready.ready();
            return;
        };
        if should_stop {
            tap.invalidate();
            ready.ready();
            return;
        }
        if !tap.attach() {
            {
                let _slot = shared.slot.lock().unwrap();
                shared.core.stop();
            }
            tap.invalidate();
            ready.ready();
            return;
        }
        ready.ready();
        run::run();
        {
            let mut slot = shared.slot.lock().unwrap();
            shared.core.stop();
            slot.tap = None;
            slot.run_loop = None;
        }
        tap.invalidate();
    }

    /// A receipt is only release evidence for the matching event kind.
    pub fn receipt(&self, event_type: u32, code: i64) -> u64 {
        self.shared.core.receipt(release_event_kind(event_type, code))
    }

    pub fn wait_for_up(&self, event_type: u32, code: i64, after: u64) -> Outcome<()> {
        self.shared
            .core
            .wait_for_up(release_event_kind(event_type, code), after)
    }

    pub fn arm(&self) {
        self.shared.core.arm();
    }

    fn healthy(&self) -> bool {
        let slot = self.shared.slot.lock().unwrap();
        slot.tap.as_ref().is_some_and(|tap| tap.enabled()) && self.shared.core.ready()
    }

    pub fn check(&self) -> Outcome<()> {
        if self.healthy() {
            Ok(())
        } else {
            Err(fail("E_FOCUS_CHANGED"))
        }
    }

    pub fn stop(&self) {
        let run_loop = {
            let mut slot = self.shared.slot.lock().unwrap();
            let run_loop = slot.run_loop.take();
            self.shared.core.stop();
            run_loop
        };
        if let Some(run_loop) = run_loop {
            run_loop.schedule_stop();
        }
    }
}

impl Drop for HumanInputMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---- Accessibility reads for physical input ----

fn ix_attr(element: &AxElement, name: &str, optional: bool) -> Outcome<Option<Value>> {
    InputCancellation::shared().check()?;
    if ax::set_messaging_timeout(element, 0.05) != AxStatus::Success {
        return Err(fail("E_BACKEND_UNAVAILABLE"));
    }
    let mut value = None;
    let status = input_read_status(|| {
        let (status, copied) = ax::copy_attribute(element, name);
        value = copied;
        status
    })?;
    decode_attribute(status, value, optional)
}

fn ix_string(element: &AxElement, name: &str) -> Outcome<String> {
    ix_string_cap(element, name, 512)
}

fn ix_string_cap(element: &AxElement, name: &str, cap: usize) -> Outcome<String> {
    bounded_string(ix_attr(element, name, true)?.as_ref(), cap)
}

fn ix_bool(element: &AxElement, name: &str) -> Outcome<bool> {
    match ix_attr(element, name, false)? {
        Some(Value::Number(Num::Bool(value))) => Ok(value),
        _ => Err(fail("E_POLICY_DENIED")),
    }
}

fn ix_element(value: Option<Value>) -> Option<AxElement> {
    ax::element_of(value)
}

fn ix_bounds(element: &AxElement) -> Outcome<Rect> {
    let position = ix_attr(element, ax::POSITION, false)?;
    let size = ix_attr(element, ax::SIZE, false)?;
    let (Some(Value::Point { x, y }), Some(Value::Size { width, height })) = (position, size) else {
        return Err(fail("E_POLICY_DENIED"));
    };
    if !(x.is_finite() && y.is_finite() && width.is_finite() && height.is_finite())
        || width <= 0.0
        || height <= 0.0
    {
        return Err(fail("E_POLICY_DENIED"));
    }
    Ok(Rect::new(x, y, width, height))
}

fn range_of(value: Option<Value>) -> Outcome<(i64, i64)> {
    match value {
        Some(Value::Range { location, length }) if location >= 0 && length >= 0 => {
            Ok((location, length))
        }
        _ => Err(fail("E_POLICY_DENIED")),
    }
}

fn ix_selection(element: &AxElement) -> Outcome<(i64, i64)> {
    range_of(ix_attr(element, ax::SELECTED_TEXT_RANGE, false)?)
}

fn ix_value(element: &AxElement) -> Outcome<String> {
    match ix_attr(element, ax::VALUE, false)? {
        Some(value @ Value::Text(_)) => bounded_string(Some(&value), 4096),
        _ => Err(fail("E_POLICY_DENIED")),
    }
}

fn is_text_role(raw: &str) -> bool {
    raw == ax::TEXT_FIELD_ROLE || raw == ax::TEXT_AREA_ROLE
}

fn read_settable(element: &AxElement) -> Outcome<(AxStatus, bool)> {
    let mut writable = false;
    let status = input_read_status(|| {
        let (status, settable) = ax::is_settable(element, ax::VALUE);
        writable = settable;
        status
    })?;
    Ok((status, writable))
}

fn ix_identity(element: &AxElement) -> Outcome<String> {
    let bounds = ix_bounds(element)?;
    let raw = ix_string(element, ax::ROLE)?;
    let mut writable = false;
    if is_text_role(&raw) {
        let (status, settable) = read_settable(element)?;
        if status != AxStatus::Success {
            return Err(fail("E_POLICY_DENIED"));
        }
        writable = settable;
    }
    Ok(digest(&json!({
        "identifier": ix_string(element, ax::IDENTIFIER)?,
        "role": raw,
        "subrole": ix_string(element, ax::SUBROLE)?,
        "title": ix_string(element, ax::TITLE)?,
        "description": ix_string(element, ax::DESCRIPTION)?,
        "enabled": ix_bool(element, ax::ENABLED)?,
        "editable": writable,
        "x": bounds.min_x(),
        "y": bounds.min_y(),
        "w": bounds.width,
        "h": bounds.height,
    })))
}

fn ix_fingerprint(element: &AxElement) -> Outcome<String> {
    let mut state = Map::new();
    state.insert("identity".into(), json!(ix_identity(element)?));
    state.insert("value".into(), json!(ix_string_cap(element, ax::VALUE, 4096)?));
    if let Some(selected) = ix_attr(element, ax::SELECTED_TEXT_RANGE, true)? {
        let (start, length) = range_of(Some(selected))?;
        state.insert("selection".into(), json!({"start": start, "length": length}));
    }
    Ok(digest(&serde_json::Value::Object(state)))
}

fn idle() -> Outcome<()> {
    require_input_idle(quartz::button_down, quartz::key_down)
}

fn frontmost_pid() -> Option<i32> {
    app::frontmost_application().map(|app| app.pid())
}

fn within(a: Point, b: Point) -> bool {
    (a.0 - b.0).abs() <= 2.0 && (a.1 - b.1).abs() <= 2.0
}

// ---- Sessions ----

struct PreparedInput {
    id: String,
    frame: InputFrame,
    action: String,
    point: Point,
    element: AxElement,
    fingerprint: String,
    identity: String,
    expires: f64,
    focused_element: AxElement,
    focused_window: AxElement,
}

pub struct NativeInteractiveSession {
    lease: NativeInputLease,
    monitor: HumanInputMonitor,
    tag: i64,
    frame: RefCell<Option<InputFrame>>,
    proof: RefCell<Option<PreparedInput>>,
    pointer: Cell<Point>,
    pressed: Cell<bool>,
    poisoned: Cell<bool>,
    dispatched: Cell<bool>,
    deadline: Cell<f64>,
}

impl NativeInteractiveSession {
    fn new() -> Outcome<Self> {
        let lease = NativeInputLease::new(None, false)?;
        let tag = random_tag();
        let monitor = HumanInputMonitor::new(tag)?;
        Ok(Self {
            lease,
            monitor,
            tag,
            frame: RefCell::new(None),
            proof: RefCell::new(None),
            pointer: Cell::new(quartz::location(None).unwrap_or((0.0, 0.0))),
            pressed: Cell::new(false),
            poisoned: Cell::new(false),
            dispatched: Cell::new(false),
            deadline: Cell::new(0.0),
        })
    }

    fn post(&self, event: &Event) -> Outcome<()> {
        if event.post_tagged(self.tag) {
            Ok(())
        } else {
            Err(fail("E_INTERNAL"))
        }
    }
}

impl Drop for NativeInteractiveSession {
    fn drop(&mut self) {
        self.monitor.stop();
    }
}

impl InteractiveSession for NativeInteractiveSession {
    fn poisoned(&self) -> bool {
        self.poisoned.get()
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

fn native(session: &mut dyn InteractiveSession) -> Outcome<&NativeInteractiveSession> {
    session
        .as_any_mut()
        .downcast_mut::<NativeInteractiveSession>()
        .map(|session| &*session)
        .ok_or(fail("E_INTERNAL"))
}

// ---- Coordinator ----

pub struct InteractiveCoordinator {
    config: InteractiveConfig,
    rules: HashMap<String, Rule>,
    allow_all: bool,
}

fn key_bit(code: u16) -> Outcome<u32> {
    match code {
        0 => Ok(NativeInputLease::KEY0),
        51 => Ok(NativeInputLease::KEY51),
        _ => Err(fail("E_INTERNAL")),
    }
}

fn key_event(source: &EventSource, code: u16, down: bool) -> Option<Event> {
    Event::key(source, code, down)
}

impl InteractiveCoordinator {
    pub fn new(config: InteractiveConfig, rules: HashMap<String, Rule>, allow_all: bool) -> Self {
        Self {
            config,
            rules,
            allow_all,
        }
    }

    fn is_available(&self) -> bool {
        self.config.enabled && quartz::can_post() && ax::is_process_trusted()
    }

    fn surface(&self, id: &str) -> Option<&InputSurface> {
        self.config.surfaces.iter().find(|surface| canonical_eq(&surface.id, id))
    }

    fn top_window(&self, point: Point) -> Option<u32> {
        let rows = quartz::window_info(quartz::WINDOW_LIST_ON_SCREEN_ONLY, quartz::NULL_WINDOW)?;
        for row in rows {
            let (Some(alpha), Some(bounds)) = (row.alpha, row.bounds) else {
                continue;
            };
            if !(alpha > 0.0 && bounds.contains(point.0, point.1)) {
                continue;
            }
            // The system cursor is visible WindowServer content at the documented
            // cursor level; it is not an input-occluding window. No application
            // overlay is excluded here.
            if row.layer == Some(i64::from(quartz::cursor_window_level())) {
                if let Some(pid) = row.owner_pid {
                    let mut path = vec![0_u8; 4 * 1024];
                    let length = unsafe {
                        libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32)
                    };
                    if length > 0 {
                        let executable = String::from_utf8_lossy(&path[..length as usize]);
                        if executable.starts_with("/System/Library/")
                            && executable.ends_with("/WindowServer")
                        {
                            continue;
                        }
                    }
                }
            }
            return row.number;
        }
        None
    }

    fn hit(&self, point: Point, pid: i32) -> Outcome<AxElement> {
        let system = ax::system_wide();
        if ax::set_messaging_timeout(&system, 0.05) != AxStatus::Success {
            return Err(fail("E_BACKEND_UNAVAILABLE"));
        }
        let mut hit = None;
        let status = input_read_status(|| {
            let (status, element) = ax::copy_at_position(&system, point.0 as f32, point.1 as f32);
            hit = element;
            status
        })?;
        let (AxStatus::Success, Some(hit)) = (status, hit) else {
            return Err(fail("E_POLICY_DENIED"));
        };
        let (status, owner) = ax::pid_of(&hit);
        if status != AxStatus::Success || owner != pid {
            return Err(fail("E_FOCUS_CHANGED"));
        }
        Ok(hit)
    }

    fn window_ancestor(&self, hit: &AxElement) -> Outcome<AxElement> {
        let mut element = hit.clone();
        for _ in 0..49 {
            if ix_string(&element, ax::ROLE)? == ax::WINDOW_ROLE {
                return Ok(element);
            }
            let Some(parent) = ix_element(ix_attr(&element, ax::PARENT, true)?) else {
                return Err(fail("E_POLICY_DENIED"));
            };
            element = parent;
        }
        Err(fail("E_RESOURCE_LIMIT"))
    }

    fn safe_ancestors(&self, hit: &AxElement, gesture: bool) -> Outcome<AxElement> {
        const CONTROLS: [&str; 15] = [
            "AXButton",
            "AXLink",
            "AXTextField",
            "AXTextArea",
            "AXCheckBox",
            "AXRadioButton",
            "AXPopUpButton",
            "AXComboBox",
            "AXMenuItem",
            "AXMenuButton",
            "AXSlider",
            "AXIncrementor",
            "AXStepper",
            "AXScrollBar",
            "AXDisclosureTriangle",
        ];
        let mut element = hit.clone();
        for _ in 0..49 {
            let role = ix_string(&element, ax::ROLE)?;
            if !self.allow_all && gesture && CONTROLS.contains(&role.as_str()) {
                return Err(fail("E_POLICY_DENIED"));
            }
            if !self.allow_all {
                for key in [ax::IDENTIFIER, ax::TITLE, ax::DESCRIPTION, ax::SUBROLE] {
                    if input_unsafe(&ix_string(&element, key)?) {
                        return Err(fail("E_POLICY_DENIED"));
                    }
                }
                if let Some(value) = ix_attr(&element, ax::VALUE, true)? {
                    match value {
                        Value::Text(text) => {
                            if text.len() > 4096 || input_unsafe(&text) {
                                return Err(fail("E_POLICY_DENIED"));
                            }
                        }
                        Value::Number(_) => {}
                        _ => return Err(fail("E_POLICY_DENIED")),
                    }
                }
            }
            if role == ax::WINDOW_ROLE {
                return Ok(element);
            }
            let Some(parent) = ix_element(ix_attr(&element, ax::PARENT, true)?) else {
                return Err(fail("E_POLICY_DENIED"));
            };
            element = parent;
        }
        Err(fail("E_RESOURCE_LIMIT"))
    }

    fn focused_window(&self, pid: i32) -> Outcome<Option<AxElement>> {
        Ok(ix_element(ix_attr(
            &ax::application(pid),
            ax::FOCUSED_WINDOW,
            false,
        )?))
    }

    fn validate(
        &self,
        session: &NativeInteractiveSession,
        frame: &InputFrame,
        point: Point,
        check_cursor: bool,
        gesture: bool,
    ) -> Outcome<AxElement> {
        InputCancellation::shared().check()?;
        session.monitor.check()?;
        if uptime() >= session.deadline.get() {
            return Err(fail("E_TIMEOUT"));
        }
        let window = &frame.window;
        if session.poisoned.get()
            || !self.is_available()
            || frontmost_pid() != Some(window.pid)
            || process_start(window.pid).as_deref() != Some(window.started.as_str())
        {
            return Err(fail("E_FOCUS_CHANGED"));
        }
        let stale = || fail("E_STALE_STATE");
        let rows = quartz::window_info(quartz::WINDOW_LIST_INCLUDING_WINDOW, window.window_id)
            .ok_or_else(stale)?;
        let row = rows
            .iter()
            .find(|row| row.number == Some(window.window_id))
            .ok_or_else(stale)?;
        if row.owner_pid != Some(window.pid)
            || row.on_screen != Some(true)
            || row.bounds != Some(window.frame)
            || self.top_window(point) != Some(window.window_id)
        {
            return Err(stale());
        }
        if check_cursor {
            let Some(cursor) = quartz::location(None) else {
                return Err(fail("E_FOCUS_CHANGED"));
            };
            if !within(cursor, session.pointer.get()) {
                return Err(fail("E_FOCUS_CHANGED"));
            }
        }
        let element = self.hit(point, window.pid)?;
        let ancestor = self.safe_ancestors(&element, gesture)?;
        match self.focused_window(window.pid)? {
            Some(focused) if focused == ancestor => Ok(element),
            _ => Err(fail("E_FOCUS_CHANGED")),
        }
    }

    fn checked_frame(
        &self,
        session: &NativeInteractiveSession,
        token: Option<&serde_json::Value>,
    ) -> Outcome<InputFrame> {
        let frame = session.frame.borrow().clone();
        match frame {
            Some(frame)
                if !session.poisoned.get()
                    && token.and_then(serde_json::Value::as_str) == Some(frame.token.as_str())
                    && uptime() < frame.expires =>
            {
                Ok(frame)
            }
            _ => Err(fail("E_STALE_STATE")),
        }
    }

    fn arm(
        &self,
        session: &NativeInteractiveSession,
        bit: u32,
        verify: impl FnOnce() -> Outcome<()>,
    ) -> Outcome<()> {
        arm_native_input(&session.lease, bit, || {
            InputCancellation::shared().check()?;
            session.monitor.check()?;
            idle()?;
            verify()
        })
    }

    fn mouse(
        &self,
        session: &NativeInteractiveSession,
        kind: u32,
        point: Point,
        before_down: Option<&dyn Fn() -> Outcome<()>>,
    ) -> Outcome<()> {
        let source = EventSource::new().ok_or(fail("E_INTERNAL"))?;
        let event = Event::mouse(&source, kind, point.0, point.1).ok_or(fail("E_INTERNAL"))?;
        let receipt = session.monitor.receipt(EVENT_LEFT_MOUSE_UP, 0);
        if kind == EVENT_LEFT_MOUSE_DOWN {
            let Some(before_down) = before_down else {
                return Err(fail("E_INTERNAL"));
            };
            self.arm(session, NativeInputLease::LEFT, before_down)?;
            session.pressed.set(true);
        }
        session.post(&event)?;
        session.dispatched.set(true);
        session.pointer.set(point);
        if kind == EVENT_LEFT_MOUSE_UP {
            session.monitor.wait_for_up(EVENT_LEFT_MOUSE_UP, 0, receipt)?;
            wait_released(|| quartz::button_down(LEFT_BUTTON))?;
            session.lease.clear(NativeInputLease::LEFT)?;
            session.pressed.set(false);
        }
        Ok(())
    }

    fn release_keys(&self, session: &NativeInteractiveSession) -> Outcome<()> {
        for code in [0_u16, 51] {
            let bit = key_bit(code)?;
            if !session.lease.has(bit) {
                continue;
            }
            let (Some(source), None) = (EventSource::new(), None::<()>) else {
                return Err(fail_uncertain("E_PARTIAL_EXECUTION", true));
            };
            let Some(event) = key_event(&source, code, false) else {
                return Err(fail_uncertain("E_PARTIAL_EXECUTION", true));
            };
            let receipt = session.monitor.receipt(EVENT_KEY_UP, i64::from(code));
            event.set_flags(0);
            session.post(&event)?;
            session.dispatched.set(true);
            session.monitor.wait_for_up(EVENT_KEY_UP, i64::from(code), receipt)?;
            wait_released(|| quartz::key_down(code))?;
            session.lease.clear(bit)?;
        }
        Ok(())
    }

    fn release(&self, session: &NativeInteractiveSession) -> Outcome<()> {
        self.release_keys(session)?;
        if session.pressed.get() || session.lease.has(NativeInputLease::LEFT) {
            let point = quartz::location(None).unwrap_or_else(|| session.pointer.get());
            self.mouse(session, EVENT_LEFT_MOUSE_UP, point, None)?;
        }
        Ok(())
    }

    /// Release input recorded in the per-user journal (`--release-input`).
    fn release_journal() -> Outcome<()> {
        let lease = NativeInputLease::new(None, true)?;
        if lease.owned() == 0 {
            return Ok(());
        }
        if !quartz::can_post() {
            return Err(fail("E_BACKEND_UNAVAILABLE"));
        }
        let tag = random_tag();
        let monitor = HumanInputMonitor::new(tag)?;
        for code in [0_u16, 51] {
            let bit = key_bit(code)?;
            if !lease.has(bit) {
                continue;
            }
            let source = EventSource::new().ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
            let event = key_event(&source, code, false).ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
            let receipt = monitor.receipt(EVENT_KEY_UP, i64::from(code));
            event.set_flags(0);
            if !event.post_tagged(tag) {
                return Err(fail("E_INTERNAL"));
            }
            monitor.wait_for_up(EVENT_KEY_UP, i64::from(code), receipt)?;
            wait_released(|| quartz::key_down(code))?;
            lease.clear(bit)?;
        }
        if lease.has(NativeInputLease::LEFT) {
            let point = quartz::location(None).ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
            let source = EventSource::new().ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
            let event = Event::mouse(&source, EVENT_LEFT_MOUSE_UP, point.0, point.1)
                .ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
            let receipt = monitor.receipt(EVENT_LEFT_MOUSE_UP, 0);
            if !event.post_tagged(tag) {
                return Err(fail("E_INTERNAL"));
            }
            monitor.wait_for_up(EVENT_LEFT_MOUSE_UP, 0, receipt)?;
            wait_released(|| quartz::button_down(LEFT_BUTTON))?;
            lease.clear(NativeInputLease::LEFT)?;
        }
        Ok(())
    }

    fn operation(
        &self,
        session: &NativeInteractiveSession,
        request: &Request,
        body: impl FnOnce() -> Outcome<serde_json::Value>,
    ) -> Outcome<serde_json::Value> {
        let Some(id) = request.get("request_id").and_then(serde_json::Value::as_str) else {
            return Err(fail("E_INVALID_ARGUMENT"));
        };
        let _active = ActiveRequest::begin(InputCancellation::shared(), id)?;
        session.dispatched.set(false);
        session.deadline.set(uptime() + 6.0);
        let attempt = (|| {
            idle()?;
            let result = body()?;
            self.release(session)?;
            idle()?;
            session.monitor.check()?;
            Ok(result)
        })();
        let original: Failure = match attempt {
            Ok(result) => return Ok(result),
            Err(error) => error,
        };
        let sent = session.dispatched.get();
        if self.release(session).is_err() {
            session.poisoned.set(true);
            return Err(fail_uncertain("E_PARTIAL_EXECUTION", true));
        }
        *session.frame.borrow_mut() = None;
        *session.proof.borrow_mut() = None;
        if original.code != "E_INVALID_ARGUMENT" && original.code != "E_POLICY_DENIED" {
            session.poisoned.set(true);
        }
        Err(fail_uncertain(original.code, sent || original.uncertain))
    }

    fn vetted(&self, hit: AxElement, action: &str) -> Outcome<AxElement> {
        let mut element = hit;
        for _ in 0..16 {
            let identifier = ix_string(&element, ax::IDENTIFIER)?;
            let raw = ix_string(&element, ax::ROLE)?;
            let sub = ix_string(&element, ax::SUBROLE)?;
            let permitted = self.allow_all
                || self.rules.get(&nfc(&identifier)).is_some_and(|rule| {
                    rule.allowed.contains(action)
                        && (rule.role == raw || rule.role == input_role(&raw))
                        && rule.subrole.as_ref().is_none_or(|expected| *expected == sub)
                });
            if permitted
                && ((action == "click" && raw == ax::BUTTON_ROLE)
                    || (action == "fill" && is_text_role(&raw)))
            {
                if !ix_bool(&element, ax::ENABLED)? {
                    return Err(fail("E_POLICY_DENIED"));
                }
                if action == "click" {
                    if raw != ax::BUTTON_ROLE {
                        return Err(fail("E_POLICY_DENIED"));
                    }
                } else {
                    let (status, writable) = read_settable(&element)?;
                    if !(is_text_role(&raw)
                        && (self.allow_all || sub != ax::SECURE_TEXT_FIELD_SUBROLE)
                        && status == AxStatus::Success
                        && writable)
                    {
                        return Err(fail("E_POLICY_DENIED"));
                    }
                }
                if !self.allow_all {
                    self.unique(&element, &identifier, &raw)?;
                }
                return Ok(element);
            }
            let Some(parent) = ix_element(ix_attr(&element, ax::PARENT, true)?) else {
                break;
            };
            element = parent;
        }
        Err(fail("E_POLICY_DENIED"))
    }

    fn unique(&self, element: &AxElement, identifier: &str, raw: &str) -> Outcome<()> {
        let denied = || fail("E_POLICY_DENIED");
        let mut root = element.clone();
        for _ in 0..49 {
            if ix_string(&root, ax::ROLE)? == ax::WINDOW_ROLE {
                break;
            }
            let Some(parent) = ix_element(ix_attr(&root, ax::PARENT, true)?) else {
                return Err(denied());
            };
            root = parent;
        }
        if ix_string(&root, ax::ROLE)? != ax::WINDOW_ROLE {
            return Err(denied());
        }
        let mut queue = vec![root];
        let mut index = 0;
        let mut matches = 0;
        while index < queue.len() {
            if queue.len() > 1000 {
                return Err(fail("E_RESOURCE_LIMIT"));
            }
            let item = queue[index].clone();
            index += 1;
            if ix_string(&item, ax::IDENTIFIER)? == identifier && ix_string(&item, ax::ROLE)? == raw {
                matches += 1;
                if matches > 1 || item != *element {
                    return Err(denied());
                }
            }
            InputCancellation::shared().check()?;
            let mut count = 0_i64;
            let status = input_read_status(|| {
                let (status, value) = ax::attribute_count(&item, ax::CHILDREN);
                count = value;
                status
            })?;
            if matches!(status, AxStatus::AttributeUnsupported | AxStatus::NoValue) {
                continue;
            }
            if status != AxStatus::Success || count < 0 || queue.len() as i64 + count > 1000 {
                return Err(fail("E_RESOURCE_LIMIT"));
            }
            if count > 0 {
                let mut children = None;
                let status = input_read_status(|| {
                    let (status, values) = ax::copy_attributes(&item, ax::CHILDREN, 0, count);
                    children = values;
                    status
                })?;
                match (status, children) {
                    (AxStatus::Success, Some(values)) if values.len() as i64 == count => {
                        queue.extend(values);
                    }
                    _ => return Err(denied()),
                }
            }
        }
        if matches == 1 {
            Ok(())
        } else {
            Err(denied())
        }
    }

    fn focused(&self, element: &AxElement, pid: i32) -> Outcome<bool> {
        let current = ix_element(ix_attr(&ax::application(pid), ax::FOCUSED_UI_ELEMENT, false)?);
        Ok(current.is_some_and(|current| current == *element))
    }

    fn key_pair(
        &self,
        session: &NativeInteractiveSession,
        code: u16,
        flags: u64,
        before_down: impl FnOnce() -> Outcome<()>,
    ) -> Outcome<()> {
        let uncertain = || fail_uncertain("E_INTERNAL", true);
        let source = EventSource::new().ok_or_else(uncertain)?;
        let down = key_event(&source, code, true).ok_or_else(uncertain)?;
        let up = key_event(&source, code, false).ok_or_else(uncertain)?;
        let bit = key_bit(code)?;
        self.arm(session, bit, before_down)?;
        down.set_flags(flags);
        up.set_flags(0);
        let receipt = session.monitor.receipt(EVENT_KEY_UP, i64::from(code));
        for event in [&down, &up] {
            session.post(event)?;
            session.dispatched.set(true);
        }
        session.monitor.wait_for_up(EVENT_KEY_UP, i64::from(code), receipt)?;
        wait_released(|| quartz::key_down(code))?;
        session.lease.clear(bit)
    }

    fn gesture_body(
        &self,
        session: &NativeInteractiveSession,
        r: &Request,
        revision: i64,
    ) -> Outcome<serde_json::Value> {
        *session.proof.borrow_mut() = None;
        let frame = self.checked_frame(session, r.get("input_token"))?;
        let denied = || fail("E_POLICY_DENIED");
        let (Some(surface_id), Some(kind)) = (
            r.get("surface_id").and_then(serde_json::Value::as_str),
            r.get("kind").and_then(serde_json::Value::as_str),
        ) else {
            return Err(denied());
        };
        let surface = self.surface(surface_id).ok_or_else(denied)?;
        if input_number(r.get("expected_revision")) != Some(revision as f64)
            || !surface.kinds.contains(kind)
        {
            return Err(denied());
        }
        if kind != "drag" && kind != "swipe" {
            return Err(fail("E_UNSUPPORTED_ACTION"));
        }
        let requested = r.get("swipe_backend");
        if kind == "swipe" {
            if surface.backend.as_deref() != Some("scroll")
                || requested.and_then(serde_json::Value::as_str) != Some("scroll")
            {
                return Err(fail("E_UNSUPPORTED_ACTION"));
            }
        } else if requested.is_some() {
            return Err(fail("E_INVALID_ARGUMENT"));
        }
        let plan = gesture_points(r.get("points"), frame.width, frame.height, surface.region)?;
        *session.frame.borrow_mut() = None;
        *session.proof.borrow_mut() = None;
        let first = frame.desktop(plan.first.x, plan.first.y);
        self.validate(session, &frame, first, true, true)?;
        self.mouse(session, EVENT_MOUSE_MOVED, first, None)?;
        sleep(0.025);
        self.validate(session, &frame, first, true, true)?;
        let drag = kind == "drag";
        if drag {
            self.mouse(session, EVENT_LEFT_MOUSE_DOWN, first, Some(&|| {
                self.validate(session, &frame, first, true, true).map(|_| ())
            }))?;
        }
        let started = uptime();
        for sample in &plan.samples {
            let at = started + sample.time_ms / 1000.0;
            while uptime() < at {
                self.validate(session, &frame, session.pointer.get(), true, true)?;
                sleep(0.008_f64.min((at - uptime()).max(0.0)));
            }
            let point = frame.desktop(sample.x, sample.y);
            self.validate(session, &frame, point, true, true)?;
            if drag {
                self.mouse(session, EVENT_LEFT_MOUSE_DRAGGED, point, None)?;
            } else {
                let previous = session.pointer.get();
                let delta = (point.0 - previous.0, point.1 - previous.1);
                self.mouse(session, EVENT_MOUSE_MOVED, point, None)?;
                let source = EventSource::new().ok_or(fail("E_INTERNAL"))?;
                let event = Event::scroll(&source, delta.1.round() as i32, delta.0.round() as i32)
                    .ok_or(fail("E_INTERNAL"))?;
                session.post(&event)?;
                session.dispatched.set(true);
            }
        }
        self.validate(session, &frame, session.pointer.get(), true, true)?;
        self.release(session)?;
        Ok(json!({
            "released_input": true,
            "verified": "input_sequence_completed",
            "kind": kind,
            "points_executed": plan.count,
            "backend": if drag { "mouse_drag" } else { "scroll_swipe" },
        }))
    }

    fn prepare_body(
        &self,
        session: &NativeInteractiveSession,
        r: &Request,
    ) -> Outcome<serde_json::Value> {
        *session.proof.borrow_mut() = None;
        let frame = self.checked_frame(session, r.get("input_token"))?;
        let invalid = || fail("E_INVALID_ARGUMENT");
        let action = r
            .get("action")
            .and_then(serde_json::Value::as_str)
            .filter(|action| matches!(*action, "click" | "fill"))
            .ok_or_else(invalid)?;
        let Some(serde_json::Value::Object(p)) = r.get("point") else {
            return Err(invalid());
        };
        if p.len() != 2 || !p.contains_key("x") || !p.contains_key("y") {
            return Err(invalid());
        }
        let (Some(x), Some(y)) = (input_number(p.get("x")), input_number(p.get("y"))) else {
            return Err(invalid());
        };
        if !(x >= 0.0 && y >= 0.0 && x < frame.width as f64 && y < frame.height as f64) {
            return Err(invalid());
        }
        let point = frame.desktop(x, y);
        let hit = self.validate(session, &frame, point, true, false)?;
        let element = self.vetted(hit, action)?;
        let title = ix_string(&element, ax::TITLE)?;
        let name = if title.is_empty() {
            ix_string(&element, ax::DESCRIPTION)?
        } else {
            title
        };
        let raw = ix_string(&element, ax::ROLE)?;
        match r.get("expected_target") {
            Some(serde_json::Value::Object(expected)) => {
                let stale = || fail("E_STALE_STATE");
                if !expected.keys().all(|key| key == "role" || key == "name") {
                    return Err(stale());
                }
                if let Some(role) = expected.get("role") {
                    if role.as_str() != Some(input_role(&raw)) {
                        return Err(stale());
                    }
                }
                if let Some(expected_name) = expected.get("name") {
                    if !expected_name.as_str().is_some_and(|expected| canonical_eq(expected, &name)) {
                        return Err(stale());
                    }
                }
            }
            Some(_) => return Err(invalid()),
            None => {}
        }
        let identity = ix_identity(&element)?;
        let before = ix_fingerprint(&element)?;
        self.mouse(session, EVENT_MOUSE_MOVED, point, None)?;
        sleep(0.08);
        let after = self.vetted(self.validate(session, &frame, point, true, false)?, action)?;
        if after != element || ix_fingerprint(&element)? != before {
            return Err(fail("E_STALE_STATE"));
        }
        let application = ax::application(frame.window.pid);
        let (Some(current_focus), Some(current_window)) = (
            ix_element(ix_attr(&application, ax::FOCUSED_UI_ELEMENT, false)?),
            ix_element(ix_attr(&application, ax::FOCUSED_WINDOW, false)?),
        ) else {
            return Err(fail("E_FOCUS_CHANGED"));
        };
        let proof = PreparedInput {
            id: format!("confirm_{}", uuid_string()),
            frame: frame.clone(),
            action: action.to_owned(),
            point,
            element: element.clone(),
            fingerprint: before,
            identity,
            expires: uptime() + 30.0,
            focused_element: current_focus,
            focused_window: current_window,
        };
        let (id, expires) = (proof.id.clone(), proof.expires);
        *session.proof.borrow_mut() = Some(proof);
        *session.frame.borrow_mut() = None;
        let is_focused = self.focused(&element, frame.window.pid)?;
        let mut target = json!({
            "role": input_role(&raw),
            "name": name,
            "enabled": true,
            "focused": is_focused,
            "editable": action == "fill",
        });
        if action == "fill" {
            if let Some(Value::Range { location, length }) =
                ix_attr(&element, ax::SELECTED_TEXT_RANGE, true)?
            {
                if location >= 0 && length >= 0 {
                    target["selection"] = json!({"start": location, "length": length});
                }
            }
        }
        Ok(json!({
            "confirmation_id": id,
            "expires_in_ms": (((expires - uptime()) * 1000.0) as i64).max(1),
            "action": action,
            "target": target,
            "pointer_on_target": true,
            "focus_matches_target": is_focused,
        }))
    }

    fn commit_body(
        &self,
        session: &NativeInteractiveSession,
        r: &Request,
    ) -> Outcome<serde_json::Value> {
        let proof = session.proof.borrow_mut().take();
        let Some(proof) = proof.filter(|proof| {
            r.get("confirmation_id").and_then(serde_json::Value::as_str) == Some(proof.id.as_str())
        }) else {
            return Err(fail("E_STALE_STATE"));
        };
        if uptime() >= proof.expires {
            return Err(fail("E_STALE_STATE"));
        }
        let pid = proof.frame.window.pid;
        let application = ax::application(pid);
        let (Some(focus), Some(focused_window)) = (
            ix_element(ix_attr(&application, ax::FOCUSED_UI_ELEMENT, false)?),
            ix_element(ix_attr(&application, ax::FOCUSED_WINDOW, false)?),
        ) else {
            return Err(fail("E_FOCUS_CHANGED"));
        };
        if focus != proof.focused_element || focused_window != proof.focused_window {
            return Err(fail("E_FOCUS_CHANGED"));
        }
        let element = self.vetted(
            self.validate(session, &proof.frame, proof.point, true, false)?,
            &proof.action,
        )?;
        if element != proof.element || ix_fingerprint(&element)? != proof.fingerprint {
            return Err(fail("E_STALE_STATE"));
        }
        let value = if proof.action == "fill" {
            let text = r
                .get("value")
                .and_then(serde_json::Value::as_str)
                .filter(|text| valid_input_text(text))
                .ok_or(fail("E_INVALID_ARGUMENT"))?;
            Some(text.to_owned())
        } else if r.get("value").is_some() {
            return Err(fail("E_INVALID_ARGUMENT"));
        } else {
            None
        };
        let stale_before_down = || -> Outcome<()> {
            let live = self.vetted(
                self.validate(session, &proof.frame, proof.point, true, false)?,
                &proof.action,
            )?;
            if live != element || ix_fingerprint(&element)? != proof.fingerprint {
                return Err(fail("E_STALE_STATE"));
            }
            Ok(())
        };
        self.mouse(session, EVENT_LEFT_MOUSE_DOWN, proof.point, Some(&stale_before_down))?;
        self.mouse(session, EVENT_LEFT_MOUSE_UP, proof.point, None)?;
        sleep(0.04);
        self.validate(session, &proof.frame, proof.point, true, false)?;
        if let Some(value) = value {
            self.type_text(session, &proof, &element, &value)?;
        }
        self.release(session)?;
        Ok(json!({
            "released_input": true,
            "verified": "input_sequence_completed",
            "action": proof.action,
        }))
    }

    fn type_text(
        &self,
        session: &NativeInteractiveSession,
        proof: &PreparedInput,
        element: &AxElement,
        value: &str,
    ) -> Outcome<()> {
        let pid = proof.frame.window.pid;
        let current_target = || -> Outcome<()> {
            let current = self.vetted(
                self.validate(session, &proof.frame, proof.point, true, false)?,
                "fill",
            )?;
            if current != *element || ix_identity(element)? != proof.identity {
                return Err(fail_uncertain("E_STALE_STATE", true));
            }
            if !self.focused(element, pid)? {
                return Err(fail_uncertain("E_FOCUS_CHANGED", true));
            }
            Ok(())
        };
        let require_text = |expected: &str, start: i64, length: i64, wait: bool| -> Outcome<()> {
            let until = uptime() + if wait { 0.3 } else { 0.0 };
            loop {
                current_target()?;
                let actual = ix_value(element)?;
                let selection = ix_selection(element)?;
                if input_text_state_matches(&actual, selection, expected, start, length) {
                    return Ok(());
                }
                if !(wait && uptime() < until) {
                    return Err(fail_uncertain("E_PARTIAL_EXECUTION", true));
                }
                sleep(0.005);
            }
        };
        let units = |text: &str| text.encode_utf16().count() as i64;
        current_target()?;
        // Select-all uses a tagged key pair; plain Unicode payload never passes through the clipboard.
        let previous = ix_value(element)?;
        self.key_pair(session, 0, quartz::FLAG_MASK_COMMAND, current_target)?;
        require_text(&previous, 0, units(&previous), true)?;
        if value.is_empty() {
            current_target()?;
            self.key_pair(session, 51, 0, || {
                require_text(&previous, 0, units(&previous), false)
            })?;
            require_text("", 0, 0, true)?;
        }
        let mut prefix = String::new();
        for chunk in unicode_chunks(value) {
            let check_before = || {
                if prefix.is_empty() {
                    require_text(&previous, 0, units(&previous), false)
                } else {
                    require_text(&prefix, units(&prefix), 0, false)
                }
            };
            check_before()?;
            let uncertain = || fail_uncertain("E_INTERNAL", true);
            let source = EventSource::new().ok_or_else(uncertain)?;
            let down = key_event(&source, 0, true).ok_or_else(uncertain)?;
            let up = key_event(&source, 0, false).ok_or_else(uncertain)?;
            down.set_unicode(&chunk);
            up.set_unicode(&chunk);
            self.arm(session, NativeInputLease::KEY0, check_before)?;
            let receipt = session.monitor.receipt(EVENT_KEY_UP, 0);
            for event in [&down, &up] {
                session.post(event)?;
                session.dispatched.set(true);
            }
            session.monitor.wait_for_up(EVENT_KEY_UP, 0, receipt)?;
            wait_released(|| quartz::key_down(0))?;
            session.lease.clear(NativeInputLease::KEY0)?;
            prefix.push_str(&String::from_utf16_lossy(&chunk));
            require_text(&prefix, units(&prefix), 0, true)?;
        }
        require_text(value, units(value), 0, false)
    }
}

impl InteractiveInput for InteractiveCoordinator {
    fn available(&self) -> bool {
        self.is_available()
    }

    fn backends(&self) -> Vec<&'static str> {
        if !self.is_available() {
            return Vec::new();
        }
        let mut result = Vec::new();
        if self.config.surfaces.iter().any(|s| s.kinds.contains("drag")) {
            result.push("mouse_drag");
        }
        if self
            .config
            .surfaces
            .iter()
            .any(|s| s.kinds.contains("swipe") && s.backend.as_deref() == Some("scroll"))
        {
            result.push("scroll_swipe");
        }
        result
    }

    fn open(&self, window: &CaptureWindow) -> Outcome<Box<dyn InteractiveSession>> {
        if !self.is_available() || frontmost_pid() != Some(window.pid) {
            return Err(fail("E_INTERFERENCE_RISK"));
        }
        idle()?;
        let point = (window.frame.mid_x(), window.frame.mid_y());
        if self.top_window(point) != Some(window.window_id) {
            return Err(fail("E_INTERFERENCE_RISK"));
        }
        let hit = self.hit(point, window.pid)?;
        let ancestor = self.window_ancestor(&hit)?;
        match self.focused_window(window.pid)? {
            Some(focused) if focused == ancestor => {}
            _ => return Err(fail("E_INTERFERENCE_RISK")),
        }
        Ok(Box::new(NativeInteractiveSession::new()?))
    }

    fn captured(
        &self,
        session: &mut dyn InteractiveSession,
        window: &CaptureWindow,
        width: i64,
        height: i64,
    ) -> Outcome<String> {
        let session = native(session)?;
        *session.frame.borrow_mut() = None;
        let sampled = (|| -> Outcome<()> {
            // A read-only surrounding-image capture must preserve the prepared
            // proof and its interference history. Only a capture without a
            // proof re-arms it.
            if session.proof.borrow().is_none() {
                session.monitor.arm();
            }
            idle()?;
            session.monitor.check()?;
            let pointer = quartz::location(None).ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
            if session.proof.borrow().is_some() {
                if !within(pointer, session.pointer.get()) {
                    return Err(fail("E_FOCUS_CHANGED"));
                }
            } else {
                session.pointer.set(pointer);
            }
            Ok(())
        })();
        if let Err(error) = sampled {
            *session.proof.borrow_mut() = None;
            return Err(error);
        }
        let token = format!("input_{}", uuid_string());
        *session.frame.borrow_mut() = Some(InputFrame {
            token: token.clone(),
            window: window.clone(),
            width,
            height,
            expires: uptime() + 5.0,
        });
        Ok(token)
    }

    fn gesture(
        &self,
        session: &mut dyn InteractiveSession,
        request: &Request,
        revision: i64,
    ) -> Outcome<serde_json::Value> {
        let session = native(session)?;
        self.operation(session, request, || self.gesture_body(session, request, revision))
    }

    fn prepare(
        &self,
        session: &mut dyn InteractiveSession,
        request: &Request,
    ) -> Outcome<serde_json::Value> {
        let session = native(session)?;
        self.operation(session, request, || self.prepare_body(session, request))
    }

    fn commit(
        &self,
        session: &mut dyn InteractiveSession,
        request: &Request,
    ) -> Outcome<serde_json::Value> {
        let session = native(session)?;
        self.operation(session, request, || self.commit_body(session, request))
    }

    fn close(&self, session: &mut dyn InteractiveSession) -> Outcome<()> {
        let session = native(session)?;
        *session.frame.borrow_mut() = None;
        *session.proof.borrow_mut() = None;
        self.release(session)?;
        session.monitor.stop();
        Ok(())
    }
}

/// Release input recorded in the per-user journal (`--release-input`).
pub fn emergency_release() -> Outcome<()> {
    InteractiveCoordinator::release_journal()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn config(enabled: bool) -> InteractiveConfig {
        InteractiveConfig {
            enabled,
            surfaces: vec![InputSurface {
                id: "canvas".into(),
                region: Rect::new(1.0, 2.0, 100.0, 100.0),
                kinds: BTreeSet::from(["drag".to_owned(), "swipe".to_owned()]),
                backend: Some("scroll".into()),
            }],
        }
    }

    #[test]
    fn a_disabled_configuration_is_never_available_and_reports_no_backends() {
        let coordinator = InteractiveCoordinator::new(config(false), HashMap::new(), false);
        assert!(!coordinator.available());
        assert!(coordinator.backends().is_empty());
    }

    #[test]
    fn key_bits_cover_only_the_journalled_keys() {
        assert_eq!(key_bit(0).unwrap(), NativeInputLease::KEY0);
        assert_eq!(key_bit(51).unwrap(), NativeInputLease::KEY51);
        assert_eq!(key_bit(7).unwrap_err().code, "E_INTERNAL");
    }

    // tests/interactive/main.swift: "idle guard ..." against the real session
    // state needs a Mac with no held input; it posts nothing.
    #[test]
    #[ignore = "reads the live keyboard and mouse state of a real Mac"]
    fn idle_guard_passes_when_no_physical_input_is_held() {
        idle().unwrap();
    }

    // tests/interactive/main.swift: "Rust monitor ..." with a real listen-only
    // event tap. Needs Input Monitoring permission; posts no input.
    #[test]
    #[ignore = "creates a real listen-only CGEventTap (needs Input Monitoring permission)"]
    fn human_input_monitor_starts_checks_and_stops_a_real_tap() {
        let monitor = HumanInputMonitor::new(random_tag()).unwrap();
        monitor.arm();
        monitor.check().unwrap();
        monitor.stop();
        assert!(monitor.check().is_err());
    }

    #[test]
    #[ignore = "opens the real per-user input journal on a Mac"]
    fn emergency_release_without_owned_input_is_a_no_op() {
        emergency_release().unwrap();
    }

    #[test]
    #[ignore = "reads the real window list and cursor of a Mac"]
    fn top_window_finds_a_window_under_the_screen_center() {
        let coordinator = InteractiveCoordinator::new(config(false), HashMap::new(), false);
        let displays = quartz::displays();
        let (_, main) = displays.first().expect("a display");
        let _ = coordinator.top_window((main.mid_x(), main.mid_y()));
    }
}
