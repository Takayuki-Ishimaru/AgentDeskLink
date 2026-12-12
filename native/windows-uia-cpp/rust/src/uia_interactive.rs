//! Trusted `interactive_desktop` physical input: input proofs, prepare/commit
//! confirmation of one click or text fill, and bounded gestures. Every step
//! re-verifies exact foreground, focus, geometry, selection, held input and the
//! absence of unattributed input before and while events are injected.

use crate::input_dispatch::{
    adl_uia_desktop_mouse_move, adl_uia_dispatch_input, adl_uia_dispatch_owned_release,
    adl_uia_no_unowned_held_input, adl_uia_wait_for_cursor, adl_uia_wait_for_owned_release, InputDispatch,
    InputEvent, HWHEEL, KEY_DOWN, KEY_RELEASE, LEFT_DOWN, LEFT_UP, UNICODE_DOWN, UNICODE_UP, WHEEL,
};
use crate::input_host::{no_held_input, InputOwnership};
use crate::interactive::{
    adl_uia_gesture_admission, adl_uia_gesture_plan, adl_uia_source_point, Gesture, GestureKind,
    GestureStatus, InputPoint, InputRect,
};
use crate::interactive_json;
use crate::json::{object, Json};
use crate::protocol::{
    apply_snapshot, element_fingerprint, is_blocked_control, is_sensitive_text, new_opaque_handle,
    ControlsTable, ElemInfo, Session, SnapshotResult, Status,
};
use crate::uia_backend::*;
use crate::protocol::Backend;
use crate::uia_connection::ComRef;
use crate::uia_read::Raw;
use crate::window_capture::WindowPixels;
use std::ptr;
use std::sync::atomic::Ordering;

const VK_BACK: u16 = 0x08;
const VK_CONTROL: u16 = 0x11;
const GA_ROOT: u32 = 2;
const VT_BOOL: u16 = 11;

type Sp = *mut Session;

/// A retained COM reference that clones by AddRef.
#[derive(Default)]
pub(crate) struct Held(pub(crate) Option<ComRef>);

impl Held {
    pub(crate) fn new(element: Raw) -> Self {
        Held((!element.is_null()).then(|| retain(element)))
    }
    pub(crate) fn raw(&self) -> Raw {
        self.0.as_ref().map_or(ptr::null_mut(), |held| held.0)
    }
}

impl Clone for Held {
    fn clone(&self) -> Self {
        Held::new(self.raw())
    }
}

#[derive(Default, Clone)]
pub(crate) struct SelectionProof {
    supported: bool,
    ranges: Vec<Held>,
}

#[derive(Default, Clone)]
pub(crate) struct InputProof {
    selection: SelectionProof,
    token: String,
    bounds: Rect,
    tick: u64,
    human_sequence: u64,
    revision: i64,
    cursor: Point,
    focused: Held,
}

#[derive(Default, Clone)]
pub(crate) struct InputConfirmation {
    id: String,
    action: String,
    fingerprint: Vec<u8>,
    automation_id: String,
    role: String,
    name: String,
    element: Held,
    focused_before: Held,
    bounds: Rect,
    element_bounds: Rect,
    point: Point,
    expires: u64,
    human_sequence: u64,
    editable: bool,
    focused_selection: SelectionProof,
    target_selection: SelectionProof,
}

fn ss<'a>(session: Sp) -> Option<&'a mut SessionState> {
    state_of(unsafe { &mut *session })
}

fn target_window(session: Sp) -> Raw {
    unsafe { (*session).hwnd as usize as Raw }
}

fn public_role(role: &str) -> &str {
    match role {
        "edit" => "textbox",
        "listitem" => "option",
        "radiobutton" => "radio",
        "hyperlink" => "link",
        "tabitem" => "tab",
        other => other,
    }
}

fn exact_fields(doc: &Json, fields: &[&str]) -> bool {
    match doc {
        Json::Object(members) => members.keys().all(|key| fields.contains(&key.as_str())),
        _ => false,
    }
}

fn frame_bounds(window: Raw) -> Option<Rect> {
    let mut rect = Rect::default();
    (unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut Rect).cast(),
            std::mem::size_of::<Rect>() as u32,
        )
    } >= 0)
        .then_some(rect)
}

fn pt_in_rect(rect: &Rect, point: Point) -> bool {
    point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
}

fn current_cursor() -> Option<Point> {
    let mut point = Point::default();
    (unsafe { GetCursorPos(&mut point) } != 0).then_some(point)
}

fn pattern_as(element: Raw, id: i32, iid: &crate::windows_com::Guid) -> Option<ComRef> {
    acquire(|out| unsafe {
        method::<unsafe extern "system" fn(Raw, i32, *const crate::windows_com::Guid, Out) -> i32>(element, 14)(
            element, id, iid, out,
        )
    })
}

fn array_length(array: Raw) -> Option<i32> {
    let mut count = 0;
    (unsafe { method::<unsafe extern "system" fn(Raw, *mut i32) -> i32>(array, 3)(array, &mut count) } >= 0)
        .then_some(count)
}

fn array_element(array: Raw, index: i32) -> Option<ComRef> {
    acquire(|out| unsafe {
        method::<unsafe extern "system" fn(Raw, i32, Out) -> i32>(array, 4)(array, index, out)
    })
}

fn range_clone(range: Raw) -> Option<ComRef> {
    acquire(|out| unsafe { method::<unsafe extern "system" fn(Raw, Out) -> i32>(range, 3)(range, out) })
}

fn compare_endpoints(range: Raw, endpoint: i32, other: Raw, other_endpoint: i32) -> Option<i32> {
    let mut result = 0;
    (unsafe {
        method::<unsafe extern "system" fn(Raw, i32, Raw, i32, *mut i32) -> i32>(range, 5)(
            range,
            endpoint,
            other,
            other_endpoint,
            &mut result,
        )
    } >= 0)
        .then_some(result)
}

fn read_selection(element: Raw, out: &mut SelectionProof) -> Status {
    *out = SelectionProof::default();
    let mut available = Variant::zeroed();
    unsafe { variant_init(&mut available) };
    let hr = unsafe {
        method::<unsafe extern "system" fn(Raw, i32, *mut Variant) -> i32>(element, 10)(
            element,
            UIA_IS_TEXT_PATTERN_AVAILABLE,
            &mut available,
        )
    };
    let known = hr >= 0 && available.vt() == VT_BOOL;
    let supported = known && available.bool_value() != 0;
    unsafe { variant_clear(&mut available) };
    if !known {
        return Status::fail("E_POLICY_DENIED", "text selection support cannot be verified");
    }
    if !supported {
        return Status::ok(); // UIA provider explicitly exposes no text selection contract.
    }
    let Some(pattern) = pattern_as(element, UIA_TEXT_PATTERN_ID, &IID_TEXT_PATTERN) else {
        return Status::fail("E_POLICY_DENIED", "text selection pattern cannot be read");
    };
    out.supported = true;
    let Some(selection) = acquire(|o| unsafe {
        method::<unsafe extern "system" fn(Raw, Out) -> i32>(pattern.0, 5)(pattern.0, o)
    }) else {
        return Status::fail("E_POLICY_DENIED", "text selection cannot be verified");
    };
    let count = match array_length(selection.0) {
        Some(count) if (0..=16).contains(&count) => count,
        _ => {
            return Status::fail(
                "E_RESOURCE_LIMIT",
                "text selection exceeds the bounded confirmation contract",
            )
        }
    };
    for index in 0..count {
        let copy = array_element(selection.0, index).and_then(|range| range_clone(range.0));
        let Some(copy) = copy else {
            return Status::fail("E_POLICY_DENIED", "text selection cannot be retained");
        };
        out.ranges.push(Held(Some(copy)));
    }
    Status::ok()
}

