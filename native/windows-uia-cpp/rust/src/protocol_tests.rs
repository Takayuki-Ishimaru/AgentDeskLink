//! Port of tests/protocol_contract_tests.cpp: the request protocol exercised
//! against a fake backend, with no desktop or input interaction.

use crate::interactive::{
    adl_uia_gesture_admission, adl_uia_gesture_plan, adl_uia_interactive_config,
    adl_uia_source_point, Gesture, GestureKind, GestureStatus, InputPoint, InputRect, InputSurface,
    SwipeBackend,
};
use crate::interactive_json::{read, wire};
use crate::json::{object, Json};
use crate::protocol::{
    apply_snapshot, broad_target_enumeration, element_fingerprint, handle_request,
    handle_request_single, is_consequential_text, is_sensitive_text, load_controls, ActionRequest,
    ApplicationResult, Backend, Broker, ControlsTable, ElemInfo, FocusProbe, Session,
    SnapshotResult, Status, TargetObservation, MAX_LINE_BYTES, MAX_RESPONSE_BYTES,
};
use std::cell::{Cell, RefCell};

const TARGET: &str = "tgt-1";
const MAX_INPUT_SURFACES: usize = 16;
const MAX_GESTURE_POINTS: usize = 64;

type RevalidateHook = Box<dyn Fn(&Fake, &mut Session) -> Status>;
type CaptureHook = Box<dyn Fn(&Fake, &mut Session, &mut Json) -> Status>;
type InputHook = Box<dyn Fn(&Fake, &mut Session, &Json, &ControlsTable, &mut Json) -> Status>;

/// Mirrors the C++ `Fake`: scripted snapshots, probes and statuses indexed by
/// call count (clamped to the last entry) plus call counters. Capability
/// methods report whether the matching hook or lifecycle flag is set, like the
/// null/non-null function pointers of the C++ backend.
struct Fake {
    snapshots: RefCell<Vec<Vec<ElemInfo>>>,
    probes: RefCell<Vec<FocusProbe>>,
    act: RefCell<Vec<Status>>,
    probe: RefCell<Vec<Status>>,
    obs: RefCell<Vec<TargetObservation>>,
    enumerate: RefCell<Status>,
    acts: RefCell<Vec<ActionRequest>>,
    app_actions: RefCell<Vec<String>>,
    app_status: RefCell<Vec<Status>>,
    app_result: RefCell<Vec<ApplicationResult>>,
    gestures: RefCell<Vec<String>>,
    n_bind: Cell<i32>,
    n_revalidate: Cell<i32>,
    n_snapshot: Cell<i32>,
    n_act: Cell<i32>,
    n_probe: Cell<i32>,
    n_close: Cell<i32>,
    n_application: Cell<i32>,
    n_enumerate: Cell<i32>,
    lifecycle: Cell<bool>,
    revalidate_hook: RefCell<Option<RevalidateHook>>,
    capture_hook: RefCell<Option<CaptureHook>>,
    input_hook: RefCell<Option<InputHook>>,
}

fn bump(counter: &Cell<i32>) -> i32 {
    let previous = counter.get();
    counter.set(previous + 1);
    previous
}

fn pick<T: Clone>(items: &[T], call: i32) -> Option<T> {
    items
        .get(usize::try_from(call).unwrap_or(0).min(items.len().saturating_sub(1)))
        .cloned()
}

impl Fake {
    fn new() -> Self {
        Self {
            snapshots: RefCell::default(),
            probes: RefCell::default(),
            act: RefCell::default(),
            probe: RefCell::default(),
            obs: RefCell::default(),
            enumerate: RefCell::new(Status::ok()),
            acts: RefCell::default(),
            app_actions: RefCell::default(),
            app_status: RefCell::default(),
            app_result: RefCell::default(),
            gestures: RefCell::default(),
            n_bind: Cell::new(0),
            n_revalidate: Cell::new(0),
            n_snapshot: Cell::new(0),
            n_act: Cell::new(0),
            n_probe: Cell::new(0),
            n_close: Cell::new(0),
            n_application: Cell::new(0),
            n_enumerate: Cell::new(0),
            lifecycle: Cell::new(false),
            revalidate_hook: RefCell::new(None),
            capture_hook: RefCell::new(None),
            input_hook: RefCell::new(None),
        }
    }

    /// Like the C++ `Reset`: counters, the act log and the lifecycle scripts
    /// (n_enumerate is deliberately not reset).
    fn reset(&self) {
        for counter in [
            &self.n_bind,
            &self.n_revalidate,
            &self.n_snapshot,
            &self.n_act,
            &self.n_probe,
            &self.n_close,
            &self.n_application,
        ] {
            counter.set(0);
        }
        self.acts.borrow_mut().clear();
        self.app_actions.borrow_mut().clear();
        self.app_status.borrow_mut().clear();
        self.app_result.borrow_mut().clear();
    }

    fn set_snapshots(&self, snapshots: Vec<Vec<ElemInfo>>) {
        *self.snapshots.borrow_mut() = snapshots;
    }

    fn set_obs(&self, obs: Vec<TargetObservation>) {
        *self.obs.borrow_mut() = obs;
    }

    fn set_probes(&self, probes: Vec<FocusProbe>) {
        *self.probes.borrow_mut() = probes;
    }

    fn enable_lifecycle(&self) {
        self.lifecycle.set(true);
    }
}

impl Backend for Fake {
    fn bind(&self, _session: &mut Session) -> Status {
        bump(&self.n_bind);
        Status::ok()
    }

    fn revalidate(&self, session: &mut Session) -> Status {
        if let Some(hook) = self.revalidate_hook.borrow().as_ref() {
            return hook(self, session);
        }
        bump(&self.n_revalidate);
        Status::ok()
    }

    fn snapshot(&self, _session: &mut Session, out: &mut SnapshotResult) -> Status {
        let call = bump(&self.n_snapshot);
        if let Some(elements) = pick(self.snapshots.borrow().as_slice(), call) {
            out.elements = elements;
        }
        Status::ok()
    }

    fn act(&self, _session: &mut Session, request: &ActionRequest, detail: &mut String) -> Status {
        let call = bump(&self.n_act);
        self.acts.borrow_mut().push(request.clone());
        *detail = "done".to_owned();
        pick(self.act.borrow().as_slice(), call).unwrap_or_else(Status::ok)
    }

    fn probe(&self, _session: &mut Session, out: &mut FocusProbe) -> Status {
        let call = bump(&self.n_probe);
        *out = FocusProbe {
            foreground: 100,
            focus_identity: "human".to_owned(),
            ..FocusProbe::default()
        };
        if let Some(probe) = pick(self.probes.borrow().as_slice(), call) {
            *out = probe;
        }
        pick(self.probe.borrow().as_slice(), call).unwrap_or_else(Status::ok)
    }

    fn close(&self, _session: &mut Session) {
        bump(&self.n_close);
    }

    fn enumerate_targets(&self, out: &mut Vec<TargetObservation>, app_id: &mut String) -> Status {
        bump(&self.n_enumerate);
        *out = self.obs.borrow().clone();
        *app_id = "fixture".to_owned();
        self.enumerate.borrow().clone()
    }

    fn discover(&self, available: &mut bool, app_id: &mut String) -> Status {
        *available = true;
        *app_id = "fixture".to_owned();
        Status::ok()
    }

    fn input_enabled(&self) -> bool {
        self.input_hook.borrow().is_some()
    }

    fn input_operation(
        &self,
        session: &mut Session,
        request: &Json,
        controls: &ControlsTable,
        out: &mut Json,
    ) -> Status {
        match self.input_hook.borrow().as_ref() {
            Some(hook) => hook(self, session, request, controls, out),
            None => Status::fail("E_POLICY_DENIED", "interactive physical input is unavailable"),
        }
    }

    fn gesture_backends(&self) -> Vec<String> {
        self.gestures.borrow().clone()
    }

    fn capture_enabled(&self) -> bool {
        self.capture_hook.borrow().is_some()
    }

    fn capture(&self, session: &mut Session, out: &mut Json) -> Status {
        match self.capture_hook.borrow().as_ref() {
            Some(hook) => hook(self, session, out),
            None => Status::fail("E_POLICY_DENIED", "visual disclosure was not enabled at launch"),
        }
    }

    fn application_enabled(&self) -> bool {
        self.lifecycle.get()
    }

    fn application(&self, action: &str, out: &mut ApplicationResult) -> Status {
        bump(&self.n_application);
        self.app_actions.borrow_mut().push(action.to_owned());
        let call = i32::try_from(self.app_actions.borrow().len() - 1).unwrap_or(0);
        if let Some(result) = pick(self.app_result.borrow().as_slice(), call) {
            *out = result;
        }
        pick(self.app_status.borrow().as_slice(), call).unwrap_or_else(Status::ok)
    }
}

// ---------------------------------------------------------------- helpers

fn elem_v(automation_id: &str, role: &str, name: &str, value: &str) -> ElemInfo {
    ElemInfo {
        identity: format!("idn-{automation_id}"),
        automation_id: automation_id.to_owned(),
        role: role.to_owned(),
        name: name.to_owned(),
        value: value.to_owned(),
        enabled: true,
        ..ElemInfo::default()
    }
}

fn elem(automation_id: &str, role: &str, name: &str) -> ElemInfo {
    elem_v(automation_id, role, name, "")
}

fn find_button() -> ElemInfo {
    elem("FindButton", "button", "Find")
}

fn with_identity(mut element: ElemInfo, identity: &str) -> ElemInfo {
    element.identity = identity.to_owned();
    element
}

fn controls() -> ControlsTable {
    let entry = |role: &str, action: &str| {
        object([
            ("role", role.into()),
            ("allowed", Json::Array(vec![action.into()])),
        ])
    };
    let doc = object([
        ("FindButton", entry("button", "click")),
        ("NameEdit", entry("edit", "fill")),
        ("ListPane", entry("pane", "scroll")),
        ("AgreeBox", entry("checkbox", "check")),
        ("ApiKeyInput", entry("edit", "fill")),
    ]);
    let mut table = ControlsTable::default();
    load_controls(&doc, &mut table).expect("fixture controls table rejected");
    table
}

fn tier(mode: &str) -> ControlsTable {
    ControlsTable {
        operation_mode: mode.to_owned(),
        ..ControlsTable::default()
    }
}

fn session() -> Session {
    Session {
        target_id: TARGET.to_owned(),
        ..Session::default()
    }
}

fn parse(text: &str) -> Json {
    Json::parse(text).unwrap_or_else(|()| {
        panic!("response not JSON: {}", text.chars().take(200).collect::<String>())
    })
}

fn jget<'a>(json: &'a Json, key: &str) -> &'a Json {
    json.get(key).unwrap_or_else(|| panic!("missing member {key} in {}", json.dump()))
}

fn jat(json: &Json, index: usize) -> &Json {
    json.array_get(index)
        .unwrap_or_else(|| panic!("missing element {index} in {}", json.dump()))
}

fn jstr(json: &Json) -> &str {
    json.as_str().unwrap_or_else(|| panic!("not a string: {}", json.dump()))
}

fn result_of(response: &str) -> Json {
    jget(&parse(response), "result").clone()
}

fn code(response: &str) -> String {
    let json = parse(response);
    if json.get("ok").and_then(Json::as_bool) == Some(true) {
        return "OK".to_owned();
    }
    json.get("error")
        .and_then(|error| error.get("code"))
        .and_then(Json::as_str)
        .unwrap_or("<none>")
        .to_owned()
}

fn may_exec(response: &str) -> bool {
    let json = parse(response);
    json.get("ok").and_then(Json::as_bool) != Some(true)
        && jget(&json, "error")
            .get("may_have_executed")
            .and_then(Json::as_bool)
            == Some(true)
}

fn rev(response: &str) -> i64 {
    parse(response)
        .get("result")
        .and_then(|result| result.get("revision"))
        .and_then(Json::as_i64_wrapping)
        .unwrap_or(-1)
}

fn sid_of(response: &str) -> String {
    parse(response)
        .get("result")
        .and_then(|result| result.get("session_id"))
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_owned()
}

fn strs(items: &[&str]) -> Json {
    Json::Array(items.iter().map(|item| Json::from(*item)).collect())
}

fn open_req() -> String {
    object([
        ("op", "open".into()),
        ("request_id", "ro".into()),
        ("mode", "background_semantic".into()),
        ("target_id", TARGET.into()),
    ])
    .dump()
}

fn snap_req(sid: &str) -> String {
    snap_on(TARGET, sid)
}

fn act_req(sid: &str, element: &str, revision: i64, extra: Json) -> String {
    act_with(TARGET, sid, element, revision, extra)
}

fn act_with(target: &str, sid: &str, element: &str, revision: i64, extra: Json) -> String {
    let mut json = object([
        ("op", "act".into()),
        ("request_id", "ra".into()),
        ("target_id", target.into()),
        ("session_id", sid.into()),
        ("element_id", element.into()),
        ("expected_revision", revision.into()),
    ]);
    if let Json::Object(members) = extra {
        for (key, value) in members {
            json.set(&key, value);
        }
    }
    json.dump()
}

