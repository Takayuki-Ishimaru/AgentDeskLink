use crate::{
    application,
    desktop_visual::{VisualPermission, WireCapture},
    privacy::{clip, redact_text},
    visual_store::ProtectedImage,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(crate) mod input;
mod recovery;

const LINE_BYTES: usize = 65_536;
const CAPTURE_LINE_BYTES: usize = 12 * 1024 * 1024;
const HELPER_BYTES: u64 = 64 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);
const WINDOWS_UIA_TIMEOUT: Duration = Duration::from_secs(25);
const WAIT_READ_LIMIT: Duration = Duration::from_secs(30);
const CHECK_INTERVAL: Duration = Duration::from_millis(25);
const INPUT_CANCEL_GRACE: Duration = Duration::from_secs(2);

fn request_timeout(request: &Value) -> Duration {
    match request["op"].as_str() {
        Some("prepare_input") => return Duration::from_secs(10),
        Some("commit_input" | "gesture") => return Duration::from_secs(15),
        _ => {}
    }
    if cfg!(windows)
        && matches!(
            request["op"].as_str(),
            Some("snapshot" | "act" | "application" | "capture")
        )
    {
        WINDOWS_UIA_TIMEOUT
    } else {
        TIMEOUT
    }
}

fn strip_engine_environment(command: &mut Command, keys: impl IntoIterator<Item = OsString>) {
    for key in keys {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("ADL_")
        {
            command.env_remove(key);
        }
    }
}

/// First-come, first-served waiting line for the single helper. A caller joins
/// before it first looks at the helper and may only take it while it is at the
/// front, so a later caller can never overtake an earlier one. A caller that
/// gives up (cancellation or timeout) leaves the line when its `Place` drops.
#[derive(Default)]
pub struct Line {
    next: std::sync::atomic::AtomicU64,
    waiting: std::sync::Mutex<std::collections::VecDeque<u64>>,
}

pub struct Place<'a> {
    line: &'a Line,
    ticket: u64,
}

impl Line {
    pub fn join(&self) -> Place<'_> {
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut waiting) = self.waiting.lock() {
            waiting.push_back(ticket);
        }
        Place { line: self, ticket }
    }
}