fn same_selection(element: Raw, before: &SelectionProof) -> bool {
    let mut after = SelectionProof::default();
    let status = read_selection(element, &mut after);
    if !status.is_ok() || before.supported != after.supported || before.ranges.len() != after.ranges.len() {
        return false;
    }
    before.ranges.iter().zip(&after.ranges).all(|(a, b)| {
        compare_endpoints(a.raw(), 0, b.raw(), 0) == Some(0) && compare_endpoints(a.raw(), 1, b.raw(), 1) == Some(0)
    })
}

fn selection_metadata(element: Raw) -> Option<Json> {
    let pattern = pattern_as(element, UIA_TEXT_PATTERN_ID, &IID_TEXT_PATTERN)?;
    let document = acquire(|o| unsafe {
        method::<unsafe extern "system" fn(Raw, Out) -> i32>(pattern.0, 7)(pattern.0, o)
    })?;
    let prefix = range_clone(document.0)?;
    let ranges = acquire(|o| unsafe {
        method::<unsafe extern "system" fn(Raw, Out) -> i32>(pattern.0, 5)(pattern.0, o)
    })?;
    if array_length(ranges.0)? != 1 {
        return None;
    }
    let selected = array_element(ranges.0, 0)?;
    if unsafe {
        method::<unsafe extern "system" fn(Raw, i32, Raw, i32) -> i32>(prefix.0, 15)(prefix.0, 1, selected.0, 0)
    } < 0
    {
        return None;
    }
    let get_text = |range: Raw| {
        let mut text: *mut u16 = ptr::null_mut();
        let hr = unsafe {
            method::<unsafe extern "system" fn(Raw, i32, *mut *mut u16) -> i32>(range, 12)(range, 4097, &mut text)
        };
        let length = if text.is_null() { 0 } else { bstr_length(text) };
        if !text.is_null() {
            unsafe { SysFreeString(text) };
        }
        (hr >= 0).then_some(length)
    };
    let start = get_text(prefix.0)?;
    let length = get_text(selected.0)?;
    (start <= 4096 && length <= 4096 && start + length <= 4096)
        .then(|| object([("start", start.into()), ("length", length.into())]))
}

fn exact_input_value(element: Raw, expected: &[u16]) -> bool {
    let Some(pattern) = pattern_as(element, UIA_VALUE_PATTERN_ID, &IID_VALUE_PATTERN) else {
        return false;
    };
    let mut value: *mut u16 = ptr::null_mut();
    let hr = unsafe {
        method::<unsafe extern "system" fn(Raw, *mut *mut u16) -> i32>(pattern.0, 4)(pattern.0, &mut value)
    };
    let observed = if value.is_null() { 0 } else { bstr_length(value) };
    let exact = hr >= 0
        && observed <= 4096
        && expected.len() == observed
        && (observed == 0 || unsafe { std::slice::from_raw_parts(value, observed) } == expected);
    if !value.is_null() {
        unsafe { SysFreeString(value) };
    }
    exact
}

fn selection_covers_document(element: Raw, caret_at_end: bool) -> bool {
    let Some(pattern) = pattern_as(element, UIA_TEXT_PATTERN_ID, &IID_TEXT_PATTERN) else {
        return false;
    };
    let Some(document) = acquire(|o| unsafe {
        method::<unsafe extern "system" fn(Raw, Out) -> i32>(pattern.0, 7)(pattern.0, o)
    }) else {
        return false;
    };
    let Some(selected) = acquire(|o| unsafe {
        method::<unsafe extern "system" fn(Raw, Out) -> i32>(pattern.0, 5)(pattern.0, o)
    }) else {
        return false;
    };
    if array_length(selected.0) != Some(1) {
        return false;
    }
    let Some(range) = array_element(selected.0, 0) else {
        return false;
    };
    let start = compare_endpoints(range.0, 0, document.0, i32::from(caret_at_end));
    let end = compare_endpoints(range.0, 1, document.0, 1);
    start == Some(0) && end == Some(0)
}

fn same(backend: &WindowsBackend, a: Raw, b: Raw) -> bool {
    !a.is_null() && !b.is_null() && same_element(backend.automation(), a, b) == Some(true)
}

fn exact_focus(backend: &WindowsBackend, session: Sp, wanted: Raw) -> bool {
    let target = target_window(session);
    let thread = unsafe { GetWindowThreadProcessId(target, ptr::null_mut()) };
    let mut gui: GuiThreadInfo = unsafe { std::mem::zeroed() };
    gui.size = std::mem::size_of::<GuiThreadInfo>() as u32;
    if thread == 0
        || unsafe { GetGUIThreadInfo(thread, &mut gui) } == 0
        || gui.focus.is_null()
        || (gui.focus != target && unsafe { IsChild(target, gui.focus) } == 0)
    {
        return false;
    }
    focused_element(backend.automation()).is_some_and(|focused| same(backend, wanted, focused.0))
}

struct InputElement {
    info: ElemInfo,
    bounds: Rect,
    editable: bool,
}

impl WindowsBackend {
    fn read_input_element(&self, session: Sp, element: Raw) -> Result<InputElement, Status> {
        let denied = || Status::fail("E_POLICY_DENIED", "input target properties cannot be verified");
        let pid = ss(session).map_or(0, |state| state.pid);
        if element.is_null() {
            return Err(denied());
        }
        let ints = (|| -> Result<_, i32> {
            let process = read_int(element, PROP_PROCESS_ID)?;
            let kind = read_int(element, PROP_CONTROL_TYPE)?;
            let password = read_int(element, PROP_PASSWORD)?;
            let enabled = read_int(element, PROP_ENABLED)?;
            let focus = read_int(element, PROP_KEYBOARD_FOCUS)?;
            let offscreen = read_int(element, PROP_OFFSCREEN)?;
            Ok((process, kind, password, enabled, focus, offscreen))
        })();
        let Ok((process, kind, password, enabled, _focus, offscreen)) = ints else {
            return Err(denied());
        };
        let bounds = element_bounds(element);
        let Some(bounds) = bounds.filter(|rect| rect.right > rect.left && rect.bottom > rect.top) else {
            return Err(denied());
        };
        if process as u32 != pid || offscreen != 0 {
            return Err(denied());
        }
        let mut info = ElemInfo::default();
        if !try_text_of(element, 0, &mut info.name) || !try_text_of(element, 1, &mut info.automation_id) {
            return Err(Status::fail("E_POLICY_DENIED", "input target identity cannot be verified"));
        }
        info.role = role_of(kind);
        info.enabled = enabled != 0;
        info.is_password = password != 0;
        info.value = if info.is_password { String::new() } else { value_of(element) };
        info.sensitive = info.is_password
            || info.value == "[oversize]"
            || is_sensitive_text(&info.name)
            || is_sensitive_text(&info.automation_id)
            || is_sensitive_text(&info.value);
        if !info.enabled {
            return Err(Status::fail("E_POLICY_DENIED", "disabled input target"));
        }
        if !self.allow_all && (info.sensitive || is_blocked_control(&info)) {
            return Err(Status::fail("E_POLICY_DENIED", "sensitive or consequential input target"));
        }
        let mut editable = false;
        if let Some(value) = pattern_of(element, UIA_VALUE_PATTERN_ID, &IID_VALUE_PATTERN) {
            let mut read_only = 1;
            let hr = unsafe {
                method::<unsafe extern "system" fn(Raw, *mut i32) -> i32>(value.0, 5)(value.0, &mut read_only)
            };
            if hr < 0 {
                return Err(Status::fail("E_POLICY_DENIED", "editable state cannot be verified"));
            }
            editable = read_only == 0 && info.role == "edit";
        }
        Ok(InputElement {
            info,
            bounds,
            editable,
        })
    }