fn click() -> Json {
    object([("action", "click".into())])
}

fn h1(line: &str, s: &mut Session, f: &Fake, c: &ControlsTable, sd: &mut bool) -> String {
    handle_request_single(line, s, f, c, sd)
}

fn h2(line: &str, br: &mut Broker, f: &Fake, c: &ControlsTable, sd: &mut bool) -> String {
    handle_request(line, br, f, c, sd)
}

/// Open a v1 session and take the first snapshot so element ids exist.
fn open_and_snap(f: &Fake, s: &mut Session, c: &ControlsTable, tree: Vec<ElemInfo>) -> String {
    f.set_snapshots(vec![tree]);
    let mut sd = false;
    let sid = sid_of(&h1(&open_req(), s, f, c, &mut sd));
    if sid.is_empty() {
        return sid;
    }
    h1(&snap_req(&sid), s, f, c, &mut sd);
    sid
}

fn first_id(s: &Session) -> String {
    s.elements[0].id.clone()
}

// -------------------------------------------------- v2 broker helpers

fn obs_l(key: u64, start: u64, token: &str, label: &str) -> TargetObservation {
    TargetObservation {
        window_key: key,
        process_start: start,
        root_token: token.to_owned(),
        label: label.to_owned(),
        x: 10,
        y: 20,
        width: 300,
        height: 200,
        display_ids: vec!["d-1".to_owned()],
        minimized: false,
    }
}

fn obs(key: u64, start: u64, token: &str) -> TargetObservation {
    obs_l(key, start, token, "ADL Fixture")
}

fn disc_req() -> String {
    object([("op", "discover".into()), ("request_id", "rd".into())]).dump()
}

fn ids(response: &str) -> Vec<String> {
    let json = parse(response);
    if json.get("ok").and_then(Json::as_bool) != Some(true) {
        return Vec::new();
    }
    let targets = jget(jget(&json, "result"), "targets");
    (0..targets.len())
        .map(|index| jstr(jget(jat(targets, index), "target_id")).to_owned())
        .collect()
}

fn discover(br: &mut Broker, f: &Fake, c: &ControlsTable, sd: &mut bool) -> String {
    h2(&disc_req(), br, f, c, sd)
}

fn open_on(br: &mut Broker, f: &Fake, c: &ControlsTable, target: &str, sd: &mut bool) -> String {
    let line = object([
        ("op", "open".into()),
        ("request_id", "ro".into()),
        ("mode", "background_semantic".into()),
        ("target_id", target.into()),
    ])
    .dump();
    sid_of(&h2(&line, br, f, c, sd))
}

fn snap_on(target: &str, sid: &str) -> String {
    object([
        ("op", "snapshot".into()),
        ("request_id", "rs".into()),
        ("target_id", target.into()),
        ("session_id", sid.into()),
    ])
    .dump()
}

fn close_on(target: &str, sid: &str) -> String {
    object([
        ("op", "close".into()),
        ("request_id", "rc".into()),
        ("target_id", target.into()),
        ("session_id", sid.into()),
    ])
    .dump()
}

fn act_on(target: &str, sid: &str, element: &str, revision: i64) -> String {
    act_with(target, sid, element, revision, click())
}

fn open_mode(target: &str, mode: &str) -> String {
    object([
        ("op", "open".into()),
        ("request_id", "x".into()),
        ("mode", mode.into()),
        ("target_id", target.into()),
    ])
    .dump()
}

fn make_broker(f: &Fake, br: &mut Broker, c: &ControlsTable, sd: &mut bool) {
    f.set_obs(vec![obs(0x100, 1000, "r-a"), obs(0x200, 1000, "r-b")]);
    discover(br, f, c, sd);
}

// ------------------------------------------------ lifecycle helpers

fn app_req(action: &str) -> String {
    object([
        ("op", "application".into()),
        ("request_id", "ra".into()),
        ("action", action.into()),
    ])
    .dump()
}

fn app_req_with(field: &str, value: Json) -> String {
    let mut json = object([
        ("op", "application".into()),
        ("request_id", "ra".into()),
        ("action", "status".into()),
    ]);
    json.set(field, value);
    json.dump()
}

/// The three lifecycle facts as "running,managed,changed".
fn flags(response: &str) -> String {
    let json = parse(response);
    if json.get("ok").and_then(Json::as_bool) != Some(true) {
        return "error".to_owned();
    }
    let result = jget(&json, "result");
    let bit = |key: &str| if jget(result, key).as_bool() == Some(true) { "1" } else { "0" };
    format!("{},{},{}", bit("running"), bit("managed"), bit("changed"))
}

fn app_result(running: bool, managed: bool, changed: bool) -> ApplicationResult {
    ApplicationResult {
        running,
        managed,
        changed,
    }
}

// ------------------------------------------------------------- v1 tests

#[test]
fn strict_isolated_denied_before_bind() {
    let f = Fake::new();
    let mut s = session();
    let c = controls();
    let mut sd = false;
    let line = object([
        ("op", "open".into()),
        ("request_id", "r".into()),
        ("mode", "strict_isolated".into()),
        ("target_id", TARGET.into()),
    ])
    .dump();
    let r = h1(&line, &mut s, &f, &c, &mut sd);
    assert_eq!(code(&r), "E_INTERFERENCE_RISK");
    assert_eq!(f.n_bind.get(), 0);
    assert!(!s.open);
}

#[test]
fn wrong_target_or_session_no_side_effects() {
    let f = Fake::new();
    let mut s = session();
    let c = controls();
    let mut sd = false;
    let line = object([
        ("op", "open".into()),
        ("request_id", "r".into()),
        ("mode", "background_semantic".into()),
        ("target_id", "other".into()),
    ])
    .dump();
    assert_eq!(code(&h1(&line, &mut s, &f, &c, &mut sd)), "E_TARGET_MISMATCH");
    assert_eq!(f.n_bind.get(), 0);
    let sid = open_and_snap(&f, &mut s, &c, vec![find_button()]);
    assert!(!sid.is_empty());
    f.reset();
    let wrong_target = object([
        ("op", "snapshot".into()),
        ("request_id", "r".into()),
        ("target_id", "other".into()),
        ("session_id", sid.as_str().into()),
    ])
    .dump();
    assert_eq!(code(&h1(&wrong_target, &mut s, &f, &c, &mut sd)), "E_TARGET_MISMATCH");
    let wrong_session = object([
        ("op", "snapshot".into()),
        ("request_id", "r".into()),
        ("target_id", TARGET.into()),
        ("session_id", "s-nope".into()),
    ])
    .dump();
    assert_eq!(code(&h1(&wrong_session, &mut s, &f, &c, &mut sd)), "E_TARGET_MISMATCH");
    assert_eq!(
        code(&h1(&act_req("s-nope", "e-x", 1, click()), &mut s, &f, &c, &mut sd)),
        "E_TARGET_MISMATCH"
    );
    assert_eq!(
        f.n_revalidate.get() + f.n_snapshot.get() + f.n_act.get() + f.n_close.get(),
        0
    );
}

#[test]
fn fill_check_direction_nul_rejected_before_backend() {
    let f = Fake::new();
    let mut s = session();
    let c = controls();
    let mut sd = false;
    let sid = open_and_snap(
        &f,
        &mut s,
        &c,
        vec![elem("NameEdit", "edit", "Find"), find_button()],
    );
    let element = first_id(&s);
    let revision = s.revision;
    f.reset();
    let cases: Vec<(&str, Json)> = vec![
        ("fill_no_value", object([("action", "fill".into())])),
        (
            "fill_nul",
            object([("action", "fill".into()), ("value", Json::Str("a\0b".to_owned()))]),
        ),
        (
            "fill_too_long",
            object([("action", "fill".into()), ("value", "x".repeat(4097).into())]),
        ),
        ("check_no_checked", object([("action", "check".into())])),
        ("scroll_no_dir", object([("action", "scroll".into())])),
        (
            "scroll_bad_dir",
            object([("action", "scroll".into()), ("direction", "sideways".into())]),
        ),
        ("bad_action", object([("action", "explode".into())])),
        (
            "value_on_click",
            object([("action", "click".into()), ("value", "x".into())]),
        ),
        (
            "checked_on_click",
            object([("action", "click".into()), ("checked", true.into())]),
        ),
        (
            "dir_on_click",
            object([("action", "click".into()), ("direction", "up".into())]),
        ),
    ];
    for (name, extra) in cases {
        let r = h1(&act_req(&sid, &element, revision, extra), &mut s, &f, &c, &mut sd);
        assert_eq!(code(&r), "E_BAD_REQUEST", "{name}");
        assert!(!r.contains("may_have_executed"), "{name}");
    }
    assert_eq!(f.n_act.get() + f.n_probe.get(), 0);
}

#[test]
fn policy_denials_before_act() {
    struct Case {
        name: &'static str,
        automation_id: &'static str,
        role: &'static str,
        label: &'static str,
        action: &'static str,
        sensitive: bool,
        password: bool,
        enabled: bool,
        value: Option<&'static str>,
        want: &'static str,
    }
    let case = |name, automation_id, role, label, action, sensitive, password, enabled, value, want| Case {
        name,
        automation_id,
        role,
        label,
        action,
        sensitive,
        password,
        enabled,
        value,
        want,
    };
    let cases = [
        case("unlisted_control", "MysteryButton", "button", "Find", "click", false, false, true, None, "E_NOT_ALLOWED"),
        case("unlisted_action", "FindButton", "button", "Find", "fill", false, false, true, Some("x"), "E_NOT_ALLOWED"),
        case("wrong_role", "FindButton", "edit", "Find", "click", false, false, true, None, "E_CONTROL_TYPE_MISMATCH"),
        case("sensitive", "ApiKeyInput", "edit", "API Key", "fill", true, false, true, Some("x"), "E_CONTROL_BLOCKED"),
        case("blocked_name", "FindButton", "button", "Submit Form", "click", false, false, true, None, "E_CONTROL_BLOCKED"),
        case("password", "NameEdit", "edit", "Name", "fill", false, true, true, Some("x"), "E_CONTROL_BLOCKED"),
        case("disabled", "FindButton", "button", "Find", "click", false, false, false, None, "E_NOT_ENABLED"),
    ];
    for k in cases {
        let f = Fake::new();
        let mut s = session();
        let c = controls();
        let mut sd = false;
        let mut e = elem(k.automation_id, k.role, k.label);
        e.sensitive = k.sensitive;
        e.is_password = k.password;
        e.enabled = k.enabled;
        let sid = open_and_snap(&f, &mut s, &c, vec![e]);
        let element = first_id(&s);
        f.reset();
        let mut extra = object([("action", k.action.into())]);
        if let Some(value) = k.value {
            extra.set("value", value);
        }
        let r = h1(&act_req(&sid, &element, s.revision, extra), &mut s, &f, &c, &mut sd);
        assert_eq!(code(&r), k.want, "{}", k.name);
        assert_eq!(f.n_act.get() + f.n_probe.get() + f.n_close.get(), 0, "{}", k.name);
        assert!(s.open, "{}", k.name);
    }
}

#[test]
fn snapshot_suppresses_secret_name_and_value() {
    let f = Fake::new();
    let mut s = session();
    let c = controls();
    let api = elem_v("ApiKeyInput", "edit", "API Key", "sk-live-SECRETVALUE");
    let mut pw = elem_v("PasswordBox", "edit", "Password", "hunter2-SECRETVALUE");
    pw.is_password = true;
    let sid = open_and_snap(&f, &mut s, &c, vec![api, pw, find_button()]);
    let mut sd = false;
    let r = h1(&snap_req(&sid), &mut s, &f, &c, &mut sd);
    assert_eq!(code(&r), "OK");
    for secret in ["SECRETVALUE", "hunter2", "sk-live", "ApiKeyInput", "idn-"] {
        assert!(!r.contains(secret), "{secret} leaked: {r}");
    }
    assert!(r.contains("[redacted]"));
    let elements = result_of(&r);
    let elements = jget(&elements, "elements");
    assert_eq!(elements.len(), 3);
    assert_eq!(jstr(jget(jat(elements, 0), "name")), "[redacted]");
    assert_eq!(jstr(jget(jat(elements, 0), "value")), "");
    assert_eq!(jget(jat(elements, 0), "sensitive").as_bool(), Some(true));
    assert_eq!(jstr(jget(jat(elements, 1), "value")), "");
}

#[test]
fn revision_stable_until_tree_changes() {
    let f = Fake::new();
    let mut s = session();
    let c = controls();
    let sid = open_and_snap(&f, &mut s, &c, vec![find_button()]);
    let mut sd = false;
    let r1 = rev(&h1(&snap_req(&sid), &mut s, &f, &c, &mut sd));
    let r2 = rev(&h1(&snap_req(&sid), &mut s, &f, &c, &mut sd));
    assert_eq!(r1, 1);
    assert_eq!(r2, 1);
    f.set_snapshots(vec![vec![elem("FindButton", "button", "Renamed")]]);
    assert_eq!(rev(&h1(&snap_req(&sid), &mut s, &f, &c, &mut sd)), 2);
}

