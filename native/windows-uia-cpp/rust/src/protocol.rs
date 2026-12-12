//! Windows-independent request protocol of the UIA helper: JSON request
//! validation, policy tiers, snapshot revisions, the act exchange with its
//! focus guard, and the target and session brokers. The UIA backend is a trait
//! so the contract is testable without a desktop.

use crate::json::{object, Json};
use crate::request_contract::{
    application_action, request_field_allowed, request_op, ApplicationAction, RequestOp,
};
use crate::snapshot_policy::{project_element, SnapshotElement};
use std::any::Any;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub const MAX_RESPONSE_BYTES: usize = 12 * 1024 * 1024; // visual-only response bound; input remains 64 KiB
pub const MAX_LINE_BYTES: usize = 65536; // input and semantic snapshot bound
pub const MAX_VALUE_CHARS: usize = 4096; // bound for a fill value
pub const MAX_TREE_NODES: usize = 1000; // bound for one snapshot traversal
pub const MAX_TARGETS: usize = 32; // bound for simultaneous discover targets
pub const MAX_SESSIONS: usize = 32; // bound for simultaneous open sessions

const ACTIONS: [&str; 5] = ["fill", "click", "select", "check", "scroll"];
const DIRECTIONS: [&str; 2] = ["up", "down"];

#[derive(Clone, Debug)]
pub struct Status {
    pub code: Option<&'static str>, // None means success
    pub message: String,
    pub may_have_executed: bool,
}

impl Status {
    pub fn ok() -> Self {
        Self {
            code: None,
            message: String::new(),
            may_have_executed: false,
        }
    }