    fn safe_input_ancestors(&self, session: Sp, element: Raw, canvas: bool) -> Status {
        let Some(walker) = raw_tree_walker(self.automation()) else {
            return Status::fail("E_POLICY_DENIED", "input ancestry cannot be verified");
        };
        let mut status = Status::ok();
        let root = ss(session).map_or(ptr::null_mut(), |state| state.root);
        let result = scan_ui_tree(walker.0, element, MODE_ANCESTORS, 64, |current, _| {
            let info = match self.read_input_element(session, current) {
                Ok(info) => info,
                Err(failure) => {
                    status = failure;
                    return VISIT_STOP;
                }
            };
            let role = info.info.role.as_str();
            if !self.allow_all
                && canvas
                && !["pane", "group", "document", "unknown", "text", "window"].contains(&role)
            {
                status = Status::fail("E_POLICY_DENIED", "gesture ancestry contains an interactive control");
                return VISIT_STOP;
            }
            match same_element(self.automation(), current, root) {
                None => {
                    status = Status::fail("E_POLICY_DENIED", "input root ancestry cannot be verified");
                    VISIT_STOP
                }
                Some(true) => VISIT_STOP,
                Some(false) => VISIT_CONTINUE,
            }
        });
        match result {
            crate::uia_tree::TreeResult::Stopped => status,
            crate::uia_tree::TreeResult::BoundExceeded => Status::fail(
                "E_RESOURCE_LIMIT",
                "input ancestry exceeds the bounded confirmation contract",
            ),
            _ => Status::fail("E_POLICY_DENIED", "input target has no verified bound root ancestor"),
        }
    }

    fn hit_input_target(
        &self,
        session: Sp,
        point: Point,
        canvas: bool,
    ) -> Result<(ComRef, InputElement), Status> {
        let target = target_window(session);
        let hit = unsafe { WindowFromPoint(point) };
        if hit.is_null() || unsafe { GetAncestor(hit, GA_ROOT) } != target {
            return Err(Status::fail("E_INTERFERENCE_RISK", "point is covered by another native window"));
        }
        let mut raw: Raw = ptr::null_mut();
        if !unsafe { crate::uia_read::adl_uia_get_point_element(self.automation(), point.x, point.y, &mut raw) } {
            return Err(Status::fail(
                "E_POLICY_DENIED",
                "cannot establish the exact UI element at the point",
            ));
        }
        let element = ComRef(raw);
        let info = self.read_input_element(session, element.0)?;
        if !pt_in_rect(&info.bounds, point) {
            return Err(Status::fail("E_STALE_STATE", "point no longer belongs to the hit element"));
        }
        let ancestors = self.safe_input_ancestors(session, element.0, canvas);
        if !ancestors.is_ok() {
            return Err(ancestors);
        }
        Ok((element, info))
    }

    pub(crate) fn issue_input_proof(&self, session: &mut Session, pixels: &WindowPixels, result: &mut Json) -> Status {
        let sp: Sp = session;
        let Some(state) = ss(sp) else {
            return Status::fail("E_INTERFERENCE_RISK", "input proof requires healthy monitoring and released input");
        };
        if state.input_lease.is_none() || !self.input_monitor.healthy() || !no_held_input() {
            return Status::fail("E_INTERFERENCE_RISK", "input proof requires healthy monitoring and released input");
        }
        if self.input_cancelled.load(Ordering::SeqCst) {
            return Status::fail("E_CANCELLED", "capture was cancelled");
        }
        if self.input_monitor.sequence() != state.lease_human_sequence {
            return Status::fail("E_INTERFERENCE_RISK", "unattributed input retired this interactive lease");
        }
        let Some(cursor) = current_cursor() else {
            return Status::fail("E_INTERFERENCE_RISK", "cannot establish cursor identity");
        };
        {
            let mut snapshot = SnapshotResult::default();
            let status = self.snapshot(unsafe { &mut *sp }, &mut snapshot);
            if !status.is_ok() {
                return status;
            }
            if snapshot.truncated {
                return Status::fail("E_RESOURCE_LIMIT", "input proof requires a complete tree");
            }
            apply_snapshot(unsafe { &mut *sp }, &mut snapshot);
        }
        let mut proof = InputProof::default();
        let focused = focused_element(self.automation());
        if unsafe { GetForegroundWindow() } != target_window(sp) || focused.is_none() {
            return Status::fail("E_INTERFERENCE_RISK", "interactive proof requires exact foreground and focus");
        }
        proof.focused = Held(focused);
        let selection = read_selection(proof.focused.raw(), &mut proof.selection);
        if !selection.is_ok() {
            return selection;
        }
        proof.token = new_opaque_handle();
        if proof.token.is_empty() {
            return Status::fail("E_INTERNAL", "cannot issue input proof");
        }
        let state = ss(sp).expect("state");
        proof.cursor = cursor;
        proof.bounds = Rect {
            left: pixels.bounds[0],
            top: pixels.bounds[1],
            right: pixels.bounds[2],
            bottom: pixels.bounds[3],
        };
        proof.tick = unsafe { GetTickCount64() };
        proof.human_sequence = state.lease_human_sequence;
        proof.revision = unsafe { (*sp).revision };
        // Read-only capture preserves an armed confirmation and its original cursor,
        // focus, selection and sequence. It must never silently re-arm old intent.
        result.set("input_token", proof.token.as_str());
        state.input_proof = proof;
        Status::ok()
    }