#[test]
fn external_change_before_act_rejects_stale_before_dispatch() {
    let f = Fake::new();
    let mut s = session();
    let c = controls();
    let sid = open_and_snap(&f, &mut s, &c, vec![find_button()]);
    let mut sd = false;
    let element = first_id(&s);
    let revision = s.revision;
    f.set_snapshots(vec![vec![elem("FindButton", "button", "Renamed")]]); // UI changed externally
    f.reset();
    let r = h1(&act_req(&sid, &element, revision, click()), &mut s, &f, &c, &mut sd);
    assert_eq!(code(&r), "E_STALE_REVISION");
    assert_eq!(f.n_act.get() + f.n_probe.get() + f.n_close.get(), 0);
    assert!(s.open);
}

#[test]
fn separator_names_cannot_collide_signature() {
    let f = Fake::new();
    let mut s = session();
    let c = controls();
    let mut sd = false;
    let sep = "a],\"b\") , \"c";
    let p = elem_v("FindButton", "button", sep, "v1");
    let q = with_identity(elem_v("FindButton", "button", "x", "y\"],\n[\"z"), "idn-q");
    f.set_snapshots(vec![vec![p.clone(), q.clone()]]);
    let sid = sid_of(&h1(&open_req(), &mut s, &f, &c, &mut sd));
    let r1 = rev(&h1(&snap_req(&sid), &mut s, &f, &c, &mut sd));
    f.set_snapshots(vec![vec![q, p]]); // swapped: same multiset of fields, different tree
    let r2 = rev(&h1(&snap_req(&sid), &mut s, &f, &c, &mut sd));
    assert!(r2 > r1);
    f.set_snapshots(vec![vec![elem("FindButton", "button", sep)]]); // one element, separator text
    let r3 = rev(&h1(&snap_req(&sid), &mut s, &f, &c, &mut sd));
    assert!(r3 > r2);
    f.set_snapshots(vec![vec![
        elem("FindButton", "button", "a],\n[b"),
        elem("FindButton", "button", "c"),
    ]]);
    let r4 = rev(&h1(&snap_req(&sid), &mut s, &f, &c, &mut sd));
    assert!(r4 > r3);
    let r5 = rev(&h1(&snap_req(&sid), &mut s, &f, &c, &mut sd)); // unchanged again
    assert_eq!(r5, r4);
}

#[test]
fn successful_fill_and_click_delegate_exactly_once() {
    let f = Fake::new();
    let mut s = session();
    let c = controls();
    let mut sd = false;
    let sid = open_and_snap(
        &f,
        &mut s,
        &c,
        vec![elem("NameEdit", "edit", "Name"), find_button()],
    );
    let edit = s.elements[0].id.clone();
    let button = s.elements[1].id.clone();
    let revision = s.revision;
    f.reset();
    let fill = object([("action", "fill".into()), ("value", "hello".into())]);
    let r = h1(&act_req(&sid, &edit, revision, fill), &mut s, &f, &c, &mut sd);
    assert_eq!(code(&r), "OK");
    assert_eq!(f.n_act.get(), 1);
    assert!(f.n_probe.get() >= 2);
    {
        let acts = f.acts.borrow();
        assert_eq!(acts[0].action, "fill");
        assert_eq!(acts[0].value, "hello");
        assert_eq!(acts[0].identity, "idn-NameEdit");
        assert_eq!(acts[0].automation_id, "NameEdit");
        assert_eq!(acts[0].expected_role, "edit");
        assert_eq!(acts[0].element_id, edit);
    }
    assert!(r.contains("\"applied\":true"));
    assert!(r.contains("done"));
    let r = h1(&act_req(&sid, &button, revision, click()), &mut s, &f, &c, &mut sd);
    assert_eq!(code(&r), "OK");
    assert_eq!(f.n_act.get(), 2);
    assert_eq!(f.acts.borrow()[1].action, "click");
    assert!(s.open);
    assert!(!s.invalidated);
}

#[test]
fn delayed_post_probe_change_invalidates_with_uncertainty() {
    let f = Fake::new();
    let c = controls();
    let mut s = session();
    let mut shutdown = false;
    f.set_snapshots(vec![vec![elem("NameEdit", "edit", "Reference")]]);
    let a = FocusProbe {
        foreground: 100,
        focus_identity: "human".to_owned(),
        ..FocusProbe::default()
    };
    let changed = FocusProbe {
        cursor_x: 3,
        ..a.clone()
    };
    f.set_probes(vec![a.clone(), a, changed]);
    h1(&open_req(), &mut s, &f, &c, &mut shutdown);
    let sid = s.session_id.clone();
    let snapshot = h1(&snap_req(&sid), &mut s, &f, &c, &mut shutdown);
    let parsed = result_of(&snapshot);
    let element = jstr(jget(jat(jget(&parsed, "elements"), 0), "id")).to_owned();
    let request = object([
        ("op", "act".into()),
        ("request_id", "delayed".into()),
        ("target_id", s.target_id.as_str().into()),
        ("session_id", s.session_id.as_str().into()),
        ("element_id", element.into()),
        ("action", "fill".into()),
        ("value", "TEST".into()),
        ("expected_revision", jget(&parsed, "revision").clone()),
    ]);
    let result = h1(&request.dump(), &mut s, &f, &c, &mut shutdown);
    assert_eq!(code(&result), "E_FOCUS_CHANGED");
    assert!(may_exec(&result));
    assert_eq!(f.n_act.get(), 1);
    assert!(s.invalidated);
    assert!(f.n_probe.get() >= 3);
}

#[test]
fn post_probe_change_invalidates_with_uncertainty() {
    let f = Fake::new();
    let mut s = session();
    let c = controls();
    let mut sd = false;
    let sid = open_and_snap(&f, &mut s, &c, vec![find_button()]);
    let element = first_id(&s);
    let a = FocusProbe {
        foreground: 100,
        focus_identity: "idn-FindButton".to_owned(),
        cursor_x: 5,
        cursor_y: 5,
        input_sequence: 0,
    };
    let b2 = FocusProbe {
        cursor_x: 999, // cursor moved during the action
        ..a.clone()
    };
    f.set_probes(vec![a, b2]);
    f.reset();
    let r = h1(&act_req(&sid, &element, s.revision, click()), &mut s, &f, &c, &mut sd);
    assert_eq!(code(&r), "E_FOCUS_CHANGED");
    assert!(may_exec(&r));
    assert!(s.invalidated);
    assert!(!s.open);
    assert_eq!(f.n_close.get(), 1);
    assert_eq!(code(&h1(&snap_req(&sid), &mut s, &f, &c, &mut sd)), "E_NO_SESSION");
}

fn probe_with(foreground: u64, focus: &str, cursor_x: i64, input_sequence: u64) -> FocusProbe {
    FocusProbe {
        foreground,
        focus_identity: focus.to_owned(),
        cursor_x,
        cursor_y: 0,
        input_sequence,
    }
}

/// Opens a one-button v1 session, scripts the probes and runs one click.
fn click_with_probes(probes: Vec<FocusProbe>) -> (Fake, Session, String) {
    let f = Fake::new();
    let mut s = session();
    let c = controls();
    let mut sd = false;
    let sid = open_and_snap(&f, &mut s, &c, vec![find_button()]);
    let element = first_id(&s);
    f.set_probes(probes);
    f.reset();
    let r = h1(&act_req(&sid, &element, s.revision, click()), &mut s, &f, &c, &mut sd);
    (f, s, r)
}

#[test]
fn physical_human_focus_and_cursor_change_during_action_is_allowed() {
    let before = probe_with(100, "old-focus", 5, 10);
    let human = probe_with(200, "new-focus", 60, 11);
    let (f, s, r) = click_with_probes(vec![before, human]);
    assert_eq!(code(&r), "OK");
    assert!(s.open);
    assert!(!s.invalidated);
    assert_eq!(f.n_act.get(), 1);
    assert!(f.n_revalidate.get() >= 2);
}

#[test]
fn delayed_human_focus_change_during_100ms_guard_is_allowed() {
    let before = probe_with(100, "old-focus", 0, 20);
    let human = probe_with(200, "new-focus", 0, 21);
    let (f, s, r) = click_with_probes(vec![before.clone(), before, human]);
    assert_eq!(code(&r), "OK");
    assert!(s.open);
    assert!(!s.invalidated);
    assert!(f.n_probe.get() >= 3);
    assert!(f.n_revalidate.get() >= 2);
}

#[test]
fn physical_input_without_immediate_state_change_remains_attributable() {
    let before = probe_with(100, "old-focus", 0, 3);
    let input = probe_with(100, "old-focus", 0, 4);
    let focus = probe_with(100, "new-focus", 0, 4);
    let (f, s, r) = click_with_probes(vec![before, input, focus]);
    assert_eq!(code(&r), "OK");
    assert!(s.open);
    assert!(!s.invalidated);
    assert!(f.n_probe.get() >= 3);
}

#[test]
fn cursor_then_delayed_foreground_and_focus_share_one_physical_input() {
    let before = probe_with(100, "old-focus", 5, 8);
    let cursor = probe_with(100, "old-focus", 50, 9);
    let focus = probe_with(200, "new-focus", 50, 9);
    let (f, s, r) = click_with_probes(vec![before, cursor, focus]);
    assert_eq!(code(&r), "OK");
    assert!(s.open);
    assert!(!s.invalidated);
    assert!(f.n_probe.get() >= 3);
    assert!(f.n_revalidate.get() >= 3);
}

#[test]
fn second_focus_change_of_same_category_needs_new_physical_input() {
    let before = probe_with(100, "old-focus", 0, 12);
    let first = probe_with(100, "first-focus", 0, 13);
    let second = probe_with(100, "second-focus", 0, 13);
    let (f, s, r) = click_with_probes(vec![before, first, second]);
    assert_eq!(code(&r), "E_FOCUS_CHANGED");
    assert!(may_exec(&r));
    assert!(s.invalidated);
    assert!(!s.open);
    assert_eq!(f.n_close.get(), 1);
}

#[test]
fn input_already_present_before_action_cannot_be_reused() {
    let before = probe_with(100, "old-focus", 0, 21);
    let changed = probe_with(100, "new-focus", 0, 21);
    let (f, s, r) = click_with_probes(vec![before, changed]);
    assert_eq!(code(&r), "E_FOCUS_CHANGED");
    assert!(may_exec(&r));
    assert!(s.invalidated);
    assert!(!s.open);
    assert_eq!(f.n_close.get(), 1);
}

#[test]
fn later_provider_focus_change_is_not_masked_by_prior_human_input() {
    let before = probe_with(100, "old-focus", 0, 4);
    let human = probe_with(200, "human-focus", 0, 5);
    let provider = probe_with(200, "provider-focus", 0, 5);
    let (f, s, r) = click_with_probes(vec![before, human, provider]);
    assert_eq!(code(&r), "E_FOCUS_CHANGED");
    assert!(s.invalidated);
    assert!(!s.open);
    assert_eq!(f.n_close.get(), 1);
}

#[test]
fn human_focus_change_closes_session_if_original_target_no_longer_valid() {
    let f = Fake::new();
    let mut s = session();
    let c = controls();
    let mut shutdown = false;
    let sid = open_and_snap(&f, &mut s, &c, vec![find_button()]);
    let element = first_id(&s);
    let before = probe_with(100, "old-focus", 0, 0);
    let human = probe_with(200, "human-focus", 0, 1);
    f.set_probes(vec![before, human]);
    f.reset();
    *f.revalidate_hook.borrow_mut() = Some(Box::new(|fake: &Fake, _session: &mut Session| {
        bump(&fake.n_revalidate);
        if fake.n_revalidate.get() == 1 {
            Status::ok()
        } else {
            Status::fail("E_TARGET_NOT_FOUND", "original target closed")
        }
    }));
    let r = h1(&act_req(&sid, &element, s.revision, click()), &mut s, &f, &c, &mut shutdown);
    assert_eq!(code(&r), "E_FOCUS_CHANGED");
    assert!(may_exec(&r));
    assert!(s.invalidated);
    assert!(!s.open);
    assert_eq!(f.n_close.get(), 1);
}