impl Place<'_> {
    pub fn is_first(&self) -> bool {
        self.line
            .waiting
            .lock()
            .is_ok_and(|waiting| waiting.front() == Some(&self.ticket))
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        if let Ok(mut waiting) = self.line.waiting.lock() {
            waiting.retain(|ticket| *ticket != self.ticket);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DesktopMode {
    ReadOnly,
    Standard,
    Ask,
    /// `allowAllOperations`: every control of a granted application, without
    /// the consequential and control-allowlist gates.
    All,
}

#[derive(Clone)]
pub struct DesktopConfig {
    pub helper: PathBuf,
    pub helper_sha256: Option<String>,
    pub app_id: String,
    pub app_path: PathBuf,
    pub lifecycle_enabled: bool,
    pub operation_mode: DesktopMode,
    pub visual: VisualPermission,
    pub controls_path: Option<PathBuf>,
    pub interactive: input::InputPolicy,
    /// `allowAllApplications`: every application of the current user is a
    /// target, so `app_id` names none of them.
    pub all_applications: bool,
    /// `allowPersonalData`: names and the like in element text stay readable.
    /// Credentials are always masked.
    pub allow_personal: bool,
}

impl DesktopConfig {
    pub fn can_capture(&self) -> bool {
        self.visual.enabled
            && match std::env::consts::OS {
                "windows" => !self.lifecycle_enabled,
                "macos" => self.visual.allow_unredacted,
                _ => false,
            }
    }

    pub fn can_interact(&self) -> bool {
        self.can_capture()
            && self.interactive.enabled
            // Physical input never waits for a per-action approval, so only
            // the modes that permit unconfirmed mutations carry it. A
            // configuration file must also name a control allowlist; that is
            // checked when the file is loaded.
            && matches!(
                self.operation_mode,
                DesktopMode::All | DesktopMode::Standard
            )
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DesktopError {
    pub code: &'static str,
    pub may_have_executed: bool,
}

impl DesktopError {
    fn new(code: &'static str) -> Self {
        Self {
            code,
            may_have_executed: false,
        }
    }

    fn ambiguous(mut self, may_have_executed: bool) -> Self {
        self.may_have_executed |= may_have_executed;
        self
    }
}

type Result<T> = std::result::Result<T, DesktopError>;

pub struct DesktopTarget {
    pub id: String,
    pub application_id: String,
    pub label: String,
    pub window: Value,
    pub mutations: bool,
    pub capture_enabled: bool,
    pub interactive_backends: Option<Vec<input::GestureBackend>>,
}

pub struct DesktopSession {
    generation: Arc<AtomicBool>,
    id: String,
    pub target_id: String,
    pub mutations: bool,
    pub capture_enabled: bool,
    pub interactive_backends: Option<Vec<input::GestureBackend>>,
}

impl DesktopSession {
    pub fn is_current(&self) -> bool {
        self.generation.load(Ordering::Acquire)
    }

    pub(crate) fn capture_generation(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.generation)
    }

    #[cfg(test)]
    pub(crate) fn capture_fixture(generation: Arc<AtomicBool>) -> Self {
        Self {
            generation,
            id: "fixture-window-session".into(),
            target_id: "fixture-window".into(),
            mutations: false,
            capture_enabled: true,
            interactive_backends: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopSnapshot {
    pub revision: u64,
    pub elements: Vec<DesktopElement>,
    pub truncated: bool,
    #[serde(default, deserialize_with = "present_surface_epoch")]
    pub surface_epoch: Option<String>,
}

impl DesktopSnapshot {
    fn valid_shape(&self, capture_only: bool) -> bool {
        if capture_only {
            self.surface_epoch.is_some() && self.elements.is_empty() && !self.truncated
        } else {
            self.surface_epoch.is_none() && self.elements.len() <= 1_000
        }
    }
}

fn present_surface_epoch<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Option<String>, D::Error> {
    let epoch = String::deserialize(input)?;
    if !crate::desktop_visual::valid_surface_epoch(&epoch) {
        return Err(serde::de::Error::custom("invalid desktop surface epoch"));
    }
    Ok(Some(epoch))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopElement {
    pub id: String,
    pub role: String,
    #[serde(default, deserialize_with = "empty_name")]
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected: Option<bool>,
    #[serde(default)]
    pub sensitive: bool,
}

fn empty_name<'de, D: serde::Deserializer<'de>>(input: D) -> std::result::Result<String, D::Error> {
    Option::<String>::deserialize(input).map(Option::unwrap_or_default)
}

pub enum DesktopAction<'a> {
    Click,
    Fill(&'a str),
    Check(bool),
    Select(Option<&'a str>),
    Scroll(&'a str),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopApplied {
    applied: bool,
    action: Option<String>,
    #[serde(rename = "revision")]
    _revision: Option<u64>,
    #[serde(rename = "detail")]
    _detail: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    pub focus_moved: bool,
}

pub struct Desktop {
    generation: Arc<AtomicBool>,
    input_released: Arc<AtomicBool>,
    config: DesktopConfig,
    helper: Option<Helper>,
    dead: bool,
    /// The helper has answered at least one request. A macOS helper that never answers
    /// is the one the Accessibility permission was withheld from.
    answered: bool,
    issued: BTreeMap<String, IssuedTarget>,
}

#[derive(Clone)]
struct IssuedTarget {
    mutations: bool,
    capture_enabled: bool,
    interactive_backends: Option<Vec<input::GestureBackend>>,
}

impl Desktop {
    pub fn new(config: DesktopConfig, input_released: Arc<AtomicBool>) -> Self {
        Self {
            generation: Arc::new(AtomicBool::new(true)),
            input_released,
            config,
            helper: None,
            dead: false,
            answered: false,
            issued: BTreeMap::new(),
        }
    }

    pub fn stop(&mut self) {
        self.dead = true;
        self.generation.store(false, Ordering::Release);
        self.issued.clear();
        self.helper = None;
    }

    pub fn application(
        &mut self,
        request: &application::Request,
        allowed: &dyn Fn() -> bool,
    ) -> Result<application::State> {
        if !application::platform_supported() {
            return Err(DesktopError::new("E_UNSUPPORTED_ACTION"));
        }
        if !self.config.lifecycle_enabled || request.application_id != self.config.app_id {
            return Err(DesktopError::new("E_POLICY_DENIED"));
        }
        let mutation = request.action.is_mutation();
        let state: application::State = self.call(
            json!({"op":"application","action":request.action}),
            mutation,
            allowed,
        )?;
        if !state.valid_for(request.action) {
            return self.invalid_reply(mutation);
        }
        if request.action == application::Action::Quit && state.changed {
            self.generation.store(false, Ordering::Release);
            self.generation = Arc::new(AtomicBool::new(true));
            self.issued.clear();
        }
        Ok(state)
    }

    pub fn discover(&mut self, allowed: &dyn Fn() -> bool) -> Result<Vec<DesktopTarget>> {
        let reply: Discovery = self.call(json!({"op":"discover"}), false, allowed)?;
        if reply.protocol_version != 2 || reply.targets.len() > 32 {
            return self.invalid_reply(false);
        }
        let focus_guard = if cfg!(windows) {
            reply.autofocusing_disabled == Some(true)
        } else {
            reply.focus_control.as_deref() == Some("probe_guarded_semantic")
        };
        let mutations = self.config.operation_mode != DesktopMode::ReadOnly
            && reply.mutations_enabled
            && focus_guard;
        let capture = self.config.can_capture() && reply.visual_capture == Some(true);
        let mut ids = BTreeSet::new();
        let mut issued = BTreeMap::new();
        let mut targets = Vec::new();
        for target in reply.targets {
            if !ids.insert(target.target_id.clone()) {
                return self.invalid_reply(false);
            }
            let target = self.target(
                target,
                mutations,
                capture,
                reply.interactive_input,
                reply.gesture_backends.as_deref(),
            )?;
            if let Some(target) = target {
                issued.insert(
                    target.id.clone(),
                    IssuedTarget {
                        mutations: target.mutations,
                        capture_enabled: target.capture_enabled,
                        interactive_backends: target.interactive_backends.clone(),
                    },
                );
                targets.push(target);
            }
        }
        self.issued = issued;
        Ok(targets)
    }

    fn target(
        &mut self,
        target: NativeTarget,
        mutations: bool,
        capture: bool,
        interactive: Option<bool>,
        gesture_backends: Option<&[input::GestureBackend]>,
    ) -> Result<Option<DesktopTarget>> {
        if !valid_target_id(&target.target_id)
            || !(self.config.all_applications
                && valid_id(&target.application_id)
                || target.application_id == self.config.app_id)
            || !target.window.valid()
        {
            return self.invalid_reply(false);
        }
        let capture_enabled = capture && (cfg!(windows) || target.capture_only);
        if target.capture_only && !capture_enabled {
            return Ok(None);
        }
        let interactive_backends = (capture_enabled
            && self.config.can_interact()
            && target.interactive_input.or(interactive) == Some(true))
        .then(|| {
            target
                .gesture_backends
                .or_else(|| gesture_backends.map(|backends| backends.to_vec()))
                .unwrap_or_default()
        });
        if interactive_backends.as_ref().is_some_and(|backends| {
            backends.len() > 3 || backends.iter().collect::<BTreeSet<_>>().len() != backends.len()
        }) {
            return self.invalid_reply(false);
        }
        Ok(Some(DesktopTarget {
            id: target.target_id,
            application_id: target.application_id,
            label: bounded_text(&target.label, self.config.allow_personal),
            window: json!(target.window),
            mutations: mutations && !target.capture_only,
            capture_enabled,
            interactive_backends,
        }))
    }

    #[cfg(test)]
    fn open(&mut self, target_id: &str, allowed: &dyn Fn() -> bool) -> Result<DesktopSession> {
        self.open_with_mode(target_id, false, allowed)
    }

    pub fn open_with_mode(
        &mut self,
        target_id: &str,
        interactive: bool,
        allowed: &dyn Fn() -> bool,
    ) -> Result<DesktopSession> {
        let target = self
            .issued
            .get(target_id)
            .cloned()
            .ok_or_else(|| DesktopError::new("E_TARGET_NOT_FOUND"))?;
        if interactive && target.interactive_backends.is_none() {
            return Err(DesktopError::new("E_UNSUPPORTED_ACTION"));
        }
        let mode = if interactive {
            "interactive_desktop"
        } else {
            "background_semantic"
        };
        let opened: Opened = self.call(
            json!({"op":"open","target_id":target_id,"mode":mode}),
            false,
            allowed,
        )?;
        if !valid_id(&opened.session_id)
            || opened
                .target_id
                .as_deref()
                .is_some_and(|id| id != target_id)
        {
            return self.invalid_reply(false);
        }
        Ok(DesktopSession {
            generation: Arc::clone(&self.generation),
            id: opened.session_id,
            target_id: target_id.to_owned(),
            mutations: target.mutations && !interactive,
            capture_enabled: target.capture_enabled,
            interactive_backends: target.interactive_backends.filter(|_| interactive),
        })
    }

    pub fn snapshot(
        &mut self,
        session: &DesktopSession,
        allowed: &dyn Fn() -> bool,
    ) -> Result<DesktopSnapshot> {
        self.snapshot_before(session, allowed, None)
    }

    pub fn capture(
        &mut self,
        session: &DesktopSession,
        expected_epoch: Option<&str>,
        allowed: &dyn Fn() -> bool,
    ) -> Result<ProtectedImage> {
        self.check_session(session)?;
        if !session.capture_enabled || !self.config.can_capture() {
            return Err(DesktopError::new("E_PRIVACY_BLOCKED"));
        }
        let raw: WireCapture = self.call(
            json!({"op":"capture","target_id":session.target_id,"session_id":session.id}),
            false,
            allowed,
        )?;
        if raw.has_input_token() != session.interactive_backends.is_some() {
            return self.invalid_reply(false);
        }
        if expected_epoch.is_some_and(|epoch| !raw.matches_epoch(epoch)) {
            return Err(DesktopError::new("E_STALE_STATE"));
        }
        let image = match raw.protect(&self.config.visual) {
            Ok(image) => image,
            Err("E_BACKEND_UNAVAILABLE") => return self.invalid_reply(false),
            Err(code) => return Err(DesktopError::new(code)),
        };
        if !allowed() {
            return Err(DesktopError::new("E_CANCELLED"));
        }
        Ok(image)
    }

    pub fn prepare_input(
        &mut self,
        session: &DesktopSession,
        token: &str,
        point: input::InputPoint,
        action: input::InputAction,
        target: Option<&input::ExpectedTarget>,
        allowed: &dyn Fn() -> bool,
    ) -> Result<input::PreparedInput> {
        self.check_interactive_input(session)?;
        if !input::handle(token, 128) || target.is_some_and(|target| !target.valid()) {
            return Err(DesktopError::new("E_INVALID_ARGUMENT"));
        }
        let mut request = json!({"op":"prepare_input","target_id":session.target_id,
            "session_id":session.id,"input_token":token,"point":point,"action":action});
        if let Some(target) = target {
            request["expected_target"] = json!(target);
        }
        let mut prepared: input::PreparedInput = self.call(request, true, allowed)?;
        if !prepared.validate(action, target, cfg!(windows)) {
            return self.invalid_reply(true);
        }
        Ok(prepared)
    }

    pub fn commit_input(
        &mut self,
        session: &DesktopSession,
        action: input::InputAction,
        confirmation: &str,
        value: Option<&str>,
        allowed: &dyn Fn() -> bool,
    ) -> Result<input::ExecutedInput> {
        self.check_interactive_input(session)?;
        if !input::handle(confirmation, 128) || !input::payload_valid(action, value) {
            return Err(DesktopError::new("E_INVALID_ARGUMENT"));
        }
        let mut request = json!({"op":"commit_input","target_id":session.target_id,
            "session_id":session.id,"confirmation_id":confirmation});
        if let Some(value) = value {
            request["value"] = json!(value);
        }
        let result: input::ExecutedInput = self.call(request, true, allowed)?;
        if !result.valid(action) {
            self.require_input_recovery();
            return self.invalid_reply(true);
        }
        Ok(result)
    }

    pub fn gesture(
        &mut self,
        session: &DesktopSession,
        reference: &crate::visual_store::VisualMetadata,
        native_revision: u64,
        request: &input::GestureRequest,
        allowed: &dyn Fn() -> bool,
    ) -> Result<input::ExecutedGesture> {
        self.check_interactive_input(session)?;
        let backends = session
            .interactive_backends
            .as_deref()
            .ok_or_else(|| DesktopError::new("E_UNSUPPORTED_ACTION"))?;
        let token = reference
            .input_token
            .as_deref()
            .filter(|token| input::handle(token, 128))
            .ok_or_else(|| DesktopError::new("E_STALE_STATE"))?;
        let backend = self
            .config
            .interactive
            .gesture_backend(
                request,
                backends,
                reference.source.width,
                reference.source.height,
            )
            .map_err(DesktopError::new)?;
        let mut fields = json!({"op":"gesture","target_id":session.target_id,"session_id":session.id,
            "expected_revision":native_revision,"input_token":token,"surface_id":request.surface_id,
            "kind":request.kind,"points":request.points});
        if let Some(swipe) = backend.swipe() {
            fields["swipe_backend"] = json!(swipe);
        }
        let result: input::ExecutedGesture = self.call(fields, true, allowed)?;
        if !result.valid(request, backend) {
            self.require_input_recovery();
            return self.invalid_reply(true);
        }
        Ok(result)
    }

    fn check_interactive_input(&self, session: &DesktopSession) -> Result<()> {
        self.check_session(session)?;
        if !self.config.can_interact() || session.interactive_backends.is_none() {
            return Err(DesktopError::new("E_UNSUPPORTED_ACTION"));
        }
        Ok(())
    }

    fn require_input_recovery(&mut self) {
        if let Some(helper) = self.helper.as_mut() {
            self.input_released.store(false, Ordering::Release);
            helper.release_on_drop = true;
        }
    }

    pub fn snapshot_until(
        &mut self,
        session: &DesktopSession,
        allowed: &dyn Fn() -> bool,
        deadline: Instant,
    ) -> Result<DesktopSnapshot> {
        self.snapshot_before(session, allowed, Some(deadline))
    }

    fn snapshot_before(
        &mut self,
        session: &DesktopSession,
        allowed: &dyn Fn() -> bool,
        deadline: Option<Instant>,
    ) -> Result<DesktopSnapshot> {
        self.check_session(session)?;
        let mut snapshot: DesktopSnapshot = self.call_before(
            json!({"op":"snapshot","target_id":session.target_id,"session_id":session.id}),
            false,
            allowed,
            deadline,
        )?;
        let capture_only = cfg!(target_os = "macos") && session.capture_enabled;
        if !snapshot.valid_shape(capture_only) {
            return self.invalid_reply(false);
        }
        let mut ids = BTreeSet::new();
        for element in &mut snapshot.elements {
            if !valid_id(&element.id)
                || !ids.insert(element.id.as_str())
                || element.role.len() > 100
            {
                return self.invalid_reply(false);
            }
            element.role.make_ascii_lowercase();
            if cfg!(windows) {
                element.role = match element.role.as_str() {
                    "edit" => "textbox",
                    "listitem" => "option",
                    "radiobutton" => "radio",
                    "hyperlink" => "link",
                    "tabitem" => "tab",
                    _ => &element.role,
                }
                .to_owned();
            }
            if element.sensitive {
                element.name = "[redacted]".to_owned();
                element.value = None;
                element.checked = None;
                element.selected = None;
            } else {
                let allow = self.config.allow_personal;
                element.name = bounded_text(&element.name, allow);
                element.value = element.value.as_deref().map(|value| bounded_text(value, allow));
            }
        }
        Ok(snapshot)
    }

    pub fn act(
        &mut self,
        session: &DesktopSession,
        revision: u64,
        element_id: &str,
        action: DesktopAction<'_>,
        approved: bool,
        allowed: &dyn Fn() -> bool,
    ) -> Result<DesktopApplied> {
        self.check_session(session)?;
        if self.config.operation_mode == DesktopMode::ReadOnly {
            return Err(DesktopError::new("E_POLICY_DENIED"));
        }
        if !session.mutations {
            return Err(DesktopError::new("E_UNSUPPORTED_ACTION"));
        }
        if !valid_id(element_id) {
            return Err(DesktopError::new("E_INVALID_ARGUMENT"));
        }
        let mut request = json!({"op":"act","target_id":session.target_id,"session_id":session.id,
            "expected_revision":revision,"element_id":element_id});
        let verb = match action {
            DesktopAction::Click => "click",
            DesktopAction::Fill(value) if value.len() <= 4096 && plain_value(value) => {
                request["value"] = json!(value);
                "fill"
            }
            DesktopAction::Check(checked) => {
                request["checked"] = json!(checked);
                "check"
            }
            DesktopAction::Select(None) => "select",
            DesktopAction::Select(Some(value))
                if cfg!(target_os = "linux")
                    && value.len() <= 512
                    && !value.trim().is_empty()
                    && plain_value(value) =>
            {
                request["value"] = json!(value);
                "select"
            }
            DesktopAction::Select(Some(_)) if !cfg!(target_os = "linux") => {
                return Err(DesktopError::new("E_UNSUPPORTED_ACTION"));
            }
            DesktopAction::Scroll(direction @ ("up" | "down")) => {
                request["direction"] = json!(direction);
                "scroll"
            }
            _ => return Err(DesktopError::new("E_INVALID_ARGUMENT")),
        };
        request["action"] = json!(verb);
        if approved && self.config.operation_mode == DesktopMode::Ask {
            request["approved"] = json!(true);
        }
        let applied: DesktopApplied = self.call(request, true, allowed)?;
        if !applied.applied
            || applied
                .action
                .as_deref()
                .is_some_and(|action| action != verb)
        {
            return self.invalid_reply(true);
        }
        Ok(applied)
    }

    pub fn close(&mut self, session: &DesktopSession, allowed: &dyn Fn() -> bool) -> Result<()> {
        self.check_session(session)?;
        let closed: Closed = self.call(
            json!({"op":"close","target_id":session.target_id,"session_id":session.id}),
            false,
            allowed,
        )?;
        // Linux acknowledges closure with an empty object.
        if closed.closed == Some(false) {
            return self.invalid_reply(false);
        }
        Ok(())
    }

    fn check_session(&self, session: &DesktopSession) -> Result<()> {
        if self.dead || !Arc::ptr_eq(&session.generation, &self.generation) {
            return Err(DesktopError::new("E_TARGET_NOT_FOUND"));
        }
        Ok(())
    }

    // The Windows helper retires all of its private-desktop handles on quit.
    // macOS still accepts an explicit close for a retired semantic session.
    pub fn close_retired(&mut self, session: &DesktopSession, allowed: &dyn Fn() -> bool) {
        if cfg!(target_os = "macos") && !self.dead && self.helper.is_some() {
            let _ = self.call_before::<Closed>(
                json!({"op":"close","target_id":session.target_id,"session_id":session.id}),
                false,
                allowed,
                Some(Instant::now() + Duration::from_millis(150)),
            );
        }
    }

    fn call<T: DeserializeOwned>(
        &mut self,
        request: Value,
        mutation: bool,
        allowed: &dyn Fn() -> bool,
    ) -> Result<T> {
        self.call_before(request, mutation, allowed, None)
    }

    fn call_before<T: DeserializeOwned>(
        &mut self,
        request: Value,
        mutation: bool,
        allowed: &dyn Fn() -> bool,
        deadline: Option<Instant>,
    ) -> Result<T> {
        if !allowed() {
            return Err(DesktopError::new("E_CANCELLED"));
        }
        if deadline.is_some_and(|until| Instant::now() >= until) {
            return Err(DesktopError::new("E_TIMEOUT"));
        }
        if self.dead {
            return Err(DesktopError::new("E_BACKEND_UNAVAILABLE"));
        }
        if self.helper.is_none() {
            match Helper::launch(&self.config, Arc::clone(&self.input_released), allowed) {
                Ok(helper) => self.helper = Some(helper),
                Err(error) => {
                    if error.code != "E_CANCELLED" {
                        self.stop();
                    }
                    return Err(self.before_first_answer(error));
                }
            }
        }
        let holds_input = matches!(request["op"].as_str(), Some("commit_input" | "gesture"));
        let helper = self.helper.as_mut().expect("launched above");
        let result = helper.transport.call(request, mutation, allowed, deadline);
        self.answered |= result.is_ok();
        match result {
            Ok(Ok(result)) => serde_json::from_value(result).or_else(|_| {
                if holds_input {
                    self.require_input_recovery();
                }
                self.invalid_reply(mutation)
            }),
            Ok(Err(error)) => {
                if holds_input && error.may_have_executed {
                    self.require_input_recovery();
                    self.stop();
                }
                Err(error)
            }
            Err(error) => {
                if holds_input && error.may_have_executed {
                    self.require_input_recovery();
                }
                self.stop();
                Err(self.before_first_answer(error))
            }
        }
    }

    /// A macOS helper that fails before it ever answers has no Accessibility permission (or no
    /// reachable accessibility service): say so instead of a generic backend failure.
    fn before_first_answer(&self, error: DesktopError) -> DesktopError {
        if cfg!(target_os = "macos") && !self.answered && error.code == "E_BACKEND_UNAVAILABLE" {
            return DesktopError::new(AX_UNAVAILABLE).ambiguous(error.may_have_executed);
        }
        error
    }

    fn invalid_reply<T>(&mut self, mutation: bool) -> Result<T> {
        self.stop();
        Err(DesktopError::new("E_BACKEND_UNAVAILABLE").ambiguous(mutation))
    }
}

#[derive(Deserialize)]
struct Discovery {
    protocol_version: u8,
    targets: Vec<NativeTarget>,
    mutations_enabled: bool,
    autofocusing_disabled: Option<bool>,
    focus_control: Option<String>,
    visual_capture: Option<bool>,
    interactive_input: Option<bool>,
    gesture_backends: Option<Vec<input::GestureBackend>>,
}

#[derive(Deserialize)]
struct NativeTarget {
    target_id: String,
    application_id: String,
    label: String,
    window: Window,
    #[serde(default)]
    capture_only: bool,
    interactive_input: Option<bool>,
    gesture_backends: Option<Vec<input::GestureBackend>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Window {
    bounds: Bounds,
    display_ids: Vec<String>,
    minimized: bool,
}

impl Window {
    fn valid(&self) -> bool {
        let coordinates = if cfg!(target_os = "macos") {
            "desktop_points_top_left"
        } else {
            "desktop_physical_pixels"
        };
        self.bounds.coordinate_space == coordinates
            && self.bounds.x.is_finite()
            && self.bounds.y.is_finite()
            && self.bounds.width.is_finite()
            && self.bounds.height.is_finite()
            && self.bounds.width >= 0.0
            && self.bounds.height >= 0.0
            && self.display_ids.len() <= 16
            && self.display_ids.iter().all(|id| valid_id(id))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Bounds {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    coordinate_space: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Opened {
    session_id: String,
    target_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Closed {
    closed: Option<bool>,
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}

fn bounded_text(text: &str, allow_personal: bool) -> String {
    clip(&redact_text(text, allow_personal), 512).to_owned()
}

fn plain_value(value: &str) -> bool {
    !value
        .bytes()
        .any(|byte| matches!(byte, 0..=8 | 11..=12 | 14..=31 | 127))
}

fn valid_target_id(id: &str) -> bool {
    id.len() <= 100
        && id
            .strip_prefix("t_")
            .or_else(|| id.strip_prefix("t-"))
            .is_some_and(|suffix| {
                !suffix.is_empty()
                    && suffix
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    request_id: String,
    ok: bool,
    result: Option<serde_json::Map<String, Value>>,
    error: Option<HelperError>,
    #[serde(default)]
    may_have_executed: bool,
}

#[derive(Deserialize)]
struct HelperError {
    code: String,
    #[serde(default)]
    may_have_executed: bool,
}

/// A helper code of its own: the Linux accessibility stack (python3-gi, the Atspi typelib or
/// the accessibility bus) is missing.
pub const ATSPI_UNAVAILABLE: &str = "E_ATSPI_UNAVAILABLE";
/// A macOS helper that never answered: the Accessibility permission is missing.
pub const AX_UNAVAILABLE: &str = "E_AX_UNAVAILABLE";

fn helper_error(code: &str) -> DesktopError {
    DesktopError::new(match code {
        "E_NO_TARGET" | "E_NO_SESSION" | "E_SESSION_INVALID" | "E_TARGET_MISMATCH"
        | "E_STALE_HANDLE" | "E_NO_ELEMENT" | "E_TARGET_NOT_FOUND" => "E_TARGET_NOT_FOUND",
        "E_STALE_REVISION" | "E_STALE_ELEMENT" | "E_STALE_STATE" => "E_STALE_STATE",
        "E_PATTERN_UNSUPPORTED" | "E_UNSUPPORTED_ACTION" => "E_UNSUPPORTED_ACTION",
        "E_BAD_REQUEST" | "E_INVALID_ARGUMENT" => "E_INVALID_ARGUMENT",
        // The Linux helper reports a missing accessibility stack with its own code, so the
        // server can name the installation steps instead of a generic backend failure.
        "E_ATSPI_UNAVAILABLE" => ATSPI_UNAVAILABLE,
        "E_CONFIG" | "E_BACKEND_UNAVAILABLE" => "E_BACKEND_UNAVAILABLE",
        "E_INTERFERENCE_RISK" => "E_INTERFERENCE_RISK",
        "E_FOCUS_CHANGED" => "E_FOCUS_CHANGED",
        "E_NOT_INTERACTABLE" => "E_NOT_INTERACTABLE",
        "E_APPROVAL_REQUIRED" => "E_APPROVAL_REQUIRED",
        "E_PRIVACY_BLOCKED" => "E_PRIVACY_BLOCKED",
        "E_TIMEOUT" => "E_TIMEOUT",
        "E_PARTIAL_EXECUTION" => "E_PARTIAL_EXECUTION",
        "E_CANCELLED" => "E_CANCELLED",
        "E_RESOURCE_LIMIT" => "E_RESOURCE_LIMIT",
        "E_INTERNAL" => "E_INTERNAL",
        _ => "E_POLICY_DENIED",
    })
}

struct Exchange {
    line: Vec<u8>,
    response: Option<ExpectedReply>,
}

struct ExpectedReply {
    reply: SyncSender<Option<Vec<u8>>>,
    response_limit: usize,
}

struct Helper {
    transport: HelperTransport,
    child: Child,
    release_on_drop: bool,
    recovery_binary: Option<(PathBuf, String)>,
    input_released: Arc<AtomicBool>,
}

struct HelperTransport {
    requests: SyncSender<Exchange>,
    pending_read: Option<PendingExchange>,
}

struct PendingExchange {
    id: String,
    received: Receiver<Option<Vec<u8>>>,
    expires: Instant,
}

enum ExchangeResult {
    Complete(Result<Value>),
    Interrupted(DesktopError),
}

impl HelperTransport {
    fn call(
        &mut self,
        request: Value,
        mutation: bool,
        allowed: &dyn Fn() -> bool,
        deadline: Option<Instant>,
    ) -> Result<Result<Value>> {
        if mutation && deadline.is_some() {
            return Ok(Err(DesktopError::new("E_INTERNAL")));
        }
        // A caller can leave a read early, but the corresponding reply must be
        // consumed before another request is handed to the same helper.
        if let Some(pending) = self.pending_read.take() {
            let drain_until =
                deadline.unwrap_or_else(|| Instant::now() + request_timeout(&request));
            if let ExchangeResult::Interrupted(error) =
                receive_reply(&pending, false, allowed, Some(drain_until))?
            {
                self.pending_read = Some(pending);
                return Ok(Err(error));
            }
        }
        if matches!(
            request["op"].as_str(),
            Some("prepare_input" | "commit_input" | "gesture")
        ) {
            return self.call_input(request, mutation, allowed);
        }
        let Some(until) = deadline else {
            return call_helper(&self.requests, request, mutation, allowed);
        };
        let pending = match enqueue(&self.requests, request, allowed, Some(until))? {
            Ok(pending) => pending,
            Err(error) => return Ok(Err(error)),
        };
        match receive_reply(&pending, false, allowed, Some(until))? {
            ExchangeResult::Complete(result) => Ok(result),
            ExchangeResult::Interrupted(error) => {
                self.pending_read = Some(pending);
                Ok(Err(error))
            }
        }
    }

    fn call_input(
        &self,
        request: Value,
        mutation: bool,
        allowed: &dyn Fn() -> bool,
    ) -> Result<Result<Value>> {
        let mut pending = match enqueue(&self.requests, request, allowed, None)? {
            Ok(pending) => pending,
            Err(error) => return Ok(Err(error)),
        };
        let failure = match receive_reply(&pending, mutation, allowed, Some(pending.expires)) {
            Ok(ExchangeResult::Complete(result)) => {
                return Ok(result.map_err(|error| {
                    error.ambiguous(matches!(error.code, "E_CANCELLED" | "E_TIMEOUT") && mutation)
                }));
            }
            Ok(ExchangeResult::Interrupted(error)) => error.ambiguous(mutation),
            Err(error) if error.code == "E_TIMEOUT" => error,
            Err(error) => return Err(error),
        };
        let mut cancel = serde_json::to_vec(&json!({"op":"cancel_input","request_id":pending.id}))
            .map_err(|_| failure)?;
        cancel.push(b'\n');
        self.requests
            .try_send(Exchange {
                line: cancel,
                response: None,
            })
            .map_err(|_| failure)?;
        pending.expires = Instant::now() + INPUT_CANCEL_GRACE;
        match receive_reply(&pending, mutation, &|| true, None) {
            Ok(ExchangeResult::Complete(_)) => Ok(Err(failure)),
            _ => Err(failure),
        }
    }
}

/// The helper's grant flags. Operation breadth and target breadth are separate
/// grants: `--allow-all` alone would also widen the helper's window
/// enumeration, so it is always paired with `--restrict-targets` unless every
/// application is granted. The helpers refuse a tier or a control allowlist
/// next to `--allow-all`.
fn policy_arguments(config: &DesktopConfig) -> Vec<std::ffi::OsString> {
    let all_operations = config.operation_mode == DesktopMode::All;
    let mut arguments: Vec<std::ffi::OsString> = Vec::new();
    if all_operations {
        arguments.push("--allow-all".into());
    }
    if config.all_applications {
        arguments.push("--all-apps".into());
    } else if all_operations {
        arguments.push("--restrict-targets".into());
    }
    arguments.extend([
        "--app-id".into(),
        config.app_id.as_str().into(),
        "--app-path".into(),
        config.app_path.as_os_str().to_owned(),
    ]);
    match (&config.controls_path, config.operation_mode) {
        (_, DesktopMode::All) | (None, DesktopMode::ReadOnly) => {}
        (Some(controls), _) => {
            arguments.extend(["--controls-file".into(), controls.as_os_str().to_owned()]);
        }
        (None, DesktopMode::Standard) => {
            arguments.extend(["--operation-mode".into(), "standard".into()]);
        }
        (None, DesktopMode::Ask) => {
            arguments.extend(["--operation-mode".into(), "ask".into()]);
        }
    }
    arguments
}

impl Helper {
    fn launch(
        config: &DesktopConfig,
        input_released: Arc<AtomicBool>,
        allowed: &dyn Fn() -> bool,
    ) -> Result<Self> {
        let unavailable = DesktopError::new("E_BACKEND_UNAVAILABLE");
        if !valid_id(&config.app_id)
            || !config.app_path.is_absolute()
            || !config.helper.is_absolute()
        {
            return Err(unavailable);
        }
        let helper = config.helper.canonicalize().map_err(|_| unavailable)?;
        if !helper.is_file()
            || (cfg!(windows)
                && !helper
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")))
        {
            return Err(unavailable);
        }
        let (verified, recovery_binary) =
            match (config.helper_sha256.as_deref(), config.can_interact()) {
                (Some(digest), recovery) => (
                    Some(verify_helper(&helper, digest)?),
                    recovery.then(|| (helper.clone(), digest.to_owned())),
                ),
                (None, true) => {
                    let (file, digest) = helper_digest(&helper)?;
                    (Some(file), Some((helper.clone(), digest)))
                }
                (None, false) => (None, None),
            };
        // On Windows this handle prevents replacement until the process starts.
        let _verified = verified;
        if !allowed() {
            return Err(DesktopError::new("E_CANCELLED"));
        }
        let mut command = Command::new(&helper);
        strip_engine_environment(&mut command, std::env::vars_os().map(|(key, _)| key));
        command.args(policy_arguments(config));
        if application::platform_supported() && config.lifecycle_enabled {
            command.arg("--lifecycle-enabled");
        }
        if config.can_capture() {
            command.arg("--visual-enabled");
        }
        if config.can_interact() {
            let policy = config.interactive.helper_json().map_err(|_| unavailable)?;
            if policy.len() > 8192 {
                return Err(DesktopError::new("E_RESOURCE_LIMIT"));
            }
            command.arg("--interactive-config").arg(policy);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| unavailable)?;
        let (requests, queue) = sync_channel(2);
        let pipes = child.stdin.take().zip(child.stdout.take());
        let workers = pipes.and_then(|(input, output)| {
            let (responses, reading) = sync_channel(1);
            let read = thread::Builder::new()
                .name("native-desktop-stdout".into())
                .spawn(move || read_exchanges(output, reading))
                .ok()?;
            let write = thread::Builder::new()
                .name("native-desktop-stdin".into())
                .spawn(move || write_exchanges(input, queue, responses))
                .ok()?;
            Some((read, write))
        });
        if workers.is_none() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(unavailable);
        }
        Ok(Self {
            transport: HelperTransport {
                requests,
                pending_read: None,
            },
            child,
            release_on_drop: false,
            recovery_binary,
            input_released,
        })
    }
}

/// An outer error invalidates the transport. A helper policy or stale-state
/// rejection leaves the transport available.
fn call_helper(
    requests: &SyncSender<Exchange>,
    request: Value,
    mutation: bool,
    allowed: &dyn Fn() -> bool,
) -> Result<Result<Value>> {
    let pending = match enqueue(requests, request, allowed, None)? {
        Ok(pending) => pending,
        Err(error) => return Ok(Err(error)),
    };
    match receive_reply(&pending, mutation, allowed, None)? {
        ExchangeResult::Complete(result) => Ok(result),
        ExchangeResult::Interrupted(error) => Err(error.ambiguous(mutation)),
    }
}

fn enqueue(
    requests: &SyncSender<Exchange>,
    mut request: Value,
    allowed: &dyn Fn() -> bool,
    deadline: Option<Instant>,
) -> Result<Result<PendingExchange>> {
    let response_limit = if request["op"] == "capture" {
        CAPTURE_LINE_BYTES
    } else {
        LINE_BYTES
    };
    // UIA can walk a cold application tree through synchronous provider calls.
    // A caller-supplied wait still uses its own absolute deadline for the reply.
    let transport_timeout = if deadline.is_some() {
        WAIT_READ_LIMIT
    } else {
        request_timeout(&request)
    };
    let id = Uuid::new_v4().to_string();
    request["request_id"] = json!(id);
    let mut line = serde_json::to_vec(&request).map_err(|_| DesktopError::new("E_INTERNAL"))?;
    line.push(b'\n');
    if line.len() > LINE_BYTES {
        return Ok(Err(DesktopError::new("E_RESOURCE_LIMIT")));
    }
    let (reply, received) = sync_channel(1);
    if !allowed() {
        return Ok(Err(DesktopError::new("E_CANCELLED")));
    }
    if deadline.is_some_and(|until| Instant::now() >= until) {
        return Ok(Err(DesktopError::new("E_TIMEOUT")));
    }
    requests
        .try_send(Exchange {
            line,
            response: Some(ExpectedReply {
                reply,
                response_limit,
            }),
        })
        .map_err(|_| DesktopError::new("E_BACKEND_UNAVAILABLE"))?;
    Ok(Ok(PendingExchange {
        id,
        received,
        expires: Instant::now() + transport_timeout,
    }))
}

fn receive_reply(
    pending: &PendingExchange,
    mutation: bool,
    allowed: &dyn Fn() -> bool,
    deadline: Option<Instant>,
) -> Result<ExchangeResult> {
    let invalid = || DesktopError::new("E_BACKEND_UNAVAILABLE").ambiguous(mutation);
    let line = loop {
        if !allowed() {
            return if deadline.is_some() {
                Ok(ExchangeResult::Interrupted(DesktopError::new(
                    "E_CANCELLED",
                )))
            } else {
                Err(DesktopError::new("E_CANCELLED").ambiguous(mutation))
            };
        }
        let now = Instant::now();
        if now >= pending.expires {
            // A previously timed-out read may already have finished while idle.
            // Its buffered reply is still safe to validate and drain.
            if deadline.is_some()
                && let Ok(Some(line)) = pending.received.try_recv()
            {
                break line;
            }
            return Err(DesktopError::new("E_TIMEOUT").ambiguous(mutation));
        }
        let until = deadline.map_or(pending.expires, |until| until.min(pending.expires));
        let remaining = until.saturating_duration_since(now);
        if remaining.is_zero() {
            return Ok(ExchangeResult::Interrupted(DesktopError::new("E_TIMEOUT")));
        }
        match pending.received.recv_timeout(remaining.min(CHECK_INTERVAL)) {
            Ok(line) => break line.ok_or_else(invalid)?,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(invalid()),
        }
    };
    if deadline.is_none() && !allowed() {
        return Err(DesktopError::new("E_CANCELLED").ambiguous(mutation));
    }
    let response: Reply = serde_json::from_slice(&line).map_err(|_| invalid())?;
    if response.request_id != pending.id {
        return Err(invalid());
    }
    let result = match (response.ok, response.result, response.error) {
        (true, Some(result), None) => Ok(Value::Object(result)),
        (false, None, Some(error)) if error.code.len() <= 100 => {
            let ambiguous = response.may_have_executed
                || error.may_have_executed
                || error.code == "E_PARTIAL_EXECUTION";
            Err(helper_error(&error.code).ambiguous(ambiguous))
        }
        _ => return Err(invalid()),
    };
    let result = if deadline.is_some() && !allowed() {
        Err(DesktopError::new("E_CANCELLED"))
    } else if deadline.is_some_and(|until| Instant::now() >= until) {
        Err(DesktopError::new("E_TIMEOUT"))
    } else {
        result
    };
    Ok(ExchangeResult::Complete(result))
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let stopped = self.child.wait().is_ok();
        if stopped
            && self.release_on_drop
            && let Some((path, digest)) = &self.recovery_binary
            && recovery::release_input(path, digest)
        {
            self.input_released.store(true, Ordering::Release);
        }
    }
}

fn write_exchanges(
    mut input: ChildStdin,
    queue: Receiver<Exchange>,
    responses: SyncSender<ExpectedReply>,
) {
    while let Ok(Exchange { line, response }) = queue.recv() {
        if input.write_all(&line).and_then(|()| input.flush()).is_err() {
            if let Some(response) = response {
                let _ = response.reply.send(None);
            }
            break;
        }
        if let Some(response) = response
            && responses.send(response).is_err()
        {
            break;
        }
    }
}

fn read_exchanges(output: ChildStdout, queue: Receiver<ExpectedReply>) {
    let mut reader = BufReader::new(output);
    while let Ok(ExpectedReply {
        reply,
        response_limit,
    }) = queue.recv()
    {
        let result = read_line(&mut reader, response_limit);
        let complete = result.is_some();
        if reply.send(result).is_err() || !complete {
            break;
        }
    }
}

fn read_line(reader: &mut impl BufRead, limit: usize) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    reader
        .take(limit as u64 + 2)
        .read_until(b'\n', &mut line)
        .ok()?;
    if line.pop() != Some(b'\n') {
        return None;
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    (line.len() <= limit).then_some(line)
}

fn verify_helper(path: &Path, expected: &str) -> Result<File> {
    let unavailable = DesktopError::new("E_BACKEND_UNAVAILABLE");
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(unavailable);
    }
    let (file, digest) = helper_digest(path)?;
    if !digest.eq_ignore_ascii_case(expected) {
        return Err(unavailable);
    }
    Ok(file)
}

fn helper_digest(path: &Path) -> Result<(File, String)> {
    let unavailable = DesktopError::new("E_BACKEND_UNAVAILABLE");
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    let mut file = options.open(path).map_err(|_| unavailable)?;
    let metadata = file.metadata().map_err(|_| unavailable)?;
    if !metadata.is_file() || metadata.len() > HELPER_BYTES {
        return Err(unavailable);
    }
    let mut digest = Sha256::new();
    if std::io::copy(&mut (&mut file).take(HELPER_BYTES + 1), &mut digest)
        .map_err(|_| unavailable)?
        > HELPER_BYTES
    {
        return Err(unavailable);
    }
    Ok((file, format!("{:x}", digest.finalize())))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Replaces linux-desktop.test.ts: the helper's missing-accessibility code stays distinct from a
    // generic backend failure, so the server can name the installation steps.
    #[test]
    fn a_missing_accessibility_stack_is_a_code_of_its_own() {
        assert_eq!(helper_error("E_ATSPI_UNAVAILABLE").code, ATSPI_UNAVAILABLE);
        assert_ne!(helper_error("E_ATSPI_UNAVAILABLE").code, "E_BACKEND_UNAVAILABLE");
        for code in ["E_CONFIG", "E_BACKEND_UNAVAILABLE"] {
            assert_eq!(helper_error(code).code, "E_BACKEND_UNAVAILABLE");
        }
        // Only a macOS helper that never answered is read as a withheld permission.
        let desktop = Desktop::new(grant_config(DesktopMode::Standard, false), Arc::new(AtomicBool::new(true)));
        let before = desktop.before_first_answer(DesktopError::new("E_BACKEND_UNAVAILABLE"));
        assert_eq!(
            before.code,
            if cfg!(target_os = "macos") { AX_UNAVAILABLE } else { "E_BACKEND_UNAVAILABLE" }
        );
        assert_eq!(
            desktop.before_first_answer(DesktopError::new("E_TIMEOUT")).code,
            "E_TIMEOUT"
        );
    }
    use std::cell::Cell;

    fn grant_config(mode: DesktopMode, all_applications: bool) -> DesktopConfig {
        DesktopConfig {
            helper: PathBuf::from("helper"),
            helper_sha256: None,
            app_id: if all_applications { "*" } else { "fixture" }.to_owned(),
            app_path: PathBuf::from("app"),
            lifecycle_enabled: false,
            operation_mode: mode,
            visual: VisualPermission::default(),
            controls_path: None,
            interactive: input::InputPolicy::default(),
            all_applications,
            allow_personal: false,
        }
    }

    // The helper flags of the original adapter (src/desktop.ts): the tier, or
    // --allow-all bound to the named application, or every application.
    #[test]
    fn helper_flags_keep_operation_and_application_breadth_separate() {
        let flags = |mode, all_applications| {
            policy_arguments(&grant_config(mode, all_applications))
                .into_iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(
            flags(DesktopMode::ReadOnly, false),
            "--app-id fixture --app-path app"
        );
        assert_eq!(
            flags(DesktopMode::Standard, false),
            "--app-id fixture --app-path app --operation-mode standard"
        );
        assert_eq!(
            flags(DesktopMode::Ask, false),
            "--app-id fixture --app-path app --operation-mode ask"
        );
        assert_eq!(
            flags(DesktopMode::All, false),
            "--allow-all --restrict-targets --app-id fixture --app-path app"
        );
        assert_eq!(
            flags(DesktopMode::ReadOnly, true),
            "--all-apps --app-id * --app-path app"
        );
        assert_eq!(
            flags(DesktopMode::Standard, true),
            "--all-apps --app-id * --app-path app --operation-mode standard"
        );
        assert_eq!(
            flags(DesktopMode::All, true),
            "--allow-all --all-apps --app-id * --app-path app"
        );
        let mut listed = grant_config(DesktopMode::Standard, false);
        listed.controls_path = Some(PathBuf::from("controls.json"));
        assert!(
            policy_arguments(&listed)
                .ends_with(&["--controls-file".into(), "controls.json".into()])
        );
        listed.operation_mode = DesktopMode::All;
        assert!(!policy_arguments(&listed).contains(&"--controls-file".into()));
    }

    // `allowAllApplications` / `desktopAppId`: a discovered window belongs to
    // the named application unless every application is granted.
    #[test]
    fn discovered_targets_follow_the_application_selection() {
        let window = || {
            serde_json::from_value::<NativeTarget>(json!({
                "target_id":"t_other", "application_id":"other.app", "label":"Other",
                "window":{"bounds":{"x":0,"y":0,"width":80,"height":30,
                    "coordinate_space":if cfg!(target_os = "macos") {
                        "desktop_points_top_left"
                    } else {
                        "desktop_physical_pixels"
                    }},"display_ids":[],"minimized":false}
            }))
            .unwrap()
        };
        let released = || Arc::new(AtomicBool::new(true));
        let mut named = Desktop::new(grant_config(DesktopMode::Standard, false), released());
        assert!(named.target(window(), true, false, None, None).is_err());
        let mut broad = Desktop::new(grant_config(DesktopMode::Standard, true), released());
        let target = broad
            .target(window(), true, false, None, None)
            .unwrap()
            .unwrap();
        assert_eq!(target.application_id, "other.app");
        assert!(target.mutations && target.interactive_backends.is_none());
    }

    // `allowPhysicalInput`: without the grant, or in a tier that waits for an
    // approval or permits no mutation, no session can take physical input.
    #[test]
    fn physical_input_needs_its_grant_the_window_image_and_an_unconfirmed_tier() {
        let supported = cfg!(any(windows, target_os = "macos"));
        for (mode, granted, images, expected) in [
            (DesktopMode::All, true, true, supported),
            (DesktopMode::Standard, true, true, supported),
            (DesktopMode::Ask, true, true, false),
            (DesktopMode::ReadOnly, true, true, false),
            (DesktopMode::All, false, true, false),
            (DesktopMode::All, true, false, false),
        ] {
            let mut config = grant_config(mode, true);
            config.visual = VisualPermission::from_grant(images);
            if granted {
                config.interactive = input::InputPolicy::whole_window();
            }
            assert!(config.interactive.valid());
            assert_eq!(config.can_interact(), expected);
        }
    }

    fn unlaunchable(lifecycle: bool) -> Desktop {
        let missing = std::env::temp_dir().join("adl-helper-that-does-not-exist");
        Desktop::new(
            DesktopConfig {
                helper: missing.clone(),
                helper_sha256: None,
                app_id: "fixture".into(),
                app_path: missing,
                lifecycle_enabled: lifecycle,
                operation_mode: DesktopMode::ReadOnly,
                visual: VisualPermission::default(),
                controls_path: None,
                interactive: input::InputPolicy::default(),
                all_applications: false,
                allow_personal: false,
            },
            Arc::new(AtomicBool::new(true)),
        )
    }

    // Replaces application-lifecycle.test.ts: "pre-cancelled lifecycle does not
    // launch its helper" (and the same rule for every other desktop call).
    #[test]
    fn a_call_cancelled_before_dispatch_never_launches_the_helper() {
        let mut desktop = unlaunchable(false);
        let error = desktop.discover(&|| false).err().unwrap();
        assert_eq!(error.code, "E_CANCELLED");
        assert!(!error.may_have_executed);
        assert!(desktop.helper.is_none() && !desktop.dead);
        // Only a call that is allowed to run tries (and here fails) to start it.
        let error = desktop.discover(&|| true).err().unwrap();
        let expected = if cfg!(target_os = "macos") {
            AX_UNAVAILABLE
        } else {
            "E_BACKEND_UNAVAILABLE"
        };
        assert_eq!(error.code, expected);
        assert!(desktop.dead);
    }

    // Replaces application-lifecycle.test.ts: "lifecycle is explicit opt-in and
    // wrong app IDs cannot start a helper".
    #[test]
    fn lifecycle_needs_the_opt_in_and_the_exact_application_before_any_launch() {
        for (enabled, application_id) in [(false, "fixture"), (true, "other"), (true, "FIXTURE")] {
            let mut desktop = unlaunchable(enabled);
            let request: application::Request = serde_json::from_value(
                json!({"application_id":application_id,"action":"launch"}),
            )
            .unwrap();
            let error = desktop.application(&request, &|| true).err().unwrap();
            assert_eq!(
                error.code,
                if application::platform_supported() {
                    "E_POLICY_DENIED"
                } else {
                    "E_UNSUPPORTED_ACTION"
                },
                "{enabled} {application_id}"
            );
            assert!(desktop.helper.is_none() && !desktop.dead);
        }
    }

    // Replaces application-lifecycle-contract.test.ts: "concurrent lifecycle
    // calls are dispatched in FIFO order" (the waiting line itself).
    #[test]
    fn the_waiting_line_serves_callers_in_arrival_order_and_forgets_those_who_leave() {
        let line = Line::default();
        let first = line.join();
        let second = line.join();
        let third = line.join();
        let fourth = line.join();
        assert!(first.is_first() && !second.is_first() && !third.is_first());
        // A caller that gives up from the middle does not block those behind it.
        drop(third);
        assert!(!second.is_first());
        drop(first);
        assert!(second.is_first() && !fourth.is_first());
        drop(second);
        assert!(fourth.is_first());
        // Late arrivals queue behind everyone who was already waiting.
        let fifth = line.join();
        assert!(!fifth.is_first());
        drop(fourth);
        assert!(fifth.is_first());
    }

    #[test]
    fn mac_capture_only_snapshot_requires_its_private_epoch() {
        let visual =
            json!({"revision":2,"elements":[],"truncated":false,"surface_epoch":"fixture"});
        let snapshot: DesktopSnapshot = serde_json::from_value(visual.clone()).unwrap();
        assert!(snapshot.valid_shape(true));
        assert!(!snapshot.valid_shape(false));
        let mut missing = visual.clone();
        missing.as_object_mut().unwrap().remove("surface_epoch");
        let semantic: DesktopSnapshot = serde_json::from_value(missing).unwrap();
        assert!(semantic.valid_shape(false));
        assert!(!semantic.valid_shape(true));
        let mut explicit_null = visual;
        explicit_null["surface_epoch"] = Value::Null;
        assert!(serde_json::from_value::<DesktopSnapshot>(explicit_null).is_err());
    }

    #[test]
    fn gives_synchronous_windows_provider_calls_time_without_extending_other_operations() {
        for op in ["snapshot", "act", "application"] {
            assert_eq!(
                request_timeout(&json!({"op":op})),
                if cfg!(windows) {
                    WINDOWS_UIA_TIMEOUT
                } else {
                    TIMEOUT
                }
            );
        }
        for op in ["discover", "open", "close"] {
            assert_eq!(request_timeout(&json!({"op":op})), TIMEOUT);
        }
    }

    #[test]
    fn rejects_oversized_and_incomplete_frames() {
        let mut exact = vec![b'a'; LINE_BYTES];
        exact.push(b'\n');
        assert_eq!(
            read_line(&mut exact.as_slice(), LINE_BYTES).unwrap().len(),
            LINE_BYTES
        );
        assert!(read_line(&mut [vec![b'a'], exact].concat().as_slice(), LINE_BYTES).is_none());
        let mut windows = vec![b'a'; LINE_BYTES];
        windows.extend_from_slice(b"\r\n");
        assert_eq!(
            read_line(&mut windows.as_slice(), LINE_BYTES)
                .unwrap()
                .len(),
            LINE_BYTES
        );
        assert!(read_line(&mut b"no newline".as_slice(), LINE_BYTES).is_none());
    }

    #[test]
    fn redacts_a_value_that_crosses_the_public_text_limit() {
        let text = format!("{} sample@example.test", "_".repeat(500));
        let output = bounded_text(&text, false);
        assert!(output.len() <= 512);
        assert!(!output.contains("sample"));
    }

    #[test]
    fn verifies_managed_helper_digest_before_launch() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("helper");
        std::fs::write(&file, b"helper fixture").unwrap();
        let expected = format!("{:x}", Sha256::digest(b"helper fixture"));
        drop(verify_helper(&file, &expected).unwrap());
        assert!(verify_helper(&file, "skip").is_err());
        std::fs::write(&file, b"changed fixture").unwrap();
        assert!(verify_helper(&file, &expected).is_err());
    }

    #[test]
    fn mismatched_act_reply_preserves_uncertainty() {
        let (sender, queue) = sync_channel::<Exchange>(1);
        let responder = thread::spawn(move || {
            let exchange = queue.recv_timeout(Duration::from_secs(2)).unwrap();
            let response =
                json!({"ok":true,"request_id":"some-other-request","result":{"applied":true}});
            exchange
                .response
                .unwrap()
                .reply
                .send(Some(serde_json::to_vec(&response).unwrap()))
                .unwrap();
        });
        let error = call_helper(&sender, json!({"op":"act"}), true, &|| true).unwrap_err();
        assert_eq!(error.code, "E_BACKEND_UNAVAILABLE");
        assert!(error.may_have_executed);
        responder.join().unwrap();
    }

    #[test]
    fn cancellation_distinguishes_preflight_and_dispatched_action() {
        let (sender, queue) = sync_channel::<Exchange>(1);
        let error = call_helper(&sender, json!({"op":"act"}), true, &|| false)
            .unwrap()
            .unwrap_err();
        assert_eq!(error.code, "E_CANCELLED");
        assert!(!error.may_have_executed);
        assert!(queue.try_recv().is_err());

        let calls = Cell::new(0);
        let error = call_helper(&sender, json!({"op":"act"}), true, &|| {
            calls.set(calls.get() + 1);
            calls.get() == 1
        })
        .unwrap_err();
        assert_eq!(error.code, "E_CANCELLED");
        assert!(error.may_have_executed);
        assert!(queue.try_recv().is_ok());
    }

    #[test]
    fn known_helper_policy_error_keeps_transport_available() {
        let (sender, queue) = sync_channel::<Exchange>(1);
        let responder = thread::spawn(move || {
            let exchange = queue.recv_timeout(Duration::from_secs(2)).unwrap();
            let request: Value = serde_json::from_slice(&exchange.line).unwrap();
            let response = json!({"ok":false,"request_id":request["request_id"],
                "error":{"code":"E_APPROVAL_REQUIRED","message":"private fixture diagnostic"}});
            exchange
                .response
                .unwrap()
                .reply
                .send(Some(serde_json::to_vec(&response).unwrap()))
                .unwrap();
        });
        let error = call_helper(&sender, json!({"op":"act"}), true, &|| true)
            .unwrap()
            .unwrap_err();
        assert_eq!(error.code, "E_APPROVAL_REQUIRED");
        assert!(!error.may_have_executed);
        responder.join().unwrap();
    }

    #[test]
    fn partial_input_execution_without_flags_requires_recovery() {
        let (requests, queue) = sync_channel::<Exchange>(1);
        let responder = thread::spawn(move || {
            let exchange = queue.recv_timeout(Duration::from_secs(2)).unwrap();
            let request: Value = serde_json::from_slice(&exchange.line).unwrap();
            let response = json!({"ok":false,"request_id":request["request_id"],
                "error":{"code":"E_PARTIAL_EXECUTION"}});
            exchange
                .response
                .unwrap()
                .reply
                .send(Some(serde_json::to_vec(&response).unwrap()))
                .unwrap();
        });
        let mut transport = HelperTransport {
            requests,
            pending_read: None,
        };
        let error = transport
            .call(json!({"op":"commit_input"}), true, &|| true, None)
            .unwrap()
            .unwrap_err();
        assert_eq!(error.code, "E_PARTIAL_EXECUTION");
        assert!(error.may_have_executed);
        responder.join().unwrap();
    }

    #[test]
    fn physical_cancellation_sends_one_exact_out_of_band_request_and_drains_its_ack() {
        let (requests, queue) = sync_channel::<Exchange>(2);
        let live = Arc::new(AtomicBool::new(true));
        let signal = Arc::clone(&live);
        let responder = thread::spawn(move || {
            let input = queue.recv_timeout(Duration::from_secs(2)).unwrap();
            let request: Value = serde_json::from_slice(&input.line).unwrap();
            assert_eq!(request["op"], "commit_input");
            signal.store(false, Ordering::Release);
            let cancel = queue.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(
                cancel.response.is_none(),
                "cancellation has no independent reply"
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&cancel.line).unwrap(),
                json!({"op":"cancel_input","request_id":request["request_id"]})
            );
            let ack = json!({"ok":false,"request_id":request["request_id"],
                "error":{"code":"E_CANCELLED","may_have_executed":true}});
            input
                .response
                .unwrap()
                .reply
                .send(Some(serde_json::to_vec(&ack).unwrap()))
                .unwrap();

            let next = queue.recv_timeout(Duration::from_secs(2)).unwrap();
            let read: Value = serde_json::from_slice(&next.line).unwrap();
            assert_eq!(read["op"], "snapshot");
            assert_ne!(read["request_id"], request["request_id"]);
            let reply = json!({"ok":true,"request_id":read["request_id"],"result":{"revision":2}});
            next.response
                .unwrap()
                .reply
                .send(Some(serde_json::to_vec(&reply).unwrap()))
                .unwrap();
        });
        let mut transport = HelperTransport {
            requests,
            pending_read: None,
        };
        let interrupted = transport
            .call(
                json!({"op":"commit_input"}),
                true,
                &|| live.load(Ordering::Acquire),
                None,
            )
            .unwrap()
            .unwrap_err();
        assert_eq!(interrupted.code, "E_CANCELLED");
        assert!(interrupted.may_have_executed);
        assert_eq!(
            transport
                .call(json!({"op":"snapshot"}), false, &|| true, None)
                .unwrap()
                .unwrap()["revision"],
            2
        );
        responder.join().unwrap();
    }

    #[test]
    fn timed_out_and_cancelled_reads_are_drained_before_the_next_write() {
        for cancel in [false, true] {
            let (requests, queue) = sync_channel::<Exchange>(1);
            let (release, released) = sync_channel(1);
            let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let signal = cancelled.clone();
            let responder = thread::spawn(move || {
                let first = queue.recv_timeout(Duration::from_secs(2)).unwrap();
                let read: Value = serde_json::from_slice(&first.line).unwrap();
                assert_eq!(read["op"], "snapshot");
                if cancel {
                    signal.store(true, std::sync::atomic::Ordering::Release);
                }
                released.recv_timeout(Duration::from_secs(2)).unwrap();
                assert!(
                    queue.recv_timeout(Duration::from_millis(50)).is_err(),
                    "a write raced a pending read"
                );
                let reply = json!({"ok":true,"request_id":read["request_id"],
                    "result":{"elements":[{"enabled":true}]}});
                first
                    .response
                    .unwrap()
                    .reply
                    .send(Some(serde_json::to_vec(&reply).unwrap()))
                    .unwrap();
                let second = queue.recv_timeout(Duration::from_secs(2)).unwrap();
                let write: Value = serde_json::from_slice(&second.line).unwrap();
                assert_eq!(write["op"], "act");
                assert_ne!(read["request_id"], write["request_id"]);
                let reply =
                    json!({"ok":true,"request_id":write["request_id"],"result":{"applied":true}});
                second
                    .response
                    .unwrap()
                    .reply
                    .send(Some(serde_json::to_vec(&reply).unwrap()))
                    .unwrap();
            });
            let mut transport = HelperTransport {
                requests,
                pending_read: None,
            };
            let started = Instant::now();
            let budget = if cancel {
                Duration::from_secs(1)
            } else {
                Duration::from_millis(40)
            };
            let error = transport
                .call(
                    json!({"op":"snapshot"}),
                    false,
                    &|| !cancelled.load(std::sync::atomic::Ordering::Acquire),
                    Some(started + budget),
                )
                .unwrap()
                .unwrap_err();
            assert_eq!(error.code, if cancel { "E_CANCELLED" } else { "E_TIMEOUT" });
            assert!(!error.may_have_executed);
            assert!(transport.pending_read.is_some());
            release.send(()).unwrap();
            let applied = transport
                .call(json!({"op":"act"}), true, &|| true, None)
                .unwrap()
                .unwrap();
            assert_eq!(applied["applied"], true);
            assert!(transport.pending_read.is_none());
            responder.join().unwrap();
        }
    }

    #[cfg(windows)]
    struct WindowsFixture(Child);

    #[cfg(windows)]
    impl Drop for WindowsFixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(windows)]
    fn windows_fixture_config(mode: DesktopMode) -> DesktopConfig {
        let app_path = PathBuf::from(std::env::var_os("ADL_TEST_UIA_FIXTURE").unwrap());
        let helper = PathBuf::from(std::env::var_os("ADL_TEST_UIA_HELPER").unwrap());
        assert!(app_path.is_absolute());
        assert_eq!(app_path.file_name().unwrap(), "FixtureApp.exe");
        let bytes = std::fs::read(&helper).unwrap();
        let helper_sha256 = Some(format!("{:x}", Sha256::digest(bytes)));
        DesktopConfig {
            helper,
            helper_sha256,
            app_id: "fixture".to_owned(),
            app_path,
            lifecycle_enabled: false,
            operation_mode: mode,
            visual: VisualPermission::default(),
            controls_path: None,
            interactive: input::InputPolicy::default(),
            all_applications: false,
            allow_personal: false,
        }
    }

    #[cfg(windows)]
    fn windows_fixture(mode: DesktopMode) -> (WindowsFixture, DesktopConfig) {
        let fixture_config = windows_fixture_config(mode);
        let fixture = WindowsFixture(Command::new(&fixture_config.app_path).spawn().unwrap());
        (fixture, fixture_config)
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires the built UIA helper and WinForms fixture on Windows"]
    fn windows_private_desktop_lifecycle_revokes_sessions_on_quit() {
        let mut desktop = windows_fixture_config(DesktopMode::ReadOnly);
        desktop.lifecycle_enabled = true;
        let mut config = crate::config::Config::load(&[]).unwrap();
        config.desktop = Some(desktop);
        let engine = crate::engine::Engine::new(config);
        let cancelled = AtomicBool::new(false);
        let call = |tool, args| {
            let answer = engine.call(tool, args, &cancelled);
            serde_json::from_str::<Value>(answer["content"][0]["text"].as_str().unwrap()).unwrap()
        };
        let application = |action| {
            call(
                "adl_app",
                json!({"action":action,"application_id":"fixture"}),
            )
        };
        let listing = call("adl_applications", json!({}));
        assert_eq!(listing["applications"][0]["application_id"], "fixture");
        assert_eq!(
            call(
                "adl_app",
                json!({"application_id":"other","action":"launch"})
            )["error"]["code"],
            "E_POLICY_DENIED"
        );
        assert_eq!(application("status")["running"], false);
        let launched = application("launch");
        assert_eq!(launched["managed"], true, "{launched}");
        assert_eq!(launched["changed"], true, "{launched}");
        let operation = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_eq!(application("launch")["changed"], false);
            let until = Instant::now() + Duration::from_secs(30);
            let target = loop {
                let targets = call("adl_targets", json!({"surface":"desktop"}));
                if let Some(rows) = targets["targets"].as_array() {
                    if let Some(target) = rows
                        .iter()
                        .find(|target| target["name"] == "ADL Native UIA Fixture")
                    {
                        break target["target_id"].clone();
                    }
                } else {
                    assert_eq!(targets["error"]["code"], "E_TARGET_NOT_FOUND", "{targets}");
                }
                assert!(Instant::now() < until, "fixture window was not discovered");
                thread::sleep(Duration::from_millis(100));
            };
            let opened = call(
                "adl_open",
                json!({"target_id":target,"mode":"background_semantic"}),
            );
            assert_eq!(opened["ok"], true, "{opened}");
            opened["session_id"].clone()
        }));
        let quit = application("quit");
        let session = operation.unwrap();
        assert_eq!(quit["running"], false, "{quit}");
        assert_eq!(quit["changed"], true, "{quit}");
        assert_eq!(call("adl_sessions", json!({}))["sessions"], json!([]));
        assert_eq!(
            call("adl_observe", json!({"session_id":session}))["error"]["code"],
            "E_TARGET_NOT_FOUND"
        );
        assert_eq!(application("quit")["changed"], false);
        engine.stop();
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires Windows Graphics Capture and the dedicated WinForms fixture"]
    fn windows_uia_fixture_captures_and_crops_only_its_retained_window() {
        let (_fixture, mut desktop) = windows_fixture(DesktopMode::ReadOnly);
        desktop.visual = serde_json::from_value(json!({"enabled":true,
            "maskRegions":[{"x":0,"y":0,"width":1,"height":1}]}))
        .unwrap();
        let mut config = crate::config::Config::load(&[]).unwrap();
        config.desktop = Some(desktop);
        let engine = crate::engine::Engine::new(config);
        assert!(
            engine
                .tools()
                .iter()
                .any(|tool| tool["name"] == "adl_capture")
        );
        let cancel = AtomicBool::new(false);
        let metadata = |reply: &Value| {
            serde_json::from_str::<Value>(reply["content"][0]["text"].as_str().unwrap()).unwrap()
        };
        let until = Instant::now() + Duration::from_secs(30);
        let id = loop {
            let result =
                metadata(&engine.call("adl_targets", json!({"surface":"desktop"}), &cancel));
            let rows = result["targets"]
                .as_array()
                .unwrap_or_else(|| panic!("{result}"));
            if let Some(row) = rows
                .iter()
                .find(|row| row["name"] == "ADL Native UIA Fixture")
            {
                assert_eq!(row["visual_capture"], true, "{row}");
                break row["target_id"].clone();
            }
            assert!(Instant::now() < until, "fixture window was not discovered");
            thread::sleep(Duration::from_millis(100));
        };
        let session = metadata(&engine.call("adl_open", json!({"target_id":id}), &cancel));
        assert_eq!(session["ok"], true, "{session}");
        let session_id = session["session_id"].clone();
        let result = engine.call(
            "adl_capture",
            json!({"session_id":session_id,"max_dimension":128}),
            &cancel,
        );
        let capture = metadata(&result);
        assert_eq!(capture["ok"], true, "{capture}");
        assert_eq!(capture["redacted"], true);
        assert_eq!(result["content"][1]["mimeType"], "image/png");
        let source = capture["source"].clone();
        let frame_id = capture["frame_id"].clone();
        let result = engine.call(
            "adl_capture",
            json!({"session_id":session_id,"frame_id":frame_id,
            "region":{"x":0,"y":0,"width":1,"height":1}}),
            &cancel,
        );
        let crop = metadata(&result);
        assert_eq!(crop["frame_id"], frame_id);
        assert_eq!(crop["source"], source);
        assert_eq!(crop["output"]["width"], 1);
        assert_eq!(crop["output"]["height"], 1);
        assert_eq!(result["content"][1]["mimeType"], "image/png");
        assert_eq!(
            metadata(&engine.call("adl_close", json!({"session_id":session_id}), &cancel))["closed"],
            true
        );
        let closed = metadata(&engine.call(
            "adl_capture",
            json!({"session_id":session_id,"frame_id":frame_id}),
            &cancel,
        ));
        assert_eq!(closed["error"]["code"], "E_TARGET_NOT_FOUND");
        engine.stop();
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a logged-in Windows desktop and the built UIA WinForms fixture"]
    fn windows_uia_fixture_semantic_round_trip() {
        let (_fixture, fixture_config) = windows_fixture(DesktopMode::Standard);
        let mut desktop = Desktop::new(fixture_config, Arc::new(AtomicBool::new(true)));
        let allowed = || true;
        let expires = Instant::now() + Duration::from_secs(15);
        let target = loop {
            let mut targets = desktop.discover(&allowed).unwrap().into_iter();
            if let Some(target) = targets.find(|target| target.label == "ADL Native UIA Fixture") {
                break target;
            }
            assert!(
                Instant::now() < expires,
                "fixture window was not discovered"
            );
            thread::sleep(Duration::from_millis(100));
        };
        assert!(target.mutations);
        assert_eq!(target.application_id, "fixture");
        let session = desktop.open(&target.id, &allowed).unwrap();
        let first = desktop.snapshot(&session, &allowed).unwrap();
        let initial = desktop.snapshot(&session, &allowed).unwrap();
        assert_eq!(first.revision, initial.revision);
        let password = initial.elements.iter().find(|e| e.sensitive).unwrap();
        assert_eq!(password.name, "[redacted]");
        assert!(password.value.is_none());
        let blocked = desktop
            .act(
                &session,
                initial.revision,
                &password.id,
                DesktopAction::Fill("x"),
                false,
                &allowed,
            )
            .err()
            .unwrap();
        assert_eq!(blocked.code, "E_PRIVACY_BLOCKED");
        assert!(!blocked.may_have_executed);
        let delete = initial
            .elements
            .iter()
            .find(|e| e.name == "Delete record")
            .unwrap();
        let blocked = desktop
            .act(
                &session,
                initial.revision,
                &delete.id,
                DesktopAction::Click,
                false,
                &allowed,
            )
            .err()
            .unwrap();
        assert_eq!(blocked.code, "E_APPROVAL_REQUIRED");
        assert!(!blocked.may_have_executed);
        let field = initial
            .elements
            .iter()
            .find(|e| e.name == "Fixture text")
            .unwrap();
        assert_eq!(field.role, "textbox");
        desktop
            .act(
                &session,
                initial.revision,
                &field.id,
                DesktopAction::Fill("native-fixture-value"),
                false,
                &allowed,
            )
            .unwrap();
        let filled = desktop.snapshot(&session, &allowed).unwrap();
        assert_ne!(initial.revision, filled.revision);
        assert!(
            filled
                .elements
                .iter()
                .any(|field| field.name == "Fixture text"
                    && field.value.as_deref() == Some("native-fixture-value"))
        );
        let button = filled
            .elements
            .iter()
            .find(|e| e.name == "Fixture button")
            .unwrap();
        desktop
            .act(
                &session,
                filled.revision,
                &button.id,
                DesktopAction::Click,
                false,
                &allowed,
            )
            .unwrap();
        let clicked = desktop.snapshot(&session, &allowed).unwrap();
        assert!(
            clicked
                .elements
                .iter()
                .any(|label| label.name == "Button clicks: 1")
        );
        desktop.close(&session, &allowed).unwrap();
        assert_eq!(
            desktop.snapshot(&session, &allowed).err().unwrap().code,
            "E_TARGET_NOT_FOUND"
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a logged-in Windows desktop and the built UIA WinForms fixture"]
    fn windows_uia_fixture_waits_for_an_enabled_control() {
        let (_fixture, fixture_config) = windows_fixture(DesktopMode::ReadOnly);
        let mut config = crate::config::Config::load(&[]).unwrap();
        config.desktop = Some(fixture_config);
        let engine = crate::engine::Engine::new(config);
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let call = |tool, args| {
            let result = engine.call(tool, args, &cancelled);
            serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap()
        };
        let until = Instant::now() + Duration::from_secs(20);
        let target = loop {
            let targets = call("adl_targets", json!({"surface":"desktop"}));
            let rows = targets["targets"]
                .as_array()
                .unwrap_or_else(|| panic!("{targets}"));
            if let Some(target) = rows
                .iter()
                .find(|target| target["name"] == "ADL Native UIA Fixture")
            {
                break target["target_id"].clone();
            }
            assert!(Instant::now() < until, "fixture window was not discovered");
            thread::sleep(Duration::from_millis(100));
        };
        let opened = call(
            "adl_open",
            json!({"target_id":target,"mode":"background_semantic"}),
        );
        assert_eq!(opened["ok"], true, "{opened}");
        let session = &opened["session_id"];
        let wait = || {
            call(
                "adl_wait",
                json!({"session_id":session,
            "condition":{"role":"button","name":"Fixture button","state":"enabled"},"timeout_ms":30000}),
            )
        };
        assert_eq!(wait(), json!({"ok":true,"revision":1,"matched":true}));
        let result = call(
            "adl_wait",
            json!({"session_id":session,
            "condition":{"name":"Never appears"},"timeout_ms":10}),
        );
        assert_eq!(result["error"]["code"], "E_TIMEOUT", "{result}");
        let resumed = wait();
        assert_eq!(resumed["matched"], true, "{resumed}");
        assert_eq!(
            call("adl_close", json!({"session_id":session}))["closed"],
            true
        );
    }
}
#[test]
fn desktop_helper_drops_engine_credentials_and_keeps_display_settings() {
    let mut command = Command::new("fixture");
    command
        .env("ADL_APPROVAL_TOKEN", "synthetic-credential")
        .env("ADL_OPERATION_EPOCH", "synthetic-epoch")
        .env("DISPLAY", ":1");
    strip_engine_environment(
        &mut command,
        [
            "ADL_APPROVAL_TOKEN".into(),
            "ADL_OPERATION_EPOCH".into(),
            "DISPLAY".into(),
        ],
    );
    let vars: BTreeMap<_, _> = command.get_envs().collect();
    assert_eq!(vars[std::ffi::OsStr::new("ADL_APPROVAL_TOKEN")], None);
    assert_eq!(vars[std::ffi::OsStr::new("ADL_OPERATION_EPOCH")], None);
    assert_eq!(
        vars[std::ffi::OsStr::new("DISPLAY")],
        Some(std::ffi::OsStr::new(":1"))
    );
}