    fn validate_proof(&self, session: Sp, token: &str) -> Result<InputProof, Status> {
        let state = ss(session);
        let usable = state.as_ref().is_some_and(|s| s.input_lease.is_some())
            && self.interactive_enabled
            && unsafe { (*session).mode == "interactive_desktop" };
        if !usable {
            return Err(Status::fail("E_POLICY_DENIED", "physical input requires the interactive lease"));
        }
        let proof = state.unwrap().input_proof.clone();
        if token.is_empty() || token != proof.token || unsafe { GetTickCount64() }.wrapping_sub(proof.tick) > 5000 {
            return Err(Status::fail("E_STALE_STATE", "input proof is stale or no longer current"));
        }
        let mut fresh = SnapshotResult::default();
        let status = self.snapshot(unsafe { &mut *session }, &mut fresh);
        if !status.is_ok() {
            return Err(status);
        }
        if fresh.truncated {
            return Err(Status::fail("E_RESOURCE_LIMIT", "input validation requires a complete native tree"));
        }
        apply_snapshot(unsafe { &mut *session }, &mut fresh);
        if proof.revision != unsafe { (*session).revision } {
            return Err(Status::fail("E_STALE_STATE", "native semantic state changed after capture"));
        }
        Ok(proof)
    }
}

fn source_point(value: &Json, bounds: &Rect) -> Option<Point> {
    if !value.is_object() {
        return None;
    }
    let x = value.get("x").filter(|v| v.is_number())?.as_f64()?;
    let y = value.get("y").filter(|v| v.is_number())?.as_f64()?;
    let mut source = InputPoint::default();
    let rect = InputRect::new(bounds.left, bounds.top, bounds.right, bounds.bottom);
    if !unsafe { adl_uia_source_point(x, y, rect, &mut source) } {
        return None;
    }
    Some(Point {
        x: source.x,
        y: source.y,
    })
}

struct PhysicalInput<'a> {
    im: &'a WindowsBackend,
    session: Sp,
    proof: InputProof,
    cursor: Point,
    cursor_known: bool,
    left: bool,
    ctrl: bool,
    a: bool,
    back: bool,
    may: bool,
    released: bool,
    check_selection: bool,
    owned_bits: u32,
    unicode_owned: Vec<u16>,
    arm_failure: Status,
    ownership_dispatched: bool,
}

impl<'a> PhysicalInput<'a> {
    fn new(im: &'a WindowsBackend, session: Sp, proof: InputProof) -> Self {
        let cursor = proof.cursor;
        Self {
            im,
            session,
            proof,
            cursor,
            cursor_known: true,
            left: false,
            ctrl: false,
            a: false,
            back: false,
            may: false,
            released: true,
            check_selection: true,
            owned_bits: 0,
            unicode_owned: Vec::new(),
            arm_failure: Status::ok(),
            ownership_dispatched: false,
        }
    }

    fn fail(&self, code: &'static str, message: &str) -> Status {
        if self.arm_failure.is_ok() {
            Status::fail_uncertain(code, message, self.may)
        } else {
            Status::fail_uncertain(
                self.arm_failure.code.unwrap_or("E_INTERNAL"),
                self.arm_failure.message.clone(),
                self.may,
            )
        }
    }

    fn guard(&self, check_focus: bool) -> Status {
        let im = self.im;
        if im.input_cancelled.load(Ordering::SeqCst) {
            return self.fail("E_CANCELLED", "physical input cancelled");
        }
        if !self.may && self.proof.tick != 0 && unsafe { GetTickCount64() }.wrapping_sub(self.proof.tick) > 5000 {
            return self.fail("E_STALE_STATE", "input proof expired before the first physical event");
        }
        if !im.input_monitor.healthy() || im.input_monitor.sequence() != self.proof.human_sequence {
            return self.fail(
                "E_INTERFERENCE_RISK",
                "unattributed human or injected input invalidated the proof",
            );
        }
        let revalidated = im.revalidate(unsafe { &mut *self.session });
        if !revalidated.is_ok() {
            return Status::fail_uncertain(
                revalidated.code.unwrap_or("E_INTERNAL"),
                revalidated.message,
                self.may,
            );
        }
        let target = target_window(self.session);
        if unsafe { GetForegroundWindow() } != target {
            return self.fail("E_INTERFERENCE_RISK", "target is not the exact foreground window");
        }
        if frame_bounds(target) != Some(self.proof.bounds) {
            return self.fail("E_STALE_STATE", "window geometry changed after observation");
        }
        if check_focus && (self.proof.focused.raw().is_null() || !exact_focus(im, self.session, self.proof.focused.raw())) {
            return self.fail(
                "E_INTERFERENCE_RISK",
                "keyboard focus changed outside the validated input sequence",
            );
        }
        if check_focus
            && self.check_selection
            && !same_selection(self.proof.focused.raw(), &self.proof.selection)
        {
            return self.fail("E_STALE_STATE", "caret or text selection changed after observation");
        }
        let held_exemptions = (if self.left { InputOwnership::LEFT } else { 0 })
            | (if self.ctrl { InputOwnership::CTRL } else { 0 })
            | (if self.a { InputOwnership::A } else { 0 })
            | (if self.back { InputOwnership::BACK } else { 0 })
            | (self.owned_bits & InputOwnership::UNICODE);
        if !adl_uia_no_unowned_held_input(held_exemptions) {
            return self.fail("E_INTERFERENCE_RISK", "another input is held");
        }
        match current_cursor() {
            Some(now) if self.cursor_known && now == self.cursor => Status::ok(),
            _ => self.fail("E_INTERFERENCE_RISK", "cursor moved outside the input sequence"),
        }
    }

    fn own(&mut self, bits: u32, units: &[u16]) -> bool {
        let Some(state) = ss(self.session) else {
            return false;
        };
        let Some(lease) = state.input_lease.as_mut() else {
            return false;
        };
        if !lease.journal().set(bits, units) {
            return false;
        }
        self.owned_bits = bits;
        self.unicode_owned = units.to_vec();
        self.ownership_dispatched = false;
        true
    }

    fn arm(&mut self, bits: u32, units: &[u16]) -> bool {
        if !self.own(bits, units) {
            return false;
        }
        let status = self.guard(true);
        if status.is_ok() {
            return true;
        }
        // No down has been dispatched for this record. Do not send an up for
        // somebody else's newly held input when cancelling during journal I/O.
        if self.own(0, &[]) {
            self.left = false;
            self.ctrl = false;
            self.a = false;
            self.back = false;
        }
        self.arm_failure = status;
        false
    }

    fn observe_dispatch(&mut self, before: u64, result: InputDispatch) -> bool {
        if result.requested == 0 {
            return false;
        }
        self.may = true;
        if self.owned_bits != 0 {
            self.ownership_dispatched = true;
        }
        let observed = self.im.input_monitor.await_own(before + u64::from(result.sent));
        result.sent == result.requested && observed
    }

    fn send(&mut self, inputs: &[InputEvent]) -> bool {
        if !self.im.input_monitor.healthy() {
            return false;
        }
        let before = self.im.input_monitor.own_sequence();
        let result = unsafe { adl_uia_dispatch_input(inputs.as_ptr(), inputs.len(), self.im.input_monitor.tag()) };
        self.observe_dispatch(before, result)
    }

    fn mouse(kind: u32, data: i32) -> InputEvent {
        InputEvent { kind, x: 0, y: 0, data }
    }

    fn key(key: u16, up: bool, unicode: bool) -> InputEvent {
        let kind = match (unicode, up) {
            (true, true) => UNICODE_UP,
            (true, false) => UNICODE_DOWN,
            (false, true) => KEY_RELEASE,
            (false, false) => KEY_DOWN,
        };
        InputEvent {
            kind,
            x: 0,
            y: 0,
            data: i32::from(key),
        }
    }