#[test]
fn failed_action_may_have_executed_invalidates() {
    {
        // may_have_executed=true: invalidate + close + uncertainty flag
        let f = Fake::new();
        let mut s = session();
        let c = controls();
        let mut sd = false;
        let sid = open_and_snap(&f, &mut s, &c, vec![find_button()]);
        let element = first_id(&s);
        *f.act.borrow_mut() = vec![Status::fail_uncertain("E_BACKEND", "provider error", true)];
        f.reset();
        let r = h1(&act_req(&sid, &element, s.revision, click()), &mut s, &f, &c, &mut sd);
        assert_eq!(code(&r), "E_BACKEND");
        assert!(may_exec(&r));
        assert!(s.invalidated);
        assert!(!s.open);
        assert_eq!(f.n_close.get(), 1);
        assert_eq!(code(&h1(&snap_req(&sid), &mut s, &f, &c, &mut sd)), "E_NO_SESSION");
    }
    {
        // may_have_executed=false: error surfaces, session stays usable
        let f = Fake::new();
        let mut s = session();
        let c = controls();
        let mut sd = false;
        let sid = open_and_snap(&f, &mut s, &c, vec![find_button()]);
        let element = first_id(&s);
        *f.act.borrow_mut() = vec![Status::fail_uncertain("E_BACKEND", "provider refused", false)];
        f.reset();
        let r = h1(&act_req(&sid, &element, s.revision, click()), &mut s, &f, &c, &mut sd);
        assert_eq!(code(&r), "E_BACKEND");
        assert!(!r.contains("may_have_executed"));
        assert!(!s.invalidated);
        assert!(s.open);
        assert_eq!(f.n_close.get(), 0);
    }
    {
        // post-probe itself fails: invalidate with uncertainty
        let f = Fake::new();
        let mut s = session();
        let c = controls();
        let mut sd = false;
        let sid = open_and_snap(&f, &mut s, &c, vec![find_button()]);
        let element = first_id(&s);
        *f.probe.borrow_mut() = vec![Status::ok(), Status::fail("E_PROBE", "probe unavailable")];
        f.reset();
        let r = h1(&act_req(&sid, &element, s.revision, click()), &mut s, &f, &c, &mut sd);
        assert_eq!(code(&r), "E_PROBE");
        assert!(may_exec(&r));
        assert!(s.invalidated);
        assert!(!s.open);
    }
}

#[test]
fn snapshot_output_bounded_to_64kib_with_flag() {
    let f = Fake::new();
    let mut s = session();
    let c = controls();
    let mut sd = false;
    let big: Vec<ElemInfo> = (0..300)
        .map(|i| {
            let letter = char::from(b'a' + (i % 26) as u8);
            let mut e = elem("FindButton", "button", &letter.to_string().repeat(600));
            e.identity = format!("idn-{i}");
            e
        })
        .collect();
    f.set_snapshots(vec![big]);
    let sid = sid_of(&h1(&open_req(), &mut s, &f, &c, &mut sd));
    let r = h1(&snap_req(&sid), &mut s, &f, &c, &mut sd);
    assert_eq!(code(&r), "OK");
    assert!(r.len() <= MAX_LINE_BYTES);
    let result = result_of(&r);
    assert_eq!(jget(&result, "truncated").as_bool(), Some(true));
    assert!(jget(&result, "elements").len() < 300);
}

#[test]
fn close_cleans_up_and_expired_session_denies() {
    let f = Fake::new();
    let mut s = session();
    let c = controls();
    let mut sd = false;
    let sid = open_and_snap(&f, &mut s, &c, vec![find_button()]);
    f.reset();
    let close = object([
        ("op", "close".into()),
        ("request_id", "rc".into()),
        ("target_id", TARGET.into()),
        ("session_id", sid.as_str().into()),
    ])
    .dump();
    let r = h1(&close, &mut s, &f, &c, &mut sd);
    assert_eq!(code(&r), "OK");
    assert_eq!(f.n_close.get(), 1);
    assert!(sd);
    assert!(!s.open);
    assert_eq!(code(&h1(&snap_req(&sid), &mut s, &f, &c, &mut sd)), "E_NO_SESSION");
    assert_eq!(
        code(&h1(&act_req(&sid, "e-x", 1, click()), &mut s, &f, &c, &mut sd)),
        "E_NO_SESSION"
    );
    // An expired (invalidated) but still-open session denies every op.
    let f2 = Fake::new();
    let mut s2 = session();
    let mut sd2 = false;
    let sid2 = open_and_snap(&f2, &mut s2, &c, vec![find_button()]);
    f2.reset();
    s2.invalidated = true; // focus loss detected out of band; session not yet closed
    assert_eq!(code(&h1(&snap_req(&sid2), &mut s2, &f2, &c, &mut sd2)), "E_SESSION_INVALID");
    assert_eq!(
        code(&h1(&act_req(&sid2, "e-x", 1, click()), &mut s2, &f2, &c, &mut sd2)),
        "E_SESSION_INVALID"
    );
    assert_eq!(f2.n_act.get() + f2.n_snapshot.get(), 0);
}

// -------------------------------------------- snapshot revision tests

#[test]
fn exact_delimiter_collision() {
    let a = elem_v("NameEdit", "edit", "a|b", "c");
    let mut b = a.clone();
    b.name = "a".to_owned();
    b.value = "b|c".to_owned();
    assert_ne!(element_fingerprint(&a), element_fingerprint(&b));
    let mut session = Session::default();
    let mut first = SnapshotResult {
        elements: vec![a],
        truncated: false,
    };
    apply_snapshot(&mut session, &mut first);
    let revision = session.revision;
    let mut second = SnapshotResult {
        elements: vec![b],
        truncated: false,
    };
    apply_snapshot(&mut session, &mut second);
    assert!(session.revision > revision);
}

#[test]
fn secret_change_updates_private_revision() {
    let f = Fake::new();
    let mut s = session();
    let c = controls();
    let mut shutdown = false;
    let mut secret = elem_v("ApiKeyInput", "edit", "Account", "PRIVATE_VALUE_A");
    let button = elem("FindButton", "button", "Find");
    let sid = open_and_snap(&f, &mut s, &c, vec![secret.clone(), button.clone()]);
    let revision = s.revision;
    let id = s.elements[1].id.clone();
    secret.value = "PRIVATE_VALUE_B".to_owned();
    f.set_snapshots(vec![vec![secret, button]]);
    f.reset();
    let response = h1(&act_req(&sid, &id, revision, click()), &mut s, &f, &c, &mut shutdown);
    assert_eq!(code(&response), "E_STALE_REVISION");
    assert_eq!(f.n_act.get(), 0);
    let response = h1(&snap_req(&sid), &mut s, &f, &c, &mut shutdown);
    assert!(!response.contains("PRIVATE_VALUE"));
    assert!(response.contains("[redacted]"));
}

#[test]
fn snapshot_utf8_boundary_and_private_tail() {
    let mut session = Session::default();
    let prefix = "a".repeat(511);
    let item = elem("NameEdit", "edit", &format!("{prefix}\u{754c}"));
    let mut first = SnapshotResult {
        elements: vec![item.clone()],
        truncated: false,
    };
    apply_snapshot(&mut session, &mut first);
    let revision = session.revision;
    let id = session.elements[0].id.clone();
    assert!(first.truncated);
    assert_eq!(session.elements[0].name, prefix);
    let mut unchanged = SnapshotResult {
        elements: vec![item.clone()],
        truncated: false,
    };
    apply_snapshot(&mut session, &mut unchanged);
    assert_eq!(session.revision, revision);
    assert_eq!(session.elements[0].id, id);
    let mut changed = item;
    changed.name.push('b');
    let mut second = SnapshotResult {
        elements: vec![changed],
        truncated: false,
    };
    apply_snapshot(&mut session, &mut second);
    assert_eq!(session.revision, revision + 1);
    assert_eq!(session.elements[0].name, prefix);
    assert_eq!(session.elements[0].id, id);
}

// ------------------------------------------------------------- v2 tests

#[test]
fn v2_same_title_targets_are_distinct() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    f.set_obs(vec![
        obs_l(0x100, 1000, "r-a", "Same"),
        obs_l(0x200, 1000, "r-b", "Same"),
    ]);
    let mut br = Broker::default();
    let r = discover(&mut br, &f, &c, &mut sd);
    let result = result_of(&r);
    assert_eq!(code(&r), "OK");
    assert_eq!(jget(&result, "protocol_version").as_i64_wrapping(), Some(2));
    let targets = jget(&result, "targets");
    assert_eq!(targets.len(), 2);
    assert_eq!(jget(&result, "mutations_enabled").as_bool(), Some(true));
    assert_eq!(jget(&result, "autofocusing_disabled").as_bool(), Some(true));
    let (t0, t1) = (jat(targets, 0), jat(targets, 1));
    assert_ne!(jget(t0, "target_id"), jget(t1, "target_id"));
    assert_eq!(jstr(jget(t0, "label")), "Same");
    assert_eq!(jstr(jget(t1, "label")), "Same");
    assert_eq!(jstr(jget(t0, "application_id")), "fixture");
    let window = jget(t0, "window");
    let bounds = jget(window, "bounds");
    assert_eq!(jstr(jget(bounds, "coordinate_space")), "desktop_physical_pixels");
    assert_eq!(jget(bounds, "x").as_i64_wrapping(), Some(10));
    assert_eq!(jget(window, "minimized").as_bool(), Some(false));
    assert_eq!(jget(window, "display_ids").len(), 1);
}

#[test]
fn v2_open_exact_forged_and_retired_denied() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    let mut br = Broker::default();
    make_broker(&f, &mut br, &c, &mut sd);
    let target_ids = ids(&discover(&mut br, &f, &c, &mut sd));
    assert_eq!(target_ids.len(), 2);
    let sid = open_on(&mut br, &f, &c, &target_ids[0], &mut sd);
    assert!(!sid.is_empty());
    assert_eq!(f.n_bind.get(), 1);
    assert_eq!(
        code(&h2(&open_mode("t-forged", "background_semantic"), &mut br, &f, &c, &mut sd)),
        "E_TARGET_NOT_FOUND"
    );
    f.set_obs(vec![obs(0x200, 1000, "r-b")]); // window A closed
    discover(&mut br, &f, &c, &mut sd);
    assert_eq!(
        code(&h2(&open_mode(&target_ids[0], "background_semantic"), &mut br, &f, &c, &mut sd)),
        "E_TARGET_NOT_FOUND"
    );
    assert_eq!(f.n_bind.get(), 1);
}

#[test]
fn v2_simultaneous_sessions_are_isolated() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    let mut br = Broker::default();
    make_broker(&f, &mut br, &c, &mut sd);
    let t = ids(&discover(&mut br, &f, &c, &mut sd));
    f.set_snapshots(vec![vec![find_button()]]);
    let s1 = open_on(&mut br, &f, &c, &t[0], &mut sd);
    let s2 = open_on(&mut br, &f, &c, &t[1], &mut sd);
    assert!(!s1.is_empty() && !s2.is_empty() && s1 != s2);
    assert_eq!(br.sessions.size(), 2);
    f.reset();
    assert_eq!(code(&h2(&snap_on(&t[1], &s1), &mut br, &f, &c, &mut sd)), "E_TARGET_MISMATCH");
    assert_eq!(f.n_snapshot.get(), 0);
    assert_eq!(code(&h2(&snap_on(&t[0], &s1), &mut br, &f, &c, &mut sd)), "OK");
    let again = result_of(&h2(&snap_on(&t[0], &s1), &mut br, &f, &c, &mut sd));
    let e1 = jstr(jget(jat(jget(&again, "elements"), 0), "id")).to_owned();
    assert_eq!(
        code(&h2(&act_on(&t[1], &s2, &e1, 1), &mut br, &f, &c, &mut sd)),
        "E_NO_ELEMENT"
    );
    assert_eq!(f.n_act.get(), 0);
}

#[test]
fn v2_close_one_session_leaves_the_other_and_helper_alive() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    let mut br = Broker::default();
    make_broker(&f, &mut br, &c, &mut sd);
    let t = ids(&discover(&mut br, &f, &c, &mut sd));
    f.set_snapshots(vec![vec![find_button()]]);
    let s1 = open_on(&mut br, &f, &c, &t[0], &mut sd);
    let s2 = open_on(&mut br, &f, &c, &t[1], &mut sd);
    f.reset();
    assert_eq!(code(&h2(&close_on(&t[0], &s1), &mut br, &f, &c, &mut sd)), "OK");
    assert!(!sd);
    assert_eq!(f.n_close.get(), 1);
    assert_eq!(br.sessions.size(), 1);
    assert_eq!(code(&h2(&snap_on(&t[1], &s2), &mut br, &f, &c, &mut sd)), "OK");
    assert_eq!(code(&h2(&snap_on(&t[0], &s1), &mut br, &f, &c, &mut sd)), "E_TARGET_MISMATCH");
    br.close_all(&f);
    assert_eq!(f.n_close.get(), 2);
    assert_eq!(br.sessions.size(), 0);
}