    pub fn fail(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code: Some(code),
            message: message.into(),
            may_have_executed: false,
        }
    }

    pub fn fail_uncertain(code: &'static str, message: impl Into<String>, may: bool) -> Self {
        Self {
            may_have_executed: may,
            ..Self::fail(code, message)
        }
    }

    pub fn is_ok(&self) -> bool {
        self.code.is_none()
    }

    fn text(&self) -> String {
        if self.message.is_empty() {
            self.code.unwrap_or_default().to_owned()
        } else {
            self.message.clone()
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ElemInfo {
    pub identity: String, // private, never returned to the caller
    pub id: String,       // opaque handle assigned per session
    pub automation_id: String,
    pub role: String,
    pub name: String,
    pub value: String,
    pub enabled: bool,
    pub has_checked: bool,
    pub checked: bool,
    pub has_selected: bool,
    pub selected: bool,
    pub sensitive: bool,
    pub is_password: bool,
    pub fingerprint: Vec<u8>,
}

#[derive(Default)]
pub struct SnapshotResult {
    pub elements: Vec<ElemInfo>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ActionRequest {
    pub element_id: String,
    pub identity: String,      // resolved by the helper, never taken from the caller
    pub automation_id: String, // the AutomationId the handle was bound to
    pub expected_role: String, // bound by the trusted controls configuration
    pub action: String,
    pub value: String,
    pub has_checked: bool,
    pub checked: bool,
    pub direction: String,
    // The parent's one-shot host approval for this exact action. Accepted only
    // from an --operation-mode ask launch; it lifts the consequential gate alone.
    pub approved: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FocusProbe {
    pub foreground: u64,
    pub focus_identity: String,
    pub cursor_x: i64,
    pub cursor_y: i64,
    // Monotonic sequence from the global low-level input hooks. This lets the
    // protocol attribute focus/cursor changes to human desktop activity.
    pub input_sequence: u64,
}

/// Only these three facts of the session-less application lifecycle op are
/// ever reported: no window, process or path information leaves the helper.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ApplicationResult {
    pub running: bool,
    pub managed: bool,
    pub changed: bool,
}

/// One window as the backend observed it. Identity is exactly
/// (window_key, process_start, root_token); label and geometry never route.
#[derive(Clone, Debug, Default)]
pub struct TargetObservation {
    pub window_key: u64,
    pub process_start: u64,
    pub root_token: String, // changes when the root element changes
    pub label: String,      // window title, display only
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
    pub display_ids: Vec<String>,
    pub minimized: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TargetEntry {
    pub target_id: String,
    pub window_key: u64,
    pub process_start: u64,
    pub root_token: String,
    pub label: String,
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
    pub display_ids: Vec<String>,
    pub minimized: bool,
}

pub struct Session {
    pub session_id: String,
    pub target_id: String,
    pub mode: String,
    pub binding_token: String, // private exact root generation from the target registry
    pub pid: u32,
    pub start_time: u64,
    pub hwnd: u64,
    pub state: Option<Box<dyn Any>>, // backend private state
    pub revision: i64,
    pub has_revision: bool,
    pub invalidated: bool,
    pub open: bool,
    pub tree_fingerprint: Vec<u8>,
    pub elements: Vec<ElemInfo>, // last snapshot, tree order
    pub id_by_identity: BTreeMap<String, String>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            target_id: String::new(),
            mode: "background_semantic".to_owned(),
            binding_token: String::new(),
            pid: 0,
            start_time: 0,
            hwnd: 0,
            state: None,
            revision: 0,
            has_revision: false,
            invalidated: false,
            open: false,
            tree_fingerprint: Vec::new(),
            elements: Vec::new(),
            id_by_identity: BTreeMap::new(),
        }
    }
}

/// UIA backend behind a trait so the protocol is testable off a desktop. Every
/// optional capability reports its launch-time opt-in.
pub trait Backend {
    fn bind(&self, session: &mut Session) -> Status;
    fn revalidate(&self, session: &mut Session) -> Status;
    fn snapshot(&self, session: &mut Session, out: &mut SnapshotResult) -> Status;
    fn act(&self, session: &mut Session, request: &ActionRequest, detail: &mut String) -> Status;
    fn probe(&self, session: &mut Session, out: &mut FocusProbe) -> Status;
    fn close(&self, session: &mut Session);
    fn enumerate_targets(&self, out: &mut Vec<TargetObservation>, app_id: &mut String) -> Status;
    /// Legacy single-target discovery (protocol v1 shape): availability and application id.
    #[cfg(test)]
    fn discover(&self, available: &mut bool, app_id: &mut String) -> Status {
        let mut observed = Vec::new();
        let status = self.enumerate_targets(&mut observed, app_id);
        *available = status.is_ok() && !observed.is_empty();
        status
    }
    fn input_enabled(&self) -> bool {
        false
    }
    fn input_operation(
        &self,
        _session: &mut Session,
        _request: &Json,
        _controls: &ControlsTable,
        _out: &mut Json,
    ) -> Status {
        Status::fail("E_POLICY_DENIED", "interactive physical input is unavailable")
    }
    fn gesture_backends(&self) -> Vec<String> {
        Vec::new()
    }
    fn capture_enabled(&self) -> bool {
        false
    }
    fn capture(&self, _session: &mut Session, _out: &mut Json) -> Status {
        Status::fail("E_POLICY_DENIED", "visual disclosure was not enabled at launch")
    }
    /// Application lifecycle (status/launch/quit) of the configured executable.
    /// Disabled unless the trusted --lifecycle-enabled launch flag opted in; the
    /// protocol never dispatches without it and never accepts a target, PID,
    /// path or command.
    fn application_enabled(&self) -> bool {
        false
    }
    fn application(&self, _action: &str, _out: &mut ApplicationResult) -> Status {
        Status::fail("E_POLICY_DENIED", "application lifecycle was not enabled at launch")
    }
}

#[derive(Clone, Debug)]
pub struct ControlPolicy {
    pub role: String,
    pub actions: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ControlsTable {
    pub allowed: BTreeMap<String, ControlPolicy>,
    // Trusted --allow-all launch mode: supported actions on any observed, enabled
    // control are permitted without an allowlist entry. Set only from argv.
    pub allow_all: bool,
    // Trusted --operation-mode launch tier ("standard" or "ask", else empty):
    // supported actions on enabled controls that are neither sensitive
    // (E_PRIVACY_BLOCKED) nor consequential by the shared vocabulary
    // (E_APPROVAL_REQUIRED); scroll is exempt. "ask" also honours the request
    // field approved:true on the consequential gate only. Set only from argv.
    pub operation_mode: String,
}

impl ControlsTable {
    pub fn tier(&self) -> bool {
        self.operation_mode == "standard" || self.operation_mode == "ask"
    }

    pub fn ask(&self) -> bool {
        self.operation_mode == "ask"
    }

    pub fn action_allowed(&self, automation_id: &str, action: &str) -> bool {
        self.allowed
            .get(automation_id)
            .is_some_and(|policy| policy.actions.iter().any(|allowed| allowed == action))
    }

    pub fn expected_role(&self, automation_id: &str) -> String {
        self.allowed
            .get(automation_id)
            .map(|policy| policy.role.clone())
            .unwrap_or_default()
    }
}

pub fn load_controls(doc: &Json, out: &mut ControlsTable) -> Result<(), String> {
    let Json::Object(entries) = doc else {
        return Err("controls file must be a JSON object".to_owned());
    };
    for (id, entry) in entries {
        if id.is_empty() || id.len() > 256 || id.contains('\0') {
            return Err("invalid AutomationId key".to_owned());
        }
        let role = match entry {
            Json::Object(members)
                if members.len() == 2 && members.contains_key("allowed") =>
            {
                members.get("role").and_then(Json::as_str)
            }
            _ => None,
        };
        let Some(role) = role else {
            return Err(format!("entry for '{id}' must contain only role and allowed"));
        };
        if !["button", "checkbox", "edit", "listitem", "radiobutton", "pane"].contains(&role) {
            return Err(format!("unsupported control role for '{id}'"));
        }
        let allowed = entry.get("allowed").unwrap();
        let Json::Array(items) = allowed else {
            return Err(format!("'allowed' for '{id}' must be a non-empty array"));
        };
        if items.is_empty() {
            return Err(format!("'allowed' for '{id}' must be a non-empty array"));
        }
        let mut actions: Vec<String> = Vec::new();
        for item in items {
            let Some(action) = item.as_str().filter(|action| ACTIONS.contains(action)) else {
                return Err(format!("unknown action for '{id}'"));
            };
            if !actions.iter().any(|known| known == action) {
                actions.push(action.to_owned());
            }
        }
        out.allowed.insert(
            id.clone(),
            ControlPolicy {
                role: role.to_owned(),
                actions,
            },
        );
    }
    Ok(())
}

pub fn is_sensitive_text(text: &str) -> bool {
    crate::is_sensitive_text(text.as_bytes())
}

pub fn is_consequential_text(text: &str) -> bool {
    crate::is_consequential_text(text.as_bytes())
}

pub fn is_blocked_control(element: &ElemInfo) -> bool {
    if element.is_password {
        return true;
    }
    let text = format!("{} {} {}", element.automation_id, element.name, element.role);
    crate::is_blocked_control(text.as_bytes())
}

/// Broader discovery is independent from permission to mutate arbitrary
/// controls. --all-apps only opts into enumerating other applications.
pub fn broad_target_enumeration(all_apps: bool, allow_all: bool, restrict_targets: bool) -> bool {
    all_apps || (allow_all && !restrict_targets)
}

#[cfg(windows)]
pub fn random_hex(bytes: usize) -> String {
    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(algorithm: *mut core::ffi::c_void, buffer: *mut u8, count: u32, flags: u32) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 2;
    let mut raw = vec![0_u8; bytes];
    if unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            raw.as_mut_ptr(),
            raw.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    } < 0
    {
        return String::new();
    }
    raw.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn new_opaque_handle() -> String {
    random_hex(16)
}

pub fn redact(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        "[redacted]".to_owned()
    }
}

fn element_state(element: &ElemInfo) -> SnapshotElement<'_> {
    SnapshotElement {
        identity: element.identity.as_bytes(),
        automation_id: element.automation_id.as_bytes(),
        role: element.role.as_bytes(),
        name: element.name.as_bytes(),
        value: element.value.as_bytes(),
        enabled: element.enabled,
        has_checked: element.has_checked,
        checked: element.checked,
        has_selected: element.has_selected,
        selected: element.selected,
        sensitive: element.sensitive,
        is_password: element.is_password,
    }
}

pub fn element_fingerprint(element: &ElemInfo) -> Vec<u8> {
    project_element(&element_state(element), false).0
}

pub fn element_json(element: &ElemInfo) -> Json {
    let mut json = object([
        ("id", element.id.as_str().into()),
        ("role", element.role.as_str().into()),
        ("name", element.name.as_str().into()),
        ("value", element.value.as_str().into()),
        ("enabled", element.enabled.into()),
    ]);
    if element.has_checked {
        json.set("checked", element.checked);
    }
    if element.has_selected {
        json.set("selected", element.selected);
    }
    if element.sensitive {
        json.set("sensitive", true);
    }
    json
}

/// Assigns ids, revision and redaction for a fresh observation.
pub fn apply_snapshot(session: &mut Session, snapshot: &mut SnapshotResult) {
    let mut combined = Vec::new();
    let mut next_ids = BTreeMap::new();
    for element in &mut snapshot.elements {
        let (fingerprint, projection) = project_element(&element_state(element), true);
        combined.extend_from_slice(&fingerprint);
        element.fingerprint = fingerprint;
        element.sensitive = projection.sensitive;
        if projection.redact_name {
            element.name = redact(&element.name);
        } else {
            element.name.truncate(projection.name_bytes);
        }
        element.value.truncate(projection.value_bytes);
        snapshot.truncated = snapshot.truncated || projection.truncated;
        if !element.identity.is_empty() {
            let id = session
                .id_by_identity
                .entry(element.identity.clone())
                .or_insert_with(|| format!("e-{}", random_hex(16)))
                .clone();
            element.id = id;
            next_ids.insert(element.identity.clone(), element.id.clone());
        } else {
            element.id = format!("e-{}", random_hex(16));
        }
    }
    session.id_by_identity = next_ids;
    if !session.has_revision || combined != session.tree_fingerprint {
        session.revision = if session.has_revision { session.revision + 1 } else { 1 };
        session.has_revision = true;
        session.tree_fingerprint = combined;
    }
    session.elements = snapshot.elements.clone();
}

fn ok_response(rid: &Json, result: Json) -> String {
    object([("ok", true.into()), ("request_id", rid.clone()), ("result", result)]).dump()
}

fn err_response(rid: &Json, code: &str, message: &str, may_have_executed: bool) -> String {
    let mut error = object([("code", code.into()), ("message", message.into())]);
    if may_have_executed {
        error.set("may_have_executed", true);
    }
    object([("ok", false.into()), ("request_id", rid.clone()), ("error", error)]).dump()
}

fn err(rid: &Json, code: &str, message: &str) -> String {
    err_response(rid, code, message, false)
}

fn string_field(doc: &Json, key: &str) -> Result<String, String> {
    let Some(text) = doc.get(key).and_then(Json::as_str) else {
        return Err(format!("missing or non-string '{key}'"));
    };
    if text.contains('\0') {
        return Err(format!("'{key}' must not contain NUL"));
    }
    Ok(text.to_owned())
}

fn status_err(rid: &Json, status: &Status) -> String {
    err(rid, status.code.unwrap_or("E_INTERNAL"), &status.text())
}

fn status_err_uncertain(rid: &Json, status: &Status) -> String {
    err_response(
        rid,
        status.code.unwrap_or("E_INTERNAL"),
        &status.text(),
        status.may_have_executed,
    )
}

fn invalidate(session: &mut Session, backend: &dyn Backend) {
    session.invalidated = true;
    backend.close(session);
    session.open = false;
}

/// One act exchange: fresh snapshot, revision gate, policy gates, focus probes.
fn do_act(
    rid: &Json,
    doc: &Json,
    session: &mut Session,
    backend: &dyn Backend,
    controls: &ControlsTable,
) -> String {
    let mut request = ActionRequest::default();
    match string_field(doc, "element_id") {
        Ok(id) => request.element_id = id,
        Err(message) => return err(rid, "E_BAD_REQUEST", &message),
    }
    match string_field(doc, "action") {
        Ok(action) => request.action = action,
        Err(message) => return err(rid, "E_BAD_REQUEST", &message),
    }
    if !ACTIONS.contains(&request.action.as_str()) {
        return err(rid, "E_BAD_REQUEST", "unsupported action");
    }
    let Some(expected) = doc
        .get("expected_revision")
        .filter(|revision| revision.is_integer())
        .and_then(Json::as_i64_wrapping)
    else {
        return err(rid, "E_BAD_REQUEST", "expected_revision must be an integer");
    };
    if let Some(value) = doc.get("value") {
        let Some(text) = value.as_str() else {
            return err(rid, "E_BAD_REQUEST", "value must be a string");
        };
        request.value = text.to_owned();
    }
    if let Some(checked) = doc.get("checked") {
        let Some(flag) = checked.as_bool() else {
            return err(rid, "E_BAD_REQUEST", "checked must be a boolean");
        };
        request.has_checked = true;
        request.checked = flag;
    }
    if let Some(direction) = doc.get("direction") {
        match direction.as_str().filter(|text| DIRECTIONS.contains(text)) {
            Some(text) => request.direction = text.to_owned(),
            None => return err(rid, "E_BAD_REQUEST", "direction must be up or down"),
        }
    }
    let action = request.action.as_str();
    if action == "fill" && !doc.contains("value") {
        return err(rid, "E_BAD_REQUEST", "fill requires a string 'value'");
    }
    if action == "fill" && request.value.contains('\0') {
        return err(rid, "E_BAD_REQUEST", "value must not contain NUL");
    }
    if action == "fill" && request.value.len() > MAX_VALUE_CHARS {
        return err(rid, "E_BAD_REQUEST", "value exceeds 4096 UTF-8 bytes");
    }
    if action != "fill" && doc.contains("value") {
        return err(rid, "E_BAD_REQUEST", "value is only valid for fill");
    }
    if action == "check" && !request.has_checked {
        return err(rid, "E_BAD_REQUEST", "check requires a boolean 'checked'");
    }
    if action != "check" && doc.contains("checked") {
        return err(rid, "E_BAD_REQUEST", "checked is only valid for check");
    }
    if action == "scroll" && request.direction.is_empty() {
        return err(rid, "E_BAD_REQUEST", "scroll requires 'direction'");
    }
    if action != "scroll" && doc.contains("direction") {
        return err(rid, "E_BAD_REQUEST", "direction is only valid for scroll");
    }
    if let Some(approved) = doc.get("approved") {
        // Only an ask-tier launch accepts the parent's one-shot approval, and only as the literal true.
        if approved.as_bool() != Some(true) {
            return err(rid, "E_BAD_REQUEST", "approved must be true when present");
        }
        if !controls.ask() {
            return err(rid, "E_BAD_REQUEST", "approved is only accepted with --operation-mode ask");
        }
        request.approved = true;
    }

    let mut fresh = SnapshotResult::default();
    let fresh_status = backend.snapshot(session, &mut fresh);
    if !fresh_status.is_ok() {
        return status_err(rid, &fresh_status);
    }
    apply_snapshot(session, &mut fresh);
    if expected != session.revision {
        return err(rid, "E_STALE_REVISION", "expected_revision is stale");
    }

    let Some(found) = session
        .elements
        .iter()
        .rev()
        .find(|element| element.id == request.element_id)
        .cloned()
    else {
        return err(rid, "E_NO_ELEMENT", "unknown element handle");
    };
    if controls.tier() && !controls.allow_all {
        // Standard / ask tier: no allowlist, the shared vocabulary decides. Sensitive
        // controls are refused even with approved:true; scroll never needs approval.
        if found.sensitive || found.is_password {
            return err(rid, "E_PRIVACY_BLOCKED", "sensitive control");
        }
        if request.action != "scroll"
            && !request.approved
            && (is_consequential_text(&found.name) || is_consequential_text(&found.automation_id))
        {
            return err(
                rid,
                "E_APPROVAL_REQUIRED",
                if controls.ask() {
                    "consequential control; retry with the one-shot host approval"
                } else {
                    "consequential control; the standard tier refuses it"
                },
            );
        }
        request.expected_role = found.role.clone();
    } else if !controls.allow_all {
        if found.sensitive || is_blocked_control(&found) {
            return err(rid, "E_CONTROL_BLOCKED", "control is not eligible for semantic mutation");
        }
        if !controls.action_allowed(&found.automation_id, &request.action) {
            return err(rid, "E_NOT_ALLOWED", "action not allowed for this control");
        }
        request.expected_role = controls.expected_role(&found.automation_id);
        if request.expected_role.is_empty() || found.role != request.expected_role {
            return err(
                rid,
                "E_CONTROL_TYPE_MISMATCH",
                "control type does not match its trusted configuration",
            );
        }
    } else {
        // Trusted allow-all: no allowlist entry, label or role configuration is
        // required, so the expected role is the latest observed role and the
        // backend still validates the actual UIA role and patterns.
        request.expected_role = found.role.clone();
    }
    if !found.enabled {
        return err(rid, "E_NOT_ENABLED", "control is disabled");
    }
    request.identity = found.identity.clone();
    request.automation_id = found.automation_id.clone();

    let mut before = FocusProbe::default();
    let status = backend.probe(session, &mut before);
    if !status.is_ok() {
        return status_err(rid, &status);
    }
    let mut detail = String::new();
    let act_status = backend.act(session, &request, &mut detail);
    // Providers may enqueue an asynchronous handler after Invoke returns.
    // Observe the bounded completion interval; never replay the semantic action.
    let settled = Instant::now()
        + Duration::from_millis(if act_status.is_ok() || act_status.may_have_executed {
            100
        } else {
            0
        });
    let mut previous = before.clone();
    let mut last_foreground_input = before.input_sequence;
    let mut last_focus_input = before.input_sequence;
    let mut last_cursor_input = before.input_sequence;
    let mut after = FocusProbe::default();
    loop {
        let post_probe = backend.probe(session, &mut after);
        if !post_probe.is_ok() {
            invalidate(session, backend);
            return err_response(
                rid,
                post_probe.code.unwrap_or("E_INTERNAL"),
                &post_probe.text(),
                true,
            );
        }
        let foreground_changed = previous.foreground != after.foreground;
        let focus_changed = previous.focus_identity != after.focus_identity;
        let cursor_changed = previous.cursor_x != after.cursor_x || previous.cursor_y != after.cursor_y;
        if foreground_changed || focus_changed || cursor_changed {
            // Coexist with ordinary human desktop activity only when independent
            // low-level hooks observed untagged input for every changed state category,
            // and the original bound target still revalidates. Keep attribution per
            // category: an input event may precede its focus update by one or more
            // probes, and one event can explain separate cursor/focus/foreground
            // updates while a second update of the same category still needs new input.
            if (foreground_changed && after.input_sequence <= last_foreground_input)
                || (focus_changed && after.input_sequence <= last_focus_input)
                || (cursor_changed && after.input_sequence <= last_cursor_input)
                || !backend.revalidate(session).is_ok()
            {
                invalidate(session, backend);
                return err_response(
                    rid,
                    "E_FOCUS_CHANGED",
                    "foreground, focus or cursor changed without attributable human input; session invalidated",
                    true,
                );
            }
            if foreground_changed {
                last_foreground_input = after.input_sequence;
            }
            if focus_changed {
                last_focus_input = after.input_sequence;
            }
            if cursor_changed {
                last_cursor_input = after.input_sequence;
            }
        }
        if Instant::now() >= settled {
            break;
        }
        previous = after.clone();
        std::thread::sleep(Duration::from_millis(10));
    }
    if !act_status.is_ok() {
        if act_status.may_have_executed {
            invalidate(session, backend);
        }
        return status_err_uncertain(rid, &act_status);
    }
    ok_response(
        rid,
        object([
            ("applied", true.into()),
            ("action", request.action.as_str().into()),
            ("revision", session.revision.into()),
            ("detail", detail.into()),
        ]),
    )
}

/// Parses one request line and applies the envelope checks shared by both routes.
fn parse_envelope(line: &str, version: u8) -> Result<(Json, Json, RequestOp), String> {
    let empty = Json::Str(String::new());
    let Ok(doc) = Json::parse(line) else {
        return Err(err(&empty, "E_BAD_REQUEST", "invalid JSON"));
    };
    let Json::Object(members) = &doc else {
        return Err(err(&empty, "E_BAD_REQUEST", "request must be a JSON object"));
    };
    if members
        .keys()
        .any(|key| !request_field_allowed(version, key.as_bytes()))
    {
        return Err(err(&empty, "E_BAD_REQUEST", "request contains an unsupported field"));
    }
    let rid = match members.get("request_id") {
        Some(Json::Str(id)) if !id.is_empty() && id.len() <= 128 => Json::Str(id.clone()),
        _ => {
            return Err(err(
                &empty,
                "E_BAD_REQUEST",
                "request_id must be a non-empty string up to 128 characters",
            ))
        }
    };
    let op_name = match string_field(&doc, "op") {
        Ok(name) => name,
        Err(message) => return Err(err(&rid, "E_BAD_REQUEST", &message)),
    };
    let op = request_op(op_name.as_bytes());
    if matches!(op, RequestOp::Invalid | RequestOp::CancelInput) {
        return Err(err(&rid, "E_BAD_REQUEST", "unsupported op"));
    }
    Ok((doc, rid, op))
}

fn snapshot_response(rid: &Json, session: &Session, snapshot: &SnapshotResult) -> String {
    let mut elements: Vec<Json> = session.elements.iter().map(element_json).collect();
    let mut truncated = snapshot.truncated;
    loop {
        let result = object([
            ("elements", Json::Array(elements.clone())),
            ("revision", session.revision.into()),
            ("truncated", truncated.into()),
        ]);
        let response = ok_response(rid, result);
        if response.len() > MAX_LINE_BYTES && !elements.is_empty() {
            elements.pop();
            truncated = true;
            continue;
        }
        return response;
    }
}

/// Legacy single-target, single-session route (protocol v1 shape).
#[cfg(test)]
pub fn handle_request_single(
    line: &str,
    session: &mut Session,
    backend: &dyn Backend,
    controls: &ControlsTable,
    shutdown: &mut bool,
) -> String {
    let (doc, rid, op) = match parse_envelope(line, 1) {
        Ok(parts) => parts,
        Err(response) => return response,
    };
    match op {
        RequestOp::Application => {
            return err(&rid, "E_UNSUPPORTED_ACTION", "application lifecycle requires protocol v2")
        }
        RequestOp::Gesture | RequestOp::PrepareInput | RequestOp::CommitInput => {
            return err(&rid, "E_UNSUPPORTED_ACTION", "interactive input requires protocol v2")
        }
        RequestOp::Capture => {
            return err(&rid, "E_UNSUPPORTED_ACTION", "visual capture requires protocol v2")
        }
        _ => {}
    }

    if op == RequestOp::Discover {
        let (mut available, mut app_id) = (false, String::new());
        let status = backend.discover(&mut available, &mut app_id);
        if !status.is_ok() {
            return status_err(&rid, &status);
        }
        return ok_response(
            &rid,
            object([
                ("target_id", session.target_id.as_str().into()),
                ("application_id", app_id.into()),
                ("available", available.into()),
                ("mutations_enabled", true.into()),
                ("autofocusing_disabled", true.into()),
            ]),
        );
    }

    if op == RequestOp::Open {
        let (mode, target) = match (string_field(&doc, "mode"), string_field(&doc, "target_id")) {
            (Err(message), _) | (_, Err(message)) => return err(&rid, "E_BAD_REQUEST", &message),
            (Ok(mode), Ok(target)) => (mode, target),
        };
        if mode != "background_semantic" {
            if mode == "strict_isolated" {
                return err(
                    &rid,
                    "E_INTERFERENCE_RISK",
                    "strict_isolated is not served by the native UIA helper",
                );
            }
            return err(&rid, "E_BAD_REQUEST", "mode must be background_semantic");
        }
        if target != session.target_id {
            return err(&rid, "E_TARGET_MISMATCH", "unknown target_id");
        }
        if session.open {
            return err(&rid, "E_ALREADY_OPEN", "session already open");
        }
        let status = backend.bind(session);
        if !status.is_ok() {
            return status_err(&rid, &status);
        }
        session.open = true;
        session.invalidated = false;
        let random = new_opaque_handle();
        if random.is_empty() {
            return err(&rid, "E_INTERNAL", "could not allocate opaque session handle");
        }
        session.session_id = format!("s-{random}");
        return ok_response(&rid, object([("session_id", session.session_id.as_str().into())]));
    }

    if !session.open {
        return err(&rid, "E_NO_SESSION", "open a session first");
    }
    if session.invalidated {
        return err(&rid, "E_SESSION_INVALID", "session invalidated by a focus change");
    }
    let target = match string_field(&doc, "target_id") {
        Ok(target) => target,
        Err(message) => return err(&rid, "E_BAD_REQUEST", &message),
    };
    if target != session.target_id {
        return err(&rid, "E_TARGET_MISMATCH", "unknown target_id");
    }
    let sid = match string_field(&doc, "session_id") {
        Ok(sid) => sid,
        Err(message) => return err(&rid, "E_BAD_REQUEST", &message),
    };
    if sid != session.session_id {
        return err(&rid, "E_TARGET_MISMATCH", "unknown session_id");
    }
    let revalidated = backend.revalidate(session);
    if !revalidated.is_ok() {
        return status_err(&rid, &revalidated);
    }

    if op == RequestOp::Snapshot {
        let mut snapshot = SnapshotResult::default();
        let status = backend.snapshot(session, &mut snapshot);
        if !status.is_ok() {
            return status_err(&rid, &status);
        }
        apply_snapshot(session, &mut snapshot);
        return snapshot_response(&rid, session, &snapshot);
    }

    if op == RequestOp::Close {
        backend.close(session);
        session.open = false;
        *shutdown = true;
        return ok_response(&rid, object([("closed", true.into())]));
    }
    do_act(&rid, &doc, session, backend, controls)
}

/// Stable opaque target ids over repeated enumerations. An id survives title,
/// position, size and display changes; it is dropped when the window closes or
/// its root element changes, and a recreated window gets a new id. Dropped ids
/// are never reused because fresh ids are random.
#[derive(Default)]
pub struct TargetRegistry {
    live: Vec<TargetEntry>,
}

impl TargetRegistry {
    pub fn synchronize(&mut self, observations: &[TargetObservation]) -> Result<Vec<TargetEntry>, Status> {
        if observations.len() > MAX_TARGETS {
            return Err(Status::fail(
                "E_TARGET_LIMIT",
                "more than 32 candidate windows; refusing to guess",
            ));
        }
        if observations
            .iter()
            .any(|o| o.window_key == 0 || o.process_start == 0 || o.root_token.is_empty())
        {
            return Err(Status::fail(
                "E_TARGET_IDENTITY",
                "window observation lacks an exact identity",
            ));
        }
        for (index, observed) in observations.iter().enumerate() {
            if observations[..index]
                .iter()
                .any(|o| o.window_key == observed.window_key && o.process_start == observed.process_start)
            {
                return Err(Status::fail(
                    "E_TARGET_IDENTITY",
                    "duplicate window identity in one enumeration",
                ));
            }
        }
        let mut next = Vec::with_capacity(observations.len());
        for observed in observations {
            let prior = self.live.iter().find(|entry| {
                entry.window_key == observed.window_key
                    && entry.process_start == observed.process_start
                    && entry.root_token == observed.root_token
            });
            let target_id = match prior {
                Some(entry) => entry.target_id.clone(),
                None => {
                    let handle = new_opaque_handle();
                    if handle.is_empty() {
                        return Err(Status::fail("E_INTERNAL", "could not allocate an opaque target id"));
                    }
                    format!("t-{handle}")
                }
            };
            next.push(TargetEntry {
                target_id,
                window_key: observed.window_key,
                process_start: observed.process_start,
                root_token: observed.root_token.clone(),
                label: observed.label.clone(),
                x: observed.x,
                y: observed.y,
                width: observed.width,
                height: observed.height,
                display_ids: observed.display_ids.clone(),
                minimized: observed.minimized,
            });
        }
        self.live = next;
        Ok(self.live.clone())
    }

    pub fn find(&self, target_id: &str) -> Option<&TargetEntry> {
        self.live.iter().find(|entry| entry.target_id == target_id)
    }

    #[cfg(test)]
    pub fn live_count(&self) -> usize {
        self.live.len()
    }
}

/// Owned sessions keyed by exact session id; iteration is byte-lexicographic.
#[derive(Default)]
pub struct SessionTable {
    entries: BTreeMap<String, Box<Session>>,
}

impl SessionTable {
    pub fn size(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn at(&self, id: &str) -> Option<&Session> {
        self.entries.get(id).map(|session| &**session)
    }

    pub fn find_mut(&mut self, id: &str, target: &str) -> Option<&mut Session> {
        self.entries
            .get_mut(id)
            .filter(|session| session.target_id == target)
            .map(|session| &mut **session)
    }

    /// Returns the session back when the table is full or the id is taken.
    pub fn insert(&mut self, session: Box<Session>) -> Result<(), Box<Session>> {
        if session.session_id.is_empty()
            || session.target_id.is_empty()
            || self.entries.len() >= MAX_SESSIONS
            || self.entries.contains_key(&session.session_id)
        {
            return Err(session);
        }
        self.entries.insert(session.session_id.clone(), session);
        Ok(())
    }

    pub fn remove(&mut self, id: &str) {
        self.entries.remove(id);
    }

    pub fn close_all(&mut self, backend: &dyn Backend) {
        for session in self.entries.values_mut() {
            if session.open {
                backend.close(session);
            }
            session.open = false;
        }
        self.entries.clear();
    }
}

/// Multi-target request context: the target registry and every exact session.
#[derive(Default)]
pub struct Broker {
    pub registry: TargetRegistry,
    pub sessions: SessionTable,
    pub app_id: String,
}

impl Broker {
    pub fn close_all(&mut self, backend: &dyn Backend) {
        self.sessions.close_all(backend);
    }
}

fn target_json(entry: &TargetEntry, app_id: &str, backend: &dyn Backend) -> Json {
    let displays: Vec<Json> = entry.display_ids.iter().map(|id| id.as_str().into()).collect();
    let label = if is_sensitive_text(&entry.label) {
        redact(&entry.label)
    } else {
        entry.label.clone()
    };
    object([
        ("target_id", entry.target_id.as_str().into()),
        ("application_id", app_id.into()),
        ("label", label.into()),
        ("interactive_input", backend.input_enabled().into()),
        ("gesture_backends", backend.gesture_backends().into()),
        (
            "window",
            object([
                (
                    "bounds",
                    object([
                        ("x", entry.x.into()),
                        ("y", entry.y.into()),
                        ("width", entry.width.into()),
                        ("height", entry.height.into()),
                        ("coordinate_space", "desktop_physical_pixels".into()),
                    ]),
                ),
                ("display_ids", Json::Array(displays)),
                ("minimized", entry.minimized.into()),
            ]),
        ),
    ])
}

/// V2 route: discover and open go through the broker registry; snapshot, act and
/// close address one exact target plus session.
pub fn handle_request(
    line: &str,
    broker: &mut Broker,
    backend: &dyn Backend,
    controls: &ControlsTable,
    shutdown: &mut bool,
) -> String {
    let _ = &shutdown; // V2 never shuts down on one op
    let (doc, rid, op) = match parse_envelope(line, 2) {
        Ok(parts) => parts,
        Err(response) => return response,
    };

    // Session-less lifecycle of the configured executable. Exactly op, request_id
    // and action are accepted: no target, session, PID, path or command field ever
    // reaches the backend, and nothing dispatches unless the trusted launch-time
    // opt-in supplied the application callback.
    if op == RequestOp::Application {
        if doc.len() != 3 {
            return err(&rid, "E_BAD_REQUEST", "application accepts only op, request_id and action");
        }
        let action = match string_field(&doc, "action") {
            Ok(action) => action,
            Err(message) => return err(&rid, "E_BAD_REQUEST", &message),
        };
        let requested = application_action(action.as_bytes());
        if requested == ApplicationAction::Invalid {
            return err(&rid, "E_BAD_REQUEST", "action must be status, launch or quit");
        }
        if !backend.application_enabled() {
            return err(&rid, "E_POLICY_DENIED", "application lifecycle was not enabled at launch");
        }
        let mut result = ApplicationResult::default();
        let status = backend.application(&action, &mut result);
        if !status.is_ok() {
            return status_err_uncertain(&rid, &status);
        }
        if requested == ApplicationAction::Quit && result.changed && !result.running {
            // The owned application exited, so no session or target id may outlive it:
            // release every session and retire the registry. Later discovery re-populates.
            broker.close_all(backend);
            if let Err(cleared) = broker.registry.synchronize(&[]) {
                return status_err(&rid, &cleared);
            }
        }
        return ok_response(
            &rid,
            object([
                ("running", result.running.into()),
                ("managed", result.managed.into()),
                ("changed", result.changed.into()),
            ]),
        );
    }

    if op == RequestOp::Discover {
        let mut observed = Vec::new();
        let mut app_id = String::new();
        let status = backend.enumerate_targets(&mut observed, &mut app_id);
        if !status.is_ok() {
            return status_err(&rid, &status);
        }
        let entries = match broker.registry.synchronize(&observed) {
            Ok(entries) => entries,
            Err(status) => return status_err(&rid, &status),
        };
        broker.app_id = app_id.clone();
        let targets: Vec<Json> = entries
            .iter()
            .map(|entry| target_json(entry, &app_id, backend))
            .collect();
        return ok_response(
            &rid,
            object([
                ("protocol_version", 2.into()),
                ("targets", Json::Array(targets)),
                // Honest launch-time fact: without --allow-all, a tier or an allowlist entry no act can succeed.
                (
                    "mutations_enabled",
                    (controls.allow_all || controls.tier() || !controls.allowed.is_empty()).into(),
                ),
                ("autofocusing_disabled", true.into()),
                ("visual_capture", backend.capture_enabled().into()),
                ("interactive_input", backend.input_enabled().into()),
                ("gesture_backends", backend.gesture_backends().into()),
            ]),
        );
    }

    if op == RequestOp::Open {
        let (mode, target) = match (string_field(&doc, "mode"), string_field(&doc, "target_id")) {
            (Err(message), _) | (_, Err(message)) => return err(&rid, "E_BAD_REQUEST", &message),
            (Ok(mode), Ok(target)) => (mode, target),
        };
        if mode == "interactive_desktop" && !backend.input_enabled() {
            return err(
                &rid,
                "E_POLICY_DENIED",
                "interactive desktop input was not enabled at launch",
            );
        }
        if mode != "background_semantic" && mode != "interactive_desktop" {
            if mode == "strict_isolated" {
                return err(
                    &rid,
                    "E_INTERFERENCE_RISK",
                    "strict_isolated is not served by the native UIA helper",
                );
            }
            return err(&rid, "E_BAD_REQUEST", "mode must be background_semantic");
        }
        let Some(entry) = broker.registry.find(&target) else {
            return err(&rid, "E_TARGET_NOT_FOUND", "target_id is not a live target of this helper");
        };
        if entry.minimized {
            return err(
                &rid,
                "E_TARGET_NOT_FOUND",
                "minimized windows cannot be observed or mutated",
            );
        }
        if broker.sessions.size() >= MAX_SESSIONS {
            return err(&rid, "E_SESSION_LIMIT", "32 simultaneous sessions is the bound");
        }
        let mut session = Box::new(Session {
            target_id: entry.target_id.clone(),
            mode,
            hwnd: entry.window_key,
            start_time: entry.process_start,
            binding_token: entry.root_token.clone(),
            ..Session::default()
        });
        let status = backend.bind(&mut session);
        if !status.is_ok() {
            return status_err(&rid, &status); // bind owns no state on failure
        }
        let random = new_opaque_handle();
        if random.is_empty() {
            backend.close(&mut session); // release whatever bind retained before the id failed
            return err(&rid, "E_INTERNAL", "could not allocate an opaque session handle");
        }
        session.session_id = format!("s-{random}");
        session.open = true;
        session.invalidated = false;
        let sid = session.session_id.clone();
        let target_id = session.target_id.clone();
        if let Err(mut rejected) = broker.sessions.insert(session) {
            backend.close(&mut rejected);
            return err(&rid, "E_INTERNAL", "could not allocate an opaque session handle");
        }
        return ok_response(
            &rid,
            object([("session_id", sid.into()), ("target_id", target_id.into())]),
        );
    }

    let (sid, target) = match (string_field(&doc, "session_id"), string_field(&doc, "target_id")) {
        (Err(message), _) | (_, Err(message)) => return err(&rid, "E_BAD_REQUEST", &message),
        (Ok(sid), Ok(target)) => (sid, target),
    };
    let Broker { registry, sessions, .. } = broker;
    let Some(session) = sessions.find_mut(&sid, &target) else {
        return err(&rid, "E_TARGET_MISMATCH", "unknown session_id or target_id");
    };
    if op == RequestOp::Close {
        // An exact session+target close always releases and succeeds, even after
        // the target retired or the session invalidated; otherwise it could never
        // be closed and its backend state would leak.
        backend.close(session);
        session.open = false;
        sessions.remove(&sid);
        return ok_response(&rid, object([("closed", true.into())]));
    }
    if session.invalidated {
        return err(&rid, "E_SESSION_INVALID", "session invalidated by a focus change");
    }
    if registry.find(&session.target_id).is_none() {
        backend.close(session);
        session.open = false;
        sessions.remove(&sid);
        return err(&rid, "E_TARGET_NOT_FOUND", "target closed; the session was released");
    }
    let revalidated = backend.revalidate(session);
    if !revalidated.is_ok() {
        return status_err(&rid, &revalidated);
    }

    if op == RequestOp::Snapshot {
        let mut snapshot = SnapshotResult::default();
        let status = backend.snapshot(session, &mut snapshot);
        if !status.is_ok() {
            return status_err(&rid, &status);
        }
        apply_snapshot(session, &mut snapshot);
        return snapshot_response(&rid, session, &snapshot);
    }

    if op == RequestOp::Capture {
        if doc.len() != 4 {
            return err(
                &rid,
                "E_BAD_REQUEST",
                "capture accepts only exact target and session handles",
            );
        }
        if !backend.capture_enabled() {
            return err(&rid, "E_POLICY_DENIED", "visual disclosure was not enabled at launch");
        }
        let mut result = Json::Null;
        let status = backend.capture(session, &mut result);
        if !status.is_ok() {
            return status_err(&rid, &status);
        }
        let after = backend.revalidate(session);
        if !after.is_ok() {
            return status_err(&rid, &after);
        }
        let response = ok_response(&rid, result);
        if response.len() > MAX_RESPONSE_BYTES {
            return err(&rid, "E_RESOURCE_LIMIT", "visual response exceeds bounded transport");
        }
        return response;
    }

    if matches!(op, RequestOp::Gesture | RequestOp::PrepareInput | RequestOp::CommitInput) {
        if session.mode != "interactive_desktop" || !backend.input_enabled() {
            return err(
                &rid,
                "E_POLICY_DENIED",
                "physical input requires an explicitly enabled interactive session",
            );
        }
        let mut result = Json::Null;
        let status = backend.input_operation(session, &doc, controls, &mut result);
        if !status.is_ok() {
            return status_err_uncertain(&rid, &status);
        }
        return ok_response(&rid, result);
    }

    if session.mode == "interactive_desktop" {
        return err(
            &rid,
            "E_POLICY_DENIED",
            "interactive mutations require prepare_input and commit_input",
        );
    }
    let out = do_act(&rid, &doc, session, backend, controls);
    if !session.open {
        sessions.remove(&sid); // act invalidated the session
    }
    out
}