    fn move_to(&mut self, point: Point) -> Status {
        let status = self.guard(true);
        if !status.is_ok() {
            return status;
        }
        let mut event = InputEvent { kind: 0, x: 0, y: 0, data: 0 };
        if !adl_uia_desktop_mouse_move(point.x, point.y, &mut event) {
            return self.fail("E_INTERFERENCE_RISK", "point is outside the current virtual desktop");
        }
        if !self.send(&[event]) {
            return self.fail("E_ACTION_FAILED", "mouse move injection failed");
        }
        if adl_uia_wait_for_cursor(point.x, point.y) {
            self.cursor = point;
            return self.guard(true);
        }
        self.fail("E_INTERFERENCE_RISK", "mouse did not reach the validated point")
    }

    fn disarm_released(&mut self) -> bool {
        if !adl_uia_wait_for_owned_release(self.owned_bits, false) || !self.own(0, &[]) {
            self.released = false;
            return false;
        }
        self.left = false;
        self.ctrl = false;
        self.a = false;
        self.back = false;
        self.released = true;
        true
    }

    fn release(&mut self) -> bool {
        if self.owned_bits == 0 {
            self.released = true;
            return true;
        }
        // A failed final guard can leave a persisted plan with no submitted input.
        // Clearing it must not send an up for somebody else's held key or button.
        if !self.ownership_dispatched {
            self.released = self.own(0, &[]);
            if self.released {
                self.left = false;
                self.ctrl = false;
                self.a = false;
                self.back = false;
            }
            return self.released;
        }
        if !self.im.input_monitor.desktop_current() {
            self.released = false;
            return false;
        }
        let before = self.im.input_monitor.own_sequence();
        let result = unsafe {
            adl_uia_dispatch_owned_release(
                self.owned_bits,
                self.unicode_owned.as_ptr(),
                self.unicode_owned.len(),
                self.im.input_monitor.tag(),
                false,
            )
        };
        if !self.observe_dispatch(before, result) {
            self.released = false;
            return false;
        }
        self.disarm_released()
    }

    fn wait_focus(&mut self, target: Raw) -> Status {
        for _ in 0..40 {
            let status = self.guard(false);
            if !status.is_ok() {
                return status;
            }
            if exact_focus(self.im, self.session, target) {
                self.proof.focused = Held::new(target);
                let selection = read_selection(target, &mut self.proof.selection);
                if !selection.is_ok() {
                    return self.fail(selection.code.unwrap_or("E_INTERNAL"), &selection.message);
                }
                return self.guard(true);
            }
            unsafe { Sleep(5) };
        }
        self.fail("E_INTERFERENCE_RISK", "pointer input did not focus the exact validated target")
    }

    fn click(&mut self, target: Raw, mut verify_target: impl FnMut(&mut Self) -> Status) -> Status {
        let status = self.guard(true);
        if !status.is_ok() {
            return status;
        }
        let inputs = [Self::mouse(LEFT_DOWN, 0), Self::mouse(LEFT_UP, 0)];
        if !self.arm(InputOwnership::LEFT, &[]) {
            return self.fail("E_ACTION_FAILED", "cannot persist owned mouse state");
        }
        let status = verify_target(self);
        if !status.is_ok() {
            self.own(0, &[]);
            return status;
        }
        self.check_selection = false;
        self.left = true;
        if !self.send(&inputs) {
            return self.fail("E_ACTION_FAILED", "mouse click injection failed");
        }
        if !self.disarm_released() {
            return self.fail("E_ACTION_FAILED", "cannot verify click input release");
        }
        self.wait_focus(target)
    }
}

impl Drop for PhysicalInput<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

impl WindowsBackend {
    fn fresh_confirmation_target(
        &self,
        input: &mut PhysicalInput<'_>,
        confirmation: &InputConfirmation,
        require_focus: bool,
    ) -> Result<ElemInfo, Status> {
        let status = input.guard(true);
        if !status.is_ok() {
            return Err(status);
        }
        let (hit, found) = match self.hit_input_target(input.session, confirmation.point, false) {
            Ok(found) => found,
            Err(status) => {
                return Err(Status::fail_uncertain(status.code.unwrap_or("E_INTERNAL"), status.message, input.may))
            }
        };
        if !same(self, confirmation.element.raw(), hit.0)
            || found.bounds != confirmation.element_bounds
            || element_fingerprint(&found.info) != confirmation.fingerprint
            || !same_selection(hit.0, &confirmation.target_selection)
        {
            return Err(input.fail("E_STALE_STATE", "confirmed input target changed"));
        }
        if require_focus && !exact_focus(self, input.session, confirmation.element.raw()) {
            return Err(input.fail("E_INTERFERENCE_RISK", "keyboard focus is not the exact confirmed element"));
        }
        Ok(found.info)
    }