#[test]
fn v2_close_works_after_target_retired_or_session_invalidated() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    let mut br = Broker::default();
    make_broker(&f, &mut br, &c, &mut sd);
    let t = ids(&discover(&mut br, &f, &c, &mut sd));
    let s1 = open_on(&mut br, &f, &c, &t[0], &mut sd);
    f.set_obs(vec![obs(0x200, 1000, "r-b")]); // only A closes; B remains live
    discover(&mut br, &f, &c, &mut sd);
    f.reset();
    // close beats the liveness gate
    assert_eq!(code(&h2(&close_on(&t[0], &s1), &mut br, &f, &c, &mut sd)), "OK");
    assert_eq!(f.n_close.get(), 1);
    assert_eq!(br.sessions.size(), 0);
    let id_b = ids(&discover(&mut br, &f, &c, &mut sd))[0].clone(); // B still live
    let s2 = open_on(&mut br, &f, &c, &id_b, &mut sd);
    f.set_obs(Vec::new()); // B closes too; its id retires on the next synchronize
    discover(&mut br, &f, &c, &mut sd);
    assert_eq!(code(&h2(&snap_on(&id_b, &s2), &mut br, &f, &c, &mut sd)), "E_TARGET_NOT_FOUND");
    assert_eq!(f.n_close.get(), 2); // the dead session was released, not leaked
    assert_eq!(br.sessions.size(), 0);
}

#[test]
fn v2_geometry_title_display_updates_keep_target_id() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    f.set_obs(vec![obs_l(0x100, 1000, "r-a", "Old")]);
    let mut br = Broker::default();
    let id1 = ids(&discover(&mut br, &f, &c, &mut sd))[0].clone();
    let mut moved = obs_l(0x100, 1000, "r-a", "Renamed");
    moved.x = -1920;
    moved.y = 500;
    moved.width = 800;
    moved.height = 600;
    moved.display_ids = vec!["d-2".to_owned(), "d-3".to_owned()];
    f.set_obs(vec![moved]);
    let id2 = ids(&discover(&mut br, &f, &c, &mut sd))[0].clone();
    assert_eq!(id1, id2);
    let result = result_of(&discover(&mut br, &f, &c, &mut sd));
    let window = jget(jat(jget(&result, "targets"), 0), "window");
    assert_eq!(jget(jget(window, "bounds"), "x").as_i64_wrapping(), Some(-1920));
    assert_eq!(jget(window, "display_ids").len(), 2);
    assert!(!open_on(&mut br, &f, &c, &id1, &mut sd).is_empty());
}

#[test]
fn v2_root_element_change_retires_id_forever() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    f.set_obs(vec![obs(0x100, 1000, "r-a")]);
    let mut br = Broker::default();
    let id1 = ids(&discover(&mut br, &f, &c, &mut sd))[0].clone();
    f.set_obs(vec![obs(0x100, 1000, "r-a2")]); // same HWND, recreated root
    let id2 = ids(&discover(&mut br, &f, &c, &mut sd))[0].clone();
    assert_ne!(id1, id2);
    assert_eq!(
        code(&h2(&open_mode(&id1, "background_semantic"), &mut br, &f, &c, &mut sd)),
        "E_TARGET_NOT_FOUND"
    );
    f.set_obs(vec![obs(0x100, 1000, "r-a")]); // old token reappears: still a new identity
    let id3 = ids(&discover(&mut br, &f, &c, &mut sd))[0].clone();
    assert_ne!(id3, id1);
}

#[test]
fn v2_reorder_and_failed_discovery_preserve_ids() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    let first = obs(0x100, 1000, "first");
    let second = obs(0x200, 2000, "second");
    f.set_obs(vec![first.clone(), second.clone()]);
    let mut br = Broker::default();
    let t = ids(&discover(&mut br, &f, &c, &mut sd));
    assert_eq!(t.len(), 2);
    f.set_obs(vec![second, first.clone()]);
    let reordered = ids(&discover(&mut br, &f, &c, &mut sd));
    assert_eq!(reordered, vec![t[1].clone(), t[0].clone()]);
    f.set_obs(vec![obs(0x100, 1000, "replacement"), first]);
    assert_eq!(code(&discover(&mut br, &f, &c, &mut sd)), "E_TARGET_IDENTITY");
    assert_eq!(br.registry.live_count(), 2);
    assert!(br.registry.find(&t[0]).is_some());
    assert!(br.registry.find(&t[1]).is_some());
}

#[test]
fn v2_no_windows_no_fallback_and_limit_denies() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    let mut br = Broker::default();
    f.set_obs(Vec::new());
    let json = parse(&discover(&mut br, &f, &c, &mut sd));
    assert_eq!(code(&discover(&mut br, &f, &c, &mut sd)), "OK");
    assert_eq!(jget(jget(&json, "result"), "targets").len(), 0);
    assert_eq!(f.n_bind.get(), 0);
    f.set_obs((1..=33).map(|i| obs(0x1000 + i, 1000, &format!("r-{i}"))).collect());
    assert_eq!(code(&discover(&mut br, &f, &c, &mut sd)), "E_TARGET_LIMIT");
    let mut minimized = obs(0x100, 1000, "r-min");
    minimized.minimized = true;
    f.set_obs(vec![minimized]);
    let mid = ids(&discover(&mut br, &f, &c, &mut sd))[0].clone();
    assert_eq!(
        code(&h2(&open_mode(&mid, "background_semantic"), &mut br, &f, &c, &mut sd)),
        "E_TARGET_NOT_FOUND"
    );
    assert_eq!(f.n_bind.get(), 0);
}

#[test]
fn v2_capture_opt_in_exact_binding_and_revalidation() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    f.set_obs(vec![obs(0x100, 1000, "r-a"), obs(0x200, 1000, "r-b")]);
    let mut br = Broker::default();
    let t = ids(&discover(&mut br, &f, &c, &mut sd));
    let sid = open_on(&mut br, &f, &c, &t[0], &mut sd);
    let mut request = object([
        ("op", "capture".into()),
        ("request_id", "cap".into()),
        ("target_id", t[0].as_str().into()),
        ("session_id", sid.as_str().into()),
    ]);
    assert_eq!(code(&h2(&request.dump(), &mut br, &f, &c, &mut sd)), "E_POLICY_DENIED");
    *f.capture_hook.borrow_mut() = Some(Box::new(|fake: &Fake, session: &mut Session, out: &mut Json| {
        bump(&fake.n_act);
        *out = object([
            ("png_base64", "iVBORw0KGgo=".into()),
            ("surface_epoch", "epoch".into()),
            ("target", session.target_id.as_str().into()),
        ]);
        Status::ok()
    }));
    request.set("target_id", t[1].as_str());
    assert_eq!(code(&h2(&request.dump(), &mut br, &f, &c, &mut sd)), "E_TARGET_MISMATCH");
    assert_eq!(f.n_act.get(), 0);
    request.set("target_id", t[0].as_str());
    request.set("action", "click");
    assert_eq!(code(&h2(&request.dump(), &mut br, &f, &c, &mut sd)), "E_BAD_REQUEST");
    assert_eq!(f.n_act.get(), 0);
    request.remove("action");
    let validations = f.n_revalidate.get();
    let reply = parse(&h2(&request.dump(), &mut br, &f, &c, &mut sd));
    assert_eq!(jget(&reply, "ok").as_bool(), Some(true));
    assert_eq!(jstr(jget(jget(&reply, "result"), "target")), t[0]);
    assert_eq!(f.n_act.get(), 1);
    assert_eq!(f.n_revalidate.get(), validations + 2);
    assert!(!br.sessions.at(&sid).expect("session").has_revision);
    *f.capture_hook.borrow_mut() = Some(Box::new(|_: &Fake, _: &mut Session, _: &mut Json| {
        Status::fail("E_TIMEOUT", "bounded acquisition")
    }));
    assert_eq!(code(&h2(&request.dump(), &mut br, &f, &c, &mut sd)), "E_TIMEOUT");
    *f.capture_hook.borrow_mut() = Some(Box::new(|_: &Fake, _: &mut Session, out: &mut Json| {
        *out = object([("png_base64", "a".repeat(MAX_RESPONSE_BYTES).into())]);
        Status::ok()
    }));
    assert_eq!(code(&h2(&request.dump(), &mut br, &f, &c, &mut sd)), "E_RESOURCE_LIMIT");
    *f.capture_hook.borrow_mut() = Some(Box::new(|_: &Fake, _: &mut Session, out: &mut Json| {
        *out = object([("png_base64", "must-not-return".into())]);
        Status::ok()
    }));
    *f.revalidate_hook.borrow_mut() = Some(Box::new(|fake: &Fake, _: &mut Session| {
        bump(&fake.n_revalidate);
        if fake.n_revalidate.get() % 2 == 0 {
            Status::fail("E_TARGET_NOT_FOUND", "closed during capture")
        } else {
            Status::ok()
        }
    }));
    f.n_revalidate.set(0);
    let closed = h2(&request.dump(), &mut br, &f, &c, &mut sd);
    assert_eq!(code(&closed), "E_TARGET_NOT_FOUND");
    assert!(!closed.contains("must-not-return"));
}

#[test]
fn v2_interactive_mode_is_opt_in_and_operations_are_session_scoped() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    f.set_obs(vec![obs(0x100, 1000, "root")]);
    let mut br = Broker::default();
    let target = ids(&discover(&mut br, &f, &c, &mut sd))[0].clone();
    let open = open_mode(&target, "interactive_desktop");
    assert_eq!(code(&h2(&open, &mut br, &f, &c, &mut sd)), "E_POLICY_DENIED");
    assert_eq!(f.n_bind.get(), 0);
    let background = open_on(&mut br, &f, &c, &target, &mut sd);
    *f.input_hook.borrow_mut() = Some(Box::new(
        |fake: &Fake, session: &mut Session, doc: &Json, _: &ControlsTable, out: &mut Json| {
            bump(&fake.n_act);
            *out = object([
                ("mode", session.mode.as_str().into()),
                ("op", jget(doc, "op").clone()),
                ("released_input", true.into()),
            ]);
            Status::ok()
        },
    ));
    *f.gestures.borrow_mut() = vec!["mouse_drag".to_owned(), "scroll_swipe".to_owned()];
    let d = result_of(&discover(&mut br, &f, &c, &mut sd));
    assert_eq!(jget(&d, "interactive_input").as_bool(), Some(true));
    assert_eq!(jget(&d, "gesture_backends").len(), 2);
    assert_eq!(
        jget(jat(jget(&d, "targets"), 0), "interactive_input").as_bool(),
        Some(true)
    );
    let sid = sid_of(&h2(&open, &mut br, &f, &c, &mut sd));
    assert!(!sid.is_empty());
    assert_eq!(br.sessions.at(&sid).expect("session").mode, "interactive_desktop");
    for op in ["gesture", "prepare_input", "commit_input"] {
        let mut req = object([
            ("op", op.into()),
            ("request_id", "input".into()),
            ("target_id", target.as_str().into()),
            ("session_id", background.as_str().into()),
        ]);
        assert_eq!(code(&h2(&req.dump(), &mut br, &f, &c, &mut sd)), "E_POLICY_DENIED");
        req.set("session_id", sid.as_str());
        let reply = parse(&h2(&req.dump(), &mut br, &f, &c, &mut sd));
        assert_eq!(jget(&reply, "ok").as_bool(), Some(true));
        assert_eq!(jstr(jget(jget(&reply, "result"), "mode")), "interactive_desktop");
        req.set("target_id", "t-foreign");
        assert_eq!(code(&h2(&req.dump(), &mut br, &f, &c, &mut sd)), "E_TARGET_MISMATCH");
    }
    assert_eq!(f.n_act.get(), 3);
    let act = object([
        ("op", "act".into()),
        ("request_id", "old-act".into()),
        ("target_id", target.as_str().into()),
        ("session_id", sid.as_str().into()),
        ("action", "click".into()),
        ("element_id", "none".into()),
        ("expected_revision", 1.into()),
    ]);
    assert_eq!(code(&h2(&act.dump(), &mut br, &f, &c, &mut sd)), "E_POLICY_DENIED");
    assert_eq!(f.n_act.get(), 3);
    *f.input_hook.borrow_mut() = Some(Box::new(
        |_: &Fake, _: &mut Session, _: &Json, _: &ControlsTable, _: &mut Json| {
            Status::fail_uncertain("E_CANCELLED", "released after cancellation", true)
        },
    ));
    let cancel = object([
        ("op", "gesture".into()),
        ("request_id", "cancel".into()),
        ("target_id", target.as_str().into()),
        ("session_id", sid.as_str().into()),
    ]);
    let cancelled = h2(&cancel.dump(), &mut br, &f, &c, &mut sd);
    assert_eq!(code(&cancelled), "E_CANCELLED");
    assert!(may_exec(&cancelled));
}

// ----------------------------------------------------- lifecycle tests

#[test]
fn lifecycle_without_launch_opt_in_denies_and_never_dispatches() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    let mut br = Broker::default();
    assert!(!f.application_enabled());
    for action in ["status", "launch", "quit"] {
        let r = h2(&app_req(action), &mut br, &f, &c, &mut sd);
        assert_eq!(code(&r), "E_POLICY_DENIED");
        assert!(!r.contains("may_have_executed"));
    }
    assert_eq!(f.n_application.get(), 0);
    assert_eq!(f.n_enumerate.get() + f.n_bind.get() + f.n_close.get(), 0);
    // Existing routes are untouched by the new op.
    f.set_obs(vec![obs(0x100, 1000, "r-a")]);
    assert_eq!(code(&discover(&mut br, &f, &c, &mut sd)), "OK");
    let target = ids(&discover(&mut br, &f, &c, &mut sd))[0].clone();
    assert!(!open_on(&mut br, &f, &c, &target, &mut sd).is_empty());
    assert_eq!(f.n_application.get(), 0);
}

#[test]
fn lifecycle_status_launch_idempotent_quit_are_sessionless() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    let mut br = Broker::default(); // no discover, no open: the call needs no session or target
    f.enable_lifecycle();
    *f.app_result.borrow_mut() = vec![app_result(false, false, false)];
    assert_eq!(flags(&h2(&app_req("status"), &mut br, &f, &c, &mut sd)), "0,0,0");
    *f.app_result.borrow_mut() = vec![app_result(true, true, true)];
    assert_eq!(flags(&h2(&app_req("launch"), &mut br, &f, &c, &mut sd)), "1,1,1");
    *f.app_result.borrow_mut() = vec![app_result(true, true, false)]; // idempotent: already live
    assert_eq!(flags(&h2(&app_req("launch"), &mut br, &f, &c, &mut sd)), "1,1,0");
    *f.app_result.borrow_mut() = vec![app_result(false, false, true)];
    assert_eq!(flags(&h2(&app_req("quit"), &mut br, &f, &c, &mut sd)), "0,0,1");
    assert_eq!(f.n_application.get(), 4);
    assert_eq!(*f.app_actions.borrow(), ["status", "launch", "launch", "quit"]);
    assert_eq!(
        f.n_enumerate.get() + f.n_bind.get() + f.n_snapshot.get() + f.n_close.get(),
        0
    );
    let json = parse(&h2(&app_req("status"), &mut br, &f, &c, &mut sd));
    assert_eq!(jstr(jget(&json, "request_id")), "ra");
    assert_eq!(jget(&json, "result").len(), 3); // exactly running, managed, changed
}

#[test]
fn lifecycle_missing_nonstring_or_unknown_action_never_dispatches() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    let mut br = Broker::default();
    f.enable_lifecycle();
    let base = |action: Option<Json>| {
        let mut json = object([("op", "application".into()), ("request_id", "ra".into())]);
        if let Some(action) = action {
            json.set("action", action);
        }
        json.dump()
    };
    let cases = [
        base(None),                                    // missing
        base(Some(Json::Int(4))),                      // non-string
        base(Some(Json::Null)),                        // null
        base(Some("".into())),                         // empty
        base(Some("Status".into())),                   // case sensitive
        base(Some("restart".into())),
        base(Some("terminate".into())),
        base(Some(Json::Str("a\0b".to_owned()))),      // NUL
        base(Some("status extra".into())),
    ];
    for request in cases {
        let r = h2(&request, &mut br, &f, &c, &mut sd);
        assert_eq!(code(&r), "E_BAD_REQUEST", "{request}");
        assert!(!r.contains("may_have_executed"), "{request}");
    }
    assert_eq!(f.n_application.get(), 0);
}

#[test]
fn lifecycle_rejects_any_target_session_or_command_field() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    let mut br = Broker::default();
    f.enable_lifecycle();
    let fields = [
        "target_id", "session_id", "element_id", "expected_revision", "mode", "value", "checked",
        "direction", "input_token", "surface_id", "kind", "points", "swipe_backend", "point",
        "expected_target", "confirmation_id", "path", "pid", "executable", "command", "arguments",
        "desktop",
    ];
    for field in fields {
        let r = h2(&app_req_with(field, "x".into()), &mut br, &f, &c, &mut sd);
        assert_eq!(code(&r), "E_BAD_REQUEST", "{field} accepted");
        assert!(!r.contains("may_have_executed"), "{field}");
    }
    // A non-string extraneous value is denied too, and nothing dispatches.
    assert_eq!(
        code(&h2(&app_req_with("target_id", Json::Int(7)), &mut br, &f, &c, &mut sd)),
        "E_BAD_REQUEST"
    );
    assert_eq!(f.n_application.get(), 0);
    // exact keys still work
    assert_eq!(flags(&h2(&app_req("status"), &mut br, &f, &c, &mut sd)), "0,0,0");
}

#[test]
fn lifecycle_backend_error_propagates_code_and_may_have_executed() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    let mut br = Broker::default();
    f.enable_lifecycle();
    *f.app_status.borrow_mut() = vec![Status::fail("E_LIFECYCLE_REFUSED", "a modal dialog is open")];
    let refused = h2(&app_req("quit"), &mut br, &f, &c, &mut sd);
    assert_eq!(code(&refused), "E_LIFECYCLE_REFUSED");
    assert!(!refused.contains("may_have_executed"));
    assert_eq!(flags(&refused), "error");
    *f.app_status.borrow_mut() = vec![Status::fail_uncertain(
        "E_CANCELLED",
        "cancelled after the close was requested",
        true,
    )];
    let cancelled = h2(&app_req("quit"), &mut br, &f, &c, &mut sd);
    assert_eq!(code(&cancelled), "E_CANCELLED");
    assert!(may_exec(&cancelled));
    *f.app_status.borrow_mut() = vec![Status::fail_uncertain("E_LIFECYCLE_TIMEOUT", "still running", true)];
    assert!(may_exec(&h2(&app_req("quit"), &mut br, &f, &c, &mut sd)));
    assert_eq!(f.n_application.get(), 3);
    assert_eq!(f.n_close.get(), 0); // an error never releases sessions
}

#[test]
fn lifecycle_quit_clears_sessions_and_targets_then_discovers_again() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    let mut br = Broker::default();
    f.enable_lifecycle();
    f.set_obs(vec![obs(0x100, 1000, "r-a"), obs(0x200, 1000, "r-b")]);
    let t = ids(&discover(&mut br, &f, &c, &mut sd));
    f.set_snapshots(vec![vec![find_button()]]);
    let s1 = open_on(&mut br, &f, &c, &t[0], &mut sd);
    let s2 = open_on(&mut br, &f, &c, &t[1], &mut sd);
    assert_eq!(br.sessions.size(), 2);
    // A launch, and a quit that changed nothing, keep the observed state.
    *f.app_result.borrow_mut() = vec![app_result(true, true, false)];
    assert_eq!(flags(&h2(&app_req("launch"), &mut br, &f, &c, &mut sd)), "1,1,0");
    assert_eq!(br.sessions.size(), 2);
    *f.app_result.borrow_mut() = vec![app_result(true, true, false)];
    assert_eq!(flags(&h2(&app_req("quit"), &mut br, &f, &c, &mut sd)), "1,1,0");
    assert_eq!(br.sessions.size(), 2);
    assert_eq!(f.n_close.get(), 0);
    // A confirmed quit releases both sessions and retires both target ids.
    *f.app_result.borrow_mut() = vec![app_result(false, false, true)];
    assert_eq!(flags(&h2(&app_req("quit"), &mut br, &f, &c, &mut sd)), "0,0,1");
    assert_eq!(br.sessions.size(), 0);
    assert_eq!(f.n_close.get(), 2);
    assert_eq!(br.registry.live_count(), 0);
    f.reset();
    assert_eq!(code(&h2(&snap_on(&t[0], &s1), &mut br, &f, &c, &mut sd)), "E_TARGET_MISMATCH");
    assert_eq!(
        code(&h2(&act_on(&t[1], &s2, "e-x", 1), &mut br, &f, &c, &mut sd)),
        "E_TARGET_MISMATCH"
    );
    assert_eq!(code(&h2(&close_on(&t[0], &s1), &mut br, &f, &c, &mut sd)), "E_TARGET_MISMATCH");
    assert_eq!(
        f.n_snapshot.get() + f.n_act.get() + f.n_close.get() + f.n_revalidate.get(),
        0
    );
    // Discovery after the quit works and hands out fresh ids.
    let again = ids(&discover(&mut br, &f, &c, &mut sd));
    assert_eq!(again.len(), 2);
    assert!(again[0] != t[0] && again[1] != t[1]);
    assert!(!open_on(&mut br, &f, &c, &again[0], &mut sd).is_empty());
    let fresh = open_on(&mut br, &f, &c, &again[0], &mut sd);
    assert_eq!(code(&h2(&snap_on(&again[0], &fresh), &mut br, &f, &c, &mut sd)), "OK");
}

#[test]
fn lifecycle_on_legacy_v1_route_is_unsupported_and_undispatched() {
    let f = Fake::new();
    let c = controls();
    let mut sd = false;
    let mut s = session();
    f.enable_lifecycle();
    assert_eq!(code(&h1(&app_req("status"), &mut s, &f, &c, &mut sd)), "E_UNSUPPORTED_ACTION");
    assert_eq!(code(&h1(&app_req("launch"), &mut s, &f, &c, &mut sd)), "E_UNSUPPORTED_ACTION");
    assert_eq!(f.n_application.get(), 0);
    // The legacy route still serves its own ops unchanged.
    assert_eq!(code(&h1(&open_req(), &mut s, &f, &c, &mut sd)), "OK");
    let sid = s.session_id.clone();
    assert_eq!(code(&h1(&snap_req(&sid), &mut s, &f, &c, &mut sd)), "OK");
}

// ------------------------------------------- trusted --allow-all mode

#[test]
fn allow_all_defaults_false_and_strict_denies_unlisted_submit() {
    let fresh = ControlsTable::default();
    assert!(!fresh.allow_all); // opt-in only, never implied by an empty table
    let c = controls();
    assert!(!c.allow_all); // a loaded controls file cannot enable it either
    let f = Fake::new();
    let mut s = session();
    let mut sd = false;
    let submit = elem("", "button", "Submit Form");
    let plain = with_identity(elem("", "button", "Find"), "idn-plain");
    let sid = open_and_snap(&f, &mut s, &c, vec![submit, plain]);
    let (eid, pid) = (s.elements[0].id.clone(), s.elements[1].id.clone());
    let revision = s.revision;
    let mut forged = parse(&act_req(&sid, &eid, revision, click()));
    forged.set("allow_all", true); // the protocol exposes no broad-mode input
    assert_eq!(code(&h1(&forged.dump(), &mut s, &f, &c, &mut sd)), "E_BAD_REQUEST");
    assert_eq!(
        code(&h1(&act_req(&sid, &eid, revision, click()), &mut s, &f, &c, &mut sd)),
        "E_CONTROL_BLOCKED" // consequential label still denied in strict mode
    );
    let empty = ControlsTable::default(); // strict mode with no policy at all
    assert_eq!(
        code(&h1(&act_req(&sid, &pid, revision, click()), &mut s, &f, &empty, &mut sd)),
        "E_NOT_ALLOWED" // unlisted control with an empty AutomationId is denied
    );
    assert_eq!(f.n_act.get() + f.n_probe.get(), 0);
    assert!(s.open);
}

#[test]
fn allow_all_empty_table_permits_supported_enabled_action() {
    let f = Fake::new();
    let mut s = session();
    let c = ControlsTable {
        allow_all: true, // no policy/controls file needed
        ..ControlsTable::default()
    };
    let mut sd = false;
    let submit = elem("", "button", "Submit Form");
    let mut api = elem("ApiKeyInput", "edit", "API Key");
    api.sensitive = true;
    let sid = open_and_snap(&f, &mut s, &c, vec![submit, api]);
    let revision = s.revision;
    let (submit_id, api_id) = (s.elements[0].id.clone(), s.elements[1].id.clone());
    f.reset();
    assert_eq!(
        code(&h1(&act_req(&sid, &submit_id, revision, click()), &mut s, &f, &c, &mut sd)),
        "OK"
    );
    let fill = object([("action", "fill".into()), ("value", "hello".into())]);
    assert_eq!(
        code(&h1(&act_req(&sid, &api_id, revision, fill), &mut s, &f, &c, &mut sd)),
        "OK"
    );
    assert_eq!(f.n_act.get(), 2);
    let acts = f.acts.borrow();
    assert_eq!(acts[0].expected_role, "button"); // expected role is the latest observed role
    assert_eq!(acts[1].expected_role, "edit");
    assert!(acts[0].automation_id.is_empty()); // an empty AutomationId is not a restriction
    assert!(s.open);
}