    fn prepare_input(&self, session: Sp, doc: &Json, controls: &ControlsTable, out: &mut Json) -> Status {
        let bad = || Status::fail("E_BAD_REQUEST", "invalid prepare input fields");
        let fields = ["op", "request_id", "target_id", "session_id", "input_token", "point", "action", "expected_target"];
        let (Some(token), Some(action), Some(point_json)) = (
            doc.get("input_token").and_then(Json::as_str),
            doc.get("action").and_then(Json::as_str),
            doc.get("point"),
        ) else {
            return bad();
        };
        if !exact_fields(doc, &fields) || !exact_fields(point_json, &["x", "y"]) {
            return bad();
        }
        let action = action.to_owned();
        if action != "click" && action != "fill" {
            return Status::fail("E_BAD_REQUEST", "prepare supports click or fill only");
        }
        let proof = match self.validate_proof(session, token) {
            Ok(proof) => proof,
            Err(status) => return status,
        };
        let Some(point) = source_point(point_json, &proof.bounds) else {
            return Status::fail("E_BAD_REQUEST", "point is outside the captured source");
        };
        let mut input = PhysicalInput::new(self, session, proof.clone());
        let status = input.guard(true);
        if !status.is_ok() {
            return status;
        }
        let (element, hit) = match self.hit_input_target(session, point, false) {
            Ok(found) => found,
            Err(status) => return status,
        };
        let (info, bounds, editable) = (hit.info, hit.bounds, hit.editable);
        if (!controls.allow_all
            && (!controls.action_allowed(&info.automation_id, &action)
                || controls.expected_role(&info.automation_id) != info.role))
            || (action == "fill" && !editable)
        {
            return Status::fail("E_POLICY_DENIED", "target does not match the trusted control/action/role contract");
        }
        let verified = {
            let state = ss(session).expect("state");
            self.verify_unique_live_element(state, element.0, &info.automation_id, &info.role)
        };
        if !verified.is_ok() {
            return verified;
        }
        if let Some(expected) = doc.get("expected_target") {
            if !expected.is_object() || !exact_fields(expected, &["role", "name"]) || expected.is_empty() {
                return Status::fail("E_BAD_REQUEST", "invalid target expectation");
            }
            let role_mismatch = expected
                .get("role")
                .is_some_and(|role| role.as_str() != Some(public_role(&info.role)));
            let name_mismatch = expected.get("name").is_some_and(|name| name.as_str() != Some(info.name.as_str()));
            if role_mismatch || name_mismatch {
                return Status::fail("E_STALE_STATE", "target does not match the expected role/name");
            }
        }
        let mut confirmation = InputConfirmation {
            id: new_opaque_handle(),
            ..InputConfirmation::default()
        };
        if confirmation.id.is_empty() {
            return Status::fail("E_INTERNAL", "cannot issue confirmation");
        }
        confirmation.action = action.clone();
        confirmation.element = Held::new(element.0);
        confirmation.element_bounds = bounds;
        confirmation.bounds = proof.bounds;
        confirmation.point = point;
        confirmation.automation_id = info.automation_id.clone();
        confirmation.role = info.role.clone();
        confirmation.name = info.name.clone();
        confirmation.fingerprint = element_fingerprint(&info);
        confirmation.editable = editable;
        confirmation.focused_before = proof.focused.clone();
        confirmation.focused_selection = proof.selection.clone();
        let status = read_selection(element.0, &mut confirmation.target_selection);
        if !status.is_ok() {
            return status;
        }
        if action == "fill" && !confirmation.target_selection.supported {
            return Status::fail(
                "E_UNSUPPORTED_ACTION",
                "physical fill requires a provider with verifiable text selection",
            );
        }
        let status = input.move_to(point);
        if !status.is_ok() {
            return status;
        }
        unsafe { Sleep(60) };
        if let Err(status) = self.fresh_confirmation_target(&mut input, &confirmation, false) {
            return status;
        }
        confirmation.expires = unsafe { GetTickCount64() } + 30000;
        confirmation.human_sequence = self.input_monitor.sequence();
        let focus_matches = exact_focus(self, session, element.0);
        let mut target = object([
            ("role", public_role(&info.role).into()),
            ("name", info.name.as_str().into()),
            ("enabled", true.into()),
            ("focused", focus_matches.into()),
            ("editable", editable.into()),
        ]);
        if let Some(selection) = selection_metadata(element.0) {
            target.set("selection", selection);
        }
        *out = object([
            ("confirmation_id", confirmation.id.as_str().into()),
            ("expires_in_ms", 30000.into()),
            ("action", action.as_str().into()),
            ("target", target),
            ("pointer_on_target", true.into()),
            ("focus_matches_target", focus_matches.into()),
        ]);
        ss(session).expect("state").confirmation = confirmation;
        Status::ok()
    }