#[test]
fn allow_all_still_denies_disabled_stale_unknown_and_unsupported() {
    let f = Fake::new();
    let mut s = session();
    let c = ControlsTable {
        allow_all: true,
        ..ControlsTable::default()
    };
    let mut sd = false;
    let mut off = elem("", "button", "Submit Form");
    off.enabled = false;
    let live = with_identity(elem("", "button", "Submit Form"), "idn-live");
    let sid = open_and_snap(&f, &mut s, &c, vec![off, live]);
    let eid = s.elements[0].id.clone();
    let revision = s.revision;
    f.reset();
    let mut act = |element: &str, revision: i64, extra: Json| {
        code(&h1(&act_req(&sid, element, revision, extra), &mut s, &f, &c, &mut sd))
    };
    assert_eq!(act(&eid, revision, click()), "E_NOT_ENABLED");
    assert_eq!(act(&eid, revision + 1, click()), "E_STALE_REVISION");
    assert_eq!(act("e-nope", revision, click()), "E_NO_ELEMENT");
    assert_eq!(act(&eid, revision, object([("action", "explode".into())])), "E_BAD_REQUEST");
    assert_eq!(
        act(&eid, revision, object([("action", "click".into()), ("value", "x".into())])),
        "E_BAD_REQUEST"
    );
    assert_eq!(f.n_act.get() + f.n_probe.get() + f.n_close.get(), 0);
    assert!(s.open);
    // A focus change during the completion interval still invalidates in broad mode.
    f.set_probes(vec![probe_with(100, "before", 0, 0), probe_with(101, "after", 0, 0)]);
    let live_id = s.elements[1].id.clone();
    let r = h1(&act_req(&sid, &live_id, s.revision, click()), &mut s, &f, &c, &mut sd);
    assert_eq!(code(&r), "E_FOCUS_CHANGED");
    assert!(may_exec(&r));
    assert!(!s.open);
}

#[test]
fn all_apps_broadens_target_enumeration_without_allow_all_controls() {
    let controls = ControlsTable::default();
    assert!(broad_target_enumeration(true, false, false));
    assert!(broad_target_enumeration(true, false, true));
    assert!(!broad_target_enumeration(false, false, false));
    assert!(broad_target_enumeration(false, true, false));
    assert!(!broad_target_enumeration(false, true, true));
    assert!(!controls.allow_all);
}

#[test]
fn physical_input_attribution_excludes_injected_events() {
    use crate::input_ownership::adl_uia_is_physical_input as physical;
    const MOUSE_INJECTED: u32 = 0x0000_0001;
    const KEYBOARD_INJECTED: u32 = 0x0000_0010;
    assert!(physical(0, MOUSE_INJECTED));
    assert!(physical(0, KEYBOARD_INJECTED));
    assert!(!physical(MOUSE_INJECTED, MOUSE_INJECTED));
    assert!(!physical(KEYBOARD_INJECTED, KEYBOARD_INJECTED));
    assert!(!physical(MOUSE_INJECTED | 0x0000_0002, MOUSE_INJECTED));
}

// ------------------------------------- trusted --operation-mode tiers

#[test]
fn standard_tier_permits_ordinary_refuses_consequential_and_sensitive() {
    let c = tier("standard");
    assert!(c.tier());
    assert!(!c.ask());
    assert!(!ControlsTable::default().tier());
    let f = Fake::new();
    let mut s = session();
    let mut sd = false;
    let plain = elem("", "button", "Find");
    let del = with_identity(elem("", "button", "Delete record"), "idn-del");
    let camel = elem("btnDelete", "button", "Go");
    let filters = with_identity(elem("", "button", "Remove filters"), "idn-filters");
    let mut api = elem("ApiKeyInput", "edit", "API Key");
    api.sensitive = true;
    let mut pw = elem("NameEdit", "edit", "Name");
    pw.is_password = true;
    let jp = with_identity(elem("", "edit", "送信先"), "idn-jp");
    let pane = with_identity(elem("", "pane", "送信履歴"), "idn-pane");
    let sid = open_and_snap(&f, &mut s, &c, vec![plain, del, camel, filters, api, pw, jp, pane]);
    let revision = s.revision;
    let id = |s: &Session, index: usize| s.elements[index].id.clone();
    f.reset();
    let fill = || object([("action", "fill".into()), ("value", "x".into())]);
    let mut run = |s: &mut Session, index: usize, extra: Json| {
        let element = id(s, index);
        code(&h1(&act_req(&sid, &element, revision, extra), s, &f, &c, &mut sd))
    };
    assert_eq!(run(&mut s, 0, click()), "OK");
    assert_eq!(run(&mut s, 1, click()), "E_APPROVAL_REQUIRED");
    assert_eq!(run(&mut s, 2, click()), "E_APPROVAL_REQUIRED");
    assert_eq!(run(&mut s, 3, click()), "OK");
    assert_eq!(run(&mut s, 4, fill()), "E_PRIVACY_BLOCKED");
    assert_eq!(run(&mut s, 5, fill()), "E_PRIVACY_BLOCKED");
    assert_eq!(run(&mut s, 6, fill()), "E_APPROVAL_REQUIRED");
    // scroll is exempt
    let scroll = object([("action", "scroll".into()), ("direction", "down".into())]);
    assert_eq!(run(&mut s, 7, scroll), "OK");
    // The approval field is not a standard-tier input, and the tier is never a protocol input.
    let approved = object([("action", "click".into()), ("approved", true.into())]);
    assert_eq!(run(&mut s, 1, approved), "E_BAD_REQUEST");
    let element = id(&s, 1);
    let mut forged = parse(&act_req(&sid, &element, revision, click()));
    forged.set("operation_mode", "ask");
    assert_eq!(code(&h1(&forged.dump(), &mut s, &f, &c, &mut sd)), "E_BAD_REQUEST");
    assert_eq!(f.n_act.get(), 3);
    {
        let acts = f.acts.borrow();
        assert_eq!(acts[0].expected_role, "button");
        assert!(!acts[0].approved);
    }
    assert!(s.open);
    // Discovery reports the launch-time fact honestly: a tier enables mutations,
    // an empty strict table does not.
    let g = Fake::new();
    let mut br = Broker::default();
    let mut gsd = false;
    g.set_obs(vec![obs_l(0x100, 1000, "r-a", "Same")]);
    let enabled = |br: &mut Broker, table: &ControlsTable, sd: &mut bool| {
        jget(&result_of(&discover(br, &g, table, sd)), "mutations_enabled").as_bool()
    };
    assert_eq!(enabled(&mut br, &c, &mut gsd), Some(true));
    let empty = ControlsTable::default();
    let mut br2 = Broker::default();
    assert_eq!(enabled(&mut br2, &empty, &mut gsd), Some(false));
}

#[test]
fn ask_tier_accepts_approved_true_only_on_the_consequential_gate() {
    let c = tier("ask");
    assert!(c.tier());
    assert!(c.ask());
    let f = Fake::new();
    let mut s = session();
    let mut sd = false;
    let del = elem("", "button", "Delete record");
    let mut api = elem("ApiKeyInput", "edit", "API Key");
    api.sensitive = true;
    let plain = with_identity(elem("", "button", "Find"), "idn-plain");
    let sid = open_and_snap(&f, &mut s, &c, vec![del, api, plain]);
    let revision = s.revision;
    let (del_id, api_id, plain_id) = (
        s.elements[0].id.clone(),
        s.elements[1].id.clone(),
        s.elements[2].id.clone(),
    );
    f.reset();
    let with_approved = |value: Json| object([("action", "click".into()), ("approved", value)]);
    let mut run = |s: &mut Session, element: &str, revision: i64, extra: Json| {
        code(&h1(&act_req(&sid, element, revision, extra), s, &f, &c, &mut sd))
    };
    assert_eq!(run(&mut s, &del_id, revision, click()), "E_APPROVAL_REQUIRED");
    assert_eq!(run(&mut s, &del_id, revision, with_approved(false.into())), "E_BAD_REQUEST");
    assert_eq!(run(&mut s, &del_id, revision, with_approved("yes".into())), "E_BAD_REQUEST");
    let fill_approved = object([
        ("action", "fill".into()),
        ("value", "x".into()),
        ("approved", true.into()),
    ]);
    assert_eq!(run(&mut s, &api_id, revision, fill_approved), "E_PRIVACY_BLOCKED");
    assert_eq!(f.n_act.get(), 0);
    assert_eq!(run(&mut s, &del_id, revision, with_approved(true.into())), "OK");
    assert_eq!(run(&mut s, &plain_id, revision, click()), "OK");
    assert_eq!(f.n_act.get(), 2);
    {
        let acts = f.acts.borrow();
        assert!(acts[0].approved);
        assert!(!acts[1].approved);
        assert_eq!(acts[0].expected_role, "button");
    }
    assert!(s.open);
    // The field is honoured per request: the same consequential control is refused again without it.
    let current = s.revision;
    assert_eq!(run(&mut s, &del_id, current, click()), "E_APPROVAL_REQUIRED");
    assert_eq!(f.n_act.get(), 2);
}