    fn commit_input(&self, session: Sp, doc: &Json, out: &mut Json) -> Status {
        let fields = ["op", "request_id", "target_id", "session_id", "confirmation_id", "value"];
        let Some(confirmation_id) = doc.get("confirmation_id").and_then(Json::as_str) else {
            return Status::fail("E_BAD_REQUEST", "invalid commit input fields");
        };
        if !exact_fields(doc, &fields) {
            return Status::fail("E_BAD_REQUEST", "invalid commit input fields");
        }
        let state = ss(session).expect("state");
        let confirmation = std::mem::take(&mut state.confirmation);
        state.input_proof = InputProof::default();
        if confirmation.id.is_empty()
            || confirmation.id != confirmation_id
            || unsafe { GetTickCount64() } > confirmation.expires
        {
            return Status::fail("E_STALE_STATE", "confirmation is stale, foreign or already consumed");
        }
        let mut value: Vec<u16> = Vec::new();
        if confirmation.action == "fill" {
            let Some(text) = doc.get("value").and_then(Json::as_str).filter(|text| text.len() <= 4096) else {
                return Status::fail("E_BAD_REQUEST", "fill requires bounded plain text");
            };
            value = to_wide(text);
            if value.is_empty() && !text.is_empty() {
                return Status::fail("E_BAD_REQUEST", "invalid fill text");
            }
            if value
                .iter()
                .any(|&c| c < 0x20 || (0x7f..=0x9f).contains(&c) || c == 0x2028 || c == 0x2029)
            {
                return Status::fail("E_BAD_REQUEST", "control characters are not permitted in physical fill");
            }
        } else if doc.contains("value") {
            return Status::fail("E_BAD_REQUEST", "click cannot carry a fill value");
        }
        let mut proof = InputProof::default();
        proof.bounds = confirmation.bounds;
        proof.human_sequence = confirmation.human_sequence;
        proof.focused = confirmation.focused_before.clone();
        proof.selection = confirmation.focused_selection.clone();
        let mut input = PhysicalInput::new(self, session, proof);
        input.cursor = confirmation.point;
        input.cursor_known = true;
        if let Err(status) = self.fresh_confirmation_target(&mut input, &confirmation, false) {
            return status;
        }
        let element = confirmation.element.raw();
        let mut status;
        if confirmation.action == "click" {
            status = input.click(element, |input| {
                match self.fresh_confirmation_target(input, &confirmation, false) {
                    Ok(_) => Status::ok(),
                    Err(status) => status,
                }
            });
        } else {
            if !exact_focus(self, session, element) {
                status = input.click(element, |input| {
                    match self.fresh_confirmation_target(input, &confirmation, false) {
                        Ok(_) => Status::ok(),
                        Err(status) => status,
                    }
                });
                if !status.is_ok() {
                    return status;
                }
                for _ in 0..40 {
                    if exact_focus(self, session, element) {
                        break;
                    }
                    status = input.guard(true);
                    if !status.is_ok() {
                        return status;
                    }
                    unsafe { Sleep(5) };
                }
            }
            if !exact_focus(self, session, element) {
                return input.fail("E_INTERFERENCE_RISK", "validated click did not focus the exact editable target");
            }
            status = input.guard(true);
            if !status.is_ok() {
                return status;
            }
            let editable_info = self.read_input_element(session, element);
            let original_value: Vec<u16> = match &editable_info {
                Ok(read) if read.editable && read.bounds == confirmation.element_bounds => {
                    to_wide(&read.info.value)
                }
                _ => return input.fail("E_POLICY_DENIED", "confirmed field is no longer editable"),
            };
            let verify_replacement = |input: &mut PhysicalInput<'_>, expected: &[u16], full_selection: bool| -> Status {
                let checked = input.guard(true);
                if !checked.is_ok() {
                    return checked;
                }
                let (hit, live) = match self.hit_input_target(session, confirmation.point, false) {
                    Ok(found) => found,
                    Err(status) => {
                        return Status::fail_uncertain(status.code.unwrap_or("E_INTERNAL"), status.message, input.may)
                    }
                };
                if !same(self, hit.0, element)
                    || !live.editable
                    || live.bounds != confirmation.element_bounds
                    || live.info.automation_id != confirmation.automation_id
                    || live.info.role != confirmation.role
                    || live.info.name != confirmation.name
                {
                    return input.fail(
                        "E_STALE_STATE",
                        "editable hit identity, ancestry or geometry changed before replacement",
                    );
                }
                if !exact_focus(self, session, element) {
                    return input.fail("E_INTERFERENCE_RISK", "focus changed before replacement");
                }
                if !exact_input_value(element, expected) || !selection_covers_document(element, !full_selection) {
                    return input.fail(
                        "E_STALE_STATE",
                        "editable value, caret or selection changed before replacement",
                    );
                }
                Status::ok()
            };
            let select = [
                PhysicalInput::key(VK_CONTROL, false, false),
                PhysicalInput::key(u16::from(b'A'), false, false),
                PhysicalInput::key(u16::from(b'A'), true, false),
                PhysicalInput::key(VK_CONTROL, true, false),
            ];
            if !input.arm(InputOwnership::CTRL | InputOwnership::A, &[]) {
                return input.fail("E_ACTION_FAILED", "cannot persist owned selection keys");
            }
            {
                let selection_hit = self.hit_input_target(session, confirmation.point, false);
                let mismatch = match &selection_hit {
                    Ok((hit, found)) => {
                        !same(self, hit.0, element)
                            || !found.editable
                            || found.bounds != confirmation.element_bounds
                            || found.info.automation_id != confirmation.automation_id
                            || found.info.role != confirmation.role
                            || found.info.name != confirmation.name
                            || !exact_input_value(element, &original_value)
                    }
                    Err(_) => true,
                };
                if mismatch {
                    input.own(0, &[]);
                    return match selection_hit {
                        Ok(_) => input.fail("E_STALE_STATE", "editable target changed before selection"),
                        Err(status) => {
                            Status::fail_uncertain(status.code.unwrap_or("E_INTERNAL"), status.message, input.may)
                        }
                    };
                }
                status = input.guard(true);
                if !status.is_ok() {
                    input.own(0, &[]);
                    return status;
                }
            }
            input.check_selection = false;
            input.ctrl = true;
            input.a = true;
            if !input.send(&select) {
                return input.fail("E_ACTION_FAILED", "text selection injection failed");
            }
            if !input.disarm_released() {
                return input.fail("E_ACTION_FAILED", "cannot verify selection key release");
            }
            let mut all_selected = false;
            for _ in 0..50 {
                status = input.guard(true);
                if !status.is_ok() {
                    return status;
                }
                if selection_covers_document(element, false) {
                    all_selected = true;
                    break;
                }
                unsafe { Sleep(4) };
            }
            if !all_selected {
                return input.fail("E_ACTION_FAILED", "full text selection could not be verified before replacement");
            }
            if value.is_empty() {
                status = verify_replacement(&mut input, &original_value, true);
                if !status.is_ok() {
                    return status;
                }
                if !input.arm(InputOwnership::BACK, &[]) {
                    return input.fail("E_ACTION_FAILED", "cannot persist owned erase key");
                }
                status = verify_replacement(&mut input, &original_value, true);
                if !status.is_ok() {
                    input.own(0, &[]);
                    return status;
                }
                input.back = true;
                let erase = [PhysicalInput::key(VK_BACK, false, false), PhysicalInput::key(VK_BACK, true, false)];
                if !input.send(&erase) {
                    return input.fail("E_ACTION_FAILED", "empty text replacement failed");
                }
                if !input.disarm_released() {
                    return input.fail("E_ACTION_FAILED", "cannot verify erase key release");
                }
            }
            let mut i = 0;
            while i < value.len() {
                status = input.guard(true);
                if !status.is_ok() {
                    return status;
                }
                if !exact_focus(self, session, element) {
                    return input.fail("E_INTERFERENCE_RISK", "focus changed before a text input chunk");
                }
                match self.read_input_element(session, element) {
                    Ok(current)
                        if current.editable
                            && current.bounds == confirmation.element_bounds
                            && current.info.automation_id == confirmation.automation_id
                            && current.info.role == confirmation.role
                            && current.info.name == confirmation.name => {}
                    _ => {
                        return input.fail(
                            "E_STALE_STATE",
                            "editable target identity, geometry or state changed",
                        )
                    }
                }
                let before: &[u16] = if i != 0 { &value[..i] } else { &original_value };
                status = verify_replacement(&mut input, before, i == 0);
                if !status.is_ok() {
                    return status;
                }
                let mut end = value.len().min(i + 16);
                if end < value.len() && (0xd800..=0xdbff).contains(&value[end - 1]) {
                    end -= 1;
                }
                let units: Vec<u16> = value[i..end].to_vec();
                if !input.arm(InputOwnership::UNICODE, &units) {
                    return input.fail("E_ACTION_FAILED", "cannot persist owned Unicode input");
                }
                status = verify_replacement(&mut input, before, i == 0);
                if !status.is_ok() {
                    input.own(0, &[]);
                    return status;
                }
                let mut text = Vec::new();
                for &unit in &value[i..end] {
                    text.push(PhysicalInput::key(unit, false, true));
                    text.push(PhysicalInput::key(unit, true, true));
                }
                if !input.send(&text) {
                    input.release();
                    return input.fail("E_ACTION_FAILED", "plain text injection failed");
                }
                if !input.disarm_released() {
                    return input.fail("E_ACTION_FAILED", "cannot verify Unicode input release");
                }
                let mut exact = false;
                for _ in 0..50 {
                    status = input.guard(true);
                    if !status.is_ok() {
                        return status;
                    }
                    if exact_input_value(element, &value[..end]) && selection_covers_document(element, true) {
                        exact = true;
                        break;
                    }
                    unsafe { Sleep(4) };
                }
                if !exact {
                    return input.fail(
                        "E_ACTION_FAILED",
                        "text replacement or caret position did not match the intended prefix",
                    );
                }
                i = end;
            }
            let mut value_exact = false;
            for _ in 0..50 {
                status = input.guard(true);
                if !status.is_ok() {
                    return status;
                }
                if exact_input_value(element, &value) {
                    value_exact = true;
                    break;
                }
                unsafe { Sleep(4) };
            }
            if !value_exact {
                return input.fail("E_ACTION_FAILED", "text replacement did not match the intended value");
            }
            status = input.guard(true);
            if status.is_ok() && !exact_focus(self, session, element) {
                status = input.fail("E_INTERFERENCE_RISK", "focus changed during text input");
            }
        }
        if !status.is_ok() {
            return status;
        }
        if !input.release() {
            return input.fail("E_ACTION_FAILED", "could not release owned input");
        }
        *out = object([
            ("released_input", true.into()),
            ("verified", "input_sequence_completed".into()),
            ("action", confirmation.action.as_str().into()),
        ]);
        Status::ok()
    }

    fn gesture_input(&self, session: Sp, doc: &Json, out: &mut Json) -> Status {
        let wire = interactive_json::wire(doc);
        let mut admission = Gesture { expected_revision: 0, surface_index: 0, kind: GestureKind::Drag };
        let admitted = unsafe {
            adl_uia_gesture_admission(
                wire,
                interactive_json::read,
                self.input_surfaces.as_ptr(),
                self.input_surfaces.len(),
                &mut admission,
            )
        };
        if admitted != GestureStatus::Ok {
            return gesture_rejection(admitted);
        }
        let kind = if admission.kind == GestureKind::Drag { "drag" } else { "swipe" };
        let token = doc.get("input_token").and_then(Json::as_str).unwrap_or_default().to_owned();
        let proof = match self.validate_proof(session, &token) {
            Ok(proof) => proof,
            Err(status) => return status,
        };
        if admission.expected_revision != unsafe { (*session).revision } {
            return Status::fail("E_STALE_STATE", "native gesture revision is stale");
        }
        let mut plan = [InputPoint::default(); 64];
        let mut count = 0_usize;
        let frame = InputRect::new(proof.bounds.left, proof.bounds.top, proof.bounds.right, proof.bounds.bottom);
        let planned = unsafe {
            adl_uia_gesture_plan(
                wire,
                interactive_json::read,
                frame,
                self.input_surfaces[admission.surface_index].region,
                plan.as_mut_ptr(),
                plan.len(),
                &mut count,
            )
        };
        if planned != GestureStatus::Ok {
            return gesture_rejection(planned);
        }
        let points: Vec<(Point, u32)> = plan[..count]
            .iter()
            .map(|p| (Point { x: p.x, y: p.y }, p.time_ms))
            .collect();
        {
            let state = ss(session).expect("state");
            state.input_proof = InputProof::default();
            state.confirmation = InputConfirmation::default();
        }
        let mut input = PhysicalInput::new(self, session, proof);
        // Validate every planned hit before emitting any input, then repeat each hit
        // immediately before dispatch because application content can still change.
        for (point, _) in &points {
            let status = input.guard(true);
            if !status.is_ok() {
                return status;
            }
            if let Err(status) = self.hit_input_target(session, *point, true) {
                return status;
            }
        }
        let start = unsafe { GetTickCount64() };
        for (index, (point, time)) in points.iter().enumerate() {
            while unsafe { GetTickCount64() }.wrapping_sub(start) < u64::from(*time) {
                let status = input.guard(true);
                if !status.is_ok() {
                    return status;
                }
                unsafe { Sleep(2) };
            }
            let status = input.guard(true);
            if !status.is_ok() {
                return status;
            }
            if let Err(status) = self.hit_input_target(session, *point, true) {
                return Status::fail_uncertain(status.code.unwrap_or("E_INTERNAL"), status.message, input.may);
            }
            if kind == "drag" || index == 0 {
                let status = input.move_to(*point);
                if !status.is_ok() {
                    return status;
                }
            }
            let (current_hit, current) = match self.hit_input_target(session, input.cursor, true) {
                Ok(found) => found,
                Err(status) => {
                    return Status::fail_uncertain(status.code.unwrap_or("E_INTERNAL"), status.message, input.may)
                }
            };
            if kind == "swipe" && !exact_focus(self, session, current_hit.0) {
                return input.fail("E_INTERFERENCE_RISK", "scroll swipe requires the exact focused canvas");
            }
            if index == 0 && kind == "drag" {
                let down = PhysicalInput::mouse(LEFT_DOWN, 0);
                if !input.arm(InputOwnership::LEFT, &[]) {
                    return input.fail("E_ACTION_FAILED", "cannot persist owned drag state");
                }
                let last = self.hit_input_target(session, input.cursor, true);
                let changed = match &last {
                    Ok((final_hit, final_info)) => {
                        !same(self, current_hit.0, final_hit.0)
                            || current.bounds != final_info.bounds
                            || element_fingerprint(&current.info) != element_fingerprint(&final_info.info)
                    }
                    Err(_) => true,
                };
                if changed {
                    input.own(0, &[]);
                    return match last {
                        Ok(_) => input.fail("E_STALE_STATE", "gesture start hit changed before press"),
                        Err(status) => {
                            Status::fail_uncertain(status.code.unwrap_or("E_INTERNAL"), status.message, input.may)
                        }
                    };
                }
                input.check_selection = false;
                input.left = true;
                if !input.send(&[down]) {
                    return input.fail("E_ACTION_FAILED", "drag press failed");
                }
                let status = input.wait_focus(current_hit.0);
                if !status.is_ok() {
                    return status;
                }
            }
            if index > 0 && kind == "swipe" {
                let previous = points[index - 1].0;
                let delta = previous.y - point.y;
                let horizontal = point.x - previous.x;
                if delta != 0 {
                    let wheel = PhysicalInput::mouse(WHEEL, (delta * 3).clamp(-1200, 1200));
                    if !input.send(&[wheel]) {
                        return input.fail("E_ACTION_FAILED", "scroll swipe injection failed");
                    }
                }
                if horizontal != 0 {
                    let wheel = PhysicalInput::mouse(HWHEEL, (horizontal * 3).clamp(-1200, 1200));
                    if !input.send(&[wheel]) {
                        return input.fail("E_ACTION_FAILED", "horizontal scroll swipe injection failed");
                    }
                }
            }
        }
        if !input.release() {
            return input.fail("E_ACTION_FAILED", "could not release gesture input");
        }
        let status = input.guard(true);
        if !status.is_ok() {
            return status;
        }
        *out = object([
            ("released_input", true.into()),
            ("verified", "input_sequence_completed".into()),
            ("kind", kind.into()),
            ("points_executed", points.len().into()),
            ("backend", (if kind == "drag" { "mouse_drag" } else { "scroll_swipe" }).into()),
        ]);
        Status::ok()
    }

    pub(crate) fn input_operation_impl(
        &self,
        session: &mut Session,
        doc: &Json,
        controls: &ControlsTable,
        out: &mut Json,
    ) -> Status {
        let sp: Sp = session;
        let leased = ss(sp).is_some_and(|state| state.input_lease.is_some());
        if !self.interactive_enabled || unsafe { (*sp).mode != "interactive_desktop" } || !leased {
            return Status::fail("E_POLICY_DENIED", "interactive physical input is unavailable");
        }
        match doc.get("op").and_then(Json::as_str).unwrap_or_default() {
            "prepare_input" => self.prepare_input(sp, doc, controls, out),
            "commit_input" => self.commit_input(sp, doc, out),
            "gesture" => self.gesture_input(sp, doc, out),
            _ => Status::fail("E_BAD_REQUEST", "unknown physical input operation"),
        }
    }
}

fn gesture_rejection(status: GestureStatus) -> Status {
    match status {
        GestureStatus::Ok => Status::ok(),
        GestureStatus::Fields => Status::fail("E_BAD_REQUEST", "invalid gesture fields"),
        GestureStatus::Kind => Status::fail("E_BAD_REQUEST", "unknown gesture kind"),
        GestureStatus::Surface => Status::fail("E_POLICY_DENIED", "gesture surface/kind was not explicitly allowed"),
        GestureStatus::SwipeBackend => {
            Status::fail("E_UNSUPPORTED_ACTION", "only provenance-safe native scroll swipe is available")
        }
        GestureStatus::DragBackend => Status::fail("E_BAD_REQUEST", "drag cannot select a swipe backend"),
        GestureStatus::Point => Status::fail("E_BAD_REQUEST", "invalid source gesture point"),
        GestureStatus::Time => Status::fail("E_BAD_REQUEST", "gesture time exceeds the bounded input contract"),
        GestureStatus::Bounds => {
            Status::fail("E_BAD_REQUEST", "gesture points exceed the trusted surface or time bounds")
        }
        GestureStatus::NoMovement => Status::fail("E_BAD_REQUEST", "gesture requires a nonzero physical path"),
    }
}