#[test]
fn typed_request_contract_keeps_parse_field_id_and_op_precedence() {
    let f = Fake::new();
    let mut legacy = session();
    let mut current = Broker::default();
    f.enable_lifecycle();
    let c = ControlsTable::default();
    let mut shutdown = false;
    let mut call = |line: &str, v2: bool| {
        parse(&if v2 {
            handle_request(line, &mut current, &f, &c, &mut shutdown)
        } else {
            handle_request_single(line, &mut legacy, &f, &c, &mut shutdown)
        })
    };
    let rejected: [(&str, &str, &str); 8] = [
        ("{", "", "invalid JSON"),
        ("[]", "", "request must be a JSON object"),
        (r#"{"op":5,"request_id":0,"pid":8}"#, "", "request contains an unsupported field"),
        (
            r#"{"op":5,"request_id":0}"#,
            "",
            "request_id must be a non-empty string up to 128 characters",
        ),
        (r#"{"op":5,"request_id":"r"}"#, "r", "missing or non-string 'op'"),
        (r#"{"op":"open\u0000","request_id":"r"}"#, "r", "'op' must not contain NUL"),
        (r#"{"op":"Open","request_id":"r"}"#, "r", "unsupported op"),
        (r#"{"op":"cancel_input","request_id":"r"}"#, "r", "unsupported op"),
    ];
    for (line, rid, reason) in rejected {
        for v2 in [false, true] {
            let reply = call(line, v2);
            assert_eq!(jget(&reply, "ok").as_bool(), Some(false), "{line}");
            let error = jget(&reply, "error");
            assert_eq!(jstr(jget(error, "code")), "E_BAD_REQUEST", "{line}");
            assert_eq!(jstr(jget(&reply, "request_id")), rid, "{line}");
            assert_eq!(jstr(jget(error, "message")), reason, "{line}");
        }
    }
    assert_eq!(f.n_enumerate.get(), 0);
    assert_eq!(f.n_application.get(), 0);

    // The v1/v2 field lists are global to each protocol, not per-operation.
    let v2_extra = r#"{"op":"discover","request_id":"r","input_token":"unused"}"#;
    assert_eq!(
        jstr(jget(jget(&call(v2_extra, false), "error"), "message")),
        "request contains an unsupported field"
    );
    assert_eq!(jget(&call(v2_extra, true), "ok").as_bool(), Some(true));
    assert_eq!(f.n_enumerate.get(), 1);

    // The last duplicate key wins before the request is classified.
    let repeated = call(
        r#"{"op":"discover","request_id":"r","op":"application","action":"status"}"#,
        true,
    );
    assert_eq!(jget(&repeated, "ok").as_bool(), Some(true));
    assert_eq!(f.n_enumerate.get(), 1);
    assert_eq!(f.n_application.get(), 1);
    assert_eq!(*f.app_actions.borrow(), ["status"]);
    assert!(!shutdown);
}

// --------------------------------------------- interactive policy FFI

fn blank_surfaces() -> [InputSurface; MAX_INPUT_SURFACES] {
    // SAFETY: every field of InputSurface is valid when zeroed (integers,
    // bools and an enum whose zero discriminant is `None`).
    unsafe { std::mem::zeroed() }
}

fn blank_points() -> [InputPoint; MAX_GESTURE_POINTS] {
    // SAFETY: InputPoint is three integers.
    unsafe { std::mem::zeroed() }
}

fn blank_gesture() -> Gesture {
    // SAFETY: zero is a valid Gesture (Drag kind, index 0, revision 0).
    unsafe { std::mem::zeroed() }
}

fn member<'a>(json: &'a mut Json, key: &str) -> &'a mut Json {
    match json {
        Json::Object(map) => map.get_mut(key).unwrap_or_else(|| panic!("missing member {key}")),
        _ => panic!("not an object"),
    }
}

fn element<'a>(json: &'a mut Json, index: usize) -> &'a mut Json {
    match json {
        Json::Array(items) => &mut items[index],
        _ => panic!("not an array"),
    }
}

fn first_surface(config: &mut Json) -> &mut Json {
    element(member(config, "surfaces"), 0)
}

#[test]
fn interactive_config_schema_and_defaults() {
    let surfaces = RefCell::new(blank_surfaces());
    let enabled = Cell::new(true);
    let count = Cell::new(1_usize);
    let parse_config = |config: &Json| -> bool {
        let view = wire(config);
        let mut surfaces = surfaces.borrow_mut();
        // SAFETY: `config` outlives the call and is not moved; the buffers are
        // writable with the stated capacity.
        unsafe {
            adl_uia_interactive_config(
                view,
                read,
                surfaces.as_mut_ptr(),
                surfaces.len(),
                enabled.as_ptr(),
                count.as_ptr(),
            )
        }
    };
    let list = |items: Vec<Json>| Json::Array(items);
    assert!(parse_config(&Json::object()));
    assert!(!enabled.get() && count.get() == 0);
    assert!(!parse_config(&list(Vec::new())));
    assert!(!parse_config(&object([
        ("enabled", true.into()),
        ("surfaces", list(Vec::new())),
        ("unknown", Json::Null),
    ])));
    assert!(!parse_config(&object([("surfaces", list(Vec::new()))])));
    assert!(parse_config(&object([("enabled", true.into()), ("surfaces", list(Vec::new()))])));
    assert!(enabled.get() && count.get() == 0);

    let surface = Json::parse(
        r#"{"id":"pad","region":{"x":0,"y":0,"width":4096,"height":4096},"kinds":["drag","swipe"]}"#,
    )
    .unwrap();
    let mut config = object([
        ("enabled", true.into()),
        ("surfaces", list(vec![surface.clone()])),
    ]);
    assert!(parse_config(&config));
    {
        let surfaces = surfaces.borrow();
        assert!(enabled.get() && count.get() == 1 && surfaces[0].drag && surfaces[0].swipe);
        assert_eq!(surfaces[0].swipe_backend, SwipeBackend::Scroll);
        assert_eq!(surfaces[0].region.right, 4096);
    }
    element_push(member(&mut config, "surfaces"), surface.clone());
    assert!(!parse_config(&config));
    element_pop(member(&mut config, "surfaces"));
    first_surface(&mut config).set("kinds", strs(&["drag", "drag"]));
    assert!(!parse_config(&config));
    first_surface(&mut config).set("kinds", strs(&["drag"]));
    assert!(parse_config(&config));
    {
        let surfaces = surfaces.borrow();
        assert!(surfaces[0].drag && !surfaces[0].swipe && surfaces[0].swipe_backend == SwipeBackend::None);
    }
    first_surface(&mut config).set("swipe_backend", "touch");
    assert!(parse_config(&config));
    assert_eq!(surfaces.borrow()[0].swipe_backend, SwipeBackend::Touch);
    first_surface(&mut config).set("swipe_backend", Json::Null);
    assert!(!parse_config(&config));
    *first_surface(&mut config) = surface.clone();
    member(member(first_surface(&mut config), "region"), "x").clone_from(&Json::Int(1));
    assert!(!parse_config(&config));
    member(member(first_surface(&mut config), "region"), "width").clone_from(&Json::Float(4095.0));
    assert!(!parse_config(&config));
    member(member(first_surface(&mut config), "region"), "width").clone_from(&Json::Int(4095));
    assert!(parse_config(&config));
    first_surface(&mut config).set("id", Json::Str("bad\0id".to_owned()));
    assert!(!parse_config(&config));
    let id = "\u{1F680}".repeat(50);
    first_surface(&mut config).set("id", id.as_str());
    assert!(parse_config(&config));
    assert_eq!(surfaces.borrow()[0].id_len, 200);
    first_surface(&mut config).set("id", format!("{id}x"));
    assert!(!parse_config(&config));
    let many: Vec<Json> = (0..MAX_INPUT_SURFACES)
        .map(|i| {
            let mut candidate = surface.clone();
            candidate.set("id", format!("pad{i}"));
            candidate
        })
        .collect();
    config.set("surfaces", list(many.clone()));
    assert!(parse_config(&config));
    assert_eq!(count.get(), MAX_INPUT_SURFACES);
    let mut too_many = many;
    too_many.push(surface);
    config.set("surfaces", list(too_many));
    assert!(!parse_config(&config));
}

fn element_push(array: &mut Json, value: Json) {
    array.push(value);
}

fn element_pop(array: &mut Json) {
    if let Json::Array(items) = array {
        items.pop();
    }
}

#[test]
fn interactive_gesture_staged_validation() {
    use GestureStatus as Result;
    let surfaces = RefCell::new(blank_surfaces());
    let config = Json::parse(
        r#"{"enabled":true,"surfaces":[{"id":"pad","region":{"x":2,"y":2,"width":6,"height":6},"kinds":["drag","swipe"]},{"id":"touch","region":{"x":0,"y":0,"width":5,"height":5},"kinds":["swipe"],"swipe_backend":"touch"}]}"#,
    )
    .unwrap();
    let enabled = Cell::new(false);
    let surface_count = Cell::new(0_usize);
    {
        let view = wire(&config);
        let mut surfaces = surfaces.borrow_mut();
        // SAFETY: `config` outlives the call; the buffers are writable.
        let parsed = unsafe {
            adl_uia_interactive_config(
                view,
                read,
                surfaces.as_mut_ptr(),
                surfaces.len(),
                enabled.as_ptr(),
                surface_count.as_ptr(),
            )
        };
        assert!(parsed);
    }
    assert!(enabled.get() && surface_count.get() == 2);
    let drag = Json::parse(
        r#"{"op":"gesture","input_token":"proof","surface_id":"pad","kind":"drag","expected_revision":42,"points":[{"x":2.99,"y":2.01,"t_ms":0},{"x":3,"y":2,"t_ms":5000}]}"#,
    )
    .unwrap();
    let request = RefCell::new(drag.clone());
    let admitted = Cell::new(blank_gesture());
    let admit = || {
        let request = request.borrow();
        let view = wire(&request);
        let surfaces = surfaces.borrow();
        // SAFETY: the borrowed request stays alive and unmoved during the call.
        unsafe {
            adl_uia_gesture_admission(
                view,
                read,
                surfaces.as_ptr(),
                surface_count.get(),
                admitted.as_ptr(),
            )
        }
    };
    let reset = |value: &Json| *request.borrow_mut() = value.clone();
    let set = |key: &str, value: Json| request.borrow_mut().set(key, value);
    assert_eq!(admit(), Result::Ok);
    assert!(admitted.get().kind == GestureKind::Drag && admitted.get().surface_index == 0);
    assert_eq!(admitted.get().expected_revision, 42);
    set("expected_revision", Json::UInt(u64::MAX));
    assert_eq!(admit(), Result::Ok);
    assert_eq!(admitted.get().expected_revision, -1);
    set("expected_revision", Json::Float(42.0));
    assert_eq!(admit(), Result::Fields);
    reset(&drag);
    set("kind", "unknown".into());
    set("surface_id", "unknown".into());
    assert_eq!(admit(), Result::Kind);
    set("unknown", Json::Null);
    assert_eq!(admit(), Result::Fields);
    reset(&drag);
    set("surface_id", "unknown".into());
    set("swipe_backend", Json::Null);
    assert_eq!(admit(), Result::Surface);
    set("surface_id", "pad".into());
    assert_eq!(admit(), Result::DragBackend);
    set("kind", "swipe".into());
    assert_eq!(admit(), Result::SwipeBackend);
    set("swipe_backend", "scroll".into());
    assert_eq!(admit(), Result::Ok);
    set("surface_id", "touch".into());
    assert_eq!(admit(), Result::SwipeBackend);
    set("kind", "drag".into());
    assert_eq!(admit(), Result::Surface);

    reset(&drag);
    let bounds = InputRect {
        left: -20,
        top: -10,
        right: 0,
        bottom: 10,
    };
    let points = RefCell::new(blank_points());
    let count = Cell::new(0_usize);
    let region = surfaces.borrow()[0].region;
    let plan = || {
        let request = request.borrow();
        let view = wire(&request);
        let mut points = points.borrow_mut();
        // SAFETY: the borrowed request stays alive and unmoved during the call.
        unsafe {
            adl_uia_gesture_plan(
                view,
                read,
                bounds,
                region,
                points.as_mut_ptr(),
                points.len(),
                count.as_ptr(),
            )
        }
    };
    let set_point = |index: usize, key: &str, value: Json| {
        let mut request = request.borrow_mut();
        element(member(&mut request, "points"), index).set(key, value);
    };
    assert_eq!(plan(), Result::Ok);
    assert_eq!(count.get(), 2);
    {
        let points = points.borrow();
        assert!(points[0].x == -18 && points[0].y == -8 && points[0].time_ms == 0);
        assert!(points[1].x == -17 && points[1].y == -8 && points[1].time_ms == 5000);
    }
    set_point(1, "t_ms", Json::Int(5001));
    assert_eq!(plan(), Result::Time);
    set_point(1, "t_ms", Json::UInt(u64::MAX));
    assert_eq!(plan(), Result::Time);
    set_point(1, "x", Json::Int(20));
    assert_eq!(plan(), Result::Point);
    // Source validation belongs after the live proof check.
    assert_eq!(admit(), Result::Ok);
    reset(&drag);
    set_point(1, "t_ms", Json::Int(0));
    assert_eq!(plan(), Result::Bounds);
    reset(&drag);
    set_point(0, "t_ms", Json::Int(1));
    assert_eq!(plan(), Result::Bounds);
    reset(&drag);
    set_point(1, "x", Json::Int(8));
    assert_eq!(plan(), Result::Bounds);
    set_point(1, "x", Json::Float(7.999));
    assert_eq!(plan(), Result::Ok);
    set_point(1, "x", Json::Float(2.999));
    assert_eq!(plan(), Result::NoMovement);
    set_point(1, "extra", Json::Null);
    assert_eq!(plan(), Result::Point);
    let many: Vec<Json> = (0..MAX_GESTURE_POINTS)
        .map(|i| {
            object([
                ("x", Json::Int(2 + (i % 2) as i64)),
                ("y", Json::Int(2)),
                ("t_ms", Json::Int(i as i64)),
            ])
        })
        .collect();
    set("points", Json::Array(many));
    assert_eq!(admit(), Result::Ok);
    assert_eq!(plan(), Result::Ok);
    assert_eq!(count.get(), MAX_GESTURE_POINTS);
    request.borrow_mut().get_mut_points().push(object([
        ("x", Json::Int(2)),
        ("y", Json::Int(2)),
        ("t_ms", Json::Int(MAX_GESTURE_POINTS as i64)),
    ]));
    assert_eq!(admit(), Result::Fields);
    assert_eq!(plan(), Result::Fields);
    let mut point = InputPoint {
        x: 0,
        y: 0,
        time_ms: 0,
    };
    // SAFETY: `point` is writable.
    unsafe {
        assert!(adl_uia_source_point(0.0, -0.0, bounds, &mut point));
        assert!(point.x == -20 && point.y == -10);
        assert!(!adl_uia_source_point(f64::NAN, 0.0, bounds, &mut point));
        assert!(!adl_uia_source_point(0.0, f64::INFINITY, bounds, &mut point));
    }
}

trait PointsMut {
    fn get_mut_points(&mut self) -> &mut Vec<Json>;
}

impl PointsMut for Json {
    fn get_mut_points(&mut self) -> &mut Vec<Json> {
        match member(self, "points") {
            Json::Array(items) => items,
            _ => panic!("points is not an array"),
        }
    }
}

// --------------------------------------------------- shared vocabulary

#[test]
fn sensitive_label_boundaries_and_japanese() {
    for label in ["Shipping address", "Author", "spinbutton", "monkey", "Quantity"] {
        assert!(!is_sensitive_text(label), "{label}");
    }
    for label in [
        "PIN",
        "auth",
        "api_key",
        "access-token",
        "accessToken",
        "newPassword",
        "ApiKeyInput",
        "apiKey1",
        "password1",
        "accessToken2",
        "dummy@example.com",
        "暗証番号",
        "パスワード",
        "認証コード",
        "ＡＰＩキー",
        "apiキー",
    ] {
        assert!(is_sensitive_text(label), "{label}");
    }
}

#[test]
fn consequential_vocabulary_shared_with_the_browser_and_linux_paths() {
    for label in [
        "Delete record",
        "btnDelete",
        "delete_all",
        "delete-row",
        "Submit Form",
        "Log in",
        "login",
        "LogIn",
        "Sign up",
        "sign-in",
        "Remove item",
        "sendMail",
        "Pay now",
        "Checkout",
        "Register",
        "Transfer funds",
        "Confirm",
        "Cancel order",
        "Order",
        "削除",
        "注文を確定",
        "キャンセル",
        "ログイン",
        "振込",
        "Ｄｅｌｅｔｅ",
        "送信",
        "Close",
        "Quit",
        "Exit",
        "Discard",
        "Don't save",
        "Do not save",
        "閉じる",
        "終了",
        "破棄",
        "保存しない",
    ] {
        assert!(is_consequential_text(label), "{label}");
    }
    for label in [
        "",
        "Find",
        "Fixture button",
        "Remove filters",
        "Remove filter",
        "Shipping address",
        "Recorder",
        "Payload",
        "Sender",
        "Registered users",
        "Confirmation",
        "Fixture text",
        "FixtureText",
        "Cancelled",
        "Orders list",
        "Save",
        "Find",
        "Save dialog",
    ] {
        assert!(!is_consequential_text(label), "unexpectedly consequential: {label}");
    }
}
